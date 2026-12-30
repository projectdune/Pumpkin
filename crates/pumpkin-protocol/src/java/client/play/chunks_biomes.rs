use pumpkin_data::packet::clientbound::play::CHUNKS_BIOMES;
use pumpkin_macros::java_packet;

use crate::{ClientPacket, codec::var_int::VarInt, ser::NetworkWriteExt};
use pumpkin_util::version::JavaMinecraftVersion;

/// `data` is the biomes of every section, lowest first, written as in the chunk's own packet.
/// `data` is the biomes of every section, lowest first, written as in the chunk's own packet.
pub struct ChunkBiomeEntry<'a> {
    pub chunk_x: i32,
    pub chunk_z: i32,
    pub data: &'a [u8],
}

#[java_packet(CHUNKS_BIOMES)]
pub struct CChunksBiomes<'a> {
    pub chunks: &'a [ChunkBiomeEntry<'a>],
}

impl<'a> CChunksBiomes<'a> {
    #[must_use]
    pub const fn new(chunks: &'a [ChunkBiomeEntry<'a>]) -> Self {
        Self { chunks }
    }
}

impl ClientPacket for CChunksBiomes<'_> {
    fn write_packet_data(
        &self,
        mut write: impl std::io::Write,
        _version: &JavaMinecraftVersion,
    ) -> Result<(), crate::ser::WritingError> {
        write.write_var_int(&VarInt(self.chunks.len() as i32))?;
        for chunk in self.chunks {
            // The game reads the position as one long with Z in its upper half.
            write.write_i32_be(chunk.chunk_z)?;
            write.write_i32_be(chunk.chunk_x)?;
            write.write_var_int(&VarInt(chunk.data.len() as i32))?;
            write.write_slice(chunk.data)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pumpkin_data::packet::CURRENT_MC_VERSION;

    #[test]
    fn a_chunk_is_its_position_z_first_then_its_biomes_with_their_length() {
        let chunks = [ChunkBiomeEntry {
            chunk_x: 1,
            chunk_z: -2,
            data: &[0, 50],
        }];
        let mut out = Vec::new();
        CChunksBiomes::new(&chunks)
            .write_packet_data(&mut out, &CURRENT_MC_VERSION)
            .unwrap();
        assert_eq!(out, [1, 0xFF, 0xFF, 0xFF, 0xFE, 0, 0, 0, 1, 2, 0, 50]);
    }
}
