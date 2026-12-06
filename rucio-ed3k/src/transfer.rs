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
//! Both sides keep the file off the heap where they can: the uploader reads each
//! block from disk on demand ([`ServedFile::open`]) and the downloader streams its
//! verified blocks to a [`BlockSink`], so a multi-gigabyte transfer costs a block,
//! not the file. Blocks may be zstd-compressed (§12.3). The first version serves
//! the ideal case: both peers reachable, a single source, a slot granted at once
//! (`rank = 0`), no queue (§12.5).

use std::borrow::Cow;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Mutex;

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
    /// An I/O error: reading a served block, decompressing one, or writing a
    /// downloaded one to its sink.
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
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

/// Where a served file's bytes come from.
enum Source {
    /// The whole file in memory (tests and small files).
    Memory(Vec<u8>),
    /// A file on disk, read a block at a time so a large file is never buffered.
    Disk(Mutex<File>),
}

/// A complete file this node serves, with its §12.4 hash tree precomputed. The tree
/// (one chaining value per 256 KiB block) is small and kept in memory; the content
/// is either in memory or read from disk a block at a time, so serving a
/// multi-gigabyte file costs a block, not the file.
pub struct ServedFile {
    source: Source,
    size: u64,
    name: String,
    root: blake3::Hash,
    cvs: Vec<[u8; 32]>,
    levels: Vec<Vec<[u8; 32]>>,
}

impl ServedFile {
    /// Prepare in-memory `data` for serving under `name`, hashing it once.
    pub fn new(data: Vec<u8>, name: impl Into<String>) -> Self {
        let root = hashes::root(&data);
        let cvs = hashes::block_cvs(&data);
        let levels = hashes::tree_levels(&cvs);
        Self {
            size: data.len() as u64,
            source: Source::Memory(data),
            name: name.into(),
            root,
            cvs,
            levels,
        }
    }

    /// Prepare a file on disk for serving under `name`, reading it once to build its
    /// root and §12.4 tree (§12.4); blocks are then read from it on demand and the
    /// content is never held in memory.
    pub fn open(path: &Path, name: impl Into<String>) -> std::io::Result<Self> {
        let file = File::open(path)?;
        let size = file.metadata()?.len();
        let (root, cvs) = hash_file(&file, size)?;
        let levels = hashes::tree_levels(&cvs);
        Ok(Self {
            source: Source::Disk(Mutex::new(file)),
            size,
            name: name.into(),
            root,
            cvs,
            levels,
        })
    }

    /// The file's BLAKE3 root, i.e. its ed3k file ID.
    pub fn root(&self) -> blake3::Hash {
        self.root
    }

    /// The file's size in bytes.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// The `len` bytes of the file at `offset`, from memory or disk.
    fn block_bytes(&self, offset: u64, len: usize) -> std::io::Result<Cow<'_, [u8]>> {
        match &self.source {
            Source::Memory(data) => {
                let start = offset as usize;
                Ok(Cow::Borrowed(&data[start..start + len]))
            }
            Source::Disk(file) => {
                let mut buf = vec![0u8; len];
                let mut guard = file.lock().unwrap();
                guard.seek(SeekFrom::Start(offset))?;
                guard.read_exact(&mut buf)?;
                Ok(Cow::Owned(buf))
            }
        }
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

/// Read a file sequentially once to compute its BLAKE3 root and the chaining value
/// of every 256 KiB block (§12.4), without holding the whole file in memory.
fn hash_file(file: &File, size: u64) -> std::io::Result<(blake3::Hash, Vec<[u8; 32]>)> {
    let mut reader = BufReader::new(file.try_clone()?);
    let mut root = blake3::Hasher::new();
    let mut cvs = Vec::with_capacity(block_count(size) as usize);
    let mut buf = vec![0u8; BLOCK_LEN];
    let mut index = 0u64;
    let mut remaining = size;
    while remaining > 0 {
        let n = remaining.min(BLOCK_LEN as u64) as usize;
        reader.read_exact(&mut buf[..n])?;
        root.update(&buf[..n]);
        cvs.push(hashes::block_cv(index, &buf[..n]));
        index += 1;
        remaining -= n as u64;
    }
    Ok((root.finalize(), cvs))
}

/// Where [`download_to`] writes each verified block. The daemon implements this
/// over a partial file on disk; [`VecSink`] keeps the whole file in memory.
pub trait BlockSink {
    /// Place `bytes` at `offset` in the output, once per block, in request order,
    /// after the block has been verified against its chaining value.
    fn put(&mut self, offset: u64, bytes: &[u8]) -> std::io::Result<()>;
}

/// What a completed download reports: the size and the name the uploader gave.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadSummary {
    /// The file's size in bytes.
    pub size: u64,
    /// The name the uploader advertised (untrusted — sanitise before use as a path).
    pub name: String,
}

