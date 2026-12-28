use bytes::Bytes;
use dashmap::DashMap;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use std::hash::BuildHasher;
use std::num::NonZero;
use std::sync::{Arc, Weak};

use crate::net::java::chunk_data::CPartlyLitChunk;
use pumpkin_data::packet::CURRENT_MC_VERSION;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::java::client::play::{CChunkBatchEnd, CChunkBatchStart, CUnloadChunk};
use pumpkin_protocol::ser::NetworkWriteExt;
use pumpkin_protocol::{ClientPacket, MultiVersionJavaPacket};
use pumpkin_util::math::vector2::Vector2;
use pumpkin_util::version::JavaMinecraftVersion;
use pumpkin_world::chunk::ChunkData;
use pumpkin_world::cylindrical_chunk_iterator::Cylindrical;
use pumpkin_world::level::{Level, SyncChunk};

use crate::net::ClientPlatform;
use crate::net::chunk_budget::{ChunkBudget, Portion};

const MIN_CHUNKS_PER_TICK: f32 = 0.1;
const MAX_CHUNKS_PER_TICK: f32 = 500.0;
const INITIAL_CHUNKS_PER_TICK: f32 = 9.0;
const MAX_CONCURRENT_BATCHES: u16 = 10;

pub struct PreparedChunk {
    pub position: Vector2<i32>,
    pub chunk: SyncChunk,
}

/// A committed Bedrock chunk plus the token identifying this dispatch of it.
pub struct DispatchedChunk {
    pub position: Vector2<i32>,
    pub chunk: SyncChunk,
    pub delivery_token: u64,
}

pub struct PreparedBatch {
    pub chunks: Vec<PreparedChunk>,
    pub epoch_snapshot: u32,
    /// Client protocol, only for batch flow -> chunks are always encoded as `CURRENT_MC_VERSION`.
    pub target_version: JavaMinecraftVersion,
}

pub struct EncodedChunk {
    pub position: Vector2<i32>,
    pub payload: Bytes,
    chunk: SyncChunk,
    /// The chunk's `packet_revision` from before the payload was built.
    revision: u64,
    light_left_out: u64,
}

impl EncodedChunk {
    /// Whether the chunk is still as in the payload, and the light missing there still to be sent.
    fn is_current(&self) -> bool {
        self.chunk.packet_revision() == self.revision
            && self.chunk.is_light_left_out(self.light_left_out)
    }
}

#[derive(Debug)]
pub struct ChunkSender {
    pub pending_chunks: FxHashSet<Vector2<i32>>,
    sent_chunks: FxHashSet<Vector2<i32>>,
    /// Chunks out of view that a Java client still holds, as they were when they left it.
    kept_chunks: FxHashMap<Vector2<i32>, (Weak<ChunkData>, u64)>,
    /// Committed Bedrock chunks packets are still being encoded, by dispatch token.
    awaiting_delivery: FxHashMap<Vector2<i32>, u64>,
    /// Monotonic across resets, so a superseded dispatch can never match again.
    next_delivery_token: u64,
    pub in_flight_batches: u16,
    pub desired_rate: f32,
    pub send_quota: f32,
    pub max_in_flight: u16,
}

impl ChunkSender {
    #[must_use]
    pub fn new() -> Self {
        Self {
            pending_chunks: FxHashSet::default(),
            sent_chunks: FxHashSet::default(),
            kept_chunks: FxHashMap::default(),
            awaiting_delivery: FxHashMap::default(),
            next_delivery_token: 0,
            in_flight_batches: 0,
            desired_rate: INITIAL_CHUNKS_PER_TICK,
            send_quota: 0.0,
            max_in_flight: 1,
        }
    }

    pub fn reset(&mut self) {
        self.pending_chunks.clear();
        self.sent_chunks.clear();
        self.kept_chunks.clear();
        self.awaiting_delivery.clear();
        self.in_flight_batches = 0;
        self.send_quota = 0.0;
    }

    #[must_use]
    pub fn is_chunk_sent(&self, pos: &Vector2<i32>) -> bool {
        self.sent_chunks.contains(pos)
    }

    /// Vanilla `ChunkMap.isChunkTracked` -> the client holds this chunk (view checked by caller).
    #[must_use]
    pub fn is_chunk_ready(&self, pos: &Vector2<i32>) -> bool {
        self.sent_chunks.contains(pos) && !self.awaiting_delivery.contains_key(pos)
    }

