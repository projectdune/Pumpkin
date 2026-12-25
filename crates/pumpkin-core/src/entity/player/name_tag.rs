//! A name tag of any text, drawn in place of the vanilla one.
//!
//! The vanilla client colours a player's name above their head with one of the 16 named colours at
//! most (their team's). This is a text display that rides the player instead: it takes any colour,
//! follows the player without a move packet of its own, and hides the vanilla name tag, which the
//! client doesn't draw on an entity that carries another (`LivingEntityRenderer.shouldShowName`).
//!
//! It isn't an entity of the world. The player's [`TrackedEntity`] sends it to whoever sees the
//! player, so it comes and goes with them; the player doesn't get their own.

use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Mutex, MutexGuard, PoisonError};

use bytes::BufMut;
use pumpkin_data::entity::EntityType;
use pumpkin_data::packet::CURRENT_MC_VERSION;
use pumpkin_data::tracked_data::text_display;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::java::client::play::{
    CRemoveEntities, CSetEntityMetadata, CSetPassengers, CSpawnEntity, Metadata,
};
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::text::TextComponent;
use uuid::Uuid;

use crate::entity::decoration::display::Vector3fSerializer;
use crate::entity::player::Player;
use crate::entity::{Entity, EntityBase};
use crate::net::java::JavaClient;
use crate::world::World;
use crate::world::entity_tracker::TrackedEntity;

/// From the top of the player's hitbox, where a passenger sits, to the bottom of the vanilla tag.
const HEIGHT: f32 = 0.275;
/// Turns to face the viewer.
const BILLBOARD_CENTER: u8 = 3;
/// Block and sky light 15, as readable in the dark as the vanilla tag.
const FULL_BRIGHT: i32 = 15 << 4 | 15 << 20;
const SEE_THROUGH: u8 = 0b010;
/// The background the viewer chose for name tags and chat.
const DEFAULT_BACKGROUND: u8 = 0b100;

/// What the viewers of the player have on screen.
#[derive(Clone, Debug, PartialEq)]
struct Shown {
    text: TextComponent,
    sneaking: bool,
}

pub struct NameTag {
    entity_id: i32,
    entity_uuid: Uuid,
    text: Mutex<Option<TextComponent>>,
    /// Held while packets are queued, so a viewer gets them in the order things happened.
    shown: Mutex<Option<Shown>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Default for NameTag {
    fn default() -> Self {
        Self::new()
    }
}

impl NameTag {
    #[must_use]
    pub fn new() -> Self {
        Self {
            entity_id: Entity::reserve_ids(1),
            entity_uuid: Uuid::new_v4(),
            text: Mutex::new(None),
            shown: Mutex::new(None),
        }
    }

    #[must_use]
    pub fn get(&self) -> Option<TextComponent> {
        lock(&self.text).clone()
    }

    /// Viewers get it with the next tick of the world.
    pub fn set(&self, text: Option<TextComponent>) {
        *lock(&self.text) = text;
    }

    /// Sends what changed since the last tick to everyone who sees the player.
    pub fn sync(&self, player: &Player, tracked: &TrackedEntity, world: &World) {
        let entity = player.get_entity();
        let hidden = player.is_spectator() || entity.invisible.load(Relaxed);
        let sneaking = entity.is_sneaking();
        let mut shown = lock(&self.shown);
        let wanted = {
            let text = lock(&self.text);
            let text = text.as_ref().filter(|_| !hidden);
            match (text, shown.as_ref()) {
                (None, None) => return,
                (Some(text), Some(now)) if now.sneaking == sneaking && now.text == *text => return,
                (text, _) => text.map(|text| Shown {
                    text: text.clone(),
                    sneaking,
                }),
            }
        };
        if let Some(new) = &wanted {
            if shown.is_none() {
                entity.name_tag.store(self.entity_id, Relaxed);
                tracked.send_to_tracking_players(&self.spawn_packet(entity), world);
                tracked.send_to_tracking_players(&self.metadata_packet(new), world);
                let passengers = entity.passenger_ids(&lock(&entity.passengers));
                tracked.send_to_tracking_players(
                    &CSetPassengers::new(VarInt(entity.entity_id), &passengers),
                    world,
                );
            } else {
                tracked.send_to_tracking_players(&self.metadata_packet(new), world);
            }
        } else {
            entity.name_tag.store(0, Relaxed);
            tracked
                .send_to_tracking_players(&CRemoveEntities::new(&[VarInt(self.entity_id)]), world);
        }
        *shown = wanted;
    }

