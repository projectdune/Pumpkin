//! What a custom generator built in a chunk, kept so that other worlds can have the same.

use pumpkin_data::BlockStateId;

use super::proto_chunk::ProtoChunk;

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
    use pumpkin_data::Block;
    use pumpkin_data::dimension::Dimension;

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

    #[test]
    fn another_chunk_gets_the_same_blocks() {
        let generator = WorldGenerator::Custom(std::sync::Arc::new(Empty(Dimension::OVERWORLD)));
        let mut first = ProtoChunk::new(0, 0, &generator);
        for y in 60..=100 {
            first.set_block_state(3, y, 5, Block::STONE.default_state);
        }
        first.flat_biome_map.fill(7);
        let mut second = ProtoChunk::new(0, 0, &generator);
        second.set_block_state(1, 200, 1, Block::STONE.default_state);
        BuiltChunk::of(&first).place_in(&mut second);
        assert_eq!(first.flat_block_map, second.flat_block_map);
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