    /// Bedrock chunks become ready once `send_chunks` has queued them. Returns the
    /// positions that became ready: a position re-enqueued since its dispatch holds a
    /// newer token and stays not ready until that dispatch completes.
    pub fn mark_delivered(&mut self, deliveries: &[(Vector2<i32>, u64)]) -> Vec<Vector2<i32>> {
        let mut delivered = Vec::with_capacity(deliveries.len());
        for &(pos, token) in deliveries {
            if self.awaiting_delivery.get(&pos) == Some(&token) {
                self.awaiting_delivery.remove(&pos);
                delivered.push(pos);
            }
        }
        delivered
    }

    #[must_use]
    pub fn sent_chunks_count(&self) -> usize {
        self.sent_chunks.len()
    }

    /// Records a chunk sent outside the batch path as held.
    pub fn mark_sent_out_of_band(&mut self, pos: Vector2<i32>) {
        self.pending_chunks.remove(&pos);
        self.awaiting_delivery.remove(&pos);
        self.sent_chunks.insert(pos);
    }

    pub const fn on_batch_acknowledged(&mut self, client_requested_rate: f32) -> bool {
        if self.in_flight_batches == 0 {
            return false;
        }

        self.in_flight_batches = self.in_flight_batches.saturating_sub(1);
        self.desired_rate = if client_requested_rate.is_nan() {
            MIN_CHUNKS_PER_TICK
        } else {
            client_requested_rate.clamp(MIN_CHUNKS_PER_TICK, MAX_CHUNKS_PER_TICK)
        };

        if self.in_flight_batches == 0 {
            self.send_quota = 1.0;
        }

        self.max_in_flight = MAX_CONCURRENT_BATCHES;
        true
    }

    /// Vanilla `ChunkMap.markChunkPendingToSend` -> a held copy stays tracked while re-queued.
    pub fn enqueue_chunk(&mut self, pos: Vector2<i32>) {
        self.awaiting_delivery.remove(&pos);
        self.pending_chunks.insert(pos);
    }

    pub fn unload_chunk(&mut self, client: &ClientPlatform, pos: Vector2<i32>) {
        self.pending_chunks.remove(&pos);
        self.awaiting_delivery.remove(&pos);
        if self.sent_chunks.remove(&pos)
            && let ClientPlatform::Java(java_client) = client
            && !java_client.is_closed()
        {
            java_client.try_send_packet(&CUnloadChunk::new(pos.x, pos.y));
        }
    }

    /// A chunk left the view but stays close: a Java client goes on holding it, so that a player
    /// who walks back over a chunk border doesn't need it again. Returns whether it is kept.
    pub fn keep_chunk(&mut self, pos: Vector2<i32>, chunk: &Arc<ChunkData>) -> bool {
        // One that still waits to be sent once more is not what the client holds.
        if self.pending_chunks.contains(&pos) || !self.sent_chunks.remove(&pos) {
            return false;
        }
        self.kept_chunks
            .insert(pos, (Arc::downgrade(chunk), chunk.packet_revision()));
        true
    }

    /// A chunk came into view. Returns whether the client still holds it exactly as it is now;
    /// if not, it has to be sent.
    pub fn take_back(&mut self, pos: Vector2<i32>, chunk: Option<&Arc<ChunkData>>) -> bool {
        let Some((kept, revision)) = self.kept_chunks.remove(&pos) else {
            return false;
        };
        let same = chunk.is_some_and(|chunk| {
            std::ptr::eq(kept.as_ptr(), Arc::as_ptr(chunk)) && chunk.packet_revision() == revision
        });
        if same {
            self.sent_chunks.insert(pos);
        }
        same
    }

    /// Makes the client forget the chunks it holds out of view, except those `stays` is true for.
    pub fn forget_kept_chunks(
        &mut self,
        client: &ClientPlatform,
        stays: impl Fn(&Vector2<i32>) -> bool,
    ) {
        self.kept_chunks.retain(|pos, _| {
            let stays = stays(pos);
            if !stays
                && let ClientPlatform::Java(java_client) = client
                && !java_client.is_closed()
            {
                java_client.try_send_packet(&CUnloadChunk::new(pos.x, pos.y));
            }
            stays
        });
    }

