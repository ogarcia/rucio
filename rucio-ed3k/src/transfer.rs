//! The file transfer on a file stream (§12): request a file, learn its status,
//! fetch and verify its blocks against the BLAKE3 root.
//!
//! One exchange carries everything about one file between two peers (§12.1). The
//! downloader opens it with a [`FileRequest`] naming the root; the uploader
//! answers a [`FileStatus`] with the size, name and a queue `rank` (0 = a slot is
//! granted). The downloader then learns the per-block chaining values with a
//! [`HashRequest`]/[`HashAnswer`] (§12.4), checks they rebuild the root, and pulls
//! the blocks with [`BlockRequest`]: each [`Block`] frame is followed by its raw
//! bytes *outside* the frame (§12.3), and every block is verified by its own
//! chaining value before it is kept.
//!
//! This is the ideal-case happy path the first version targets: both peers
//! reachable, a single source, a slot granted at once (`rank = 0`), no queue and
//! no compression — a `Block`'s bytes are sent as they are (`plain = 0`). zstd
//! block compression (§12.3) and queueing (§12.5) come later.

use prost::Message;
use quinn::Connection;

use crate::frame::{FrameError, read_frame, write_frame};
use crate::hashes::{self, BLOCK_LEN};
use crate::message::{
    Block, BlockRequest, FileRequest, FileStatus, HashAnswer, HashRequest, msg_type,
};

/// At most this many block ranges may be outstanding at once (§12.2).
const MAX_OUTSTANDING: u64 = 16;

