//! The ed3k protobuf messages Rucio needs, and the frame type numbers (§5).
//!
//! The ed3k wire uses protobuf (`proto/ed3k.proto` is normative). We define only
//! the messages of the file-exchange subset as `prost` structs — hand-annotated
//! with the spec's field numbers, so no `protoc` or code generation is pulled
//! into the build. Each message carries only its file-exchange fields; the
//! extension fields the spec assigns alongside them are simply absent, and prost
//! skips any it meets on decode.

/// Frame type numbers (§5.1, the `type` in `tag = (type << 1) | z`).
pub mod msg_type {
    /// `Hello` (§5.5).
    pub const HELLO: u64 = 1;
    /// `Error` (§5.6).
    pub const ERROR: u64 = 2;
    /// `FileRequest` (§12.1).
    pub const FILE_REQUEST: u64 = 5;
    /// `FileStatus` (§12.1).
    pub const FILE_STATUS: u64 = 6;
    /// `BlockRequest` (§12.2).
    pub const BLOCK_REQUEST: u64 = 7;
    /// `Block` (§12.3); followed by `size` raw bytes outside the frame.
    pub const BLOCK: u64 = 8;
    /// `HashRequest` (§12.4).
    pub const HASH_REQUEST: u64 = 9;
    /// `HashAnswer` (§12.4).
    pub const HASH_ANSWER: u64 = 10;
}

/// Capability bits advertised in [`Hello::caps`] (§2). Only the few a pure
/// file-sharing client cares about are named here.
pub mod caps {
    /// Reachable without prior signalling; may be placed in routing tables.
    pub const ROUTER: u64 = 1 << 0;
    /// Forwards rendezvous signalling for firewalled nodes.
    pub const RELAY: u64 = 1 << 1;
    /// Index node ("server").
    pub const INDEX: u64 = 1 << 2;
    /// Also speaks eD2K (informational).
    pub const ED2K: u64 = 1 << 6;
}

/// First message on every connection (§5.5). No user hash, key or signature: the
/// transport already delivered and verified the key, and the node ID is computed
/// from it.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct Hello {
    /// Capability bits (§2), see [`caps`].
    #[prost(uint64, tag = "1")]
    pub caps: u64,
    /// Client agent string, e.g. "rucio-ed3k/0.1"; at most 64 bytes.
    #[prost(string, tag = "2")]
    pub agent: String,
    /// The peer's endpoint as this node observed it.
    #[prost(bytes = "vec", tag = "3")]
    pub observed: Vec<u8>,
    /// Advertised IPv4 endpoint (`ip ‖ port`, 6 bytes); empty = none.
    #[prost(bytes = "vec", tag = "4")]
    pub ep4: Vec<u8>,
    /// Advertised IPv6 endpoint (18 bytes); empty = none.
    #[prost(bytes = "vec", tag = "5")]
    pub ep6: Vec<u8>,
    /// NAT class in this connection's family: 0 unknown, 1 open, 2 cone,
    /// 3 symmetric (§9.2).
    #[prost(uint32, tag = "6")]
    pub nat: u32,
    /// Optional nickname; at most 64 bytes.
    #[prost(string, tag = "7")]
    pub nick: String,
    /// Highest zstd dictionary ID held (§5.3); 0 = none.
    #[prost(uint32, tag = "10")]
    pub dict: u32,
}

/// A compact peer: a 16-byte node ID and its endpoints (§5.4). Carried in
/// `FileStatus.sources` for source exchange and in Kad answers.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct Peer {
    /// 16-byte node ID.
    #[prost(bytes = "vec", tag = "1")]
    pub id: Vec<u8>,
    /// IPv4 endpoint (`ip ‖ port`, 6 bytes); empty = none.
    #[prost(bytes = "vec", tag = "2")]
    pub ep4: Vec<u8>,
    /// IPv6 endpoint (18 bytes); empty = none.
    #[prost(bytes = "vec", tag = "3")]
    pub ep6: Vec<u8>,
    /// Relays to reach this peer when it is not open (`n × 22 B`); empty = none.
    #[prost(bytes = "vec", tag = "4")]
    pub relays4: Vec<u8>,
    /// IPv6 relays (`n × 34 B`); empty = none.
    #[prost(bytes = "vec", tag = "5")]
    pub relays6: Vec<u8>,
}