    /// For someone who just got the player's spawn packet. The passengers packet comes after.
    pub fn pair(&self, entity: &Entity, client: &JavaClient) {
        let shown = lock(&self.shown);
        if let Some(shown) = shown.as_ref() {
            client.try_send_packet(&self.spawn_packet(entity));
            client.try_send_packet(&self.metadata_packet(shown));
        }
    }

    fn spawn_packet(&self, entity: &Entity) -> CSpawnEntity {
        CSpawnEntity::new(
            VarInt(self.entity_id),
            self.entity_uuid,
            VarInt(i32::from(EntityType::TEXT_DISPLAY.id)),
            entity.pos.load(),
            0.0,
            0.0,
            0.0,
            VarInt(0),
            Vector3::new(0.0, 0.0, 0.0),
        )
    }

    fn metadata_packet(&self, shown: &Shown) -> CSetEntityMetadata {
        CSetEntityMetadata::new(VarInt(self.entity_id), metadata(shown))
    }
}

/// As the vanilla tag: seen through walls from 64 blocks, but when sneaking fainter, from half as
/// far and not through walls.
fn metadata(shown: &Shown) -> Box<[u8]> {
    let version = CURRENT_MC_VERSION;
    let (flags, opacity, view_range) = if shown.sneaking {
        (DEFAULT_BACKGROUND, 0x80_u8, 0.5_f32)
    } else {
        (DEFAULT_BACKGROUND | SEE_THROUGH, 0xFF, 1.0)
    };
    let mut buf = Vec::new();
    let height = Vector3fSerializer(0.0, HEIGHT, 0.0);
    let _ = Metadata::new(text_display::TRANSLATION, height).write(&mut buf, &version);
    let _ = Metadata::new(text_display::BILLBOARD, BILLBOARD_CENTER).write(&mut buf, &version);
    let _ = Metadata::new(text_display::BRIGHTNESS, VarInt(FULL_BRIGHT)).write(&mut buf, &version);
    let _ = Metadata::new(text_display::VIEW_RANGE, view_range).write(&mut buf, &version);
    let _ = Metadata::new(text_display::TEXT, shown.text.clone()).write(&mut buf, &version);
    let _ = Metadata::new(text_display::LINE_WIDTH, VarInt(1000)).write(&mut buf, &version);
    let _ = Metadata::new(text_display::TEXT_OPACITY, opacity).write(&mut buf, &version);
    let _ = Metadata::new(text_display::TEXT_DISPLAY_FLAGS, flags).write(&mut buf, &version);
    buf.put_u8(255);
    buf.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(sneaking: bool) -> Shown {
        Shown {
            text: TextComponent::text("[42] PHARAOH Tidec"),
            sneaking,
        }
    }

    #[test]
    fn a_sneaking_players_tag_is_fainter_and_not_seen_through_walls() {
        let (standing, sneaking) = (metadata(&shown(false)), metadata(&shown(true)));
        // The last two values: opacity, then the flags, each after its index and type; then the end.
        let tail = |m: &[u8]| (m[m.len() - 5], m[m.len() - 2], m[m.len() - 1]);
        assert_eq!(tail(&standing), (0xFF, 0b110, 255));
        assert_eq!(tail(&sneaking), (0x80, 0b100, 255));
    }

    #[test]
    fn every_name_tag_has_its_own_entity() {
        let (a, b) = (NameTag::new(), NameTag::new());
        assert_ne!(a.entity_id, b.entity_id);
        assert!(a.entity_id != 0 && a.get().is_none());
        a.set(Some(TextComponent::text("Tidec")));
        assert_eq!(a.get(), Some(TextComponent::text("Tidec")));
    }
}
