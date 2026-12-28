//! Moves of players, as the players around them see them.
//!
//! A client reports its position up to 20 times a second. Passing every report on to everyone
//! nearby costs `players * players` packets, which a crowded spawn cannot carry. So the tracker
//! sends the moves, as vanilla does: every 2 ticks, and only what changed. In a crowd that is
//! still too much, so each viewer hears less often about the players who are not close to them.

use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

use bytes::Bytes;
use pumpkin_data::packet::CURRENT_MC_VERSION;
use pumpkin_protocol::ClientPacket;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::java::client::play::{
    CEntityPositionSync, CEntityVelocity, CHeadRot, CUpdateEntityPos, CUpdateEntityPosRot,
    CUpdateEntityRot,
};
use pumpkin_util::math::pack_degrees;
use pumpkin_util::math::vector3::Vector3;

use super::{EntityTracker, MIN_MOVE_SQUARED, MoveSync, TrackedEntity, encode_delta};
use crate::entity::{Entity, EntityBase, player::Player};
use crate::net::ClientPlatform;
use crate::net::java::JavaClient;

/// Ticks between two looks at which players are close to a viewer.
const RANKING_INTERVAL: u32 = 20;
/// Vanilla sends the full position after this many updates without one.
const MAX_RELATIVE_MOVES: u32 = 400;

/// How often a viewer hears about the moves of a player.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum MoveRate {
    /// Vanilla's rate for players.
    #[default]
    Close,
    /// The client spreads a move over 3 ticks, so this still looks like walking.
    Near,
    Far,
}

impl MoveRate {
    const ALL: [Self; 3] = [Self::Close, Self::Near, Self::Far];

    const fn interval(self) -> u32 {
        match self {
            Self::Close => 2,
            Self::Near => 4,
            Self::Far => 10,
        }
    }

    /// The rate for the player who is the `rank`th closest to a viewer, counted from 0.
    fn of(rank: usize, distance_squared: f64) -> Self {
        if rank < 24 && distance_squared <= 48.0 * 48.0 {
            Self::Close
        } else if rank < 64 && distance_squared <= 96.0 * 96.0 {
            Self::Near
        } else {
            Self::Far
        }
    }
}

/// Someone whose client knows the tracked entity.
pub(super) struct Viewer {
    pub client: Arc<ClientPlatform>,
    rate: MoveRate,
    /// Whether the client has the position that the next relative move of its rate starts from.
    in_step: bool,
}

impl Viewer {
    pub fn new(client: Arc<ClientPlatform>) -> Self {
        Self {
            client,
            rate: MoveRate::default(),
            in_step: false,
        }
    }

    fn set_rate(&mut self, rate: MoveRate) {
        if self.rate != rate {
            self.rate = rate;
            self.in_step = false;
        }
    }
}

/// What the viewers of one rate last heard about a player.
#[derive(Clone, Copy)]
pub(super) struct SentMove {
    pos: Vector3<f64>,
    yaw: u8,
    pitch: u8,
    on_ground: bool,
    riding: bool,
    relative_moves: u32,
}

impl SentMove {
    pub fn now(entity: &Entity, riding: bool) -> Self {
        Self {
            pos: entity.pos.load(),
            yaw: pack_degrees(entity.yaw.load()),
            pitch: pack_degrees(entity.pitch.load()),
            on_ground: entity.on_ground.load(Relaxed),
            riding,
            relative_moves: 0,
        }
    }

    /// The packet that takes viewers from here to `now`, with this moved along to where it
    /// leaves them.
    fn advance(&mut self, now: Self) -> Option<MoveSync> {
        let turned = (now.yaw, now.pitch) != (self.yaw, self.pitch);
        if now.riding {
            // The vehicle carries the player on the client.
            let sync = turned.then_some(MoveSync::Rot);
            *self = now;
            return sync;
        }
        let moved = (now.pos - self.pos).length_squared() >= MIN_MOVE_SQUARED;
        let sync = match encode_delta(self.pos, now.pos) {
            Some(delta)
                if self.relative_moves < MAX_RELATIVE_MOVES
                    && !self.riding
                    && self.on_ground == now.on_ground =>
            {
                match (moved, turned) {
                    (true, true) => MoveSync::PosRot(delta),
                    (true, false) => MoveSync::Pos(delta),
                    (false, true) => MoveSync::Rot,
                    (false, false) => return None,
                }
            }
            _ => {
                *self = now;
                return Some(MoveSync::Absolute);
            }
        };
        let relative_moves = self.relative_moves + 1;
        let pos = if moved { now.pos } else { self.pos };
        *self = Self {
            pos,
            relative_moves,
            ..now
        };
        Some(sync)
    }
}