    fn collect_sorted_candidates(
        &self,
        level: &Level,
        center: Vector2<i32>,
        view_distance: NonZero<u8>,
        portion: &mut Portion,
    ) -> Vec<PreparedChunk> {
        let mut ready = Vec::new();

        // If pending_chunks is small, sorting it directly avoids scanning offsets.
        if self.pending_chunks.len() <= 16 {
            let mut sorted: Vec<Vector2<i32>> = self.pending_chunks.iter().copied().collect();
            sorted.sort_unstable_by_key(|pos| {
                let dx = (pos.x - center.x).unsigned_abs() as u64;
                let dz = (pos.y - center.y).unsigned_abs() as u64;
                dx * dx + dz * dz
            });

            for pos in sorted {
                if let Some(chunk) = level.loaded_chunks.get(&pos) {
                    if !portion.take(pos.x - center.x, pos.y - center.y) {
                        break;
                    }
                    ready.push(PreparedChunk {
                        position: pos,
                        chunk: chunk.value().clone(),
                    });
                }
            }
        } else {
            // Re-use precompiled cylindrical chunk view LUT which is already sorted center-outward.
            let offsets = Cylindrical::get_offsets(view_distance.get());
            for &(dx, dy) in offsets {
                if portion.is_empty() {
                    break;
                }

                let pos = Vector2::new(center.x + i32::from(dx), center.y + i32::from(dy));
                if self.pending_chunks.contains(&pos)
                    && let Some(chunk) = level.loaded_chunks.get(&pos)
                {
                    if !portion.take(i32::from(dx), i32::from(dy)) {
                        break;
                    }
                    ready.push(PreparedChunk {
                        position: pos,
                        chunk: chunk.value().clone(),
                    });
                }
            }

            // Fallback for any pending chunks outside the precomputed table
            if ready.is_empty() {
                for &pos in &self.pending_chunks {
                    if let Some(chunk) = level.loaded_chunks.get(&pos) {
                        if !portion.take(pos.x - center.x, pos.y - center.y) {
                            break;
                        }
                        ready.push(PreparedChunk {
                            position: pos,
                            chunk: chunk.value().clone(),
                        });
                    }
                }
            }
        }

        ready
    }

    pub fn prepare_batch(
        &mut self,
        level: &Level,
        budget: &ChunkBudget,
        player_chunk: Vector2<i32>,
        view_distance: NonZero<u8>,
        epoch: u32,
        version: JavaMinecraftVersion,
    ) -> Option<PreparedBatch> {
        if version >= JavaMinecraftVersion::V_1_20_2 && self.in_flight_batches >= self.max_in_flight
        {
            return None;
        }

        let max_batch = self.desired_rate.max(1.0);
        self.send_quota = (self.send_quota + self.desired_rate).min(max_batch);

        if self.send_quota < 1.0 || self.pending_chunks.is_empty() {
            return None;
        }

        let mut portion = budget.portion(self.send_quota.floor() as usize);
        let candidates =
            self.collect_sorted_candidates(level, player_chunk, view_distance, &mut portion);
        budget.spend(&portion);
        if candidates.is_empty() {
            return None;
        }

        Some(PreparedBatch {
            chunks: candidates,
            epoch_snapshot: epoch,
            target_version: version,
        })
    }

    /// Encodes the batch's chunks. With `share`, a chunk's packet is kept with the chunk and
    /// serves every player until something in it changes: worth its memory (about 110 KB a
    /// chunk) only where several players see the same chunks.
    #[must_use]
    pub fn encode_batch<S: BuildHasher + Clone + Sync>(
        batch: &PreparedBatch,
        loaded: &DashMap<Vector2<i32>, SyncChunk, S>,
        share: bool,
    ) -> Vec<EncodedChunk> {
        batch
            .chunks
            .par_iter()
            .filter_map(|candidate| {
                let chunk = &candidate.chunk;
                let revision = chunk.packet_revision();
                let light_left_out = leave_out_light(chunk, loaded);
                let shared = share.then(|| chunk.shared_packet(light_left_out)).flatten();
                let payload = if let Some(packet) = shared {
                    packet
                } else {
                    let packet = encode_chunk(chunk, light_left_out)?;
                    if share {
                        chunk.share_packet(revision, light_left_out, packet.clone());
                    }
                    packet
                };
                Some(EncodedChunk {
                    position: candidate.position,
                    payload,
                    chunk: chunk.clone(),
                    revision,
                    light_left_out,
                })
            })
            .collect()
    }