/// What can go wrong transferring a file.
#[derive(Debug, thiserror::Error)]
pub enum TransferError {
    /// A frame failed to read or write (carries the I/O and framing errors).
    #[error("frame: {0}")]
    Frame(#[from] FrameError),
    /// A protobuf body did not parse.
    #[error("decode: {0}")]
    Decode(#[from] prost::DecodeError),
    /// A frame of an unexpected type arrived where another was required.
    #[error("unexpected frame type {0}")]
    UnexpectedType(u64),
    /// The uploader does not share the requested file.
    #[error("file not found on peer")]
    NotFound,
    /// A slot was not granted at once; queueing is not handled yet.
    #[error("peer queued us at rank {0}")]
    Queued(u32),
    /// A compressed block's bytes did not decompress to their declared length.
    #[error("block decompression failed: {0}")]
    Decompress(#[from] std::io::Error),
    /// The chaining values did not rebuild the file's root (§12.4).
    #[error("hash answer does not reconstruct the root")]
    BadHashes,
    /// A block's bytes did not match its chaining value.
    #[error("block at offset {0} failed verification")]
    BadBlock(u64),
    /// An answer's length or shape did not match the request.
    #[error("malformed answer")]
    Malformed,
}

/// Number of 256 KiB blocks in a file of `size` bytes.
fn block_count(size: u64) -> u64 {
    size.div_ceil(BLOCK_LEN as u64)
}

/// A complete file this node serves, with its hash tree precomputed (§12.4). Holds
/// the content in memory, which suits the single-file happy path and the tests;
/// serving from disk is a later concern.
pub struct ServedFile {
    data: Vec<u8>,
    name: String,
    root: blake3::Hash,
    cvs: Vec<[u8; 32]>,
    levels: Vec<Vec<[u8; 32]>>,
}

impl ServedFile {
    /// Prepare `data` for serving under `name`, hashing it once.
    pub fn new(data: Vec<u8>, name: impl Into<String>) -> Self {
        let root = hashes::root(&data);
        let cvs = hashes::block_cvs(&data);
        let levels = hashes::tree_levels(&cvs);
        Self {
            data,
            name: name.into(),
            root,
            cvs,
            levels,
        }
    }

    /// The file's BLAKE3 root, i.e. its ed3k file ID.
    pub fn root(&self) -> blake3::Hash {
        self.root
    }

    fn hash_answer(&self, req: &HashRequest) -> Result<HashAnswer, TransferError> {
        let first = req.first as usize;
        let count = req.count as usize;
        if count == 0 || first + count > self.cvs.len() {
            return Err(TransferError::Malformed);
        }
        let mut cvs = Vec::with_capacity(count * 32);
        for cv in &self.cvs[first..first + count] {
            cvs.extend_from_slice(cv);
        }
        let mut proof = Vec::new();
        for p in hashes::hash_proof(&self.levels, req.first, u64::from(req.count)) {
            proof.extend_from_slice(&p);
        }
        Ok(HashAnswer { cvs, proof })
    }
}

/// Serve one file stream as the uploader: accept the exchange, answer the opening
/// [`FileRequest`], then satisfy the downloader's hash and block requests until it
/// closes the stream. Grants the slot at once (`rank = 0`); no queue (§12.5).
pub async fn serve(conn: &Connection, file: &ServedFile) -> Result<(), TransferError> {
    let (mut send, mut recv) = conn.accept_bi().await.map_err(FrameError::from)?;

    // The opening FileRequest names the file (§12.1).
    let frame = read_frame(&mut recv).await?;
    if frame.type_num != msg_type::FILE_REQUEST {
        return Err(TransferError::UnexpectedType(frame.type_num));
    }
    let req = FileRequest::decode(frame.body.as_slice())?;
    if req.root != file.root.as_bytes() {
        return Err(TransferError::NotFound);
    }

    // A full FileStatus: complete (empty `have`), slot granted (`rank = 0`).
    let status = FileStatus {
        size: file.data.len() as u64,
        name: file.name.clone(),
        rank: Some(0),
        ..Default::default()
    };
    write_frame(&mut send, msg_type::FILE_STATUS, &status.encode_to_vec()).await?;

    loop {
        let frame = match read_frame(&mut recv).await {
            Ok(f) => f,
            // The downloader closed the stream: nothing more to serve.
            Err(FrameError::Read(_)) => break,
            Err(e) => return Err(e.into()),
        };
        match frame.type_num {
            msg_type::HASH_REQUEST => {
                let hr = HashRequest::decode(frame.body.as_slice())?;
                let answer = file.hash_answer(&hr)?;
                write_frame(&mut send, msg_type::HASH_ANSWER, &answer.encode_to_vec()).await?;
            }
            msg_type::BLOCK_REQUEST => {
                let br = BlockRequest::decode(frame.body.as_slice())?;
                for (&offset, &length) in br.offset.iter().zip(&br.length) {
                    let start = offset as usize;
                    let end = start + length as usize;
                    if end > file.data.len() {
                        return Err(TransferError::Malformed);
                    }
                    let raw = &file.data[start..end];
                    // Compress the block when it shrinks it and `raw` was not asked
                    // for (§12.3); otherwise send the bytes as they are.
                    let packed = (!br.raw).then(|| crate::compress::compress(raw));
                    let (bytes, plain) = match packed {
                        Some(ref p) if p.len() < raw.len() => (p.as_slice(), length),
                        _ => (raw, 0),
                    };
                    let block = Block {
                        offset,
                        size: bytes.len() as u32,
                        plain,
                    };
                    write_frame(&mut send, msg_type::BLOCK, &block.encode_to_vec()).await?;
                    send.write_all(bytes).await.map_err(FrameError::from)?;
                }
            }
            // The downloader is done, or sent something the happy path ignores.
            _ => break,
        }
    }

    send.finish().map_err(FrameError::from)?;
    Ok(())
}

/// Download the whole file named by `root` from `conn` as the downloader, verifying
/// every block against the root (§12). Returns the file's bytes. Expects a slot at
/// once (`rank = 0`); a queued answer is an error until queueing lands.
pub async fn download(conn: &Connection, root: blake3::Hash) -> Result<Vec<u8>, TransferError> {
    let (mut send, mut recv) = conn.open_bi().await.map_err(FrameError::from)?;

    // Open the stream with the file's root (§12.1).
    let request = FileRequest {
        root: root.as_bytes().to_vec(),
        ..Default::default()
    };
    write_frame(&mut send, msg_type::FILE_REQUEST, &request.encode_to_vec()).await?;

    let frame = read_frame(&mut recv).await?;
    if frame.type_num != msg_type::FILE_STATUS {
        return Err(TransferError::UnexpectedType(frame.type_num));
    }
    let status = FileStatus::decode(frame.body.as_slice())?;
    if let Some(rank) = status.rank
        && rank != 0
    {
        return Err(TransferError::Queued(rank));
    }

    let size = status.size;
    let n = block_count(size);

    // Learn and check the block chaining values (§12.4). A file of one block (or
    // the empty file) carries no hash exchange; its root is the block's own hash.
    let cvs = if n >= 2 {
        let hr = HashRequest {
            first: 0,
            count: n as u32,
        };
        write_frame(&mut send, msg_type::HASH_REQUEST, &hr.encode_to_vec()).await?;
        let frame = read_frame(&mut recv).await?;
        if frame.type_num != msg_type::HASH_ANSWER {
            return Err(TransferError::UnexpectedType(frame.type_num));
        }
        let answer = HashAnswer::decode(frame.body.as_slice())?;
        if answer.cvs.len() != (n as usize) * 32 {
            return Err(TransferError::Malformed);
        }
        let cvs: Vec<[u8; 32]> = answer.cvs.as_chunks::<32>().0.to_vec();
        if hashes::root_from_block_cvs(&cvs) != root {
            return Err(TransferError::BadHashes);
        }
        cvs
    } else {
        Vec::new()
    };

    // Pull every block, at most MAX_OUTSTANDING ranges per request (§12.2).
    let mut out = vec![0u8; size as usize];
    let mut next = 0u64;
    while next < n {
        let batch = (n - next).min(MAX_OUTSTANDING);
        let mut offset = Vec::with_capacity(batch as usize);
        let mut length = Vec::with_capacity(batch as usize);
        for k in next..next + batch {
            let off = k * BLOCK_LEN as u64;
            offset.push(off);
            length.push((size - off).min(BLOCK_LEN as u64) as u32);
        }
        let br = BlockRequest {
            offset,
            length,
            raw: false,
        };
        write_frame(&mut send, msg_type::BLOCK_REQUEST, &br.encode_to_vec()).await?;

        for _ in 0..batch {
            let frame = read_frame(&mut recv).await?;
            if frame.type_num != msg_type::BLOCK {
                return Err(TransferError::UnexpectedType(frame.type_num));
            }
            let header = Block::decode(frame.body.as_slice())?;
            // A block and its decompressed form are each at most 256 KiB (§12.3);
            // reject anything larger before allocating for it.
            if header.size as usize > BLOCK_LEN || header.plain as usize > BLOCK_LEN {
                return Err(TransferError::Malformed);
            }
            let mut wire = vec![0u8; header.size as usize];
            recv.read_exact(&mut wire).await.map_err(FrameError::from)?;
            let data = if header.plain == 0 {
                wire // raw file bytes
            } else {
                // Compressed: the bytes decompress to exactly `plain` (§12.3).
                let plain = header.plain as usize;
                let out = crate::compress::decompress(&wire, plain)?;
                if out.len() != plain {
                    return Err(TransferError::Malformed);
                }
                out
            };

            let index = header.offset / BLOCK_LEN as u64;
            let ok = if n == 1 {
                hashes::root(&data) == root
            } else {
                cvs.get(index as usize)
                    .is_some_and(|cv| hashes::block_cv(index, &data) == *cv)
            };
            if !ok {
                return Err(TransferError::BadBlock(header.offset));
            }
            let start = header.offset as usize;
            let end = start + data.len();
            if end > out.len() {
                return Err(TransferError::Malformed);
            }
            out[start..end].copy_from_slice(&data);
        }
        next += batch;
    }

    send.finish().map_err(FrameError::from)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::testsupport::connected_pair;

    /// A reproducible, non-uniform content of `len` bytes.
    fn content(len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| (i.wrapping_mul(131) ^ (i >> 3)) as u8)
            .collect()
    }

    async fn round_trip_data(data: Vec<u8>) {
        let pair = connected_pair().await;
        let expected = data.clone();
        let file = ServedFile::new(data, "sample.bin");
        let root = file.root();

        let server_conn = pair.server_conn.clone();
        let server = tokio::spawn(async move { serve(&server_conn, &file).await });

        let got = download(&pair.client_conn, root).await.unwrap();
        server.await.unwrap().unwrap();

        assert_eq!(got, expected);
        // The returned bytes carry the very file ID we asked for.
        assert_eq!(hashes::root(&got), root);
    }

    async fn round_trip(len: usize) {
        round_trip_data(content(len)).await;
    }

    #[tokio::test]
    async fn downloads_a_multi_block_file() {
        // ~2.56 blocks: two full 256 KiB blocks and a ragged tail (§12.4 tree).
        round_trip(660_000).await;
    }

    #[tokio::test]
    async fn downloads_a_single_block_file() {
        // n = 1: no hash exchange, the lone block is verified against the root.
        round_trip(100_000).await;
    }

    #[tokio::test]
    async fn downloads_compressed_blocks() {
        // Highly compressible content, so the uploader sends zstd blocks (§12.3)
        // and the downloader must decompress them before verifying each one. A
        // ragged tail across several blocks exercises the per-block path.
        let mut data = vec![0u8; 700_000];
        for (i, b) in data.iter_mut().enumerate() {
            *b = (i / 4096) as u8; // long runs: shrinks hard under zstd
        }
        round_trip_data(data).await;
    }
}