/// The packet's bytes, for all receivers.
fn encode<P: ClientPacket>(packet: &P) -> Option<Bytes> {
    JavaClient::serialize_packet_for_version(packet, CURRENT_MC_VERSION).ok()
}

impl TrackedEntity {
    /// The clients were told where this player is by another packet, or not at all: the next
    /// move they get says where the player is, not how far they went.
    pub fn resync_viewers(&self) {
        for viewer in self
            .seen_by
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values_mut()
        {
            viewer.in_step = false;
        }
    }

    /// The player's own velocity changed on the server, for example by a push.
    pub fn mark_pushed(&self) {
        self.pushed.store(true, Relaxed);
    }

    /// Sends what is due of this player's moves to the Java clients that see them.
    pub(super) fn send_player_moves(&self) {
        // Not every player in the same tick.
        let tick = self
            .tick_count
            .fetch_add(1, Relaxed)
            .wrapping_add(self.entity_id as u32);
        for rate in MoveRate::ALL {
            if tick.is_multiple_of(rate.interval()) {
                self.send_player_move(rate);
            }
        }
    }

    fn send_player_move(&self, rate: MoveRate) {
        let entity = self.entity.get_entity();
        let now = SentMove::now(entity, self.entity.is_passenger());
        let mut viewers = self
            .seen_by
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut sent = self
            .sent_moves
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let sent = &mut sent[rate as usize];

        let old_yaw = sent.yaw;
        let sync = sent.advance(now);
        let id = VarInt(self.entity_id);
        let position = || {
            encode(&CEntityPositionSync::new(
                id,
                sent.pos,
                Vector3::new(0.0, 0.0, 0.0),
                entity.yaw.load(),
                entity.pitch.load(),
                now.on_ground,
            ))
        };
        // A player looks where their body is turned.
        let head = || encode(&CHeadRot::new(id, now.yaw));
        let motion = (rate == MoveRate::Close && self.pushed.swap(false, Relaxed))
            .then(|| encode(&CEntityVelocity::new(id, entity.velocity.load())))
            .flatten();

        let mut step: Option<Vec<Bytes>> = None;
        let mut full: Option<Vec<Bytes>> = None;
        for viewer in viewers.values_mut().filter(|viewer| viewer.rate == rate) {
            let ClientPlatform::Java(client) = viewer.client.as_ref() else {
                continue;
            };
            let packets = if viewer.in_step {
                step.get_or_insert_with(|| {
                    let moved = match sync {
                        Some(MoveSync::Pos(delta)) => {
                            encode(&CUpdateEntityPos::new(id, delta, now.on_ground))
                        }
                        Some(MoveSync::PosRot(delta)) => encode(&CUpdateEntityPosRot::new(
                            id,
                            delta,
                            now.yaw,
                            now.pitch,
                            now.on_ground,
                        )),
                        Some(MoveSync::Rot) => encode(&CUpdateEntityRot::new(
                            id,
                            now.yaw,
                            now.pitch,
                            now.on_ground,
                        )),
                        Some(MoveSync::Absolute) => position(),
                        None => None,
                    };
                    let turned = (old_yaw != now.yaw).then(head).flatten();
                    motion.iter().cloned().chain(moved).chain(turned).collect()
                })
            } else {
                viewer.in_step = true;
                full.get_or_insert_with(|| {
                    let position = (!now.riding).then(position).flatten();
                    motion
                        .iter()
                        .cloned()
                        .chain(position)
                        .chain(head())
                        .collect()
                })
            };
            for packet in packets.iter() {
                client.try_enqueue_packet(packet.clone());
            }
        }
    }