    pub fn commit_batch(
        &mut self,
        batch: &PreparedBatch,
        encoded_chunks: &[EncodedChunk],
        client: &ClientPlatform,
        current_epoch: u32,
    ) -> Vec<Vector2<i32>> {
        if current_epoch != batch.epoch_snapshot || encoded_chunks.is_empty() {
            return Vec::new();
        }

        let mut dispatched_positions = Vec::with_capacity(encoded_chunks.len());
        let version = batch.target_version;

        if version >= JavaMinecraftVersion::V_1_20_2
            && let ClientPlatform::Java(java_client) = client
        {
            java_client.try_send_packet(&CChunkBatchStart);
        }

        for chunk in encoded_chunks {
            if !self.pending_chunks.contains(&chunk.position) {
                continue;
            }

            client.try_enqueue_packet(chunk.payload.clone());

            // What changed since the payload was built may have been sent already, to a client
            // that didn't have the chunk yet: it gets the chunk once more. Later changes follow
            // the packet above, so this has to come after it.
            if chunk.is_current() {
                self.pending_chunks.remove(&chunk.position);
            }
            self.sent_chunks.insert(chunk.position);
            dispatched_positions.push(chunk.position);
        }

        let sent_count = dispatched_positions.len();
        if sent_count > 0 {
            if version >= JavaMinecraftVersion::V_1_20_2
                && let ClientPlatform::Java(java_client) = client
            {
                java_client.try_send_packet(&CChunkBatchEnd::new(sent_count as u16));
                self.in_flight_batches = self.in_flight_batches.saturating_add(1);
            }

            self.send_quota -= sent_count as f32;
        }

        dispatched_positions
    }

    /// Marks a prepared Bedrock batch as dispatched and returns its chunks for encoding.
    ///
    /// Bedrock chunks use a different encoder from Java chunks, but they must still move from
    /// `pending_chunks` to `sent_chunks`. Otherwise the same batch is selected every tick and the
    /// Bedrock login flow never reaches its minimum-chunk spawn threshold.
    /// They stay not ready until [`Self::mark_delivered`].
    pub fn commit_bedrock_batch(
        &mut self,
        batch: &PreparedBatch,
        current_epoch: u32,
    ) -> Vec<DispatchedChunk> {
        if current_epoch != batch.epoch_snapshot || batch.chunks.is_empty() {
            return Vec::new();
        }

        let mut dispatched_chunks = Vec::with_capacity(batch.chunks.len());
        for candidate in &batch.chunks {
            if !self.pending_chunks.remove(&candidate.position) {
                continue;
            }

            let delivery_token = self.next_delivery_token;
            self.next_delivery_token += 1;
            self.sent_chunks.insert(candidate.position);
            self.awaiting_delivery
                .insert(candidate.position, delivery_token);
            dispatched_chunks.push(DispatchedChunk {
                position: candidate.position,
                chunk: candidate.chunk.clone(),
                delivery_token,
            });
        }

        self.send_quota -= dispatched_chunks.len() as f32;
        dispatched_chunks
    }
}

/// The sections to send without light: those with no block within a section of them. Clients keep no
/// light there whatever they are sent, and most of a chunk is like that: its light is about 100 KB,
/// also where it is the same everywhere. `World::send_light_left_out` sends it once a block comes near.
fn leave_out_light<S: BuildHasher + Clone>(
    chunk: &ChunkData,
    loaded: &DashMap<Vector2<i32>, SyncChunk, S>,
) -> u64 {
    let far_from_blocks = || {
        let mut far = chunk.air_sections();
        let top = 1 << chunk.section.count.saturating_sub(1);
        for (dx, dz) in (-1..=1).flat_map(|dx| (-1..=1).map(move |dz| (dx, dz))) {
            if far == 0 {
                break;
            }
            let near = loaded.get(&Vector2::new(chunk.x + dx, chunk.z + dz));
            // Without a chunk there nobody knows what will come.
            let air = near.map_or(0, |near| near.air_sections());
            far &= air & (air << 1 | 1) & (air >> 1 | top);
        }
        far
    };
    let sections = far_from_blocks();
    if sections == 0 {
        return 0;
    }
    chunk.leave_out_light(sections);
    // Once more: a block that came in between has not seen the line above.
    sections & far_from_blocks()
}

