//! Content-defined chunking using FastCDC (2020 variant) from the `fastcdc`
//! crate.
//!
//! Chunk sizes are documented format parameters. Changing them changes
//! deduplication behavior (not correctness of existing snapshots), so changes
//! should be recorded in `docs/format.md`.

use std::io::Read;

use fastcdc::v2020::StreamCDC;

use crate::error::{Error, Result};

/// Minimum block size in bytes (64 KiB).
pub const MIN_CHUNK_SIZE: u32 = 64 * 1024;
/// Average target block size in bytes (256 KiB).
pub const AVG_CHUNK_SIZE: u32 = 256 * 1024;
/// Maximum block size in bytes (1 MiB).
pub const MAX_CHUNK_SIZE: u32 = 1024 * 1024;
/// Maximum block size as `usize`.
pub const MAX_CHUNK_SIZE_USIZE: usize = MAX_CHUNK_SIZE as usize;

/// Split a reader into content-defined chunks.
///
/// Chunks are returned in file order. An empty reader yields no chunks.
pub fn chunk_reader<R: Read>(reader: R) -> impl Iterator<Item = Result<Vec<u8>>> {
    StreamCDC::new(reader, MIN_CHUNK_SIZE, AVG_CHUNK_SIZE, MAX_CHUNK_SIZE).map(|item| match item {
        Ok(chunk) => Ok(chunk.data),
        Err(err) => Err(Error::Io(std::io::Error::other(format!(
            "chunking failed: {err}"
        )))),
    })
}

/// Split an in-memory buffer into chunks (convenience helper for tests and
/// small inputs).
pub fn chunk_slice(data: &[u8]) -> Vec<&[u8]> {
    use fastcdc::v2020::FastCDC;
    FastCDC::new(data, MIN_CHUNK_SIZE, AVG_CHUNK_SIZE, MAX_CHUNK_SIZE)
        .map(|chunk| &data[chunk.offset..chunk.offset + chunk.length])
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pseudo_random(len: usize) -> Vec<u8> {
        let mut state = 0x1234_5678_9abc_def0u64;
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            out.push((state & 0xff) as u8);
        }
        out
    }

    #[test]
    fn chunking_is_deterministic_and_bounded() {
        let data = pseudo_random(3 * 1024 * 1024);
        let first = chunk_slice(&data);
        let second = chunk_slice(&data);
        assert_eq!(first, second);
        assert!(first.len() > 1);
        for chunk in &first {
            assert!(!chunk.is_empty());
            assert!(chunk.len() <= MAX_CHUNK_SIZE_USIZE);
        }
        let joined: Vec<u8> = first.iter().flat_map(|c| c.iter().copied()).collect();
        assert_eq!(joined, data);
    }

    #[test]
    fn streaming_matches_slice_chunking() {
        let data = pseudo_random(1024 * 1024 + 12345);
        let streamed: Vec<Vec<u8>> = chunk_reader(&data[..]).collect::<Result<Vec<_>>>().unwrap();
        let sliced: Vec<Vec<u8>> = chunk_slice(&data).into_iter().map(|c| c.to_vec()).collect();
        assert_eq!(streamed, sliced);
    }

    #[test]
    fn insertion_changes_only_nearby_chunks() {
        let data = pseudo_random(2 * 1024 * 1024);
        let base = chunk_slice(&data);
        let mut modified = Vec::with_capacity(data.len() + 10);
        modified.extend_from_slice(&data[..data.len() / 2]);
        modified.extend_from_slice(b"INSERTED!!");
        modified.extend_from_slice(&data[data.len() / 2..]);
        let changed = chunk_slice(&modified);
        let base_set: std::collections::HashSet<&[u8]> = base.into_iter().collect();
        let shared = changed
            .iter()
            .filter(|c| base_set.contains(*c))
            .map(|c| c.len())
            .sum::<usize>();
        // Most of the file should still deduplicate against the original.
        assert!(shared > data.len() / 2, "shared bytes: {shared}");
    }

    #[test]
    fn empty_input_has_no_chunks() {
        assert!(chunk_slice(b"").is_empty());
        assert_eq!(chunk_reader(&b""[..]).count(), 0);
    }
}