    fn set_move_rate(&self, viewer: &Player, rate: MoveRate) {
        if let Some(viewer) = self
            .seen_by
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(&viewer.gameprofile.id)
        {
            viewer.set_rate(rate);
        }
    }
}

impl EntityTracker {
    /// Decides again how often `viewer` hears about each player they see, by who is closest.
    pub(super) fn rank_players_around(&self, viewer: &Player, tick: u32) {
        let entity = viewer.get_entity();
        if !tick
            .wrapping_add(entity.entity_id as u32)
            .is_multiple_of(RANKING_INTERVAL)
        {
            return;
        }
        let from = entity.pos.load();
        let mut seen: Vec<_> = self
            .entity_map
            .iter()
            .filter(|tracked| {
                tracked.entity.get_player().is_some() && tracked.is_seen_by(&viewer.gameprofile.id)
            })
            .map(|tracked| {
                let pos = tracked.entity.get_entity().pos.load();
                ((pos - from).length_squared(), tracked.value().clone())
            })
            .collect();
        seen.sort_unstable_by(|(a, _), (b, _)| a.total_cmp(b));
        for (rank, (distance_squared, tracked)) in seen.iter().enumerate() {
            tracked.set_move_rate(viewer, MoveRate::of(rank, *distance_squared));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(x: f64) -> SentMove {
        SentMove {
            pos: Vector3::new(x, 64.0, 0.0),
            yaw: 0,
            pitch: 0,
            on_ground: true,
            riding: false,
            relative_moves: 0,
        }
    }

    /// What a client makes of the packets, as vanilla's `VecDeltaCodec` does.
    fn follow(seen: f64, sync: Option<MoveSync>, now: f64) -> f64 {
        match sync {
            Some(MoveSync::Pos(delta) | MoveSync::PosRot(delta)) => {
                ((seen * 4096.0).round() + f64::from(delta.x)) / 4096.0
            }
            Some(MoveSync::Absolute) => now,
            Some(MoveSync::Rot) | None => seen,
        }
    }

    #[test]
    fn relative_moves_do_not_drift() {
        let mut sent = at(0.3);
        let mut seen = 0.3;
        for step in 1..=5_000 {
            let now = 0.1f64.mul_add(f64::from(step), 0.300_01);
            seen = follow(seen, sent.advance(at(now)), now);
            assert!(
                (seen - now).abs() < 0.001,
                "step {step}: {seen} is not {now}"
            );
        }
    }

    #[test]
    fn standing_still_sends_nothing() {
        let mut sent = at(1.0);
        assert!(sent.advance(at(1.0)).is_none());
        assert!(matches!(
            sent.advance(SentMove { yaw: 9, ..at(1.0) }),
            Some(MoveSync::Rot)
        ));
    }

    #[test]
    fn far_moves_and_landing_send_the_position() {
        let mut sent = at(0.0);
        assert!(matches!(sent.advance(at(9.0)), Some(MoveSync::Absolute)));
        let jumped = SentMove {
            on_ground: false,
            ..at(9.1)
        };
        assert!(matches!(sent.advance(jumped), Some(MoveSync::Absolute)));
        assert!(matches!(sent.advance(at(9.2)), Some(MoveSync::Absolute)));
        assert!(matches!(sent.advance(at(9.3)), Some(MoveSync::Pos(_))));
    }

    #[test]
    fn leaving_a_vehicle_sends_the_position() {
        let mut sent = at(0.0);
        let riding = SentMove {
            riding: true,
            ..at(3.0)
        };
        assert!(sent.advance(riding).is_none());
        assert!(matches!(sent.advance(at(3.1)), Some(MoveSync::Absolute)));
    }

    #[test]
    fn only_a_crowd_or_distance_slows_moves_down() {
        assert_eq!(MoveRate::of(0, 0.0), MoveRate::Close);
        assert_eq!(MoveRate::of(23, 100.0), MoveRate::Close);
        assert_eq!(MoveRate::of(24, 100.0), MoveRate::Near);
        assert_eq!(MoveRate::of(64, 100.0), MoveRate::Far);
        assert_eq!(MoveRate::of(0, 60.0 * 60.0), MoveRate::Near);
        assert_eq!(MoveRate::of(0, 100.0 * 100.0), MoveRate::Far);
    }
}