/// A [`BlockSink`] that assembles the whole file in memory.
#[derive(Default)]
pub struct VecSink {
    /// The assembled bytes.
    pub buf: Vec<u8>,
}

impl BlockSink for VecSink {
    fn put(&mut self, offset: u64, bytes: &[u8]) -> std::io::Result<()> {
        let end = offset as usize + bytes.len();
        if self.buf.len() < end {
            self.buf.resize(end, 0);
        }
        self.buf[offset as usize..end].copy_from_slice(bytes);
        Ok(())
    }
}

/// Accept a file stream and read its opening [`FileRequest`] (§12.1), returning the
/// stream halves and the requested root. A listener serving many files resolves the
/// root (e.g. against its share table), then calls [`serve_file`] or, when it does
/// not hold the file, [`reject_not_found`].
pub async fn accept_request(
    conn: &Connection,
) -> Result<(quinn::SendStream, quinn::RecvStream, blake3::Hash), TransferError> {
    let (send, mut recv) = conn.accept_bi().await.map_err(FrameError::from)?;
    let frame = read_frame(&mut recv).await?;
    if frame.type_num != msg_type::FILE_REQUEST {
        return Err(TransferError::UnexpectedType(frame.type_num));
    }
    let req = FileRequest::decode(frame.body.as_slice())?;
    let root: [u8; 32] = req
        .root
        .as_slice()
        .try_into()
        .map_err(|_| TransferError::Malformed)?;
    Ok((send, recv, blake3::Hash::from_bytes(root)))
}

/// Tell the downloader the file is not shared here and close the stream (§12.1).
pub async fn reject_not_found(mut send: quinn::SendStream) -> Result<(), TransferError> {
    let err = crate::message::Error {
        code: crate::message::ErrorCode::NotFound as i32,
        retry_after: 0,
    };
    write_frame(&mut send, msg_type::ERROR, &err.encode_to_vec()).await?;
    send.finish().map_err(FrameError::from)?;
    Ok(())
}

/// Serve one file stream as the uploader: accept the exchange, answer the opening
/// [`FileRequest`], then satisfy the downloader's hash and block requests until it
/// closes the stream. Grants the slot at once (`rank = 0`); no queue (§12.5). A
/// convenience over [`accept_request`] + [`serve_file`] when the file is known.
pub async fn serve(conn: &Connection, file: &ServedFile) -> Result<(), TransferError> {
    let (send, recv, root) = accept_request(conn).await?;
    if root != file.root {
        reject_not_found(send).await?;
        return Err(TransferError::NotFound);
    }
    serve_file(send, recv, file).await
}

/// Serve `file` on an already-accepted stream whose opening [`FileRequest`] has been
/// read (see [`accept_request`]): answer the [`FileStatus`] and satisfy the
/// downloader's hash and block requests until it closes the stream.
pub async fn serve_file(
    send: quinn::SendStream,
    recv: quinn::RecvStream,
    file: &ServedFile,
) -> Result<(), TransferError> {
    let mut noop = |_: u64| {};
    serve_file_with(send, recv, file, &mut noop).await
}

/// Like [`serve_file`], but reports the plaintext length of each block as it is
/// served through `on_block`, so a caller can account upload traffic per block.
pub async fn serve_file_with(
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    file: &ServedFile,
    on_block: &mut (dyn FnMut(u64) + Send),
) -> Result<(), TransferError> {
    // A full FileStatus: complete (empty `have`), slot granted (`rank = 0`).
    let status = FileStatus {
        size: file.size,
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
                    if offset
                        .checked_add(u64::from(length))
                        .is_none_or(|e| e > file.size)
                    {
                        return Err(TransferError::Malformed);
                    }
                    let raw = file.block_bytes(offset, length as usize)?;
                    // Compress the block when it shrinks it and `raw` was not asked
                    // for (§12.3); otherwise send the bytes as they are.
                    let packed = (!br.raw).then(|| crate::compress::compress(&raw));
                    let (bytes, plain) = match packed {
                        Some(ref p) if p.len() < raw.len() => (p.as_slice(), length),
                        _ => (raw.as_ref(), 0),
                    };
                    let block = Block {
                        offset,
                        size: bytes.len() as u32,
                        plain,
                    };
                    write_frame(&mut send, msg_type::BLOCK, &block.encode_to_vec()).await?;
                    send.write_all(bytes).await.map_err(FrameError::from)?;
                    // Account the block by its plaintext length (file bytes moved),
                    // not its possibly-compressed wire size, to match the
                    // downloader's own tally.
                    on_block(u64::from(length));
                }
            }
            // The downloader is done, or sent something the happy path ignores.
            _ => break,
        }
    }

    send.finish().map_err(FrameError::from)?;
    Ok(())
}

