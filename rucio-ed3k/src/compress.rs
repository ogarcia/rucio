//! zstd compression for transfers (§5.3, §12.3).
//!
//! A sender MAY compress a block's bytes, and every node MUST be able to receive a
//! compressed one (§12.3); frame bodies may likewise be zstd-compressed (the `z`
//! bit, §5.1). No shared dictionary is used — Rucio advertises `Hello.dict = 0`
//! (§5.3), so every stream is a plain zstd frame. The decoder is pure Rust, so no
//! C toolchain and no CPU-baseline concern enters the build.

use std::io::{Error, ErrorKind, Read, Result};

use ruzstd::decoding::StreamingDecoder;
use ruzstd::encoding::{CompressionLevel, compress_to_vec};

/// Compress `data` as a plain zstd frame. Used when it actually shrinks the bytes;
/// the caller compares the result's length and falls back to sending raw.
pub(crate) fn compress(data: &[u8]) -> Vec<u8> {
    compress_to_vec(data, CompressionLevel::Fastest)
}

/// Decompress a plain zstd frame, refusing output beyond `max_len` bytes so a
/// hostile or corrupt stream cannot force an unbounded allocation.
pub(crate) fn decompress(input: &[u8], max_len: usize) -> Result<Vec<u8>> {
    let decoder = StreamingDecoder::new(input)
        .map_err(|e| Error::new(ErrorKind::InvalidData, e.to_string()))?;
    let mut out = Vec::new();
    // Read one byte past the cap to tell "exactly max_len" from "more than that".
    decoder.take(max_len as u64 + 1).read_to_end(&mut out)?;
    if out.len() > max_len {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "decompressed output exceeds its declared length",
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_a_compressible_buffer() {
        let data = vec![7u8; 200_000]; // highly compressible
        let packed = compress(&data);
        assert!(
            packed.len() < data.len(),
            "zstd should shrink a constant buffer"
        );
        assert_eq!(decompress(&packed, data.len()).unwrap(), data);
    }

    #[test]
    fn refuses_output_over_the_cap() {
        let data = vec![0u8; 50_000];
        let packed = compress(&data);
        // The real length is 50,000; a lower cap must be rejected, not truncated.
        assert!(decompress(&packed, 49_999).is_err());
        assert_eq!(decompress(&packed, 50_000).unwrap().len(), 50_000);
    }

    #[test]
    fn rejects_garbage() {
        assert!(decompress(b"not a zstd frame at all", 1024).is_err());
    }
}
