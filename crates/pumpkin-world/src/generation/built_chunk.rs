//! What a custom generator built in a chunk, kept so that other worlds can have the same.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use pumpkin_data::BlockStateId;

use super::proto_chunk::ProtoChunk;

/// What custom generators have built, for the next world that uses the same generator.
pub struct BuiltChunks {
    kept: Mutex<Kept>,
    /// How many bytes may be kept. Beyond that the generators not used for longest are forgotten.
    limit: usize,
}

#[derive(Default)]
struct Kept {
    generators: HashMap<u32, OfGenerator>,
    bytes: usize,
    /// Counts the chunks asked for, to tell which generator was used last.
    asked: u64,
}

#[derive(Default)]
struct OfGenerator {
    chunks: HashMap<ChunkKey, Arc<OnceLock<BuiltChunk>>>,
    bytes: usize,
    last_asked: u64,
}

/// The chunk's x, z, lowest y and height.
type ChunkKey = (i32, i32, i8, u16);

impl Default for BuiltChunks {
    fn default() -> Self {
        Self::with_limit(64 << 20)
    }
}

impl BuiltChunks {
    #[must_use]
    pub fn with_limit(limit: usize) -> Self {
        Self {
            kept: Mutex::default(),
            limit,
        }
    }

    fn kept(&self) -> MutexGuard<'_, Kept> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Fills in what the generator built here before, or has `build` do it. Worlds that need the
    /// same chunk meanwhile wait for it.
    pub fn place(
        &self,
        generator_id: u32,
        chunk: &mut ProtoChunk,
        build: impl FnOnce(&mut ProtoChunk),
    ) {
        let key = (chunk.x, chunk.z, chunk.bottom_y(), chunk.height());
        let slot = {
            let mut kept = self.kept();
            kept.asked += 1;
            let asked = kept.asked;
            let generator = kept.generators.entry(generator_id).or_default();
            generator.last_asked = asked;
            generator.chunks.entry(key).or_default().clone()
        };
        let mut built_now = false;
        let built = slot.get_or_init(|| {
            built_now = true;
            build(chunk);
            BuiltChunk::of(chunk)
        });
        if built_now {
            self.kept()
                .add(generator_id, key, &slot, built.bytes(), self.limit);
        } else {
            built.place_in(chunk);
        }
    }
}

impl Kept {
    /// Counts what was built, and makes room for it.
    fn add(
        &mut self,
        generator_id: u32,
        key: ChunkKey,
        slot: &Arc<OnceLock<BuiltChunk>>,
        bytes: usize,
        limit: usize,
    ) {
        while self.bytes + bytes > limit {
            let unused = self
                .generators
                .iter()
                .filter(|(id, generator)| **id != generator_id && generator.bytes > 0)
                .min_by_key(|(_, generator)| generator.last_asked)
                .map(|(id, _)| *id);
            let Some(forgotten) = unused.and_then(|id| self.generators.remove(&id)) else {
                break;
            };
            self.bytes -= forgotten.bytes;
        }
        // Another world may have made room by forgetting this generator while it built.
        let Some(generator) = self.generators.get_mut(&generator_id) else {
            return;
        };
        if !generator
            .chunks
            .get(&key)
            .is_some_and(|kept| Arc::ptr_eq(kept, slot))
        {
            return;
        }
        if self.bytes + bytes > limit {
            generator.chunks.remove(&key);
        } else {
            generator.bytes += bytes;
            self.bytes += bytes;
        }
    }
}

/// The blocks and biomes of a generated chunk, as runs: a chunk of an island takes a few kilobytes
/// instead of 200.
pub struct BuiltChunk {
    blocks: Vec<(BlockStateId, u32)>,
    biomes: Box<[u8]>,
    height_maps: [[i16; 256]; 6],
}

impl BuiltChunk {
    #[must_use]
    pub fn of(chunk: &ProtoChunk) -> Self {
        let mut blocks: Vec<(BlockStateId, u32)> = Vec::new();
        for &state in &chunk.flat_block_map {
            match blocks.last_mut() {
                Some((last, count)) if *last == state => *count += 1,
                _ => blocks.push((state, 1)),
            }
        }
        blocks.shrink_to_fit();
        Self {
            blocks,
            biomes: chunk.flat_biome_map.clone(),
            height_maps: [
                chunk.flat_surface_height_map,
                chunk.flat_ocean_floor_height_map,
                chunk.flat_surface_wg_height_map,
                chunk.flat_ocean_floor_wg_height_map,
                chunk.flat_motion_blocking_height_map,
                chunk.flat_motion_blocking_no_leaves_height_map,
            ],
        }
    }