/// Download the whole file named by `root` into memory, verifying every block
/// against the root (§12). A convenience over [`download_to`] for tests and small
/// files; large files should stream to a disk-backed [`BlockSink`].
pub async fn download(conn: &Connection, root: blake3::Hash) -> Result<Vec<u8>, TransferError> {
    let mut sink = VecSink::default();
    download_to(conn, root, &mut sink).await?;
    Ok(sink.buf)
}

/// Download the file named by `root` from `conn` as the downloader, writing each
/// verified block to `sink` as it arrives (§12) and returning its size and name.
/// Expects a slot at once (`rank = 0`); a queued answer is an error until queueing
/// lands. A convenience over [`open_download`] + [`FileDownload::fetch_blocks`] for
/// the whole file; a multi-network download fetches only its reserved blocks.
pub async fn download_to(
    conn: &Connection,
    root: blake3::Hash,
    sink: &mut impl BlockSink,
) -> Result<DownloadSummary, TransferError> {
    let mut dl = open_download(conn, root).await?;
    let all: Vec<u64> = (0..dl.block_count()).collect();
    dl.fetch_blocks(&all, sink).await?;
    let summary = DownloadSummary {
        size: dl.size(),
        name: dl.name().to_string(),
    };
    dl.finish().await?;
    Ok(summary)
}

/// A file stream opened as the downloader with the §12.1/§12.4 handshake done — the
/// status learned and the block chaining values fetched and checked against the
/// root. The caller can then pull any subset of the file's 256 KiB blocks and have
/// each verified against the root: this is what lets a multi-network download fetch
/// only the blocks it reserved for ed3k, instead of the whole file.
pub struct FileDownload {
    send: quinn::SendStream,
    recv: quinn::RecvStream,
    root: blake3::Hash,
    size: u64,
    name: String,
    /// One chaining value per block (§12.4); empty for a one-block file, whose
    /// single block is verified against the root directly.
    cvs: Vec<[u8; 32]>,
}

/// Open a file stream for `root` and complete the opening handshake: send the
/// [`FileRequest`] (§12.1), read the [`FileStatus`] (expecting a granted slot,
/// `rank = 0`), and fetch the full block chaining-value set (§12.4), checking it
/// rebuilds the root. The returned [`FileDownload`] can then fetch the blocks it
/// needs. A file of one block (or the empty file) carries no hash exchange.
pub async fn open_download(
    conn: &Connection,
    root: blake3::Hash,
) -> Result<FileDownload, TransferError> {
    let (mut send, mut recv) = conn.open_bi().await.map_err(FrameError::from)?;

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
    let name = status.name;
    let n = block_count(size);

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

    Ok(FileDownload {
        send,
        recv,
        root,
        size,
        name,
        cvs,
    })
}

impl FileDownload {
    /// The file's size in bytes, from its [`FileStatus`].
    pub fn size(&self) -> u64 {
        self.size
    }

    /// The name the uploader advertised (untrusted — sanitise before use as a path).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Number of 256 KiB blocks in the file.
    pub fn block_count(&self) -> u64 {
        block_count(self.size)
    }

