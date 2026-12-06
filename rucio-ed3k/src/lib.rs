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
//! This is milestone-0 work. It reproduces ed3k's identity derivation (§6.1,
//! §14.2) and hash tree (§12.4) and checks them against ed3k's own published test
//! vectors, proving the interop is exact before any wire code is written. The
//! transport (obfuscated QUIC + protobuf) and the transfer messages come in later
//! milestones; see `docs/design/ed3k.md` on the `ed3k` branch.
//!
//! Section numbers (§) refer to ed3k's `Protocol.md`.

pub mod frame;
pub mod hashes;
pub mod identity;
pub mod message;
pub mod obfs;
pub mod tls;
pub mod transfer;
pub mod transport;