    /// About how much memory this takes.
    fn bytes(&self) -> usize {
        size_of::<Self>() + size_of_val(&*self.blocks) + self.biomes.len()
    }

    /// Gives `chunk` these blocks and biomes. It must be as high as the chunk they came from.
    pub fn place_in(&self, chunk: &mut ProtoChunk) {
        chunk.flat_block_map.clear();
        let length = self.blocks.iter().map(|(_, count)| *count as usize).sum();
        chunk.flat_block_map.reserve_exact(length);
        for &(state, count) in &self.blocks {
            let end = chunk.flat_block_map.len() + count as usize;
            chunk.flat_block_map.resize(end, state);
        }
        chunk.flat_biome_map.copy_from_slice(&self.biomes);
        [
            chunk.flat_surface_height_map,
            chunk.flat_ocean_floor_height_map,
            chunk.flat_surface_wg_height_map,
            chunk.flat_ocean_floor_wg_height_map,
            chunk.flat_motion_blocking_height_map,
            chunk.flat_motion_blocking_no_leaves_height_map,
        ] = self.height_maps;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use pumpkin_data::Block;
    use pumpkin_data::dimension::Dimension;
    use pumpkin_util::math::vector3::Vector3;

    use super::*;
    use crate::generation::generator::{CustomChunkGenerator, WorldGenerator};

    struct Empty(Dimension);

    impl CustomChunkGenerator for Empty {
        fn dimension(&self) -> &Dimension {
            &self.0
        }
        fn seed(&self) -> u64 {
            0
        }
    }

    fn generator() -> WorldGenerator {
        WorldGenerator::Custom(Arc::new(Empty(Dimension::OVERWORLD)))
    }

    #[test]
    fn worlds_that_need_a_chunk_at_the_same_moment_have_it_built_once() {
        let store = BuiltChunks::default();
        let builds = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    let mut chunk = ProtoChunk::new(0, 0, &generator());
                    store.place(1, &mut chunk, |chunk| {
                        std::thread::sleep(Duration::from_millis(50));
                        builds.fetch_add(1, Ordering::Relaxed);
                        chunk.set_block_state(3, 70, 5, Block::STONE.default_state);
                    });
                    assert_eq!(
                        chunk.get_block_state(&Vector3::new(3, 70, 5)),
                        Block::STONE.default_state.id
                    );
                });
            }
        });
        assert_eq!(builds.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_chunk_that_failed_is_built_again() {
        let store = BuiltChunks::default();
        let mut chunk = ProtoChunk::new(0, 0, &generator());
        let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            store.place(1, &mut chunk, |_| panic!("the plugin failed"));
        }));
        assert!(failed.is_err());
        let mut built = false;
        store.place(1, &mut chunk, |_| built = true);
        assert!(built);
    }

    #[test]
    fn the_generator_not_used_for_longest_is_forgotten_first() {
        let mut chunk = ProtoChunk::new(0, 0, &generator());
        let one = BuiltChunk::of(&chunk).bytes();
        let store = BuiltChunks::with_limit(one * 3);
        let mut is_built = |generator_id, x| {
            let mut built = false;
            chunk.x = x;
            store.place(generator_id, &mut chunk, |_| built = true);
            assert!(store.kept().bytes <= store.limit);
            built
        };
        assert!(is_built(1, 0) && is_built(2, 0) && is_built(3, 0));
        assert!(!is_built(1, 0));
        // No room for a fourth: 2 goes.
        assert!(is_built(4, 0));
        assert!(!is_built(1, 0) && !is_built(3, 0) && !is_built(4, 0));
        assert!(is_built(2, 0));
        // One generator with more than fits keeps what does.
        for x in 0..6 {
            is_built(5, x);
        }
        assert!(!is_built(5, 0) && !is_built(5, 2) && is_built(5, 4));
        assert_eq!(store.kept().bytes, one * 3);
    }

    #[test]
    fn another_chunk_gets_the_same_blocks() {
        let generator = generator();
        let mut first = ProtoChunk::new(0, 0, &generator);
        for y in 60..=100 {
            first.set_block_state(3, y, 5, Block::STONE.default_state);
        }
        first.flat_biome_map.fill(7);
        let mut second = ProtoChunk::new(0, 0, &generator);
        second.set_block_state(1, 200, 1, Block::STONE.default_state);
        BuiltChunk::of(&first).place_in(&mut second);
        assert!(first.flat_block_map == second.flat_block_map);
        assert_eq!(first.flat_biome_map, second.flat_biome_map);
        assert_eq!(
            first.flat_surface_height_map,
            second.flat_surface_height_map
        );
        assert_eq!(
            first.flat_motion_blocking_height_map,
            second.flat_motion_blocking_height_map
        );
    }
}