fn encode_chunk(chunk: &ChunkData, light_left_out: u64) -> Option<Bytes> {
    let mut packet = Vec::with_capacity(32 * 1024);
    packet
        .write_var_int(&VarInt(CPartlyLitChunk::to_id(CURRENT_MC_VERSION)))
        .ok()?;
    CPartlyLitChunk {
        chunk,
        light_left_out,
    }
    .write_packet_data(&mut packet, &CURRENT_MC_VERSION)
    .ok()?;
    Some(Bytes::from(packet))
}

impl Default for ChunkSender {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::java::chunk_data::light_of_sections;
    use pumpkin_data::Block;
    use pumpkin_nbt::compound::NbtCompound;
    use pumpkin_protocol::codec::bit_set::BitSet;
    use pumpkin_util::math::position::BlockPos;
    use pumpkin_world::chunk::format::LightContainer;

    #[test]
    fn players_share_a_chunk_packet_until_the_chunk_changes() {
        let batch = batch_for(Vector2::new(3, -2), 0);
        let chunk = &batch.chunks[0].chunk;
        let loaded = DashMap::new();
        let encode = |share| {
            ChunkSender::encode_batch(&batch, &loaded, share)
                .remove(0)
                .payload
        };

        let first = encode(true);
        assert_eq!(encode(true).as_ptr(), first.as_ptr());
        assert_ne!(encode(false).as_ptr(), first.as_ptr());

        chunk
            .section
            .set_block_absolute_y(1, 64, 1, Block::STONE.default_state.id);
        let changed = encode(true);
        assert_ne!(changed, first);
        assert_eq!(changed, encode(false));
        assert_eq!(encode(true).as_ptr(), changed.as_ptr());
    }

    #[test]
    fn light_is_left_out_away_from_blocks_until_one_comes() {
        const LIGHT: usize = 2 * LightContainer::ARRAY_SIZE; // of the sky and of blocks
        let batch = batch_for(Vector2::new(3, -2), 0);
        let chunk = &batch.chunks[0].chunk;
        {
            let mut light = chunk.light_engine.lock().unwrap();
            light.sky_light = vec![LightContainer::new_filled(15); 24].into();
            light.block_light = vec![LightContainer::new_filled(15); 24].into();
        }
        let loaded = DashMap::new();
        let lit_sections = |loaded: &DashMap<_, _>, share| {
            ChunkSender::encode_batch(&batch, loaded, share)[0]
                .payload
                .len()
                / LIGHT
        };
        assert_eq!(
            lit_sections(&loaded, true),
            24,
            "nobody knows what is around it"
        );
        for (x, z) in (2..=4).flat_map(|x| (-3..=-1).map(move |z| (x, z))) {
            loaded.insert(Vector2::new(x, z), ChunkData::empty_sync(x, z));
        }
        loaded.insert(Vector2::new(3, -2), chunk.clone());
        assert_eq!(lit_sections(&loaded, true), 0);

        // y 64 is in section 8.
        let near = loaded.get(&Vector2::new(4, -1)).unwrap().clone();
        near.section
            .set_block_absolute_y(0, 64, 0, Block::STONE.default_state.id);
        assert_eq!(chunk.take_light_left_out(0b111 << 7), 0b111 << 7);
        assert_eq!(chunk.take_light_left_out(0b111 << 7), 0);
        let sent = light_of_sections(chunk, 0b111 << 7).light_data;
        assert_eq!(sent.sky_light_mask, BitSet::from_u64(0b111 << 8));
        assert_eq!(sent.block_light_arrays, vec![vec![0xff; 2048]; 3]);

        assert_eq!(lit_sections(&loaded, true), 3);
        assert_eq!(chunk.take_light_left_out(0b111 << 7), 0);
        assert_ne!(chunk.take_light_left_out(1 << 10), 0);

        near.section
            .set_block_absolute_y(0, -64, 0, Block::STONE.default_state.id);
        near.section
            .set_block_absolute_y(0, 319, 0, Block::STONE.default_state.id);
        assert_eq!(lit_sections(&loaded, true), 3 + 2 + 2);
    }

