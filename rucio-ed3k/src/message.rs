//! The ed3k protobuf messages Rucio needs, and the frame type numbers (§5).
//!
//! The ed3k wire uses protobuf (`proto/ed3k.proto` is normative). We define only
//! the messages of the file-exchange subset as `prost` structs — hand-annotated
//! with the spec's field numbers, so no `protoc` or code generation is pulled
//! into the build. More messages (the §12 transfer set) are added in M4.

/// Frame type numbers (§5.1, the `type` in `tag = (type << 1) | z`).
pub mod msg_type {
    /// `Hello` (§5.5).
    pub const HELLO: u64 = 1;
    /// `Error` (§5.6).
    pub const ERROR: u64 = 2;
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