    /// Fetch the given 256 KiB block indices (each `< block_count`), verify every
    /// returned [`Block`] against the root (§12.4 — the chaining value is bound to
    /// the block's offset, so a block cannot pass at the wrong place), and write it
    /// to `sink` at its offset. Requests at most [`MAX_OUTSTANDING`] ranges at a
    /// time (§12.2). Blocks may be zstd-compressed (§12.3).
    pub async fn fetch_blocks(
        &mut self,
        blocks: &[u64],
        sink: &mut impl BlockSink,
    ) -> Result<(), TransferError> {
        let n = self.block_count();
        let mut i = 0;
        while i < blocks.len() {
            let batch = &blocks[i..(i + MAX_OUTSTANDING as usize).min(blocks.len())];
            let mut offset = Vec::with_capacity(batch.len());
            let mut length = Vec::with_capacity(batch.len());
            for &idx in batch {
                if idx >= n {
                    return Err(TransferError::Malformed);
                }
                let off = idx * BLOCK_LEN as u64;
                offset.push(off);
                length.push((self.size - off).min(BLOCK_LEN as u64) as u32);
            }
            let br = BlockRequest {
                offset,
                length,
                raw: false,
            };
            write_frame(&mut self.send, msg_type::BLOCK_REQUEST, &br.encode_to_vec()).await?;

            for _ in 0..batch.len() {
                let frame = read_frame(&mut self.recv).await?;
                if frame.type_num != msg_type::BLOCK {
                    return Err(TransferError::UnexpectedType(frame.type_num));
                }
                let header = Block::decode(frame.body.as_slice())?;
                // A block and its decompressed form are each at most 256 KiB
                // (§12.3); reject anything larger before allocating for it.
                if header.size as usize > BLOCK_LEN || header.plain as usize > BLOCK_LEN {
                    return Err(TransferError::Malformed);
                }
                let mut wire = vec![0u8; header.size as usize];
                self.recv
                    .read_exact(&mut wire)
                    .await
                    .map_err(FrameError::from)?;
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
                    hashes::root(&data) == self.root
                } else {
                    self.cvs
                        .get(index as usize)
                        .is_some_and(|cv| hashes::block_cv(index, &data) == *cv)
                };
                if !ok {
                    return Err(TransferError::BadBlock(header.offset));
                }
                if header.offset + data.len() as u64 > self.size {
                    return Err(TransferError::Malformed);
                }
                sink.put(header.offset, &data)?;
            }
            i += batch.len();
        }
        Ok(())
    }

    /// Close the stream once no more blocks are needed.
    pub async fn finish(mut self) -> Result<(), TransferError> {
        self.send.finish().map_err(FrameError::from)?;
        Ok(())
    }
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
    async fn fetches_a_subset_of_blocks() {
        // A multi-network download pulls only the blocks it reserved for ed3k:
        // open the stream once, fetch blocks 0 and 2, and leave block 1 a hole.
        let data = content(660_000); // 3 blocks: 0, 1, and a ragged 2
        let expected = data.clone();
        let pair = connected_pair().await;
        let file = ServedFile::new(data, "subset.bin");
        let root = file.root();

        let server_conn = pair.server_conn.clone();
        let server = tokio::spawn(async move { serve(&server_conn, &file).await });

        let mut dl = open_download(&pair.client_conn, root).await.unwrap();
        assert_eq!(dl.block_count(), 3);
        let mut sink = VecSink::default();
        dl.fetch_blocks(&[0, 2], &mut sink).await.unwrap();
        dl.finish().await.unwrap();
        server.await.unwrap().unwrap();

        let bl = BLOCK_LEN;
        // Block 0 and the ragged block 2 are present and verified…
        assert_eq!(&sink.buf[..bl], &expected[..bl]);
        assert_eq!(&sink.buf[2 * bl..], &expected[2 * bl..]);
        // …while block 1 was never requested, so it stays a hole.
        assert!(sink.buf[bl..2 * bl].iter().all(|&b| b == 0));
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
    async fn serves_a_file_from_disk() {
        // The uploader reads blocks from disk (ServedFile::open), never buffering
        // the file, and the downloader still gets the exact, verified content.
        let data = content(660_000);
        let mut path = std::env::temp_dir();
        path.push(format!("rucio-ed3k-serve-{}.bin", std::process::id()));
        std::fs::write(&path, &data).unwrap();

        let pair = connected_pair().await;
        let file = ServedFile::open(&path, "ondisk.bin").unwrap();
        let root = file.root();
        assert_eq!(root, hashes::root(&data)); // open() computed the same root

        let server_conn = pair.server_conn.clone();
        let server = tokio::spawn(async move { serve(&server_conn, &file).await });
        let got = download(&pair.client_conn, root).await.unwrap();
        server.await.unwrap().unwrap();

        std::fs::remove_file(&path).ok();
        assert_eq!(got, data);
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