    #[test]
    fn a_chunk_that_changed_after_encoding_is_not_current() {
        let batch = batch_for(Vector2::new(3, -2), 0);
        let chunk = &batch.chunks[0].chunk;
        let loaded = DashMap::new();
        for (x, z) in (2..=4).flat_map(|x| (-3..=-1).map(move |z| (x, z))) {
            loaded.insert(Vector2::new(x, z), ChunkData::empty_sync(x, z));
        }
        loaded.insert(Vector2::new(3, -2), chunk.clone());
        let encode = || ChunkSender::encode_batch(&batch, &loaded, true).remove(0);

        let first = encode();
        assert!(first.is_current());
        assert!(encode().is_current(), "nor does the next player change it");
        chunk
            .section
            .set_block_absolute_y(1, 64, 1, Block::STONE.default_state.id);
        assert!(!first.is_current());

        // A block in the next chunk changes nothing here, but the light near it was sent.
        let second = encode();
        assert!(second.is_current());
        assert_ne!(chunk.take_light_left_out(1 << 20), 0);
        assert!(!second.is_current());
    }

    #[test]
    fn a_chunk_that_comes_back_into_view_is_only_sent_again_if_it_changed() {
        let pos = Vector2::new(3, -2);
        let chunk = ChunkData::empty_sync(pos.x, pos.y);
        let mut sender = ChunkSender::new();
        assert!(!sender.keep_chunk(pos, &chunk), "it was never sent");

        sender.mark_sent_out_of_band(pos);
        sender.enqueue_chunk(pos);
        assert!(!sender.keep_chunk(pos, &chunk), "it changed since");

        sender.mark_sent_out_of_band(pos);
        assert!(sender.keep_chunk(pos, &chunk));
        assert!(!sender.is_chunk_ready(&pos), "out of view");
        assert!(sender.take_back(pos, Some(&chunk)));
        assert!(sender.is_chunk_ready(&pos));

        assert!(sender.keep_chunk(pos, &chunk));
        chunk
            .section
            .set_block_absolute_y(1, 64, 1, Block::STONE.default_state.id);
        assert!(!sender.take_back(pos, Some(&chunk)), "a block changed");
        assert!(!sender.is_chunk_ready(&pos));

        sender.mark_sent_out_of_band(pos);
        assert!(sender.keep_chunk(pos, &chunk));
        chunk.changes_sent();
        assert!(
            !sender.take_back(pos, Some(&chunk)),
            "a change was announced after it left the view"
        );

        sender.mark_sent_out_of_band(pos);
        assert!(sender.keep_chunk(pos, &chunk));
        chunk
            .pending_block_entities
            .lock()
            .unwrap()
            .insert(BlockPos::new(49, 64, -31), NbtCompound::default());
        assert!(!sender.take_back(pos, Some(&chunk)), "a sign changed");

        sender.mark_sent_out_of_band(pos);
        assert!(sender.keep_chunk(pos, &chunk));
        let loaded_again = ChunkData::empty_sync(pos.x, pos.y);
        assert!(!sender.take_back(pos, Some(&loaded_again)));
        assert!(!sender.take_back(pos, Some(&chunk)), "it is no longer kept");
    }

    #[test]
    fn bedrock_batch_moves_pending_chunks_to_sent() {
        let position = Vector2::new(3, -2);
        let chunk = ChunkData::empty_sync(position.x, position.y);
        let batch = PreparedBatch {
            chunks: vec![PreparedChunk {
                position,
                chunk: chunk.clone(),
            }],
            epoch_snapshot: 7,
            target_version: JavaMinecraftVersion::V_1_20_2,
        };
        let mut sender = ChunkSender::new();
        sender.enqueue_chunk(position);
        sender.send_quota = 1.0;

        let dispatched = sender.commit_bedrock_batch(&batch, 7);

        assert_eq!(dispatched.len(), 1);
        assert!(Arc::ptr_eq(&dispatched[0].chunk, &chunk));
        assert!(!sender.pending_chunks.contains(&position));
        assert!(sender.is_chunk_sent(&position));
        assert_eq!(sender.sent_chunks_count(), 1);
        assert_eq!(sender.send_quota, 0.0);

        let repeated = sender.commit_bedrock_batch(&batch, 7);

        assert!(repeated.is_empty());
        assert_eq!(sender.sent_chunks_count(), 1);
        assert_eq!(sender.send_quota, 0.0);
    }

