// PlayOut's PS5 package helper (Rust port). GPL-3.0-or-later (see LICENSE).
// Ported from ProsperoPkgTool (c) pearlxcore, MIT: Containers/ProsperoInnerMountStream.cs.
//
//! Seekable, read-only view of a reconstructed PS5 inner mount that decodes only the blocks a reader actually
//! touches. The inner image is a per-block stream (raw, Kraken, dedup alias, or zero hole) whose geometry lives in
//! the NAPS `CblockInfo` table; this type maps logical mount offsets onto those blocks and decodes them on demand, so
//! enumerating or extracting from a multi-GB image never materializes the whole mount.

use super::inner_image_reader::{self, InnerBlock, ReadRegion};
use crate::dotnet::{array_copy, checked_i32, Error, PResult, ReadStream};

pub struct InnerMountStream<'a> {
    blocks: &'a [InnerBlock],
    inner_image_length: i64,
    read_inner_image: Box<ReadRegion<'a>>,
    length: i64,
    position: i64,
    cached_index: i32,
    cached_block: Option<Vec<u8>>,
}

impl<'a> InnerMountStream<'a> {
    pub fn new(
        blocks: &'a [InnerBlock],
        inner_image_length: i64,
        read_inner_image: Box<ReadRegion<'a>>,
    ) -> PResult<Self> {
        if blocks.is_empty() {
            return Err(Error::argument("The inner image has no decodable blocks.", "blocks"));
        }

        let length = inner_image_reader::mount_size(blocks);
        if length <= 0 {
            return Err(Error::invalid_data("The inner mount has no addressable bytes."));
        }
        Ok(Self {
            blocks,
            inner_image_length,
            read_inner_image,
            length,
            position: 0,
            cached_index: -1,
            cached_block: None,
        })
    }

    fn find_block(&self, position: i64) -> PResult<i32> {
        let mut low: i32 = 0;
        let mut high: i32 = self.blocks.len() as i32 - 1;
        while low <= high {
            let mid = low + ((high - low) >> 1);
            let block = &self.blocks[mid as usize];
            if position < block.uncompressed_offset {
                high = mid - 1;
            } else if position >= block.uncompressed_offset + i64::from(block.uncompressed_length) {
                low = mid + 1;
            } else {
                return Ok(mid);
            }
        }
        Err(Error::invalid_data(format!("Inner mount offset 0x{position:X} is not covered by any NAPS block.")))
    }

    fn ensure_block(&mut self, index: i32) -> PResult<()> {
        if self.cached_index == index && self.cached_block.is_some() {
            return Ok(());
        }
        let decoded =
            inner_image_reader::decode_block(self.blocks, index, &*self.read_inner_image, self.inner_image_length)?;
        self.cached_block = Some(decoded);
        self.cached_index = index;
        Ok(())
    }
}

impl ReadStream for InnerMountStream<'_> {
    fn length(&self) -> i64 {
        self.length
    }

    fn set_position(&mut self, position: i64) -> PResult<()> {
        if position < 0 {
            return Err(Error::argument_out_of_range_param("value"));
        }
        self.position = position;
        Ok(())
    }

    fn read(&mut self, buffer: &mut [u8]) -> PResult<usize> {
        let count = buffer.len() as i64;
        let remaining = self.length - self.position;
        if remaining <= 0 || count == 0 {
            return Ok(0);
        }

        // `(int)Math.Min(count, remaining)`; a .NET buffer is never longer than an `int` counts.
        let wanted = count.min(remaining).min(i64::from(i32::MAX)) as i32;
        let mut written: i32 = 0;
        while written < wanted {
            let position = self.position + i64::from(written);
            let index = self.find_block(position)?;
            let block = self.blocks[index as usize];
            let within_block = checked_i32(position - block.uncompressed_offset)?;
            let take = (block.uncompressed_length - within_block).min(wanted - written);
            if take <= 0 {
                return Err(Error::invalid_data(format!(
                    "Inner mount offset 0x{position:X} maps to an empty NAPS block."
                )));
            }
            self.ensure_block(index)?;
            let decoded = self.cached_block.as_deref().unwrap_or(&[]);
            array_copy(decoded, i64::from(within_block), buffer, i64::from(written), i64::from(take))?;
            written += take;
        }
        self.position += i64::from(written);
        Ok(written as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored(compressed_offset: i64, uncompressed_offset: i64, length: i32) -> InnerBlock {
        InnerBlock {
            compressed_offset,
            compressed_length: length,
            even_compressed_length: 0,
            uncompressed_offset,
            uncompressed_length: length,
            is_kraken: false,
            is_zero_hole: false,
            is_alias: false,
            source_block_index: -1,
            run_index: -1,
            kraken_flags: 0,
        }
    }

    #[test]
    fn reads_cross_block_boundaries_and_stop_at_the_mount_end() {
        let image: Vec<u8> = (0..=255u8).cycle().take(0x10000).collect();
        let blocks = [stored(0, 0, 0x8000), InnerBlock::zero_hole(0x8000, 0x4000), stored(0x8000, 0xC000, 0x4000)];
        let read = |offset: i64, length: i32| -> PResult<Vec<u8>> {
            Ok(image[offset as usize..offset as usize + length as usize].to_vec())
        };
        let mut mount = InnerMountStream::new(&blocks, image.len() as i64, Box::new(read)).unwrap();
        assert_eq!(mount.length(), 0x10000);

        let mut buffer = vec![0xEEu8; 0x20];
        mount.set_position(0x7FF0).unwrap();
        assert_eq!(mount.read(&mut buffer).unwrap(), 0x20);
        assert_eq!(&buffer[..0x10], &image[0x7FF0..0x8000]);
        assert_eq!(&buffer[0x10..], &[0u8; 0x10]);

        mount.set_position(0xFFF8).unwrap();
        assert_eq!(mount.read(&mut buffer).unwrap(), 8);
        assert_eq!(&buffer[..8], &image[0xBFF8..0xC000]);
        assert_eq!(mount.read(&mut buffer).unwrap(), 0);
        assert!(mount.set_position(-1).unwrap_err().is_argument());
    }

    #[test]
    fn the_padding_after_the_last_block_is_not_readable() {
        // The mount length is rounded up to 64 KiB, but no block covers the padding.
        let blocks = [stored(0, 0, 0x100)];
        let read = |_: i64, length: i32| -> PResult<Vec<u8>> { Ok(vec![7u8; length as usize]) };
        let mut mount = InnerMountStream::new(&blocks, 0x100, Box::new(read)).unwrap();
        let mut buffer = [0u8; 0x200];
        let error = mount.read(&mut buffer).unwrap_err();
        assert_eq!(error.message, "Inner mount offset 0x100 is not covered by any NAPS block.");
    }

    #[test]
    fn an_empty_map_is_refused() {
        let read = |_: i64, _: i32| -> PResult<Vec<u8>> { Ok(Vec::new()) };
        let error = InnerMountStream::new(&[], 0, Box::new(read)).err().unwrap();
        assert_eq!(error.message, "The inner image has no decodable blocks. (Parameter 'blocks')");
    }
}