/// Opens a file stream: the downloader asks for a file by root (§12.1). Only the
/// file-exchange fields are defined; the extension fields (HTTP sources, credit,
/// proxy, rooms) are skipped on decode.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct FileRequest {
    /// 32-byte BLAKE3 root; required in the first `FileRequest` of the stream.
    #[prost(bytes = "vec", tag = "1")]
    pub root: Vec<u8>,
    /// Downloader's piece bitmap, LSB first, missing bits 0 (empty = no piece);
    /// absent = unchanged / not told.
    #[prost(bytes = "vec", optional, tag = "2")]
    pub have: Option<Vec<u8>>,
    /// Maximum number of sources wanted; 0 = none.
    #[prost(uint32, tag = "3")]
    pub want_sources: u32,
    /// The downloader already knows name, ed2k and note: leave them out.
    #[prost(bool, tag = "6")]
    pub brief: bool,
}

/// The uploader's answer to a `FileRequest` (§12.1): the file's size and name, the
/// uploader's completeness, and the queue rank (0 = slot granted). Extension
/// fields are skipped on decode.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct FileStatus {
    /// File size in bytes.
    #[prost(uint64, tag = "1")]
    pub size: u64,
    /// File name (at most 255 bytes UTF-8).
    #[prost(string, tag = "2")]
    pub name: String,
    /// 16-byte eD2K MD4 hash; empty = not computed.
    #[prost(bytes = "vec", tag = "3")]
    pub ed2k: Vec<u8>,
    /// Uploader's piece bitmap, LSB first, missing bits 1 (empty = complete file);
    /// absent = unchanged / not told.
    #[prost(bytes = "vec", optional, tag = "4")]
    pub have: Option<Vec<u8>>,
    /// Queue position; 0 = upload slot granted; absent = unchanged / not told.
    #[prost(uint32, optional, tag = "5")]
    pub rank: Option<u32>,
    /// Source exchange: peers that also hold the file.
    #[prost(message, repeated, tag = "6")]
    pub sources: Vec<Peer>,
    /// Queued: 0 = stay connected, else re-ask after this many seconds; ignored
    /// while `rank = 0`; absent = unchanged / not told (§12.5).
    #[prost(uint32, optional, tag = "8")]
    pub recheck: Option<u32>,
    /// Answer this message with a `FileRequest` within 30 s (§12.5).
    #[prost(bool, tag = "13")]
    pub ping: bool,
}

/// Asks for blocks by offset (§12.2). Offsets are multiples of 256 KiB; `length`
/// is packed in step with `offset`.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct BlockRequest {
    /// Block offsets, each a multiple of 256 KiB (packed).
    #[prost(uint64, repeated, tag = "1")]
    pub offset: Vec<u64>,
    /// The length of the block at each offset (packed, same count).
    #[prost(uint32, repeated, tag = "2")]
    pub length: Vec<u32>,
    /// Send these ranges as they are, never compressed.
    #[prost(bool, tag = "3")]
    pub raw: bool,
}

/// Header of a block on the wire (§12.3): the frame is immediately followed by
/// `size` raw bytes, outside the frame.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct Block {
    /// The block's offset in the file.
    #[prost(uint64, tag = "1")]
    pub offset: u64,
    /// Number of bytes that follow this frame; the range length when uncompressed;
    /// at most 256 KiB.
    #[prost(uint32, tag = "2")]
    pub size: u32,
    /// Set when the bytes are zstd-compressed: the length of file data they hold;
    /// 0 = uncompressed.
    #[prost(uint32, tag = "3")]
    pub plain: u32,
}

/// Asks for a run of block chaining values and the proof linking them to the root
/// (§12.4).
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct HashRequest {
    /// First block index.
    #[prost(uint64, tag = "1")]
    pub first: u64,
    /// Number of blocks; at most 32,000.
    #[prost(uint32, tag = "2")]
    pub count: u32,
}

/// The chaining values of the requested run and their proof (§12.4).
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct HashAnswer {
    /// `count × 32` block chaining values.
    #[prost(bytes = "vec", tag = "1")]
    pub cvs: Vec<u8>,
    /// `n × 32` sibling values linking the range to the root.
    #[prost(bytes = "vec", tag = "2")]
    pub proof: Vec<u8>,
}

/// Error answer on an exchange (§5.6).
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct Error {
    /// The error code; see [`error_code`].
    #[prost(enumeration = "ErrorCode", tag = "1")]
    pub code: i32,
    /// A hint, in seconds, not to retry sooner; 0 = no hint.
    #[prost(uint32, tag = "2")]
    pub retry_after: u32,
}

/// `Error.Code` (§5.6). Unknown codes read as [`ErrorCode::Unknown`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, ::prost::Enumeration)]
#[repr(i32)]
pub enum ErrorCode {
    /// Unknown / unspecified.
    Unknown = 0,
    /// Message type or option not handled.
    Unsupported = 1,
    /// Body does not parse or breaks a size/layout rule.
    Malformed = 2,
    /// File not shared.
    NotFound = 3,
    /// Queue full, store full, no relay slot.
    Busy = 4,
    /// Banned, filtered, not allowed.
    Denied = 5,
}