    #[test]
    fn bedrock_batch_ignores_a_stale_epoch() {
        let position = Vector2::new(3, -2);
        let batch = PreparedBatch {
            chunks: vec![PreparedChunk {
                position,
                chunk: ChunkData::empty_sync(position.x, position.y),
            }],
            epoch_snapshot: 7,
            target_version: JavaMinecraftVersion::V_1_20_2,
        };
        let mut sender = ChunkSender::new();
        sender.enqueue_chunk(position);

        let dispatched = sender.commit_bedrock_batch(&batch, 8);

        assert!(dispatched.is_empty());
        assert!(sender.pending_chunks.contains(&position));
        assert_eq!(sender.sent_chunks_count(), 0);
    }

    #[test]
    fn watchers_become_ready_on_their_own_delivery() {
        let position = Vector2::new(1, 4);
        let batch = PreparedBatch {
            chunks: vec![PreparedChunk {
                position,
                chunk: ChunkData::empty_sync(position.x, position.y),
            }],
            epoch_snapshot: 0,
            target_version: JavaMinecraftVersion::V_1_20_2,
        };
        let mut first = ChunkSender::new();
        let mut second = ChunkSender::new();
        first.enqueue_chunk(position);
        second.enqueue_chunk(position);
        assert!(!first.is_chunk_ready(&position));
        assert!(!second.is_chunk_ready(&position));

        let first_dispatch = first.commit_bedrock_batch(&batch, 0);
        assert!(!first.is_chunk_ready(&position));
        first.mark_delivered(&[(position, first_dispatch[0].delivery_token)]);
        assert!(first.is_chunk_ready(&position));
        assert!(!second.is_chunk_ready(&position));

        let second_dispatch = second.commit_bedrock_batch(&batch, 0);
        assert!(!second.is_chunk_ready(&position));
        second.mark_delivered(&[(position, second_dispatch[0].delivery_token)]);
        assert!(second.is_chunk_ready(&position));

        // Re-queueing a held chunk keeps it tracked.
        first.enqueue_chunk(position);
        assert!(first.is_chunk_ready(&position));
        assert!(second.is_chunk_ready(&position));
    }

    #[test]
    fn stale_bedrock_delivery_cannot_clear_a_newer_batchs_marker() {
        // A world change resets the sender and re-sends the same relative position
        // under a new epoch while the old dispatch is still awaiting send_chunks.
        let position = Vector2::new(5, -1);
        let mut sender = ChunkSender::new();

        sender.enqueue_chunk(position);
        let stale = sender.commit_bedrock_batch(&batch_for(position, 0), 0);

        sender.reset();
        sender.enqueue_chunk(position);
        sender.commit_bedrock_batch(&batch_for(position, 1), 1);
        assert!(!sender.is_chunk_ready(&position));

        let delivered = sender.mark_delivered(&[(position, stale[0].delivery_token)]);

        assert!(delivered.is_empty());
        assert!(!sender.is_chunk_ready(&position));
    }

    #[test]
    fn same_epoch_re_enqueue_keeps_its_own_delivery_marker() {
        // Re-enqueueing within one epoch dispatches the position again while the
        // first task is still awaiting send_chunks.
        let position = Vector2::new(-3, 8);
        let mut sender = ChunkSender::new();

        sender.enqueue_chunk(position);
        let first = sender.commit_bedrock_batch(&batch_for(position, 0), 0);

        sender.enqueue_chunk(position);
        let second = sender.commit_bedrock_batch(&batch_for(position, 0), 0);
        assert_ne!(first[0].delivery_token, second[0].delivery_token);
        assert!(!sender.is_chunk_ready(&position));

        // First task finishes last: its token is superseded, nothing clears.
        let delivered = sender.mark_delivered(&[(position, first[0].delivery_token)]);
        assert!(delivered.is_empty());
        assert!(!sender.is_chunk_ready(&position));

        let delivered = sender.mark_delivered(&[(position, second[0].delivery_token)]);
        assert_eq!(delivered, vec![position]);
        assert!(sender.is_chunk_ready(&position));
    }

    fn batch_for(position: Vector2<i32>, epoch_snapshot: u32) -> PreparedBatch {
        PreparedBatch {
            chunks: vec![PreparedChunk {
                position,
                chunk: ChunkData::empty_sync(position.x, position.y),
            }],
            epoch_snapshot,
            target_version: JavaMinecraftVersion::V_1_20_2,
        }
    }
}
