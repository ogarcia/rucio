//! ed3k file-exchange interoperability for Rucio.
//!
//! Rucio is a pure peer-to-peer file-sharing client. ed3k — the modern eD2K/Kad
//! successor specified at <https://github.com/ed3k-protocol/ed3k-spec> — shares
//! Rucio's file identity exactly: a file's ID is the plain BLAKE3 root of its
//! contents, which is what Rucio already stores as its `root_hash`. This crate
//! implements only the parts needed to discover an ed3k peer and exchange a file
//! with it; ed3k's many other extensions stay out of scope and live in the
//! reference implementation (eMuleQt).
//!
//! The crate carries the file-exchange path end to end, each layer checked
//! against ed3k's own published test vectors where they exist:
//!
//! - [`identity`] — the node ID from an Ed25519 key, and the derived eD2K user
//!   hash a dual-protocol peer advertises (§6.1, §14.2).
//! - [`hashes`] — the BLAKE3 file root (identical to Rucio's `root_hash`), the
//!   256 KiB block chaining values and the §12.4 tree and proof.
//! - [`obfs`] — the obfuscated UDP datagram layer (§4.3–4.5).
//! - [`tls`] and [`transport`] — raw-key TLS 1.3 (§4.1) and QUIC over the
//!   obfuscated socket, with [`transport::listener`]/[`transport::dialer`] to
//!   accept and dial.
//! - [`message`] and [`frame`] — the protobuf messages and the §5 framing,
//!   including the `Hello` handshake.
//! - [`transfer`] — the §12 file stream: request a file and fetch its blocks,
//!   verified against the root.
//! - [`discovery`] — recognising an ed3k peer in an eD2K source and dialing it
//!   (§14).
//!
//! The scope is the ideal-case happy path: both peers reachable, a single source,
//! a slot granted at once, no queueing and no block compression. Queueing (§12.5),
//! NAT traversal (§9), zstd blocks and the one-port §4.5 demultiplex are out.
//!
//! Section numbers (§) refer to ed3k's `Protocol.md`.

mod compress;
pub mod discovery;
pub mod frame;
pub mod hashes;
pub mod identity;
pub mod message;
pub mod obfs;
pub mod tls;
pub mod transfer;
pub mod transport;
