//! Minimal eMule TCP chunk download protocol.
//!
//! This module implements enough of the eMule client-to-client TCP protocol to
//! download a file from an eMule peer, given that we know:
//! - The peer's IP:TCP-port.
//! - The file's ed2k hash and size.
//!
//! ## Protocol overview
//!
//! eMule TCP exchanges use a simple framing:
//!   `[protocol(1)] [length(4 LE)] [opcode(1)] [payload...]`
//!
//! For ed2k file transfers the relevant opcodes are:
//! - `0x01` HELLO — exchange client IDs.
//! - `0x4c` HELLOANSWER — response to HELLO.
//! - `0x58` FILEREQUEST — request a file by hash.
//! - `0x59` FILEREQUEST_ANSWER — server confirms it has the file.
//! - `0x4b` STARTUPLOAD_REQ — ask peer to start sending.
//! - `0x46` SENDING_CHUNK — peer is sending a data chunk.
//! - `0x47` REQUESTPARTS — request specific byte ranges.
//!
//! We implement only the **downloader** side.
//!
//! ## TCP obfuscation
//!
//! Many eMule peers enable "obfuscated TCP" (RC4 encrypted stream).  Peers
//! that *require* obfuscation will close a plain connection immediately before
//! sending HELLOANSWER — this is the "read HELLOANSWER" error seen in logs.
//!
//! When `DownloadOptions::peer_hash` is set and a plain connection is
//! rejected, `Session::connect` automatically retries using RC4.
//!
//! Wire format (outgoing obfuscated handshake), per eMule
//! `CEncryptedStreamSocket::StartNegotiation`:
//! ```text
//! [1]  marker        — plaintext, any non-protocol byte (≠ 0xE3/0xD4/0xC5)
//! [4]  random_key    — plaintext (LE)
//! [4]  RC4send(0x835E6FC4 LE)  — MAGICVALUE_SYNC, confirms key agreement
//! [1]  RC4send(0x00) — supported method (ENM_OBFUSCATION)
//! [1]  RC4send(0x00) — preferred method (ENM_OBFUSCATION)
//! [1]  RC4send(pad_len) — 0 (no padding)
//! ...  RC4send(eMule frames)   — HELLO and all subsequent sent data
//! ```
//! The peer replies, RC4-encrypted with its own send key:
//! `MAGICVALUE_SYNC(4) + method(1) + pad_len(1) + padding`.
//!
//! Two **separate** RC4 streams are used, with different magic bytes mixed into
//! the key (eMule's requester/server distinction):
//! ```text
//! send key (we encrypt) = MD5(peer_hash[16] || 0x22 || random_key[4])
//! recv key (we decrypt) = MD5(peer_hash[16] || 0xCB || random_key[4])
//! ```
//!
//! ## Chunk / part layout
//!
//! eMule splits files into 9,728,000-byte "parts" for MD4 hash verification.
//! Each part is further split into at most 3 sub-ranges per `REQUESTPARTS`
//! message (eMule's request window).
//!
//! After downloading the full file, call [`crate::ed2k::hash_reader`] to
//! compute the BLAKE3 hash for Rucio DHT integration.

use crate::ed2k::{CHUNK_SIZE, Ed2kHash};
use crate::kad::obfuscation::Rc4;
use anyhow::{Context, Result, bail};
use flate2::read::ZlibDecoder;
use md4::Md4;
use md5::{Digest, Md5};
use std::collections::HashMap;
use std::future::Future;
use std::io::{self, Read as _};
use std::net::{IpAddr, SocketAddr, SocketAddrV4};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{RwLock, Semaphore, TryAcquireError};
use tokio::time::timeout;
use tracing::{debug, info, warn};

// ── Protocol constants ────────────────────────────────────────────────────────

/// Protocol header byte for standard ed2k TCP messages.
const PROTO_ED2K: u8 = 0xe3;
/// `OP_EMULEPROT` — header byte for eMule-extended TCP messages (plaintext).
const PROTO_EMULE: u8 = 0xc5;
/// `OP_PACKEDPROT` — header byte for zlib-packed TCP messages (plaintext).
const PROTO_PACKED: u8 = 0xd4;

// eMule TCP obfuscation handshake constants (CEncryptedStreamSocket).
/// `MAGICVALUE_SYNC` — confirms a working encrypted stream (sent encrypted).
const MAGICVALUE_SYNC: u32 = 0x835E_6FC4;
/// `MAGICVALUE_REQUESTER` — mixed into the requester's send key (= server's recv key).
const MAGIC_REQUESTER: u8 = 34;
/// `MAGICVALUE_SERVER` — mixed into the server's send key (= requester's recv key).
const MAGIC_SERVER: u8 = 203;
/// `ENM_OBFUSCATION` — the only encryption method we (and modern eMule) speak.
const ENM_OBFUSCATION: u8 = 0x00;
// Obfuscation supported + requested (not required, so we still accept plain peers).
// Published as the ENCRYPTION tag when we announce ourselves as a Kad source.
pub(crate) const TCP_CONNECT_OPTIONS: u8 = 0x03;

// ── Opcodes ───────────────────────────────────────────────────────────────────

const OP_HELLO: u8 = 0x01;
const OP_HELLOANSWER: u8 = 0x4c;
const OP_FILEREQUEST: u8 = 0x58;
const OP_FILEREQUEST_ANSWER: u8 = 0x59;
const OP_FILENOTFOUND: u8 = 0x92;
const OP_REQUESTPARTS: u8 = 0x47;
const OP_SENDINGPART: u8 = 0x46;
/// 64-bit-offset variants (extended protocol 0xc5) for files larger than 4 GiB,
/// where the 32-bit offsets above overflow. Layouts:
///   REQUESTPARTS_I64: hash[16] + start[8]*3 + end[8]*3
///   SENDINGPART_I64:  hash[16] + start[8] + end[8] + data
///   COMPRESSEDPART_I64: hash[16] + start[8] + packed_size[4] + zlib_fragment
const OP_REQUESTPARTS_I64: u8 = 0xa3;
const OP_SENDINGPART_I64: u8 = 0xa2;
const OP_COMPRESSEDPART_I64: u8 = 0xa1;
/// Extended-protocol (0xc5) opcode: zlib-compressed file data block.
/// Payload: hash[16] + start_offset[4 LE] + zlib_data[…]
/// Range end is implicit: start_offset + decompressed.len()
const OP_COMPRESSEDPART: u8 = 0x40;
/// Tell the peer which file we want to download from it (payload: 16-byte file
/// hash). eMule answers with `OP_FILESTATUS` — the per-part availability bitmap
/// — so we learn which parts a *partial* source actually holds and only request
/// those. Skipping this step makes us request parts the peer lacks, which eMule
/// silently drops (no reply), stalling the transfer until it times out.
const OP_SETREQFILEID: u8 = 0x4f;
const OP_FILESTATUS: u8 = 0x50;
const OP_STARTUPLOAD_REQ: u8 = 0x54;
const OP_ACCEPTUPLOAD_REQ: u8 = 0x55;
const OP_ENDOFDOWNLOAD: u8 = 0x48;
/// Downloader aborts the current transfer (null payload). Treated like
/// `OP_ENDOFDOWNLOAD`: end the session and free the upload slot at once.
const OP_CANCELTRANSFER: u8 = 0x56;
const OP_QUEUE_RANK: u8 = 0x5c;
/// eMule's extended-protocol (0xc5) queue ranking — payload is a u16 rank plus
/// 10 bytes of padding. Modern eMule clients send this instead of the classic
/// eDonkey `OP_QUEUE_RANK`; treating it as a queue update (not an unknown
/// opcode) is what keeps us waiting in the queue instead of timing out.
const OP_QUEUERANKING: u8 = 0x60;
const OP_QUEUE_FULL: u8 = 0x93;
/// Uploader withdrew our slot and put us back on its waiting queue (null
/// payload). eMule rotates upload slots by score/time, so a peer that grants a
/// slot may bump us seconds later; its own comment: "OP_OUTOFPARTREQS will tell
/// the downloading client to go back to OnQueue". We must stay on the same
/// connection and wait to be re-granted — reconnecting would reset our queue
/// position and never win a contested slot.
const OP_OUTOFPARTREQS: u8 = 0x57;
/// Hashset request — payload: 16-byte file hash.
const OP_HASHSETREQUEST: u8 = 0x51;
/// Hashset answer — payload: file_hash(16) + part_count(u16 LE) + part_hash(16)*N.
const OP_HASHSETANSWER: u8 = 0x52;
/// Extended-protocol (0xc5) eMule capability handshake.
const OP_EMULEINFO: u8 = 0x01;
const OP_EMULEINFOANSWER: u8 = 0x02;
/// eMule extended-protocol version we speak (eMule's `EMULE_PROTOCOL`). A peer
/// that reads a different value ignores the whole packet.
const EMULE_PROTOCOL_VERSION: u8 = 0x01;
/// Client version byte advertised in OP_EMULEINFOANSWER. A value in `0x25..=0x27`
/// makes eMule recognise us as an eMule client *without* inferring any implicit
/// extended feature (UDP reask, source exchange, shared-dir browsing) — we
/// expose none, which matches what we actually implement. The one capability we
/// do support (data compression) is advertised explicitly via an `ET_*` tag.
const EMULE_VERSION_SHORT: u8 = 0x27;
/// eMule capability tag carried in OP_EMULEINFO: data-compression version
/// (`ET_COMPRESSION`). We advertise only the features we actually honour.
const ET_COMPRESSION: u8 = 0x20;
/// eMule integer tag value type (`TAGTYPE_UINT32`), used when serialising tags
/// the way eMule's `CTag::WriteTagToFile` does for a named integer.
const TAGTYPE_UINT32: u8 = 0x03;
/// eMule string tag value type (`TAGTYPE_STRING`), the counterpart of
/// [`TAGTYPE_UINT32`] for a named string (e.g. `ET_MOD_VERSION`).
const TAGTYPE_STRING: u8 = 0x02;
/// Data-compression protocol version we advertise (eMule `ET_COMPRESSION`
/// value): `1` = zlib, the only scheme eMule defines. Advertising it lets peers
/// send us zlib-packed blocks (OP_COMPRESSEDPART) — smaller on the wire for
/// compressible data — instead of raw OP_SENDINGPART.
const DATA_COMPRESSION_VERSION: u32 = 1;
/// eMule mod-version tag carried in OP_EMULEINFO (`ET_MOD_VERSION`, same id as
/// `CT_MOD_VERSION`). Announcing a mod string here identifies us honestly as
/// "Rucio" so cooperative peers and anti-leech shields recognise us as a named
/// client instead of false-flagging our otherwise near-vanilla fingerprint.
///
/// It rides in OP_EMULEINFO, *not* the HELLO, on purpose: it must travel with
/// our version byte so the receiver's client-version string is "eMule v0.27"
/// (not the bare "eMule" it sees at HELLO time). eMuleAI's shield punishes a
/// readable mod string paired with a bare-"eMule" version as a leecher, and
/// eMule's `CheckForGPLEvilDoer` only punishes the `LH`/`LIO`/`PLUS PLUS`
/// prefixes — none of which "Rucio" is.
const ET_MOD_VERSION: u8 = 0x55;
/// The mod string we advertise (see [`ET_MOD_VERSION`]). Kept to plain letters:
/// eMuleAI's mod-name scheme validator rejects punctuation/stray digits.
const MOD_VERSION: &str = "Rucio";
/// HELLO tag carrying the client's chosen nickname (`CT_NAME`), a string tag.
const CT_NAME: u8 = 0x01;
/// HELLO tag carrying our UDP ports (`CT_EMULE_UDPPORTS`). eMule packs it as a
/// single u32: `(kad_udp_port << 16) | emule_client_udp_port`. Every real eMule
/// advertises this in its HELLO; the receiver splits it back into `m_nKadPort`
/// and `m_nUDPPort` (see eMule `ProcessHelloTypePacket`). Omitting it made peers
/// read us as `KadPort=0`, which — besides being non-conformant — excluded us
/// from the Kad/NAT-T exemption in eMuleAI's aggressive-reask detector.
const CT_EMULE_UDPPORTS: u8 = 0xf9;
/// HELLO tag carrying eMule "misc options #2" (`CT_EMULE_MISCOPTIONS2`), a
/// bitfield. Crucially it holds the crypt-layer flags: bit 7 supports, bit 8
/// requests, bit 9 requires obfuscation. eMule clears these before parsing a
/// HELLO ("a client may not send a particular emule tag any longer"), so
/// omitting the tag made peers record us as *not* supporting obfuscation — they
/// then reconnected to us in plaintext and re-advertised us to the swarm (source
/// exchange) as plain, contradicting the `TAG_ENCRYPTION` we publish in Kad. We
/// set the same capabilities we truly have: obfuscation supported + requested
/// (not required), Kad v9 (as in our Kad traffic), and large-file (>4 GiB, I64
/// opcodes) support. Every other feature bit stays 0.
const CT_EMULE_MISCOPTIONS2: u8 = 0xfe;
/// Value for [`CT_EMULE_MISCOPTIONS2`]. Bit layout mirrors eMule's
/// `SendHelloTypePacket`: `KadVersion` in bits 0-3, `SupportsLargeFiles` bit 4,
/// `SupportsCryptLayer` bit 7, `RequestsCryptLayer` bit 8.
const HELLO_MISC_OPTIONS2: u32 = (KAD_VERSION_HELLO)   // bits 0-3
    | (1 << 4)   // SupportsLargeFiles
    | (1 << 7)   // SupportsCryptLayer
    | (1 << 8); // RequestsCryptLayer (prefer, not require)
/// Kad protocol version we advertise in the HELLO, taken from the same constant
/// our Kad2 traffic uses so the two never drift.
const KAD_VERSION_HELLO: u32 = crate::kad::packet::KAD_VERSION as u32;

// ── Framing ───────────────────────────────────────────────────────────────────

/// Build a framed message on an explicit protocol header byte: `PROTO_ED2K`
/// (0xe3) for standard messages, `PROTO_EMULE` (0xc5) for the extended protocol
/// (e.g. the eMule capability handshake).
fn build_message_proto(proto: u8, opcode: u8, payload: &[u8]) -> Vec<u8> {
    let len = (payload.len() + 1) as u32; // +1 for opcode byte
    let mut msg = Vec::with_capacity(6 + payload.len());
    msg.push(proto);
    msg.extend_from_slice(&len.to_le_bytes());
    msg.push(opcode);
    msg.extend_from_slice(payload);
    msg
}

/// Build the `OP_EMULEINFO`/`OP_EMULEINFOANSWER` payload: our advertised client
/// version, the extended-protocol version, and a tag list announcing the one
/// eMule capability we honour — data compression (`ET_COMPRESSION`) — plus our
/// mod string (`ET_MOD_VERSION` = "Rucio"). The compression tag makes peers send
/// us zlib-packed data blocks (`OP_COMPRESSEDPART`) instead of raw
/// `OP_SENDINGPART`; the mod string identifies us as Rucio (see
/// [`ET_MOD_VERSION`]). Other eMule features (UDP reask, source exchange, …) are
/// deliberately omitted because we do not implement them.
///
/// Tags are ordered by ascending tag id (`ET_COMPRESSION` 0x20 before
/// `ET_MOD_VERSION` 0x55) to avoid any wrong-tag-order heuristics.
fn build_emule_info() -> Vec<u8> {
    let mut p = Vec::new();
    p.push(EMULE_VERSION_SHORT);
    p.push(EMULE_PROTOCOL_VERSION);
    p.extend_from_slice(&2u32.to_le_bytes()); // tag count = 2
    // ET_COMPRESSION = 1, serialised the way eMule's `CTag::WriteTagToFile`
    // writes a named integer tag: type byte, 16-bit name length, 1-byte name
    // id, then the 32-bit LE value.
    p.push(TAGTYPE_UINT32);
    p.extend_from_slice(&1u16.to_le_bytes()); // name length = 1
    p.push(ET_COMPRESSION);
    p.extend_from_slice(&DATA_COMPRESSION_VERSION.to_le_bytes());
    // ET_MOD_VERSION = "Rucio", a named string tag: type byte, 16-bit name
    // length, 1-byte name id, then the 16-bit LE string length and its bytes.
    let mod_bytes = MOD_VERSION.as_bytes();
    p.push(TAGTYPE_STRING);
    p.extend_from_slice(&1u16.to_le_bytes()); // name length = 1
    p.push(ET_MOD_VERSION);
    p.extend_from_slice(&(mod_bytes.len() as u16).to_le_bytes());
    p.extend_from_slice(mod_bytes);
    p
}

/// RC4 stream pair for a connection. eMule uses **two independent** RC4 streams
/// with different keys — one for each direction — so a single shared cipher
/// cannot work. `None` on both fields means a plain (unencrypted) connection.
#[derive(Default)]
struct ObfCiphers {
    /// Encrypts data we send.
    send: Option<Rc4>,
    /// Decrypts data we receive.
    recv: Option<Rc4>,
}

impl ObfCiphers {
    fn is_obfuscated(&self) -> bool {
        self.send.is_some()
    }
}

/// Maximum eMule TCP frame length we will accept. Legitimate frames are small:
/// a data block is at most a ~180 KB requested window, a hashset a few hundred
/// KB. The header carries the length as a peer-supplied `u32` (up to ~4 GiB), so
/// without a cap a malformed/garbage frame — or a malicious peer — makes us
/// `vec![0u8; len]` gigabytes and the process OOM-aborts. 16 MiB is far above any
/// real frame; anything larger closes the connection instead of allocating.
const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;

/// Validate the frame length header and return the payload length (`len - 1`,
/// the opcode byte excluded). Rejects empty and oversized frames so we never
/// allocate an attacker-controlled buffer.
fn frame_payload_len(len: u32) -> io::Result<usize> {
    let len = len as usize;
    if len == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "zero-length frame",
        ));
    }
    if len > MAX_FRAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame length {len} exceeds maximum {MAX_FRAME_LEN}"),
        ));
    }
    Ok(len - 1)
}

/// Read one eMule TCP frame, applying RC4 decryption with the receive key if the
/// connection is obfuscated. Returns `(protocol, opcode, payload)`.
async fn read_frame(
    stream: &mut TcpStream,
    ciphers: &mut ObfCiphers,
) -> io::Result<(u8, u8, Vec<u8>)> {
    let mut hdr = [0u8; 6];
    stream.read_exact(&mut hdr).await?;
    if let Some(rc4) = ciphers.recv.as_mut() {
        rc4.apply(&mut hdr);
    }
    let proto = hdr[0];
    let len = u32::from_le_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]);
    let payload_len = frame_payload_len(len)?;
    let opcode = hdr[5];
    let mut payload = vec![0u8; payload_len];
    if payload_len > 0 {
        stream.read_exact(&mut payload).await?;
        if let Some(rc4) = ciphers.recv.as_mut() {
            rc4.apply(&mut payload);
        }
    }
    Ok((proto, opcode, payload))
}

/// Write a framed eMule message, applying RC4 encryption with the send key if
/// the connection is obfuscated.
async fn write_frame(
    stream: &mut TcpStream,
    ciphers: &mut ObfCiphers,
    opcode: u8,
    payload: &[u8],
) -> io::Result<()> {
    write_frame_proto(stream, ciphers, PROTO_ED2K, opcode, payload).await
}

/// Like [`write_frame`] but on an explicit protocol header byte (for extended-
/// protocol messages such as `OP_EMULEINFOANSWER` on `PROTO_EMULE`).
async fn write_frame_proto(
    stream: &mut TcpStream,
    ciphers: &mut ObfCiphers,
    proto: u8,
    opcode: u8,
    payload: &[u8],
) -> io::Result<()> {
    let mut msg = build_message_proto(proto, opcode, payload);
    if let Some(rc4) = ciphers.send.as_mut() {
        rc4.apply(&mut msg);
    }
    stream.write_all(&msg).await
}

/// Parse an OP_HASHSETANSWER payload (file_hash[16] + count(u16 LE) +
/// part_hash[16]*count). Returns None if malformed or for a different file.
fn parse_hashset_answer(payload: &[u8], file_hash: &[u8]) -> Option<Vec<[u8; 16]>> {
    if payload.len() < 18 {
        debug!(
            "OP_HASHSETANSWER too short ({} bytes); skipping",
            payload.len()
        );
        return None;
    }
    if &payload[..16] != file_hash {
        debug!("OP_HASHSETANSWER for a different file hash; skipping");
        return None;
    }
    let count = u16::from_le_bytes([payload[16], payload[17]]) as usize;
    let expected = 18 + count * 16;
    if payload.len() < expected {
        debug!(
            "OP_HASHSETANSWER truncated: {count} part hashes need {expected} bytes, got {}; skipping",
            payload.len()
        );
        return None;
    }
    let mut parts = Vec::with_capacity(count);
    for i in 0..count {
        let off = 18 + i * 16;
        let mut h = [0u8; 16];
        h.copy_from_slice(&payload[off..off + 16]);
        parts.push(h);
    }
    Some(parts)
}

/// Parse an OP_FILESTATUS payload (file_hash[16] + part_count(u16 LE) +
/// bitfield[ceil(count/8)], LSB-first). Returns the per-part availability
/// (`true` = the peer holds that part).
///
/// A `count` of 0 is eMule's "complete source" marker, and a count that does not
/// match the file's part count is treated the same way: both return `None`, so
/// the caller falls back to assuming every part is available rather than wrongly
/// skipping parts (a false "missing" would strand a slice forever).
fn parse_file_status(payload: &[u8], file_hash: &[u8], num_parts: usize) -> Option<Vec<bool>> {
    if payload.len() < 18 || &payload[..16] != file_hash {
        return None;
    }
    let count = u16::from_le_bytes([payload[16], payload[17]]) as usize;
    // 0 = complete source; a mismatched count is not something we can map onto
    // our parts safely. Either way, treat the source as holding everything.
    if count == 0 || count != num_parts {
        return None;
    }
    let need = 18 + count.div_ceil(8);
    if payload.len() < need {
        debug!(
            "OP_FILESTATUS truncated: {count} parts need {need} bytes, got {}",
            payload.len()
        );
        return None;
    }
    let mut avail = Vec::with_capacity(count);
    for i in 0..count {
        avail.push((payload[18 + i / 8] >> (i % 8)) & 1 == 1);
    }
    Some(avail)
}

// ── HELLO packet ─────────────────────────────────────────────────────────────

/// Build a HELLO / HELLOANSWER payload advertising ourselves.
///
/// `tcp_port` is our listening TCP port; pass 0 if not listening (Low-ID).
///
/// `include_hash_size` is the one structural difference between the two packets:
/// `OP_HELLO` is prefixed with the user-hash length byte (`16`), `OP_HELLOANSWER`
/// is not — eMule's `SendHelloPacket` writes it while `SendHelloAnswer` skips it,
/// and the receivers (`ProcessHelloPacket` vs `ProcessHelloAnswer`) consume it
/// accordingly. Emitting the prefix on a HELLOANSWER shifts every field by one
/// byte, so the peer misparses the answer and abandons the transfer (it never
/// sends the file request) — pass `false` when answering an incoming HELLO.
///
/// We deliberately do NOT carry a `CT_MOD_VERSION` tag here. Our client-version
/// string is unknown at HELLO time (we announce it later in `OP_EMULEINFO`), so
/// eMuleAI's shield sees it as the bare string "eMule"; pairing that with a
/// readable mod string trips its `BAD_MOD_NAME` leecher check (`ClientVer ==
/// "eMule"`). The mod string rides in `OP_EMULEINFO` instead (see
/// [`build_emule_info`]), where our version travels with it.
///
/// `kad_udp_port` is our Kad2 UDP port, advertised in `CT_EMULE_UDPPORTS` so
/// peers see us as a Kad-capable client (see [`CT_EMULE_UDPPORTS`]). Pass 0 only
/// when we genuinely have no Kad endpoint.
fn build_hello(
    our_hash: &[u8; 16],
    tcp_port: u16,
    kad_udp_port: u16,
    nick: &str,
    include_hash_size: bool,
) -> Vec<u8> {
    let mut p = Vec::new();
    if include_hash_size {
        p.push(16u8);
    }
    p.extend_from_slice(our_hash);
    p.extend_from_slice(&0u32.to_le_bytes()); // client ID = 0 (low-ID until server assigns one)
    p.extend_from_slice(&tcp_port.to_le_bytes());

    // Tags. We always advertise CT_EMULE_UDPPORTS (our Kad UDP port) and
    // CT_EMULE_MISCOPTIONS2 (crypt-layer + capability flags), and add CT_NAME
    // when we have a nick to show. Ordered by ascending tag id (CT_NAME 0x01,
    // CT_EMULE_UDPPORTS 0xf9, CT_EMULE_MISCOPTIONS2 0xfe), matching eMule's own
    // HELLO order so no wrong-tag-order heuristic is tripped.
    let nick: String = nick.trim().chars().take(60).collect();
    let tag_count: u32 = 2 + u32::from(!nick.is_empty());
    p.extend_from_slice(&tag_count.to_le_bytes());

    // CT_NAME string tag, universal new-ed2k form:
    //   [TAGTYPE_STRING(0x02) | 0x80 special-name][name=CT_NAME(0x01)][len u16 LE][bytes]
    if !nick.is_empty() {
        let bytes = nick.as_bytes();
        p.push(TAGTYPE_STRING | 0x80);
        p.push(0x01); // CT_NAME
        p.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
        p.extend_from_slice(bytes);
    }

    // CT_EMULE_UDPPORTS integer tag, same special new-ed2k form:
    //   [TAGTYPE_UINT32(0x03) | 0x80 special-name][name=CT_EMULE_UDPPORTS(0xf9)][u32 LE]
    // Value = (kad_udp_port << 16) | emule_client_udp_port. We serve Kad2 on the
    // high half; the low half stays 0 because we do not answer the eMule
    // client-UDP protocol (reask ping / UDP source exchange), so peers fall back
    // to TCP — exactly what they already do today.
    let udp_ports: u32 = u32::from(kad_udp_port) << 16;
    p.push(TAGTYPE_UINT32 | 0x80);
    p.push(CT_EMULE_UDPPORTS);
    p.extend_from_slice(&udp_ports.to_le_bytes());

    // CT_EMULE_MISCOPTIONS2 integer tag, same special new-ed2k form. Advertises
    // obfuscation support so peers keep talking to us encrypted and re-share us
    // as crypt-capable (see CT_EMULE_MISCOPTIONS2).
    p.push(TAGTYPE_UINT32 | 0x80);
    p.push(CT_EMULE_MISCOPTIONS2);
    p.extend_from_slice(&HELLO_MISC_OPTIONS2.to_le_bytes());

    p.extend_from_slice(&0u32.to_le_bytes()); // server IP (unused)
    p.extend_from_slice(&0u16.to_le_bytes()); // server port (unused)
    p
}

/// Best-effort extraction of the remote peer's chosen nickname (`CT_NAME`) from
/// an `OP_HELLO` payload. Panic-free: any short or unknown-typed tag just ends
/// the scan, yielding whatever was found so far (usually `None` → the caller
/// falls back to `ip:port`).
///
/// `OP_HELLO` layout: `hashsize(1) + userhash(16) + clientid(4) + port(2) +
/// tagcount(4) + tags… + serverip(4) + serverport(2)`. Each tag is a type byte
/// (high bit ⇒ one-byte "special" name, else a u16-length name string) followed
/// by a value sized by the (low-7-bit) type. `CT_NAME` is a string tag; eMule
/// orders tags by ascending id, so it comes before the capability tags we can't
/// skip, which is why the common case parses cleanly.
fn parse_hello_nick(payload: &[u8]) -> Option<String> {
    let mut pos = 1 + 16 + 4 + 2; // skip hashsize + userhash + clientid + port
    let tag_count = u32::from_le_bytes(payload.get(pos..pos + 4)?.try_into().ok()?);
    pos += 4;
    for _ in 0..tag_count.min(64) {
        let type_byte = *payload.get(pos)?;
        pos += 1;
        // Tag name: special (high bit) → 1 byte; otherwise u16 len + name bytes.
        let name_first = if type_byte & 0x80 != 0 {
            let b = *payload.get(pos)?;
            pos += 1;
            b
        } else {
            let l = u16::from_le_bytes(payload.get(pos..pos + 2)?.try_into().ok()?) as usize;
            let b = *payload.get(pos + 2)?;
            pos += 2 + l;
            b
        };
        let is_name = name_first == CT_NAME;
        match type_byte & 0x7f {
            // TAGTYPE_STRING: u16 len + bytes.
            0x02 => {
                let l = u16::from_le_bytes(payload.get(pos..pos + 2)?.try_into().ok()?) as usize;
                pos += 2;
                let bytes = payload.get(pos..pos + l)?;
                pos += l;
                if is_name {
                    return clean_nick(&String::from_utf8_lossy(bytes));
                }
            }
            // TAGTYPE_STR1..STR16: inline string of length (type - 0x10).
            ty @ 0x11..=0x20 => {
                let l = (ty - 0x10) as usize;
                let bytes = payload.get(pos..pos + l)?;
                pos += l;
                if is_name {
                    return clean_nick(&String::from_utf8_lossy(bytes));
                }
            }
            0x01 => pos += 16,                              // TAGTYPE_HASH16
            0x03 | 0x04 => pos += 4,                        // TAGTYPE_UINT32 / FLOAT32
            0x08 => pos += 2,                               // TAGTYPE_UINT16
            0x09 => pos += 1,                               // TAGTYPE_UINT8
            0x0b => pos += 8,                               // TAGTYPE_UINT64
            0x0a => pos += 1 + *payload.get(pos)? as usize, // TAGTYPE_BSOB: size + bytes
            _ => return None,                               // unknown type: can't size it, give up
        }
    }
    None
}

/// Trim a peer-supplied nick, drop control characters, cap at 60 chars, and
/// return `None` when nothing printable is left.
fn clean_nick(raw: &str) -> Option<String> {
    let nick: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(60)
        .collect();
    (!nick.is_empty()).then_some(nick)
}

// ── Obfuscation helpers ───────────────────────────────────────────────────────

/// Derive an RC4 key for an obfuscated TCP connection:
/// `MD5(peer_hash[16] || magic || rand[4])`. The `magic` byte
/// ([`MAGIC_REQUESTER`]/[`MAGIC_SERVER`]) yields a distinct key per direction.
fn tcp_obf_rc4_key(peer_hash: &[u8; 16], magic: u8, rand: &[u8; 4]) -> [u8; 16] {
    let mut h = Md5::new();
    h.update(peer_hash);
    h.update([magic]);
    h.update(rand);
    h.finalize().into()
}

/// Pick a plaintext handshake marker byte that is not a protocol header byte
/// (eMule's `GetSemiRandomNotProtocolMarker`): the receiver uses the first byte
/// to tell an obfuscated stream from a plain one.
fn obf_marker_byte() -> u8 {
    let [b, ..] = random_tcp_key();
    match b {
        // OP_EDONKEYPROT / OP_PACKEDPROT / OP_EMULEPROT — would read as plain.
        0xe3 | 0xd4 | 0xc5 => 0x01,
        other => other,
    }
}

/// Generate 4 pseudo-random bytes for the obfuscation key exchange.
fn random_tcp_key() -> [u8; 4] {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    use std::time::{SystemTime, UNIX_EPOCH};
    let mut h = DefaultHasher::new();
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .hash(&mut h);
    std::process::id().hash(&mut h);
    let v = h.finish();
    [v as u8, (v >> 8) as u8, (v >> 16) as u8, (v >> 24) as u8]
}

// ── Error sentinel ────────────────────────────────────────────────────────────

/// Returned by `connect_plain` when the peer closes the connection before
/// sending HELLOANSWER — the typical sign that it requires TCP obfuscation.
#[derive(Debug)]
struct PeerClosedBeforeHello;

impl std::fmt::Display for PeerClosedBeforeHello {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("peer closed connection before HELLOANSWER (may require TCP obfuscation)")
    }
}

impl std::error::Error for PeerClosedBeforeHello {}

/// Returned by [`Session::download_range`] when a peer sustains a transfer rate
/// below the configured minimum for a full check window. The caller can drop
/// this source in favour of another — but only when other sources remain in the
/// pool, since a slow source is still better than none.
#[derive(Debug)]
pub struct SlowPeer {
    /// Observed rate over the offending window, in bytes per second.
    pub rate_bytes_per_sec: u64,
}

impl std::fmt::Display for SlowPeer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "peer too slow ({} B/s sustained below the minimum)",
            self.rate_bytes_per_sec
        )
    }
}

impl std::error::Error for SlowPeer {}

/// Returned by [`Session::download_range`] when the caller's `superseded`
/// predicate reports that another worker has already completed this slice
/// (endgame). It stops at a clean message boundary, so the session stays
/// reusable for the next slice. Not a failure — the caller simply discards this
/// (redundant) copy.
#[derive(Debug)]
pub struct Superseded;

impl std::fmt::Display for Superseded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "slice already completed by another source")
    }
}

impl std::error::Error for Superseded {}

/// Returned by `download_range` when a downloaded part's MD4 does not match the
/// expected hash from the ed2k hashset — the data is corrupt (or the peer is
/// malicious). The caller should re-fetch the part from a different source and
/// drop this one.
#[derive(Debug)]
pub struct ChunkHashMismatch {
    pub part_index: usize,
}

impl std::fmt::Display for ChunkHashMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "part {} failed MD4 verification against the ed2k hashset",
            self.part_index
        )
    }
}

impl std::error::Error for ChunkHashMismatch {}

// ── Download options ──────────────────────────────────────────────────────────

/// Options for [`download_file`] and [`Session::connect`].
#[derive(Debug, Clone)]
pub struct DownloadOptions {
    /// Total timeout for the entire download.
    pub timeout: Duration,
    /// Timeout per individual network operation.
    pub op_timeout: Duration,
    /// Maximum number of queue-rank waits before giving up.
    pub max_queue_waits: usize,
    /// File size (needed for REQUESTPARTS range calculation).
    pub file_size: u64,
    /// Expected ed2k hash for per-part verification.
    pub hash: Ed2kHash,
    /// Byte offset to resume from (used only by [`download_file`]).
    /// When using [`Session`] directly, pass the range to [`Session::download_range`].
    pub start_offset: u64,
    /// Peer's KadID / UserHash (16 bytes).  When `Some`, a plain TCP connection
    /// that is rejected before HELLOANSWER will be automatically retried with
    /// RC4 obfuscation.
    pub peer_hash: Option<[u8; 16]>,
    /// Our listening TCP port to advertise in HELLO packets.
    /// Set to 0 if not listening (Low-ID mode).
    pub our_tcp_port: u16,
    /// Our Kad2 UDP port, advertised in `CT_EMULE_UDPPORTS` so peers see us as a
    /// Kad-capable client. `0` only when we have no Kad endpoint at all.
    pub our_kad_udp_port: u16,
    /// Our persistent eMule user hash (credit identity) to advertise in HELLO.
    pub our_user_hash: [u8; 16],
    /// Our nickname (CT_NAME) to advertise in HELLO. Empty = no name tag.
    pub our_nick: String,
    /// Minimum sustained transfer rate (bytes/sec) below which a source is
    /// abandoned mid-slice via [`SlowPeer`]. `0` disables the check.
    pub min_speed_bytes_per_sec: u64,
    /// Download id this session belongs to, used only to tag log lines (e.g.
    /// the end-of-session transfer summary) so they correlate with the daemon's
    /// per-download logs. `0` when not driven by the daemon.
    pub download_id: i64,
}

impl Default for DownloadOptions {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(3600),
            op_timeout: Duration::from_secs(30),
            max_queue_waits: 10,
            file_size: 0,
            hash: Ed2kHash::from_bytes([0u8; 16]),
            start_offset: 0,
            peer_hash: None,
            our_tcp_port: 0,
            our_kad_udp_port: 0,
            our_user_hash: [0u8; 16],
            our_nick: String::new(),
            min_speed_bytes_per_sec: 0,
            download_id: 0,
        }
    }
}

// ── Progress events ───────────────────────────────────────────────────────────

/// A progress event emitted during download.
#[derive(Debug)]
pub enum DownloadEvent {
    Connected,
    /// We just sent `OP_STARTUPLOAD_REQ` to the peer — an actual reask that
    /// starts eMule's `MIN_REQUESTTIME` anti-leecher window. The caller uses this
    /// to apply the reask cooldown (not the shorter cold-connect backoff) when the
    /// attempt then fails, so a re-knock never lands inside that window.
    RequestSent,
    Queued {
        rank: u32,
    },
    Started,
    Progress {
        bytes_received: u64,
        total: u64,
    },
    ChunkVerified {
        part_index: usize,
    },
    ChunkFailed {
        part_index: usize,
    },
    /// The peer returned the per-part MD4 hashset during the handshake (before
    /// the upload slot). Carries the parsed part hashes; the caller verifies
    /// them against the ed2k root before trusting them.
    Hashset(Vec<[u8; 16]>),
    /// The peer answered `OP_FILENOTFOUND`: it definitively does not have this
    /// file. The caller uses this to drop the source for a while (a dead-source
    /// list) instead of re-dialing it every search round.
    FileNotFound,
    Done,
}

// ── Session ───────────────────────────────────────────────────────────────────

/// An active eMule download session with a single peer.
///
/// Establishes the TCP connection and completes the full eMule handshake
/// (HELLO → FILEREQUEST → STARTUPLOAD_REQ → ACCEPTUPLOAD_REQ).  After
/// construction, call [`Session::download_range`] one or more times to
/// retrieve specific byte ranges from the peer.
pub struct Session {
    /// Peer address, kept for contextual logging.
    peer: SocketAddrV4,
    /// Download id this session serves, for log correlation only.
    download_id: i64,
    stream: TcpStream,
    op_timeout: Duration,
    hash: Ed2kHash,
    file_size: u64,
    /// RC4 stream pair (send/recv) for obfuscated connections; both `None` for
    /// plain connections.
    ciphers: ObfCiphers,
    /// Minimum sustained rate (bytes/sec); `0` disables the slow-peer check.
    min_speed_bytes_per_sec: u64,
    /// File bytes received uncompressed (OP_SENDINGPART); these travel 1:1 on
    /// the wire. Counted for the end-of-session compression summary.
    plain_bytes: u64,
    /// File bytes received via OP_COMPRESSEDPART, measured after decompression.
    compressed_file_bytes: u64,
    /// Wire bytes those compressed blocks actually occupied (sum of each block's
    /// `packed_size`). `compressed_file_bytes - compressed_wire_bytes` is the
    /// bandwidth compression saved us.
    compressed_wire_bytes: u64,
    /// Per-part availability learned from the peer's `OP_FILESTATUS`. `None` when
    /// the peer is a complete source (or never sent a status), meaning it holds
    /// every part; `Some(v)` marks a partial source where `v[i]` is whether it
    /// holds part `i`. The caller only requests parts the peer actually has.
    part_status: Option<Vec<bool>>,
}

impl Session {
    /// Log a one-line compression summary for the file just transferred, so the
    /// real benefit of data compression is visible: how much of the file arrived
    /// packed and how many wire bytes that saved. Skipped when no file data moved
    /// (queued or handshake-only). Called both from `Drop` (last file of the
    /// connection) and from `request_file` (before switching to the next file on
    /// a reused connection), so each file gets its own summary line.
    fn log_transfer_summary(&self) {
        let file_bytes = self.plain_bytes + self.compressed_file_bytes;
        if file_bytes == 0 {
            return;
        }
        let wire_bytes = self.plain_bytes + self.compressed_wire_bytes;
        let saved = file_bytes.saturating_sub(wire_bytes);
        let to_mib = |b: u64| b as f64 / (1024.0 * 1024.0);
        let compressed_pct = self.compressed_file_bytes as f64 / file_bytes as f64 * 100.0;
        let saved_pct = saved as f64 / file_bytes as f64 * 100.0;
        info!(
            dl = self.download_id,
            peer = %self.peer,
            "eMule transfer summary: {:.1} MiB received, {:.0}% compressed, {:.1} MiB saved on the wire ({:.1}%)",
            to_mib(file_bytes),
            compressed_pct,
            to_mib(saved),
            saved_pct,
        );
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.log_transfer_summary();
    }
}

impl Session {
    /// Connect to `peer` and perform the full eMule handshake.
    ///
    /// Tries a plain TCP connection first.  If the peer closes the connection
    /// before sending HELLOANSWER (which indicates it requires obfuscation) and
    /// `opts.peer_hash` is `Some`, transparently retries using RC4 obfuscation.
    ///
    /// Emits [`DownloadEvent::Connected`], [`DownloadEvent::Queued`] (0 or
    /// more times), and [`DownloadEvent::Started`] via `on_event`.
    pub async fn connect<F>(
        peer: SocketAddrV4,
        opts: &DownloadOptions,
        on_event: &mut F,
    ) -> Result<Self>
    where
        F: FnMut(DownloadEvent),
    {
        match Self::connect_plain(peer, opts, on_event).await {
            Ok(session) => Ok(session),
            Err(e) if e.is::<PeerClosedBeforeHello>() && opts.peer_hash.is_some() => {
                // Plain connection was rejected — retry with RC4 obfuscation.
                debug!(
                    %peer,
                    "Plain TCP rejected — retrying with RC4 obfuscation"
                );
                let r = Self::connect_obfuscated(peer, opts, on_event).await;
                if let Err(ref e) = r {
                    debug!(%peer, error = %e, "Obfuscated retry failed");
                }
                r
            }
            Err(e) => Err(e),
        }
    }

    /// Whether this session negotiated RC4 obfuscation (vs a plain stream).
    pub fn is_obfuscated(&self) -> bool {
        self.ciphers.is_obfuscated()
    }

    /// Whether the peer holds ED2K part `idx`. A source that sent no partial file
    /// status (a complete source, or a client that does not report one) is
    /// assumed to hold every part, so this returns `true` for it.
    pub fn has_part(&self, idx: usize) -> bool {
        match &self.part_status {
            None => true,
            Some(v) => v.get(idx).copied().unwrap_or(false),
        }
    }

    /// `(available, total)` parts when the peer reported a *partial* status;
    /// `None` for a complete source. For logging which sources are partial.
    pub fn part_availability(&self) -> Option<(usize, usize)> {
        self.part_status
            .as_ref()
            .map(|v| (v.iter().filter(|&&b| b).count(), v.len()))
    }

    /// Attempt a plain (unencrypted) TCP connection and handshake.
    async fn connect_plain<F>(
        peer: SocketAddrV4,
        opts: &DownloadOptions,
        on_event: &mut F,
    ) -> Result<Self>
    where
        F: FnMut(DownloadEvent),
    {
        let our_hash = opts.our_user_hash;
        let mut ciphers = ObfCiphers::default();

        let mut stream = timeout(opts.op_timeout, TcpStream::connect(peer))
            .await
            .context("connect timeout")?
            .context("connect to peer")?;
        on_event(DownloadEvent::Connected);

        Self::connection_handshake(peer, &mut stream, &mut ciphers, opts, &our_hash).await?;
        let mut session = Self {
            peer,
            download_id: opts.download_id,
            stream,
            op_timeout: opts.op_timeout,
            hash: opts.hash,
            file_size: opts.file_size,
            ciphers,
            min_speed_bytes_per_sec: opts.min_speed_bytes_per_sec,
            plain_bytes: 0,
            compressed_file_bytes: 0,
            compressed_wire_bytes: 0,
            part_status: None,
        };
        session
            .request_file(opts.hash, opts.file_size, opts.max_queue_waits, on_event)
            .await?;
        Ok(session)
    }

    /// Attempt an RC4-obfuscated TCP connection and handshake.
    async fn connect_obfuscated<F>(
        peer: SocketAddrV4,
        opts: &DownloadOptions,
        on_event: &mut F,
    ) -> Result<Self>
    where
        F: FnMut(DownloadEvent),
    {
        let peer_hash = opts.peer_hash.as_ref().unwrap();
        let our_hash = opts.our_user_hash;

        let mut stream = timeout(opts.op_timeout, TcpStream::connect(peer))
            .await
            .context("connect timeout (obfuscated)")?
            .context("connect to peer (obfuscated)")?;
        on_event(DownloadEvent::Connected);

        // Derive the two RC4 streams from the same random key (eMule mixes a
        // different magic byte per direction).
        let rand = random_tcp_key();
        let mut send = Rc4::new(&tcp_obf_rc4_key(peer_hash, MAGIC_REQUESTER, &rand));
        let mut recv = Rc4::new(&tcp_obf_rc4_key(peer_hash, MAGIC_SERVER, &rand));
        // eMule's RC4CreateKey discards the first 1024 keystream bytes for TCP
        // (the UDP/Kad path skips this). Without it the keystream is misaligned
        // and the peer rejects our sync magic.
        send.discard(1024);
        recv.discard(1024);

        // Negotiation request:
        //   marker[1] + rand[4]            (plaintext)
        //   RC4send( SYNC[4] + method[1] + method[1] + pad_len[1] )
        let mut header = Vec::with_capacity(12);
        header.push(obf_marker_byte());
        header.extend_from_slice(&rand);
        let mut enc = Vec::with_capacity(7);
        enc.extend_from_slice(&MAGICVALUE_SYNC.to_le_bytes());
        enc.push(ENM_OBFUSCATION); // supported method
        enc.push(ENM_OBFUSCATION); // preferred method
        enc.push(0); // no padding
        send.apply(&mut enc);
        header.extend_from_slice(&enc);
        stream
            .write_all(&header)
            .await
            .context("send obfuscation negotiation")?;

        let mut ciphers = ObfCiphers {
            send: Some(send),
            recv: Some(recv),
        };

        // Read and validate the peer's negotiation response (encrypted with its
        // send key = our recv key): SYNC[4] + method[1] + pad_len[1] + padding.
        Self::read_obf_response(&mut stream, &mut ciphers, opts.op_timeout).await?;

        Self::connection_handshake(peer, &mut stream, &mut ciphers, opts, &our_hash).await?;
        let mut session = Self {
            peer,
            download_id: opts.download_id,
            stream,
            op_timeout: opts.op_timeout,
            hash: opts.hash,
            file_size: opts.file_size,
            ciphers,
            min_speed_bytes_per_sec: opts.min_speed_bytes_per_sec,
            plain_bytes: 0,
            compressed_file_bytes: 0,
            compressed_wire_bytes: 0,
            part_status: None,
        };
        session
            .request_file(opts.hash, opts.file_size, opts.max_queue_waits, on_event)
            .await?;
        Ok(session)
    }

    /// Read the peer's obfuscation-negotiation response and verify the sync magic
    /// value, advancing the receive RC4 stream. Fails (so the source is dropped)
    /// if the magic does not match — the sign of a wrong key / non-obfuscated peer.
    async fn read_obf_response(
        stream: &mut TcpStream,
        ciphers: &mut ObfCiphers,
        op_timeout: Duration,
    ) -> Result<()> {
        let recv = ciphers
            .recv
            .as_mut()
            .expect("obfuscated session has recv key");
        // SYNC(4) + method(1) + pad_len(1)
        let mut head = [0u8; 6];
        timeout(op_timeout, stream.read_exact(&mut head))
            .await
            .context("obfuscation response timeout")?
            .context("read obfuscation response")?;
        recv.apply(&mut head);
        let magic = u32::from_le_bytes([head[0], head[1], head[2], head[3]]);
        if magic != MAGICVALUE_SYNC {
            bail!("obfuscation handshake failed: bad sync magic 0x{magic:08x}");
        }
        let pad_len = head[5] as usize;
        if pad_len > 0 {
            let mut pad = vec![0u8; pad_len];
            timeout(op_timeout, stream.read_exact(&mut pad))
                .await
                .context("obfuscation padding timeout")?
                .context("read obfuscation padding")?;
            recv.apply(&mut pad); // discarded, but keeps the keystream aligned
        }
        Ok(())
    }

    /// Per-connection half of the handshake: HELLO → EMULEINFO. Runs once per TCP
    /// stream, before any file is requested, and is independent of which file we
    /// go on to download — so a connection can later serve several files (A4AF).
    ///
    /// Returns a `PeerClosedBeforeHello` sentinel if the peer closes before
    /// HELLOANSWER (the signal that drives the plain→obfuscation retry in
    /// [`Session::connect`]); that error is raised here, before any file request,
    /// so the fallback still works.
    async fn connection_handshake(
        peer: SocketAddrV4,
        stream: &mut TcpStream,
        ciphers: &mut ObfCiphers,
        opts: &DownloadOptions,
        our_hash: &[u8; 16],
    ) -> Result<()> {
        // ── HELLO ────────────────────────────────────────────────────────────
        let hello_payload = build_hello(
            our_hash,
            opts.our_tcp_port,
            opts.our_kad_udp_port,
            &opts.our_nick,
            true,
        );
        write_frame(stream, ciphers, OP_HELLO, &hello_payload)
            .await
            .context("send HELLO")?;

        loop {
            let frame = timeout(opts.op_timeout, read_frame(stream, ciphers)).await;
            let (_proto, opcode, _payload) = match frame {
                Err(_timeout) => return Err(anyhow::Error::new(PeerClosedBeforeHello)),
                Ok(Err(e))
                    if e.kind() == io::ErrorKind::ConnectionReset
                        || e.kind() == io::ErrorKind::UnexpectedEof =>
                {
                    return Err(anyhow::Error::new(PeerClosedBeforeHello));
                }
                Ok(Err(e)) => return Err(anyhow::Error::new(e).context("read HELLOANSWER")),
                Ok(Ok(frame)) => frame,
            };
            if opcode == OP_HELLOANSWER {
                // First decrypted frame back: proves the transport works. For the
                // obfuscated path this confirms the RC4 key is correct, even if
                // the peer later queues us instead of granting a slot.
                debug!(
                    %peer,
                    obfuscated = ciphers.is_obfuscated(),
                    "eMule transport handshake OK (HELLOANSWER received)"
                );
                break;
            }
            debug!(%peer, "skipping opcode 0x{opcode:02x} during hello handshake");
        }

        // ── EMULEINFO ─────────────────────────────────────────────────────────
        // Announce our eMule capabilities (data compression) so the peer sends
        // us zlib-packed blocks (OP_COMPRESSEDPART) instead of raw data. eMule
        // sends this right after the HELLO exchange. We don't wait for the
        // peer's OP_EMULEINFOANSWER: the request loops below skip any opcode
        // that isn't the one they expect, so the answer is consumed harmlessly.
        write_frame_proto(
            stream,
            ciphers,
            PROTO_EMULE,
            OP_EMULEINFO,
            &build_emule_info(),
        )
        .await
        .context("send OP_EMULEINFO")?;

        Ok(())
    }

    /// Request a (new) file on this already-open, already-HELLO'd connection:
    /// FILEREQUEST (+ SETREQFILEID) → FILEREQUEST_ANSWER/FILESTATUS → (multi-part)
    /// HASHSETREQUEST → STARTUPLOAD_REQ. Resets all per-file state so the session
    /// cleanly serves the new file, and flushes the previous file's compression
    /// summary first. Used both on initial connect and when switching files on a
    /// reused connection (see [`Session::switch_file`]).
    async fn request_file<F>(
        &mut self,
        hash: Ed2kHash,
        file_size: u64,
        max_queue_waits: usize,
        on_event: &mut F,
    ) -> Result<()>
    where
        F: FnMut(DownloadEvent),
    {
        // Flush the previous file's summary (no-op on a fresh connect), then
        // reset every per-file field so nothing from the prior file bleeds in.
        self.log_transfer_summary();
        self.hash = hash;
        self.file_size = file_size;
        self.part_status = None;
        self.plain_bytes = 0;
        self.compressed_file_bytes = 0;
        self.compressed_wire_bytes = 0;

        let op_timeout = self.op_timeout;

        // ── FILEREQUEST (+ SETREQFILEID) ──────────────────────────────────────
        // Ask for the file (a name answer confirms the peer shares it) and, for
        // multi-part files, also for its part-availability status. eMule batches
        // these, answering 0x59 (name) then 0x50 (status); the status is captured
        // in whichever read loop sees it (here or the hashset loop below).
        const ED2K_PART_SIZE: u64 = 9_728_000;
        let multi_part = file_size > ED2K_PART_SIZE;
        let num_parts = file_size.div_ceil(ED2K_PART_SIZE) as usize;

        write_frame(
            &mut self.stream,
            &mut self.ciphers,
            OP_FILEREQUEST,
            hash.as_bytes(),
        )
        .await
        .context("send FILEREQUEST")?;
        if multi_part {
            write_frame(
                &mut self.stream,
                &mut self.ciphers,
                OP_SETREQFILEID,
                hash.as_bytes(),
            )
            .await
            .context("send OP_SETREQFILEID")?;
        }

        loop {
            let (_proto, opcode, payload) =
                timeout(op_timeout, read_frame(&mut self.stream, &mut self.ciphers))
                    .await
                    .context("FILEREQUEST_ANSWER timeout")?
                    .context("read FILEREQUEST_ANSWER")?;
            match opcode {
                OP_FILEREQUEST_ANSWER => break,
                OP_FILENOTFOUND => {
                    on_event(DownloadEvent::FileNotFound);
                    bail!("peer does not have the file");
                }
                OP_FILESTATUS => {
                    self.part_status = parse_file_status(&payload, hash.as_bytes(), num_parts)
                }
                _ => debug!("skipping opcode 0x{opcode:02x} during file request"),
            }
        }

        // ── HASHSET ──────────────────────────────────────────────────────────
        // eMule requests the MD4 hashset here — after the file-request answer,
        // before STARTUPLOADREQ — and the peer serves it without an upload slot.
        // Emitting it as an event means we capture it even from peers that go on
        // to queue us. Single-part files have no hashset (ed2k hash == part).
        // The OP_FILESTATUS answer to our SETREQFILEID arrives in this window too
        // (before the hashset answer, since we asked for it first), so grab it here.
        if multi_part {
            write_frame(
                &mut self.stream,
                &mut self.ciphers,
                OP_HASHSETREQUEST,
                hash.as_bytes(),
            )
            .await
            .context("send OP_HASHSETREQUEST")?;
            for _ in 0..16 {
                let (_p, opcode, payload) = match timeout(
                    op_timeout,
                    read_frame(&mut self.stream, &mut self.ciphers),
                )
                .await
                {
                    Ok(Ok(f)) => f,
                    // Timeout or read error: don't fail the handshake — the peer
                    // is still a usable source once another supplies the hashset.
                    _ => break,
                };
                match opcode {
                    OP_HASHSETANSWER => {
                        if let Some(parts) = parse_hashset_answer(&payload, hash.as_bytes()) {
                            on_event(DownloadEvent::Hashset(parts));
                        }
                        break;
                    }
                    OP_FILESTATUS if self.part_status.is_none() => {
                        self.part_status = parse_file_status(&payload, hash.as_bytes(), num_parts);
                    }
                    // skip unrelated interleaved opcode and keep scanning
                    _ => {}
                }
            }
        }

        // ── STARTUPLOAD_REQ ──────────────────────────────────────────────────
        wait_for_upload_slot(
            &mut self.stream,
            &mut self.ciphers,
            op_timeout,
            &hash,
            max_queue_waits,
            on_event,
        )
        .await?;

        Ok(())
    }

    /// Reuse this **warm** connection for a different file without tearing down
    /// the TCP connection (no new HELLO). Because the connection — and the peer's
    /// upload slot / queue position — is preserved, eMule treats this as A4AF
    /// ("asked for another file"): an already-downloading client that requests
    /// another file is granted `OP_ACCEPTUPLOADREQ` immediately, and the new
    /// file's reask timer starts fresh — so this is **not** a reask and carries no
    /// ban risk. Precondition: the connection must still hold the slot (only a
    /// slot-granted session is ever kept warm), which the pool guarantees by
    /// handing it over synchronously before the slot lapses.
    pub async fn switch_file<F>(
        &mut self,
        hash: Ed2kHash,
        file_size: u64,
        max_queue_waits: usize,
        on_event: &mut F,
    ) -> Result<()>
    where
        F: FnMut(DownloadEvent),
    {
        self.request_file(hash, file_size, max_queue_waits, on_event)
            .await
    }

    /// Ask the peer for the file's ed2k hashset (OP_HASHSETREQUEST) and return the
    /// per-part MD4 hashes parsed from OP_HASHSETANSWER. Used by the downloader to
    /// verify each part. Errors on timeout / malformed reply.
    pub async fn request_hashset(&mut self) -> Result<Vec<[u8; 16]>> {
        write_frame(
            &mut self.stream,
            &mut self.ciphers,
            OP_HASHSETREQUEST,
            self.hash.as_bytes(),
        )
        .await
        .context("send OP_HASHSETREQUEST")?;

        // Read frames until the hashset answer arrives, skipping any unrelated
        // opcode the peer interleaves. A peer can emit a fair amount of chatter
        // after granting an upload slot (FILESTATUS, queue ranking, …) before
        // the hashset, so the budget is generous; it only guards against a peer
        // that never answers, in which case the caller just moves on.
        for _ in 0..32 {
            let (_proto, opcode, payload) = timeout(
                self.op_timeout,
                read_frame(&mut self.stream, &mut self.ciphers),
            )
            .await
            .context("OP_HASHSETANSWER timeout")?
            .context("read OP_HASHSETANSWER")?;
            if opcode != OP_HASHSETANSWER {
                debug!("skipping opcode 0x{opcode:02x} while waiting for hashset");
                continue;
            }
            // A malformed or wrong-file answer must not abort the whole
            // exchange: the real hashset may still arrive in a later frame, so
            // we skip the bad one and keep scanning.
            if let Some(parts) = parse_hashset_answer(&payload, self.hash.as_bytes()) {
                return Ok(parts);
            }
        }
        bail!("peer did not return a hashset")
    }

    /// Download bytes `[start, end)` from the peer, writing to `out_writer`.
    ///
    /// Each received block is written at its absolute file offset via
    /// `seek` + `write_all`, so peers serving blocks out of order cannot
    /// corrupt the file or the assembled part used for MD4 verification.
    /// Returns the final `bytes_received` value.
    ///
    /// When `expected_part_hash` is `Some`, the MD4 of the assembled part is
    /// checked against it once the part completes; a mismatch emits
    /// [`DownloadEvent::ChunkFailed`] and fails with [`ChunkHashMismatch`] so the
    /// caller can drop this (corrupt/malicious) source and re-fetch elsewhere.
    /// On a match it emits [`DownloadEvent::ChunkVerified`]. With `None` no
    /// verification is performed (the part is accepted as-is).
    ///
    /// Emits [`DownloadEvent::Progress`] and [`DownloadEvent::ChunkVerified`]
    /// (or [`DownloadEvent::ChunkFailed`]) via `on_event`.
    ///
    /// `superseded` is polled at each request-window boundary (a point where the
    /// stream is drained, so the session stays reusable): when it returns `true`
    /// — another worker has already completed this slice in endgame — the
    /// download stops cleanly with [`Superseded`] instead of fetching more. Pass
    /// `|| false` for a plain single-slice download.
    pub async fn download_range<W, F, S>(
        &mut self,
        start: u64,
        end: u64,
        expected_part_hash: Option<[u8; 16]>,
        out_writer: &mut W,
        on_event: &mut F,
        superseded: S,
    ) -> Result<u64>
    where
        W: tokio::io::AsyncWrite + tokio::io::AsyncSeek + Unpin,
        F: FnMut(DownloadEvent),
        S: Fn() -> bool,
    {
        const PART_WINDOW: u64 = 180 * 1024;
        // How many times we re-enter the queue after the peer withdraws our slot
        // (OP_OUTOFPARTREQS) before giving up on this connection. Unlike the
        // initial handshake's short "knock and move on" budget, a peer that has
        // already granted us once is worth waiting for: staying queued (silently —
        // the uploader re-queues and re-ranks us on its own) lets our score climb
        // until we win a contested slot, without ever re-asking. Each cycle is a
        // patient wait bounded by `wait_requeued_slot`'s MAX_WAIT, so a bumped
        // connection lingers a few minutes before we reconnect from scratch.
        const MAX_REQUEUE_WAITS: usize = 8;
        // Files over 4 GiB need 64-bit-offset request/data opcodes; the 32-bit
        // fields would overflow past 4 GiB (the download would stall there).
        let large_file = self.file_size > u32::MAX as u64;

        // High-water mark of the largest `range_end` seen (clamped to `end`).
        // Peers may serve blocks out of order, so this is *not* a count of the
        // bytes assembled — it only drives the (approximate) progress reporting
        // and the windowed request pacing (`batch_end`).
        let mut bytes_received = start;
        // Total bytes actually placed inside `[start, end)`. This is the
        // authoritative completion signal: the range is done once it reaches
        // `end - start`, regardless of arrival order.
        let mut total_filled: u64 = 0;
        // Current part `[current_part_start, part_end)`; `part_buf` is sized to
        // the part length and blocks are placed by their offset within it so the
        // MD4 is computed over correctly ordered bytes. `part_filled` counts the
        // bytes placed in the current part.
        let mut current_part_start = start;
        let mut part_end = (current_part_start + CHUNK_SIZE as u64).min(end);
        let mut part_len = (part_end - current_part_start) as usize;
        let mut part_buf: Vec<u8> = vec![0u8; part_len];
        let mut part_filled: u64 = 0;
        let mut batch_end = (start + 3 * PART_WINDOW).min(end);

        // Reassembles fragmented OP_PACKEDPART blocks (see `PackedReassembler`).
        let mut packed = PackedReassembler::default();

        // Slow-peer detection. After an initial grace period (TCP slow-start /
        // upload-slot warm-up), measure the rate over fixed windows; if a full
        // window stays below `min_speed_bytes_per_sec`, abandon the source via
        // `SlowPeer` so the caller can try another. `0` disables the check.
        const SLOW_GRACE: Duration = Duration::from_secs(20);
        const SLOW_WINDOW: Duration = Duration::from_secs(15);
        let slice_started_at = Instant::now();
        let mut window_started_at = slice_started_at;
        let mut window_start_bytes = bytes_received;

        send_request_parts(
            &mut self.stream,
            &mut self.ciphers,
            self.hash.as_bytes(),
            start,
            end,
            PART_WINDOW,
            large_file,
        )
        .await?;

        // Times the peer has withdrawn our slot mid-slice (OP_OUTOFPARTREQS).
        // Scoped to this slice: enough consecutive bumps without a byte of
        // progress means we abandon the connection and let the caller retry.
        let mut requeues = 0usize;

        loop {
            if total_filled >= end - start {
                break;
            }

            // Drop the source if it is sustaining too low a rate (only once past
            // the grace period and after a full window has elapsed).
            if self.min_speed_bytes_per_sec > 0 {
                let now = Instant::now();
                if now.duration_since(slice_started_at) >= SLOW_GRACE
                    && now.duration_since(window_started_at) >= SLOW_WINDOW
                {
                    let elapsed = now.duration_since(window_started_at).as_secs_f64();
                    let moved = bytes_received - window_start_bytes;
                    let rate = (moved as f64 / elapsed) as u64;
                    if rate < self.min_speed_bytes_per_sec {
                        return Err(anyhow::Error::new(SlowPeer {
                            rate_bytes_per_sec: rate,
                        }));
                    }
                    window_started_at = now;
                    window_start_bytes = bytes_received;
                }
            }
            let (_proto, opcode, payload) = timeout(
                self.op_timeout,
                read_frame(&mut self.stream, &mut self.ciphers),
            )
            .await
            .context("data receive timeout")?
            .context("read data frame")?;

            match opcode {
                OP_SENDINGPART | OP_SENDINGPART_I64 => {
                    // 32-bit: hash[16] + start[4] + end[4] + data (header 24).
                    // 64-bit: hash[16] + start[8] + end[8] + data (header 32).
                    let i64 = opcode == OP_SENDINGPART_I64;
                    let hdr = if i64 { 32 } else { 24 };
                    if payload.len() < hdr {
                        warn!("malformed SENDINGPART (too short: {} bytes)", payload.len());
                        continue;
                    }
                    let (range_start, range_end) = if i64 {
                        (
                            u64::from_le_bytes(payload[16..24].try_into().unwrap()),
                            u64::from_le_bytes(payload[24..32].try_into().unwrap()),
                        )
                    } else {
                        (
                            u32::from_le_bytes(payload[16..20].try_into().unwrap()) as u64,
                            u32::from_le_bytes(payload[20..24].try_into().unwrap()) as u64,
                        )
                    };
                    let data = &payload[hdr..];

                    self.plain_bytes += data.len() as u64;

                    place_block(
                        out_writer,
                        start,
                        end,
                        expected_part_hash,
                        range_start,
                        data,
                        &mut current_part_start,
                        &mut part_end,
                        &mut part_len,
                        &mut part_buf,
                        &mut part_filled,
                        &mut total_filled,
                        on_event,
                    )
                    .await?;

                    bytes_received = range_end.min(end).max(bytes_received);
                    on_event(DownloadEvent::Progress {
                        bytes_received,
                        total: self.file_size,
                    });

                    if bytes_received >= batch_end && total_filled < end - start {
                        // Clean window boundary: the whole requested batch has
                        // arrived, so the stream is drained. If another worker has
                        // already completed this slice (endgame), stop here — the
                        // session stays reusable for the next slice.
                        if superseded() {
                            return Err(anyhow::Error::new(Superseded));
                        }
                        send_request_parts(
                            &mut self.stream,
                            &mut self.ciphers,
                            self.hash.as_bytes(),
                            bytes_received,
                            end,
                            PART_WINDOW,
                            large_file,
                        )
                        .await?;
                        batch_end = (bytes_received + 3 * PART_WINDOW).min(end);
                    }
                }
                OP_COMPRESSEDPART | OP_COMPRESSEDPART_I64 => {
                    // Per-sub-packet wire format (32-bit / 64-bit start):
                    //   hash[16] + block_start[4|8 LE] + packed_size[4 LE] + zlib_fragment[…]
                    // `packed_size` is the TOTAL compressed length of the block;
                    // the zlib stream is delivered across several sub-packets that
                    // all repeat this same header.  Accumulate the fragments and
                    // decompress only once the whole stream has arrived.
                    let i64 = opcode == OP_COMPRESSEDPART_I64;
                    let hdr = if i64 { 28 } else { 24 };
                    if payload.len() < hdr {
                        warn!(
                            "malformed OP_COMPRESSEDPART (too short: {} bytes)",
                            payload.len()
                        );
                        continue;
                    }
                    let (range_start, packed_size) = if i64 {
                        (
                            u64::from_le_bytes(payload[16..24].try_into().unwrap()),
                            u32::from_le_bytes(payload[24..28].try_into().unwrap()) as usize,
                        )
                    } else {
                        (
                            u32::from_le_bytes(payload[16..20].try_into().unwrap()) as u64,
                            u32::from_le_bytes(payload[20..24].try_into().unwrap()) as usize,
                        )
                    };

                    let decompressed = match packed.push(range_start, packed_size, &payload[hdr..])
                    {
                        Ok(Some(data)) => data,
                        Ok(None) => continue, // waiting for more sub-packets
                        Err(e) => {
                            warn!(
                                error = %e,
                                packed_size,
                                range_start,
                                "OP_COMPRESSEDPART decompression failed"
                            );
                            continue;
                        }
                    };

                    let range_end = range_start + decompressed.len() as u64;

                    // `packed_size` is the whole block's compressed length; the
                    // reassembler only returns `Some` once, when the block is
                    // complete, so each block is counted exactly once here.
                    self.compressed_file_bytes += decompressed.len() as u64;
                    self.compressed_wire_bytes += packed_size as u64;

                    place_block(
                        out_writer,
                        start,
                        end,
                        expected_part_hash,
                        range_start,
                        &decompressed,
                        &mut current_part_start,
                        &mut part_end,
                        &mut part_len,
                        &mut part_buf,
                        &mut part_filled,
                        &mut total_filled,
                        on_event,
                    )
                    .await?;

                    bytes_received = range_end.min(end).max(bytes_received);
                    on_event(DownloadEvent::Progress {
                        bytes_received,
                        total: self.file_size,
                    });

                    if bytes_received >= batch_end && total_filled < end - start {
                        // Clean window boundary: the whole requested batch has
                        // arrived, so the stream is drained. If another worker has
                        // already completed this slice (endgame), stop here — the
                        // session stays reusable for the next slice.
                        if superseded() {
                            return Err(anyhow::Error::new(Superseded));
                        }
                        send_request_parts(
                            &mut self.stream,
                            &mut self.ciphers,
                            self.hash.as_bytes(),
                            bytes_received,
                            end,
                            PART_WINDOW,
                            large_file,
                        )
                        .await?;
                        batch_end = (bytes_received + 3 * PART_WINDOW).min(end);
                    }
                }
                OP_OUTOFPARTREQS => {
                    // The peer rotated us out of the upload slot and back onto
                    // its waiting queue. Do NOT keep blocking for data that will
                    // never come (that path times out and reconnects, resetting
                    // our queue position every cycle so a contested slot is never
                    // won). Instead re-enter the queue on this same connection,
                    // then re-request the outstanding range and resume.
                    requeues += 1;
                    if requeues > MAX_REQUEUE_WAITS {
                        bail!(
                            "peer kept withdrawing the slot (OP_OUTOFPARTREQS x{requeues}) without sending data"
                        );
                    }
                    debug!(
                        requeues,
                        "peer re-queued us (OP_OUTOFPARTREQS) — waiting for the slot again"
                    );
                    wait_requeued_slot(
                        &mut self.stream,
                        &mut self.ciphers,
                        self.op_timeout,
                        &self.hash,
                        on_event,
                    )
                    .await?;
                    // Re-request from the current high-water mark; the peer
                    // dropped whatever it had queued for us when it bumped us.
                    send_request_parts(
                        &mut self.stream,
                        &mut self.ciphers,
                        self.hash.as_bytes(),
                        bytes_received,
                        end,
                        PART_WINDOW,
                        large_file,
                    )
                    .await?;
                    batch_end = (bytes_received + 3 * PART_WINDOW).min(end);
                }
                _ => {
                    debug!("skipping opcode 0x{opcode:02x} during data transfer");
                }
            }
        }

        Ok(bytes_received)
    }
}

/// Place one received block at its absolute file offset and into the current
/// part buffer, advancing the part when it completes.
///
/// `data` is the plain (already decompressed) bytes of the block starting at
/// absolute offset `range_start`. The block is written to `out_writer` by
/// seeking to `range_start` first, so out-of-order delivery cannot corrupt the
/// file. The same bytes are copied into `part_buf` at their offset within the
/// current part `[*current_part_start, *part_end)`; once `*part_filled` covers
/// the part, its MD4 is verified against `expected_part_hash` (when `Some`) and
/// the cursor advances to the next part.
///
/// Bytes that fall outside `[*current_part_start, *part_end)` (e.g. a block that
/// straddles a part boundary, which the daemon's one-part-per-call contract
/// avoids) are written to disk but only the in-part portion is counted toward
/// the part buffer; nothing panics. `total_filled` accumulates every byte that
/// lands within `[start, end)`.
#[allow(clippy::too_many_arguments)]
async fn place_block<W, F>(
    out_writer: &mut W,
    start: u64,
    end: u64,
    expected_part_hash: Option<[u8; 16]>,
    range_start: u64,
    data: &[u8],
    current_part_start: &mut u64,
    part_end: &mut u64,
    part_len: &mut usize,
    part_buf: &mut Vec<u8>,
    part_filled: &mut u64,
    total_filled: &mut u64,
    on_event: &mut F,
) -> Result<()>
where
    W: tokio::io::AsyncWrite + tokio::io::AsyncSeek + Unpin,
    F: FnMut(DownloadEvent),
{
    if data.is_empty() {
        return Ok(());
    }

    // Write the block to disk at its absolute offset.
    out_writer
        .seek(std::io::SeekFrom::Start(range_start))
        .await
        .context("seek to chunk offset")?;
    out_writer
        .write_all(data)
        .await
        .context("write chunk data")?;

    // Count bytes that land inside the requested range `[start, end)`.
    let in_range_lo = range_start.max(start);
    let in_range_hi = (range_start + data.len() as u64).min(end);
    if in_range_hi > in_range_lo {
        *total_filled += in_range_hi - in_range_lo;
    }

    // Place the in-part portion of the block into `part_buf`. A well-behaved
    // peer keeps each block within a single part, but we clamp defensively.
    let blk_end = range_start + data.len() as u64;
    let in_part_lo = range_start.max(*current_part_start);
    let in_part_hi = blk_end.min(*part_end);
    if in_part_hi > in_part_lo {
        let dst_off = (in_part_lo - *current_part_start) as usize;
        let src_off = (in_part_lo - range_start) as usize;
        let n = (in_part_hi - in_part_lo) as usize;
        part_buf[dst_off..dst_off + n].copy_from_slice(&data[src_off..src_off + n]);
        *part_filled += n as u64;
    } else if blk_end > *part_end {
        // The block reaches past the current part boundary (unexpected under
        // the one-part-per-call contract). Log and keep going; the file bytes
        // are already on disk and the MD4 over the part will catch any hole.
        warn!(
            range_start,
            block_len = data.len(),
            current_part_start = *current_part_start,
            part_end = *part_end,
            "block crosses part boundary; bytes beyond the part are not buffered"
        );
    }

    // Advance through every part the accumulated data now completes. (Normally
    // at most one; the loop also tolerates a part that was filled by earlier
    // out-of-order blocks.)
    while *part_filled >= *part_len as u64 && *current_part_start < end {
        let part_index = (*current_part_start / CHUNK_SIZE as u64) as usize;
        let chunk_hash: [u8; 16] = Md4::digest(&part_buf[..*part_len]).into();
        if let Some(expected) = expected_part_hash
            && chunk_hash != expected
        {
            on_event(DownloadEvent::ChunkFailed { part_index });
            return Err(anyhow::Error::new(ChunkHashMismatch { part_index }));
        }
        on_event(DownloadEvent::ChunkVerified { part_index });

        // Advance to the next part (if any).
        *current_part_start = *part_end;
        if *current_part_start >= end {
            break;
        }
        *part_end = (*current_part_start + CHUNK_SIZE as u64).min(end);
        *part_len = (*part_end - *current_part_start) as usize;
        part_buf.clear();
        part_buf.resize(*part_len, 0);
        *part_filled = 0;
    }

    Ok(())
}

// ── download_file ─────────────────────────────────────────────────────────────

/// Download a file from a single eMule peer, writing data to `out_writer`.
///
/// Convenience wrapper around [`Session::connect`] + [`Session::download_range`].
/// For parallel multi-peer downloads use [`Session`] directly.
pub async fn download_file<W, F>(
    peer: SocketAddrV4,
    opts: DownloadOptions,
    mut out_writer: W,
    mut on_event: F,
) -> Result<u64>
where
    W: tokio::io::AsyncWrite + tokio::io::AsyncSeek + Unpin,
    F: FnMut(DownloadEvent),
{
    let mut session = Session::connect(peer, &opts, &mut on_event).await?;
    let bytes = session
        .download_range(
            opts.start_offset,
            opts.file_size,
            // Per-part verification is driven by the daemon's multi-source
            // downloader, which supplies the expected hash; this single-peer
            // convenience wrapper does not verify.
            None,
            &mut out_writer,
            &mut on_event,
            // Single-peer: no other worker can supersede this slice.
            || false,
        )
        .await?;
    on_event(DownloadEvent::Done);
    Ok(bytes)
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Send `OP_STARTUPLOAD_REQ` **once** and wait for the peer to grant an upload
/// slot (`OP_ACCEPTUPLOAD_REQ`), tolerating up to `max_queue_waits` queue-rank
/// updates before giving up. Emits [`DownloadEvent::RequestSent`] once the reask
/// is on the wire, [`DownloadEvent::Queued`] for every rank update, and
/// [`DownloadEvent::Started`] once granted.
///
/// Critically, we do **not** re-send `OP_STARTUPLOAD_REQ` while queued: eMule's
/// uploader sends ranking updates on its own (`SendRankingInfo`), and re-asking
/// the same file before `MIN_REQUESTTIME` (10 min) while not being served trips
/// its anti-leecher counter (`CUpDownClient::AddRequestCount`, `badrequests`),
/// which bans us at `BADCLIENTBAN` (4 bad reasks). Stock eMule sends the request
/// exactly once and simply sits in `DS_ONQUEUE`; we mirror that.
///
/// This is the *initial-contact* wait: a peer whose queue is full is abandoned
/// after `max_queue_waits` rank updates (or an idle timeout) so the caller can
/// try another source — but the re-knock must respect the reask cooldown, never
/// reconnecting the same peer within `MIN_REQUESTTIME`. Once we have actually
/// held a slot and been rotated off it, use [`wait_requeued_slot`] instead,
/// which waits patiently on the same connection.
async fn wait_for_upload_slot<F>(
    stream: &mut TcpStream,
    ciphers: &mut ObfCiphers,
    op_timeout: Duration,
    hash: &Ed2kHash,
    max_queue_waits: usize,
    on_event: &mut F,
) -> Result<()>
where
    F: FnMut(DownloadEvent),
{
    write_frame(stream, ciphers, OP_STARTUPLOAD_REQ, hash.as_bytes())
        .await
        .context("send STARTUPLOAD_REQ")?;
    // A reask just left the wire: from here on, failing this attempt must cool the
    // peer for the full reask window, not the short cold-connect backoff.
    on_event(DownloadEvent::RequestSent);

    let mut queue_waits = 0;
    loop {
        let (proto, opcode, payload) = timeout(op_timeout, read_frame(stream, ciphers))
            .await
            .context("ACCEPTUPLOAD timeout")?
            .context("read ACCEPTUPLOAD")?;
        match opcode {
            OP_ACCEPTUPLOAD_REQ => {
                on_event(DownloadEvent::Started);
                return Ok(());
            }
            // A rank update — classic eDonkey `OP_QUEUE_RANK` (u32) or eMule's
            // extended `OP_QUEUERANKING` (u16 + padding). We only *listen*: the
            // peer keeps ranking us on its own, so we never re-send the request
            // (that would trip its reask-abuse ban). Move on after
            // `max_queue_waits` updates so a deep queue doesn't pin this worker.
            OP_QUEUE_RANK | OP_QUEUERANKING => {
                let rank = match opcode {
                    OP_QUEUERANKING if proto == PROTO_EMULE && payload.len() >= 2 => {
                        u16::from_le_bytes([payload[0], payload[1]]) as u32
                    }
                    _ if payload.len() >= 4 => {
                        u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]])
                    }
                    _ => 0,
                };
                on_event(DownloadEvent::Queued { rank });
                queue_waits += 1;
                if queue_waits > max_queue_waits {
                    bail!("exceeded max queue waits ({rank})");
                }
            }
            OP_QUEUE_FULL => bail!("peer queue is full"),
            _ => debug!("skipping opcode 0x{opcode:02x} waiting for ACCEPTUPLOAD"),
        }
    }
}

/// Wait to be re-granted an upload slot after the peer rotated us back onto its
/// queue (`OP_OUTOFPARTREQS`), staying on the *same* connection so the queue
/// score we have been building does not reset.
///
/// Unlike [`wait_for_upload_slot`]'s knock-and-move-on, this is patient: it waits
/// as long as the peer keeps ranking us — via the classic `OP_QUEUE_RANK` or
/// eMule's extended `OP_QUEUERANKING`. It **never re-sends** `OP_STARTUPLOAD_REQ`:
/// on `OP_OUTOFPARTREQS` the uploader re-queues us itself (`UploadClient.cpp`:
/// `SendOutOfPartReqsAndAddToWaitingQueue` → `AddClientToQueue`), so it keeps
/// ranking and will re-grant on the same connection with no prompting from us. A
/// reask here would be a fresh upload request that trips the peer's reask-abuse
/// counter (see [`wait_for_upload_slot`]). A busy source can take minutes to reach
/// the top of its queue, and reconnecting is actively worse (the peer often
/// refuses a fresh connection for a while). We give up (so the caller reconnects
/// as a last resort, respecting the reask cooldown) only after `MAX_WAIT` total,
/// or a run of silent windows with no reply.
async fn wait_requeued_slot<F>(
    stream: &mut TcpStream,
    ciphers: &mut ObfCiphers,
    op_timeout: Duration,
    _hash: &Ed2kHash,
    on_event: &mut F,
) -> Result<()>
where
    F: FnMut(DownloadEvent),
{
    const MAX_WAIT: Duration = Duration::from_secs(600);
    const MAX_SILENT_WINDOWS: usize = 4;

    // No STARTUPLOAD_REQ here: the peer already re-queued us when it sent
    // OP_OUTOFPARTREQS and keeps ranking us on its own. We only listen.
    let started = Instant::now();
    let mut silent = 0usize;
    loop {
        if started.elapsed() > MAX_WAIT {
            bail!("no upload slot re-granted after {MAX_WAIT:?} waiting in the queue");
        }
        match timeout(op_timeout, read_frame(stream, ciphers)).await {
            // Silent window: the peer went quiet. We do NOT nudge it (a reask
            // would count against us); enough consecutive silences just means the
            // connection is effectively dead and we give up.
            Err(_elapsed) => {
                silent += 1;
                if silent > MAX_SILENT_WINDOWS {
                    bail!("peer stopped responding while we waited in its queue");
                }
            }
            Ok(frame) => {
                let (proto, opcode, payload) = frame.context("read ACCEPTUPLOAD (re-queue)")?;
                silent = 0;
                match opcode {
                    OP_ACCEPTUPLOAD_REQ => {
                        on_event(DownloadEvent::Started);
                        return Ok(());
                    }
                    // Classic eDonkey queue rank (u32).
                    OP_QUEUE_RANK => {
                        let rank = if payload.len() >= 4 {
                            u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]])
                        } else {
                            0
                        };
                        on_event(DownloadEvent::Queued { rank });
                    }
                    // eMule's extended queue ranking (u16 rank + padding), sent on
                    // the extended protocol. This is what the failing peer uses.
                    OP_QUEUERANKING if proto == PROTO_EMULE => {
                        let rank = if payload.len() >= 2 {
                            u16::from_le_bytes([payload[0], payload[1]]) as u32
                        } else {
                            0
                        };
                        on_event(DownloadEvent::Queued { rank });
                    }
                    OP_QUEUE_FULL => bail!("peer queue is full"),
                    // Redundant bump while we are already waiting — ignore it.
                    OP_OUTOFPARTREQS => {}
                    _ => debug!("skipping opcode 0x{opcode:02x} while re-queued"),
                }
            }
        }
    }
}

/// Send a `REQUESTPARTS` message for up to 3 consecutive 180 KB windows.
///
/// `large_file` selects the 64-bit-offset opcode (`OP_REQUESTPARTS_I64`) for
/// files over 4 GiB, whose offsets do not fit in the 32-bit fields.
async fn send_request_parts(
    stream: &mut TcpStream,
    ciphers: &mut ObfCiphers,
    file_hash: &[u8; 16],
    offset: u64,
    max_end: u64,
    window: u64,
    large_file: bool,
) -> Result<()> {
    let (proto, opcode, payload) =
        build_request_parts(file_hash, offset, max_end, window, large_file);
    write_frame_proto(stream, ciphers, proto, opcode, &payload)
        .await
        .context("send REQUESTPARTS")
}

/// Build a REQUESTPARTS payload for up to 3 consecutive windows, returning the
/// protocol header byte and opcode to frame it under. `large_file` selects the
/// 64-bit-offset variant (`OP_REQUESTPARTS_I64` on the extended protocol) so
/// offsets beyond 4 GiB are not truncated.
fn build_request_parts(
    file_hash: &[u8; 16],
    offset: u64,
    max_end: u64,
    window: u64,
    large_file: bool,
) -> (u8, u8, Vec<u8>) {
    // Each window is clamped to the file end; one starting at/after the end is
    // an empty (start == end) filler slot.
    let mut starts = [0u64; 3];
    let mut ends = [0u64; 3];
    for i in 0..3 {
        let s = (offset + (i as u64) * window).min(max_end);
        starts[i] = s;
        ends[i] = (s + window).min(max_end).max(s);
    }

    if large_file {
        let mut payload = Vec::with_capacity(16 + 6 * 8);
        payload.extend_from_slice(file_hash);
        for s in &starts {
            payload.extend_from_slice(&s.to_le_bytes());
        }
        for e in &ends {
            payload.extend_from_slice(&e.to_le_bytes());
        }
        (PROTO_EMULE, OP_REQUESTPARTS_I64, payload)
    } else {
        let mut payload = Vec::with_capacity(16 + 6 * 4);
        payload.extend_from_slice(file_hash);
        for s in &starts {
            payload.extend_from_slice(&(*s as u32).to_le_bytes());
        }
        for e in &ends {
            payload.extend_from_slice(&(*e as u32).to_le_bytes());
        }
        (PROTO_ED2K, OP_REQUESTPARTS, payload)
    }
}

/// Reassembles a fragmented eMule `OP_PACKEDPART` compressed block.
///
/// eMule's `CreatePackedPackets` compresses a whole block into a single zlib
/// stream of `packed_size` bytes, then splits it into ~10 KB sub-packets that
/// all repeat the same `(block_start, packed_size)` header and each carry a
/// contiguous slice of the stream.  Feed every sub-packet's fragment through
/// [`Self::push`]; the full block is inflated once `packed_size` bytes have
/// arrived.
/// Upper bound on a packed block's *decompressed* size. We request up to three
/// consecutive ~180 KB windows per REQUESTPARTS, and a peer may answer that
/// contiguous span as one packed block, so a well-behaved OP_COMPRESSEDPART
/// decompresses to at most ~540 KB. Cap a little above that: far over anything a
/// legitimate peer sends, far under the gigabytes a zlib bomb would otherwise
/// reach. Without this, `read_to_end` grows the output `Vec` unbounded and a
/// small malicious stream that expands ~1000× OOM-aborts the process.
const MAX_PACKED_UNPACKED: usize = 4 * 180 * 1024;

/// Upper bound on a packed block's *compressed* size. Compression never grows a
/// block by more than zlib's small overhead, so a declared `packed_size` beyond
/// this is bogus. Rejecting it before buffering stops a peer from growing the
/// reassembly buffer without bound by declaring a huge size and dribbling
/// fragments.
const MAX_PACKED_PACKED: usize = MAX_PACKED_UNPACKED + 1024;

#[derive(Default)]
struct PackedReassembler {
    /// Accumulated compressed bytes for the block currently being received.
    buf: Vec<u8>,
    /// `(block_start, packed_size)` identifying the current block; `None` when
    /// no block is in progress.
    key: Option<(u64, usize)>,
}

impl PackedReassembler {
    /// Append one sub-packet `fragment` belonging to block `(start, packed_size)`.
    ///
    /// Returns `Ok(None)` while more fragments are still needed, `Ok(Some(data))`
    /// with the decompressed block once it is complete, or `Err` if the
    /// reassembled stream is not valid zlib.  A change of `(start, packed_size)`
    /// discards any partially-received previous block.
    fn push(
        &mut self,
        start: u64,
        packed_size: usize,
        fragment: &[u8],
    ) -> io::Result<Option<Vec<u8>>> {
        // Reject an implausibly large declared size before buffering anything,
        // so a peer can't grow `buf` without bound by dribbling fragments under
        // a huge `packed_size`.
        if packed_size > MAX_PACKED_PACKED {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("packed block size {packed_size} exceeds maximum {MAX_PACKED_PACKED}"),
            ));
        }
        if self.key != Some((start, packed_size)) {
            if !self.buf.is_empty() {
                warn!(
                    discarded = self.buf.len(),
                    "discarding incomplete packed block before a new one"
                );
            }
            self.buf.clear();
            self.key = Some((start, packed_size));
        }
        self.buf.extend_from_slice(fragment);

        if self.buf.len() < packed_size {
            return Ok(None);
        }

        // Bound the inflate: read one byte past the cap so a stream that expands
        // beyond a legitimate block is detected and rejected rather than left to
        // grow the output allocation unbounded (zlib-bomb protection).
        let mut out = Vec::new();
        let result = ZlibDecoder::new(&self.buf[..packed_size])
            .take(MAX_PACKED_UNPACKED as u64 + 1)
            .read_to_end(&mut out);
        self.buf.clear();
        self.key = None;
        result?;
        if out.len() > MAX_PACKED_UNPACKED {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("packed block inflates beyond maximum {MAX_PACKED_UNPACKED}"),
            ));
        }
        Ok(Some(out))
    }
}

// ── Upload context ────────────────────────────────────────────────────────────

/// Metadata about a file we can serve to peers — either an in-progress download
/// or a completed eMule download we keep seeding.
#[derive(Debug, Clone)]
pub struct UploadInfo {
    /// Display name (original filename from the ed2k link).
    pub name: String,
    /// Total expected file size in bytes.
    pub total_size: u64,
    /// Total number of 9.28 MB slices.
    pub num_slices: usize,
    /// File to read bytes from: the `.part` while downloading, the final file
    /// once the download has completed and we keep seeding it.
    pub path: PathBuf,
    /// `true` once fully downloaded: every slice is available and there is no
    /// `.part.met`, so the status bitmap is all-complete.
    pub complete: bool,
    /// ed2k part-hash set: the per-chunk MD4 hashes concatenated (16 bytes
    /// each), served on `OP_HASHSETREQUEST` so a peer can verify chunks.
    /// Empty for single-part files (no hashset) or while still downloading.
    pub hashset: Vec<u8>,
}

/// Live map of files currently being downloaded, keyed by their MD4 hash.
///
/// The download engine inserts an entry when a download starts and removes it
/// when the download completes, fails, or is cancelled.  The upload handler
/// only serves hashes present here — this prevents serving stale `.part` files
/// left over from cancelled downloads.
pub type ActiveDownloads = Arc<RwLock<HashMap<[u8; 16], UploadInfo>>>;

/// Async byte-rate limiter hook. Called with the number of bytes about to be
/// transferred; the returned future resolves once the caller may proceed. Lets
/// the daemon's token-bucket throttle gate eMule traffic without `rucio-emule`
/// depending on the daemon. `None` means no limit.
pub type ByteLimiter = Arc<dyn Fn(u64) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// Hook for reporting active upload sessions to the daemon's upload-stats
/// registry. Implemented by the daemon so this crate stays free of API types,
/// mirroring [`ByteLimiter`]. `None` means uploads are not tracked.
pub trait UploadObserver: Send + Sync {
    /// Register the start of an upload session serving `hash` (display `name`)
    /// to `peer`. The returned handle reports bytes as they are sent and
    /// deregisters the session when dropped.
    fn upload_started(
        &self,
        peer: SocketAddr,
        nick: Option<&str>,
        hash: [u8; 16],
        name: &str,
    ) -> Box<dyn UploadSession>;
}

/// Per-session handle returned by [`UploadObserver::upload_started`]. Dropping
/// it ends the session (the daemon removes the corresponding row).
pub trait UploadSession: Send + Sync {
    /// Report `bytes` just sent to the peer in this session.
    fn add_bytes(&self, bytes: u64);
}

/// Approximate upload-queue rank tracker.
///
/// We don't keep a real waiting list or promote anyone: when all slots are busy
/// we tell the peer a queue rank and close the connection, and it re-asks later
/// to race for a freed slot. This exists only so the rank we report is a
/// *plausible, changing* number — roughly "how many peers are waiting, and where
/// you are among them" — instead of a constant. A fixed rank looks scripted and
/// some anti-leech client mods may flag it.
///
/// Keyed by peer IP (the TCP port changes on every reconnect). Each waiter keeps
/// its first-seen time, so a peer that patiently re-asks holds its place and its
/// rank improves as earlier waiters are served or drop off; `last_seen` drives a
/// TTL so a waiter that stops re-asking no longer inflates the count.
#[derive(Default)]
pub struct UploadQueue {
    waiters: Mutex<HashMap<IpAddr, Waiter>>,
}

struct Waiter {
    first_seen: Instant,
    last_seen: Instant,
}

impl UploadQueue {
    /// How long a waiter keeps counting without re-asking before it is pruned.
    const TTL: Duration = Duration::from_secs(10 * 60);

    /// Record `ip` as waiting for a slot and return its 1-based queue rank: its
    /// position ordered by how long it has been waiting (1 = longest-waiting, so
    /// next in line). Prunes waiters idle longer than [`Self::TTL`] first.
    fn rank(&self, ip: IpAddr) -> u32 {
        let now = Instant::now();
        let mut w = self.waiters.lock().unwrap();
        w.retain(|_, x| now.duration_since(x.last_seen) < Self::TTL);
        let first_seen = {
            let e = w.entry(ip).or_insert(Waiter {
                first_seen: now,
                last_seen: now,
            });
            e.last_seen = now;
            e.first_seen
        };
        // Position = every waiter that has been waiting at least as long as this
        // one (itself included), so the earliest waiter is rank 1.
        w.values().filter(|x| x.first_seen <= first_seen).count() as u32
    }

    /// Drop `ip` from the waiting set — it just got a slot, so it should no
    /// longer count toward anyone else's rank.
    fn served(&self, ip: IpAddr) {
        self.waiters.lock().unwrap().remove(&ip);
    }
}

/// Everything the upload handler needs, shared across all incoming connections.
pub struct UploadContext {
    /// Semaphore that caps simultaneous upload connections.
    pub slots: Arc<Semaphore>,
    /// Tracks peers turned away while slots are full, to report a changing queue
    /// rank rather than a constant one.
    pub queue: UploadQueue,
    /// Directory where `.part` and `.part.met` files are stored.
    pub temp_dir: PathBuf,
    /// Our TCP port to advertise in HELLO packets.
    pub tcp_port: u16,
    /// Our Kad2 UDP port, advertised in `CT_EMULE_UDPPORTS` on the HELLOANSWER.
    pub kad_udp_port: u16,
    /// Our persistent eMule user hash (credit identity) advertised in HELLO.
    pub user_hash: [u8; 16],
    /// A second user hash we also accept as an inbound TCP-obfuscation key, or
    /// `None`. When ed3k announces us as a Kad source it publishes a hash derived
    /// from our ed3k node ID (§14.2) as the source owner, and a downloader keys its
    /// obfuscation to that hash. Accepting it here lets such a peer connect
    /// obfuscated without the credit identity (`user_hash`, used everywhere else)
    /// ever changing.
    pub announce_hash: Option<[u8; 16]>,
    /// Our nickname (CT_NAME) advertised in HELLO. Empty = no name tag.
    pub nick: String,
    /// Files currently being downloaded — the upload whitelist.
    pub downloads: ActiveDownloads,
    /// Counter of inbound TCP connections accepted since startup.
    /// Used by the status endpoint as direct evidence of reachability.
    pub inbound_connections: Arc<AtomicU64>,
    /// Unix-seconds timestamp of the most recent inbound TCP connection
    /// (`0` = none yet). Drives a *recent*-reachability verdict so connectivity
    /// can decay back to firewalled if inbound stops, rather than latching Open
    /// forever on the cumulative counter.
    pub last_inbound_at: Arc<AtomicU64>,
    /// Cumulative bytes sent to peers via OP_SENDINGPART. The daemon polls
    /// this counter to feed session/upload metrics.
    pub uploaded_bytes: Arc<AtomicU64>,
    /// Cumulative count of SENDINGPART blocks served, paired with
    /// `uploaded_bytes` for the daemon's metrics reconciliation.
    pub chunks_served: Arc<AtomicU64>,
    /// Optional upload rate limiter; gated before each SENDINGPART send.
    pub upload_limiter: Option<ByteLimiter>,
    /// Optional observer fed live upload activity for the stats registry.
    pub upload_observer: Option<Arc<dyn UploadObserver>>,
}

// ── Incoming TCP server ───────────────────────────────────────────────────────

/// Accept incoming eMule TCP connections and serve partial file uploads.
///
/// Spawn as a background task after binding the TCP listener.  Each connection
/// is handled in its own Tokio task.  Files are only served if they appear in
/// `ctx.downloads` (i.e. are actively being downloaded by this daemon) and
/// the corresponding `.part` / `.part.met` files are present on disk.
pub async fn serve_incoming(listener: TcpListener, ctx: Arc<UploadContext>) {
    info!(port = ctx.tcp_port, "eMule TCP listener started");
    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                ctx.inbound_connections.fetch_add(1, Ordering::Relaxed);
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                ctx.last_inbound_at.store(now, Ordering::Relaxed);
                let ctx = Arc::clone(&ctx);
                tokio::spawn(handle_incoming(stream, peer, ctx));
            }
            Err(e) => warn!("eMule TCP accept error: {e}"),
        }
    }
}

/// Negotiate inbound TCP obfuscation as the **receiver** (eMule
/// `CEncryptedStreamSocket`), the mirror of [`Session::connect_obfuscated`].
///
/// Peeks the first byte without consuming it: a protocol header byte
/// (`0xe3`/`0xc5`/`0xd4`) means a plaintext stream, so we return
/// [`ObfCiphers::default`] and the caller reads the frame untouched. Anything
/// else is the obfuscation marker — we read the `marker[1] + rand[4]` preamble,
/// derive the RC4 streams, validate the requester's sync magic, send our own,
/// and return the live ciphers.
///
/// The requester keyed its streams to the hash it knows us by (the connection
/// target): its send key ([`MAGIC_REQUESTER`]) is our recv key and its recv key
/// ([`MAGIC_SERVER`]) is our send key. That hash is normally our credit `our_hash`,
/// but a peer that found us as a Kad source published for ed3k discovery (§14) keys
/// to our derived `announce_hash` instead — so we try each, confirmed by the SYNC
/// magic. eMule discards the first 1024 RC4 bytes on TCP.
async fn negotiate_inbound_obfuscation(
    stream: &mut TcpStream,
    our_hash: &[u8; 16],
    announce_hash: Option<&[u8; 16]>,
    op_timeout: Duration,
) -> io::Result<ObfCiphers> {
    // Peek (non-consuming) so the plaintext path can read the full frame,
    // header byte included, exactly as before.
    let mut first = [0u8; 1];
    let n = timeout(op_timeout, stream.peek(&mut first))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "obfuscation peek timeout"))??;
    if n == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "peer closed before handshake",
        ));
    }
    if matches!(first[0], PROTO_ED2K | PROTO_EMULE | PROTO_PACKED) {
        return Ok(ObfCiphers::default()); // plaintext stream
    }

    // Obfuscated: consume marker[1] + rand[4].
    let mut preamble = [0u8; 5];
    timeout(op_timeout, stream.read_exact(&mut preamble))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "obfuscation preamble timeout"))??;
    let rand: [u8; 4] = preamble[1..5].try_into().unwrap();

    // Requester's negotiation: SYNC[4] + supported[1] + preferred[1] + pad_len[1]
    // (then pad_len padding bytes), encrypted with its send key (our recv). We do
    // not yet know which hash it keyed to, so read the fixed head raw and try each
    // candidate on a copy — the decrypted SYNC magic tells us the right key.
    let mut head_raw = [0u8; 7];
    timeout(op_timeout, stream.read_exact(&mut head_raw))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "obfuscation request timeout"))??;

    let candidates = std::iter::once(our_hash).chain(announce_hash.filter(|a| *a != our_hash));
    let mut negotiated: Option<(Rc4, Rc4, [u8; 7])> = None;
    for key_hash in candidates {
        let mut recv = Rc4::new(&tcp_obf_rc4_key(key_hash, MAGIC_REQUESTER, &rand));
        recv.discard(1024);
        let mut head = head_raw;
        recv.apply(&mut head);
        let magic = u32::from_le_bytes([head[0], head[1], head[2], head[3]]);
        if magic == MAGICVALUE_SYNC {
            let mut send = Rc4::new(&tcp_obf_rc4_key(key_hash, MAGIC_SERVER, &rand));
            send.discard(1024);
            negotiated = Some((recv, send, head));
            break;
        }
    }
    let (mut recv, mut send, head) = negotiated.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "obfuscation handshake failed: bad sync magic for every known hash",
        )
    })?;

    let pad_len = head[6] as usize;
    if pad_len > 0 {
        let mut pad = vec![0u8; pad_len];
        timeout(op_timeout, stream.read_exact(&mut pad))
            .await
            .map_err(|_| {
                io::Error::new(io::ErrorKind::TimedOut, "obfuscation padding timeout")
            })??;
        recv.apply(&mut pad); // discarded, but keeps the keystream aligned
    }

    // Our reply: SYNC[4] + selected method[1] + pad_len[1] (no padding),
    // encrypted with our send key — matches what `read_obf_response` reads.
    let mut resp = Vec::with_capacity(6);
    resp.extend_from_slice(&MAGICVALUE_SYNC.to_le_bytes());
    resp.push(ENM_OBFUSCATION); // selected method
    resp.push(0); // no padding
    send.apply(&mut resp);
    stream.write_all(&resp).await?;

    Ok(ObfCiphers {
        send: Some(send),
        recv: Some(recv),
    })
}

/// Handle one incoming eMule TCP connection.
async fn handle_incoming(mut stream: TcpStream, peer: SocketAddr, ctx: Arc<UploadContext>) {
    debug!(%peer, "Incoming eMule TCP connection");
    let our_hash = ctx.user_hash;
    const OP_TIMEOUT: Duration = Duration::from_secs(30);

    let result: io::Result<()> = async {
        // ── Obfuscation negotiation ───────────────────────────────────────────
        // Plaintext streams pass through with default (no-op) ciphers; an
        // obfuscated peer is decrypted from here on.
        let mut ciphers =
            negotiate_inbound_obfuscation(&mut stream, &our_hash, ctx.announce_hash.as_ref(), OP_TIMEOUT)
                .await?;
        if ciphers.is_obfuscated() {
            debug!(%peer, "Negotiated inbound TCP obfuscation");
        }

        // ── HELLO handshake ───────────────────────────────────────────────────
        // The peer's chosen nick (CT_NAME) rides in its HELLO; keep it to label
        // the upload row. None when it sent no name.
        let peer_nick: Option<String>;
        loop {
            let (_proto, opcode, payload) =
                timeout(OP_TIMEOUT, read_frame(&mut stream, &mut ciphers))
                    .await
                    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "hello timeout"))??;
            if opcode == OP_HELLO {
                peer_nick = parse_hello_nick(&payload);
                // HELLOANSWER carries no hash-size prefix (see build_hello).
                let answer = build_hello(&our_hash, ctx.tcp_port, ctx.kad_udp_port, &ctx.nick, false);
                write_frame(&mut stream, &mut ciphers, OP_HELLOANSWER, &answer).await?;
                debug!(%peer, nick = ?peer_nick, "eMule HELLO done; awaiting file request");
                break;
            }
            debug!(%peer, "got 0x{opcode:02x} before HELLO");
        }

        // ── File request loop ─────────────────────────────────────────────────
        // A peer may request several files in the same connection; serve or
        // reject each one before the connection is closed.
        loop {
            let (proto, opcode, payload) =
                match timeout(OP_TIMEOUT, read_frame(&mut stream, &mut ciphers)).await {
                    Ok(Ok(f)) => f,
                    _ => break,
                };

            // eMule capability handshake: a peer sends OP_EMULEINFO on the
            // extended protocol after HELLO; answer it so we are recognised as
            // an eMule client (otherwise we look like a plain eDonkey peer).
            if proto == PROTO_EMULE && opcode == OP_EMULEINFO {
                write_frame_proto(
                    &mut stream,
                    &mut ciphers,
                    PROTO_EMULE,
                    OP_EMULEINFOANSWER,
                    &build_emule_info(),
                )
                .await?;
                debug!(%peer, "answered OP_EMULEINFO");
                continue;
            }

            if opcode != OP_FILEREQUEST {
                debug!(%peer, "ignoring opcode 0x{opcode:02x} before FILEREQUEST");
                continue;
            }
            if payload.len() < 16 {
                break;
            }
            let mut hash = [0u8; 16];
            hash.copy_from_slice(&payload[..16]);

            // Look up in the active-download whitelist (also note how many files
            // we are seeding, to tell "empty whitelist" from "hash we don't have").
            let (info, seeding) = {
                let guard = ctx.downloads.read().await;
                (guard.get(&hash).cloned(), guard.len())
            };
            let Some(info) = info else {
                write_frame(&mut stream, &mut ciphers, OP_FILENOTFOUND, &hash).await?;
                debug!(%peer, hash = %hex::encode(hash), seeding, "FILENOTFOUND (not in seeding set)");
                continue;
            };
            debug!(%peer, hash = %hex::encode(hash), "FILEREQUEST matched a seeded file");

            // Try to claim an upload slot (non-blocking).
            let _permit = match ctx.slots.try_acquire() {
                Ok(p) => {
                    // Got a slot — no longer a waiter.
                    ctx.queue.served(peer.ip());
                    p
                }
                Err(TryAcquireError::NoPermits) => {
                    // Slots full: report a real-ish queue rank (not a constant)
                    // and close — the peer re-asks later to race for a free slot.
                    let rank = ctx.queue.rank(peer.ip());
                    write_frame(
                        &mut stream,
                        &mut ciphers,
                        OP_QUEUE_RANK,
                        &rank.to_le_bytes(),
                    )
                    .await?;
                    debug!(%peer, rank, "upload slots full — sent QUEUE_RANK");
                    break;
                }
                Err(TryAcquireError::Closed) => break,
            };

            // Completed shares have every slice; in-progress downloads load the
            // completion bitmap from their .part.met.
            let done = if info.complete {
                vec![true; info.num_slices]
            } else {
                let met_path = ctx.temp_dir.join(format!("{}.part.met", hex::encode(hash)));
                crate::progress::load_progress(&met_path, info.num_slices)
            };

            // ── FILEREQANSWER ─────────────────────────────────────────────────
            let mut ans = Vec::with_capacity(16 + 2 + info.name.len());
            ans.extend_from_slice(&hash);
            ans.extend_from_slice(&(info.name.len() as u16).to_le_bytes());
            ans.extend_from_slice(info.name.as_bytes());
            write_frame(&mut stream, &mut ciphers, OP_FILEREQUEST_ANSWER, &ans).await?;

            // ── FILESTATUS ────────────────────────────────────────────────────
            // Bitmap: one bit per 9.28 MB slice, 1 = available.
            let mut status = Vec::with_capacity(16 + 2 + done.len().div_ceil(8));
            status.extend_from_slice(&hash);
            status.extend_from_slice(&(done.len() as u16).to_le_bytes());
            let mut bits = vec![0u8; done.len().div_ceil(8)];
            for (i, &d) in done.iter().enumerate() {
                if d {
                    bits[i / 8] |= 1 << (i % 8);
                }
            }
            status.extend_from_slice(&bits);
            write_frame(&mut stream, &mut ciphers, OP_FILESTATUS, &status).await?;

            debug!(
                %peer,
                hash = %hex::encode(hash),
                available = done.iter().filter(|&&d| d).count(),
                total = done.len(),
                "Offered partial file for upload"
            );

            // ── Upload session ────────────────────────────────────────────────
            if let Err(e) = run_upload_session(
                &mut stream,
                &mut ciphers,
                &hash,
                &info,
                &done,
                &ctx,
                peer,
                peer_nick.as_deref(),
                OP_TIMEOUT,
            )
            .await
            {
                debug!(%peer, error = %e, "Upload session ended");
            }
            // Permit is released here (drop).
            break;
        }

        Ok(())
    }
    .await;

    if let Err(e) = result {
        debug!(%peer, error = %e, "Incoming eMule TCP connection error");
    }
}

/// Reply to `OP_HASHSETREQUEST` with the file's ed2k part-hash set so the peer
/// can verify the chunks it downloads. Layout: `file_hash(16) + count(u16 LE) +
/// part_hash(16)*count`. No-op when we have no hashset (single-part file, still
/// downloading, or one that did not verify) — the peer gets it from another
/// source.
async fn send_hashset_answer(
    stream: &mut TcpStream,
    ciphers: &mut ObfCiphers,
    hash: &[u8; 16],
    info: &UploadInfo,
) -> io::Result<()> {
    if info.hashset.is_empty() {
        return Ok(());
    }
    let count = (info.hashset.len() / 16) as u16;
    let mut payload = Vec::with_capacity(18 + info.hashset.len());
    payload.extend_from_slice(hash);
    payload.extend_from_slice(&count.to_le_bytes());
    payload.extend_from_slice(&info.hashset);
    write_frame(stream, ciphers, OP_HASHSETANSWER, &payload).await
}

/// Run the upload phase: STARTUPLOADREQ → ACCEPTUPLOAD → serve REQUESTPARTS.
#[allow(clippy::too_many_arguments)]
async fn run_upload_session(
    stream: &mut TcpStream,
    ciphers: &mut ObfCiphers,
    hash: &[u8; 16],
    info: &UploadInfo,
    done: &[bool],
    ctx: &UploadContext,
    peer: SocketAddr,
    peer_nick: Option<&str>,
    op_timeout: Duration,
) -> io::Result<()> {
    // Wait for STARTUPLOADREQ.
    loop {
        let (_proto, opcode, _payload) =
            timeout(op_timeout, read_frame(stream, ciphers))
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "STARTUPLOADREQ timeout"))??;
        match opcode {
            OP_STARTUPLOAD_REQ => break,
            OP_ENDOFDOWNLOAD | OP_CANCELTRANSFER => return Ok(()),
            // A peer often asks for the hashset before starting the transfer.
            OP_HASHSETREQUEST => send_hashset_answer(stream, ciphers, hash, info).await?,
            _ => debug!("ignoring 0x{opcode:02x} waiting for STARTUPLOADREQ"),
        }
    }

    write_frame(stream, ciphers, OP_ACCEPTUPLOAD_REQ, &[]).await?;

    // Register this upload with the stats registry (if any); the guard removes
    // the row when this session ends (function returns → drop).
    let session = ctx
        .upload_observer
        .as_ref()
        .map(|o| o.upload_started(peer, peer_nick, *hash, &info.name));

    // Serve from the file the whitelist entry points at: the `.part` for an
    // in-progress download, the final file for a completed share.
    let part_path = info.path.clone();

    // Serve REQUESTPARTS until the peer signals done or disconnects.
    loop {
        let (_proto, opcode, payload) = match timeout(op_timeout, read_frame(stream, ciphers)).await
        {
            Ok(Ok(f)) => f,
            _ => break,
        };

        match opcode {
            // Peer finished or aborted this transfer: stop serving and let the
            // permit drop, freeing the slot immediately.
            OP_ENDOFDOWNLOAD | OP_CANCELTRANSFER => break,
            OP_HASHSETREQUEST => send_hashset_answer(stream, ciphers, hash, info).await?,
            OP_REQUESTPARTS | OP_REQUESTPARTS_I64 => {
                // 32-bit: hash[16] + start[4]*3 + end[4]*3  (min 40 bytes)
                // 64-bit: hash[16] + start[8]*3 + end[8]*3  (min 64 bytes)
                let i64_req = opcode == OP_REQUESTPARTS_I64;
                let need = if i64_req { 16 + 48 } else { 16 + 24 };
                if payload.len() < need {
                    break;
                }
                let mut ranges = [(0u64, 0u64); 3];
                for (i, r) in ranges.iter_mut().enumerate() {
                    *r = if i64_req {
                        (
                            u64::from_le_bytes(payload[16 + i * 8..24 + i * 8].try_into().unwrap()),
                            u64::from_le_bytes(payload[40 + i * 8..48 + i * 8].try_into().unwrap()),
                        )
                    } else {
                        (
                            u32::from_le_bytes(payload[16 + i * 4..20 + i * 4].try_into().unwrap())
                                as u64,
                            u32::from_le_bytes(payload[28 + i * 4..32 + i * 4].try_into().unwrap())
                                as u64,
                        )
                    };
                }

                for (start, end) in ranges {
                    if start >= end {
                        continue; // empty range — filler slot
                    }

                    // Ensure the requested range falls within completed slices.
                    let first_slice = (start / CHUNK_SIZE as u64) as usize;
                    let last_slice = (end.saturating_sub(1) / CHUNK_SIZE as u64) as usize;
                    let all_done =
                        (first_slice..=last_slice).all(|s| done.get(s).copied().unwrap_or(false));
                    if !all_done {
                        debug!(
                            start,
                            end, "Requested range not yet complete — closing upload"
                        );
                        return Ok(());
                    }

                    // Read the range from disk.
                    let len = (end - start) as usize;
                    let mut buf = vec![0u8; len];
                    {
                        let mut file = tokio::fs::File::open(&part_path).await.map_err(|e| {
                            io::Error::new(io::ErrorKind::NotFound, format!("open part file: {e}"))
                        })?;
                        file.seek(std::io::SeekFrom::Start(start)).await?;
                        file.read_exact(&mut buf).await?;
                    }

                    // Gate on the upload rate limiter before sending (no-op
                    // when no limit is set).
                    if let Some(limiter) = &ctx.upload_limiter {
                        limiter(len as u64).await;
                    }

                    // Use the 64-bit data opcode when an offset exceeds 4 GiB,
                    // exactly as eMule's uploader does (CUploadClient).
                    if start > u32::MAX as u64 || end > u32::MAX as u64 {
                        let mut sp = Vec::with_capacity(32 + len);
                        sp.extend_from_slice(hash);
                        sp.extend_from_slice(&start.to_le_bytes());
                        sp.extend_from_slice(&end.to_le_bytes());
                        sp.extend_from_slice(&buf);
                        write_frame_proto(stream, ciphers, PROTO_EMULE, OP_SENDINGPART_I64, &sp)
                            .await?;
                    } else {
                        let mut sp = Vec::with_capacity(24 + len);
                        sp.extend_from_slice(hash);
                        sp.extend_from_slice(&(start as u32).to_le_bytes());
                        sp.extend_from_slice(&(end as u32).to_le_bytes());
                        sp.extend_from_slice(&buf);
                        write_frame(stream, ciphers, OP_SENDINGPART, &sp).await?;
                    }
                    ctx.uploaded_bytes.fetch_add(len as u64, Ordering::Relaxed);
                    ctx.chunks_served.fetch_add(1, Ordering::Relaxed);
                    if let Some(s) = &session {
                        s.add_bytes(len as u64);
                    }
                    debug!(start, end, bytes = len, "Sent SENDINGPART");
                }
            }
            _ => debug!("ignoring 0x{opcode:02x} during upload"),
        }
    }

    // Tell the peer we are done.
    let _ = write_frame(stream, ciphers, OP_ENDOFDOWNLOAD, &[]).await;
    Ok(())
}

// ── Test support ────────────────────────────────────────────────────────────

/// A minimal in-process eMule uploader for tests. Lives here (not in a test
/// module) so sibling modules — e.g. the connection pool's tests — can drive a
/// real `Session` handshake against it while still reaching this crate's private
/// framing helpers. Compiled only under `cfg(test)`.
#[cfg(test)]
pub(crate) mod mock {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    /// Accept up to `max_conns` connections; on each, complete the HELLO
    /// handshake then serve any requested (single-part) file from `files`
    /// (hash → data), granting the upload slot immediately and handling A4AF
    /// file switches, until the peer disconnects. `accepts` counts connections
    /// accepted (to assert a warm connection was reused, not reconnected).
    pub async fn serve(
        listener: TcpListener,
        files: HashMap<[u8; 16], Vec<u8>>,
        max_conns: usize,
        accepts: Arc<AtomicUsize>,
    ) {
        for _ in 0..max_conns {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            accepts.fetch_add(1, Ordering::Relaxed);
            let mut ciphers = ObfCiphers::default();

            // HELLO → HELLOANSWER (the requester ignores the answer's body).
            loop {
                match read_frame(&mut stream, &mut ciphers).await {
                    Ok((_p, OP_HELLO, _)) => break,
                    Ok(_) => {}
                    Err(_) => return,
                }
            }
            let answer = build_hello(&[0u8; 16], 4662, 4672, "mock", false);
            if write_frame(&mut stream, &mut ciphers, OP_HELLOANSWER, &answer)
                .await
                .is_err()
            {
                return;
            }

            // Serve file requests / part requests until the peer disconnects.
            loop {
                let (_proto, op, payload) = match read_frame(&mut stream, &mut ciphers).await {
                    Ok(f) => f,
                    Err(_) => break,
                };
                match op {
                    OP_FILEREQUEST => {
                        let _ =
                            write_frame(&mut stream, &mut ciphers, OP_FILEREQUEST_ANSWER, &payload)
                                .await;
                    }
                    OP_STARTUPLOAD_REQ => {
                        let _ =
                            write_frame(&mut stream, &mut ciphers, OP_ACCEPTUPLOAD_REQ, &[]).await;
                    }
                    OP_REQUESTPARTS if payload.len() >= 16 => {
                        let mut h = [0u8; 16];
                        h.copy_from_slice(&payload[..16]);
                        if let Some(data) = files.get(&h) {
                            let mut part = Vec::with_capacity(24 + data.len());
                            part.extend_from_slice(&h);
                            part.extend_from_slice(&0u32.to_le_bytes()); // range start
                            part.extend_from_slice(&(data.len() as u32).to_le_bytes()); // range end
                            part.extend_from_slice(data);
                            let _ =
                                write_frame(&mut stream, &mut ciphers, OP_SENDINGPART, &part).await;
                        }
                    }
                    // OP_EMULEINFO / OP_SETREQFILEID / anything else: no reply needed.
                    _ => {}
                }
            }
        }
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hello_nick_roundtrips_build_hello() {
        // OP_HELLO carries the hash-size prefix; CT_NAME is the first tag.
        let hello = build_hello(&[0u8; 16], 4321, 1234, "Fulanito", true);
        assert_eq!(parse_hello_nick(&hello).as_deref(), Some("Fulanito"));
        // No nick advertised → no CT_NAME tag → None (caller shows ip:port).
        let anon = build_hello(&[0u8; 16], 4321, 1234, "", true);
        assert_eq!(parse_hello_nick(&anon), None);
    }

    #[test]
    fn parse_hello_nick_is_panic_free_on_garbage() {
        // Truncated / nonsense payloads must never panic, just yield None.
        assert_eq!(parse_hello_nick(&[]), None);
        assert_eq!(parse_hello_nick(&[0x10; 8]), None);
        assert_eq!(parse_hello_nick(&[0xff; 40]), None);
    }

    #[test]
    fn upload_queue_rank_reflects_waiting_order() {
        let q = UploadQueue::default();
        let a: IpAddr = "10.0.0.1".parse().unwrap();
        let b: IpAddr = "10.0.0.2".parse().unwrap();
        let c: IpAddr = "10.0.0.3".parse().unwrap();

        // Distinct waiters get increasing ranks in arrival order…
        assert_eq!(q.rank(a), 1);
        assert_eq!(q.rank(b), 2);
        assert_eq!(q.rank(c), 3);

        // …a returning waiter keeps its (earlier) place, not a fresh last spot…
        assert_eq!(q.rank(a), 1);
        assert_eq!(q.rank(b), 2);

        // …and once the head is served it drops out, so the rest move up.
        q.served(a);
        assert_eq!(q.rank(b), 1);
        assert_eq!(q.rank(c), 2);
    }

    #[test]
    fn frame_payload_len_caps_and_rejects() {
        // Empty frame is invalid.
        assert!(frame_payload_len(0).is_err());
        // A huge peer-supplied length must be rejected, not allocated.
        assert!(frame_payload_len(u32::MAX).is_err());
        assert!(frame_payload_len(MAX_FRAME_LEN as u32 + 1).is_err());
        // The reported crash value (~3.9 GiB) is rejected.
        assert!(frame_payload_len(4_177_203_401u32).is_err());
        // Normal frames pass and return len - 1 (opcode excluded).
        assert_eq!(frame_payload_len(1).unwrap(), 0);
        assert_eq!(frame_payload_len(181).unwrap(), 180);
        assert_eq!(
            frame_payload_len(MAX_FRAME_LEN as u32).unwrap(),
            MAX_FRAME_LEN - 1
        );
    }

    #[test]
    fn test_build_message_framing() {
        let msg = build_message_proto(PROTO_ED2K, OP_HELLO, &[0xaa, 0xbb]);
        assert_eq!(msg.len(), 8);
        assert_eq!(msg[0], PROTO_ED2K);
        assert_eq!(&msg[1..5], &[3, 0, 0, 0]);
        assert_eq!(msg[5], OP_HELLO);
        assert_eq!(&msg[6..], &[0xaa, 0xbb]);
        // Extended protocol uses the 0xc5 header byte.
        let ext = build_message_proto(PROTO_EMULE, OP_EMULEINFOANSWER, &[]);
        assert_eq!(ext[0], PROTO_EMULE);
        assert_eq!(ext[5], OP_EMULEINFOANSWER);
    }

    #[test]
    fn request_parts_i64_preserves_offsets_beyond_4gib() {
        let hash = [0u8; 16];
        let offset = 5 * 1024 * 1024 * 1024u64; // 5 GiB — overflows a u32
        let window = 180 * 1024u64;

        // Large-file mode: 64-bit opcode on the extended protocol, offsets intact.
        let (proto, opcode, p) =
            build_request_parts(&hash, offset, offset + 3 * window, window, true);
        assert_eq!(proto, PROTO_EMULE);
        assert_eq!(opcode, OP_REQUESTPARTS_I64);
        assert_eq!(p.len(), 16 + 6 * 8);
        assert_eq!(u64::from_le_bytes(p[16..24].try_into().unwrap()), offset);
        assert_eq!(
            u64::from_le_bytes(p[40..48].try_into().unwrap()),
            offset + window
        );

        // 32-bit mode would silently truncate the same offset — the bug this
        // fixes (downloads stalling exactly at 4 GiB).
        let (_, op32, p32) = build_request_parts(&hash, offset, offset + window, window, false);
        assert_eq!(op32, OP_REQUESTPARTS);
        assert_eq!(
            u32::from_le_bytes(p32[16..20].try_into().unwrap()) as u64,
            offset & 0xffff_ffff
        );
    }

    #[test]
    fn file_status_parsing() {
        let hash = [0xabu8; 16];
        // count == 0 → complete source → None (treat as holding everything).
        let mut complete = hash.to_vec();
        complete.extend_from_slice(&0u16.to_le_bytes());
        assert_eq!(parse_file_status(&complete, &hash, 3), None);

        // Partial source, 10 parts, holds 0,1,3,9 (LSB-first bitfield).
        let mut partial = hash.to_vec();
        partial.extend_from_slice(&10u16.to_le_bytes());
        partial.push(0b0000_1011); // parts 0,1,3
        partial.push(0b0000_0010); // part 9 (bit 1 of second byte)
        let avail = parse_file_status(&partial, &hash, 10).unwrap();
        assert_eq!(
            avail,
            vec![
                true, true, false, true, false, false, false, false, false, true
            ]
        );

        // Wrong file hash → None (do not skip parts on a mismatched answer).
        let mut wrong = vec![0u8; 16];
        wrong.extend_from_slice(&3u16.to_le_bytes());
        wrong.push(0b0000_0111);
        assert_eq!(parse_file_status(&wrong, &hash, 3), None);

        // Count mismatching our part count → None (assume complete, never skip).
        let mut mism = hash.to_vec();
        mism.extend_from_slice(&5u16.to_le_bytes());
        mism.push(0b0001_1111);
        assert_eq!(parse_file_status(&mism, &hash, 3), None);

        // Truncated bitfield → None.
        let mut trunc = hash.to_vec();
        trunc.extend_from_slice(&10u16.to_le_bytes());
        trunc.push(0b0000_0001); // only 1 byte, needs 2
        assert_eq!(parse_file_status(&trunc, &hash, 10), None);
    }

    #[test]
    fn emule_info_payload() {
        // version + EMULE_PROTOCOL + tagcount(2) + ET_COMPRESSION tag +
        // ET_MOD_VERSION tag: recognised as eMule, advertising zlib data
        // compression and identifying us as the "Rucio" mod.
        let info = build_emule_info();
        let mut expected = vec![EMULE_VERSION_SHORT, EMULE_PROTOCOL_VERSION];
        expected.extend_from_slice(&2u32.to_le_bytes()); // tag count = 2
        expected.push(TAGTYPE_UINT32);
        expected.extend_from_slice(&1u16.to_le_bytes()); // name length = 1
        expected.push(ET_COMPRESSION);
        expected.extend_from_slice(&DATA_COMPRESSION_VERSION.to_le_bytes());
        // ET_MOD_VERSION string tag, ordered after ET_COMPRESSION (0x20 < 0x55).
        expected.push(TAGTYPE_STRING);
        expected.extend_from_slice(&1u16.to_le_bytes()); // name length = 1
        expected.push(ET_MOD_VERSION);
        expected.extend_from_slice(&(MOD_VERSION.len() as u16).to_le_bytes());
        expected.extend_from_slice(MOD_VERSION.as_bytes());
        assert_eq!(info, expected);
    }

    #[test]
    fn test_build_hello_length() {
        // No nickname → CT_EMULE_UDPPORTS + CT_EMULE_MISCOPTIONS2. Base (no tags)
        //   is 1+16+4+2 + 4(tagcount) + 4(ip) + 2(port) = 33; the two 6-byte
        //   integer tags ([0x83][id][u32]) bring it to 45.
        let h = build_hello(&[0u8; 16], 0, 4672, "", true);
        assert_eq!(h.len(), 45);
        assert_eq!(h[0], 16u8);
        assert_eq!(&h[23..27], &2u32.to_le_bytes()); // tag count = 2
        // CT_EMULE_UDPPORTS: Kad port in the high 16 bits, client-UDP 0 low.
        assert_eq!(h[27], TAGTYPE_UINT32 | 0x80);
        assert_eq!(h[28], CT_EMULE_UDPPORTS);
        assert_eq!(&h[29..33], &(4672u32 << 16).to_le_bytes());
        // CT_EMULE_MISCOPTIONS2: crypt-supported (7) + requested (8) + large
        // files (4) + Kad v9 → 0x199.
        assert_eq!(h[33], TAGTYPE_UINT32 | 0x80);
        assert_eq!(h[34], CT_EMULE_MISCOPTIONS2);
        assert_eq!(&h[35..39], &HELLO_MISC_OPTIONS2.to_le_bytes());
        assert_eq!(HELLO_MISC_OPTIONS2, 0x199);
        assert_eq!((HELLO_MISC_OPTIONS2 >> 7) & 1, 1, "SupportsCryptLayer set");
    }

    #[test]
    fn test_build_hello_name_tag() {
        // With a nickname: CT_NAME (ascending id), CT_EMULE_UDPPORTS, MISCOPTIONS2.
        //   base 33 + CT_NAME(1+1+2+5=9) + 6 + 6 = 54.
        let h = build_hello(&[0u8; 16], 0, 4672, "rucio", true);
        assert_eq!(h.len(), 54);
        assert_eq!(&h[23..27], &3u32.to_le_bytes()); // tag count = 3
        // CT_NAME first.
        assert_eq!(h[27], TAGTYPE_STRING | 0x80); // special 1-byte name
        assert_eq!(h[28], 0x01); // CT_NAME
        assert_eq!(&h[29..31], &5u16.to_le_bytes()); // string length
        assert_eq!(&h[31..36], b"rucio");
        // CT_EMULE_UDPPORTS follows.
        assert_eq!(h[36], TAGTYPE_UINT32 | 0x80);
        assert_eq!(h[37], CT_EMULE_UDPPORTS);
        assert_eq!(&h[38..42], &(4672u32 << 16).to_le_bytes());
        // CT_EMULE_MISCOPTIONS2 last.
        assert_eq!(h[42], TAGTYPE_UINT32 | 0x80);
        assert_eq!(h[43], CT_EMULE_MISCOPTIONS2);
        assert_eq!(&h[44..48], &HELLO_MISC_OPTIONS2.to_le_bytes());
    }

    #[test]
    fn hello_answer_omits_hash_size_prefix() {
        // OP_HELLOANSWER must NOT carry the leading hash-size byte that OP_HELLO
        // does; including it shifts every field by one and the peer abandons the
        // upload without ever sending a file request.
        let hash = [0xabu8; 16];
        let hello = build_hello(&hash, 4662, 4672, "", true);
        let answer = build_hello(&hash, 4662, 4672, "", false);
        assert_eq!(hello.len(), answer.len() + 1);
        assert_eq!(hello[0], 16u8); // HELLO keeps the size prefix
        assert_eq!(&answer[..16], &hash); // ANSWER starts at the user hash
        assert_eq!(&hello[1..], &answer[..]); // identical bodies otherwise
    }

    #[test]
    fn test_obf_key_derivation() {
        let peer_hash = [0xABu8; 16];
        let rand = [0x01, 0x02, 0x03, 0x04];
        let send = tcp_obf_rc4_key(&peer_hash, MAGIC_REQUESTER, &rand);
        // Key is a 16-byte MD5 — just verify it's not all zeros.
        assert_ne!(send, [0u8; 16]);
        // Same inputs → same key (deterministic).
        assert_eq!(send, tcp_obf_rc4_key(&peer_hash, MAGIC_REQUESTER, &rand));
        // The per-direction magic byte must yield a *different* key, otherwise
        // send and receive would share a keystream (the bug this fixes).
        let recv = tcp_obf_rc4_key(&peer_hash, MAGIC_SERVER, &rand);
        assert_ne!(send, recv);
    }

    #[test]
    fn test_obf_negotiation_header() {
        // Negotiation request: marker(1) + rand(4) plaintext, then RC4send over
        // SYNC(4) + method(1) + method(1) + pad_len(1) = 12 bytes total, no padding.
        let peer_hash = [0u8; 16];
        let rand = random_tcp_key();
        let mut send = Rc4::new(&tcp_obf_rc4_key(&peer_hash, MAGIC_REQUESTER, &rand));
        let mut header = Vec::new();
        header.push(obf_marker_byte());
        header.extend_from_slice(&rand);
        let mut enc = Vec::new();
        enc.extend_from_slice(&MAGICVALUE_SYNC.to_le_bytes());
        enc.push(ENM_OBFUSCATION);
        enc.push(ENM_OBFUSCATION);
        enc.push(0);
        send.apply(&mut enc);
        header.extend_from_slice(&enc);
        assert_eq!(header.len(), 12);
        // The marker must not collide with a protocol header byte.
        assert!(!matches!(header[0], 0xe3 | 0xd4 | 0xc5));
        // Decrypting the encrypted tail with the matching key restores the magic.
        let mut dec = header[5..].to_vec();
        Rc4::new(&tcp_obf_rc4_key(&peer_hash, MAGIC_REQUESTER, &rand)).apply(&mut dec);
        assert_eq!(&dec[..4], &MAGICVALUE_SYNC.to_le_bytes());
    }

    /// Full obfuscated handshake against a real localhost socket: a requester
    /// (mirroring `connect_obfuscated`) negotiates with `negotiate_inbound_
    /// obfuscation` and a HELLO frame round-trips both ways. This is the real
    /// guard for keystream alignment — the part most likely to silently break.
    #[tokio::test]
    async fn inbound_obfuscation_roundtrip() {
        let our_hash = [0x5au8; 16];
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        // Receiver: negotiate as server, read the HELLO, echo it as HELLOANSWER.
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut ciphers =
                negotiate_inbound_obfuscation(&mut stream, &our_hash, None, Duration::from_secs(5))
                    .await
                    .unwrap();
            assert!(ciphers.is_obfuscated(), "server must detect obfuscation");
            let (_p, opcode, payload) = read_frame(&mut stream, &mut ciphers).await.unwrap();
            assert_eq!(opcode, OP_HELLO);
            write_frame(&mut stream, &mut ciphers, OP_HELLOANSWER, &payload)
                .await
                .unwrap();
        });

        // Requester: mirror connect_obfuscated, keyed to the receiver's hash.
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let rand = random_tcp_key();
        let mut send = Rc4::new(&tcp_obf_rc4_key(&our_hash, MAGIC_REQUESTER, &rand));
        let mut recv = Rc4::new(&tcp_obf_rc4_key(&our_hash, MAGIC_SERVER, &rand));
        send.discard(1024);
        recv.discard(1024);
        let mut header = vec![obf_marker_byte()];
        header.extend_from_slice(&rand);
        let mut enc = Vec::new();
        enc.extend_from_slice(&MAGICVALUE_SYNC.to_le_bytes());
        enc.push(ENM_OBFUSCATION);
        enc.push(ENM_OBFUSCATION);
        enc.push(0);
        send.apply(&mut enc);
        header.extend_from_slice(&enc);
        stream.write_all(&header).await.unwrap();

        // Read the server's negotiation response: SYNC(4) + method(1) + pad_len(1).
        let mut resp = [0u8; 6];
        stream.read_exact(&mut resp).await.unwrap();
        recv.apply(&mut resp);
        assert_eq!(&resp[..4], &MAGICVALUE_SYNC.to_le_bytes());
        assert_eq!(resp[5], 0);

        // A HELLO frame must survive both encryption directions intact.
        let mut ciphers = ObfCiphers {
            send: Some(send),
            recv: Some(recv),
        };
        let hello = build_hello(&[0x11u8; 16], 4662, 4672, "tester", true);
        write_frame(&mut stream, &mut ciphers, OP_HELLO, &hello)
            .await
            .unwrap();
        let (_p, opcode, payload) = read_frame(&mut stream, &mut ciphers).await.unwrap();
        assert_eq!(opcode, OP_HELLOANSWER);
        assert_eq!(payload, hello, "payload must round-trip through RC4");

        server.await.unwrap();
    }

    /// A peer that found us as a Kad source published for ed3k discovery (§14) keys
    /// its obfuscation to our *announce* hash, not our credit hash. The server, given
    /// a different credit `our_hash`, still negotiates because it accepts the announce
    /// hash as a second candidate — and a HELLO round-trips over the keystream.
    #[tokio::test]
    async fn inbound_obfuscation_accepts_announce_hash() {
        let credit_hash = [0x5au8; 16];
        let announce_hash = [0xa7u8; 16]; // the derived §14.2 hash, distinct
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut ciphers = negotiate_inbound_obfuscation(
                &mut stream,
                &credit_hash,
                Some(&announce_hash),
                Duration::from_secs(5),
            )
            .await
            .unwrap();
            assert!(
                ciphers.is_obfuscated(),
                "server must accept the announce key"
            );
            let (_p, opcode, payload) = read_frame(&mut stream, &mut ciphers).await.unwrap();
            assert_eq!(opcode, OP_HELLO);
            write_frame(&mut stream, &mut ciphers, OP_HELLOANSWER, &payload)
                .await
                .unwrap();
        });

        // Requester keyed to the announce hash (what Kad handed it), not credit.
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let rand = random_tcp_key();
        let mut send = Rc4::new(&tcp_obf_rc4_key(&announce_hash, MAGIC_REQUESTER, &rand));
        let mut recv = Rc4::new(&tcp_obf_rc4_key(&announce_hash, MAGIC_SERVER, &rand));
        send.discard(1024);
        recv.discard(1024);
        let mut header = vec![obf_marker_byte()];
        header.extend_from_slice(&rand);
        let mut enc = Vec::new();
        enc.extend_from_slice(&MAGICVALUE_SYNC.to_le_bytes());
        enc.push(ENM_OBFUSCATION);
        enc.push(ENM_OBFUSCATION);
        enc.push(0);
        send.apply(&mut enc);
        header.extend_from_slice(&enc);
        stream.write_all(&header).await.unwrap();

        let mut resp = [0u8; 6];
        stream.read_exact(&mut resp).await.unwrap();
        recv.apply(&mut resp);
        assert_eq!(&resp[..4], &MAGICVALUE_SYNC.to_le_bytes());

        let mut ciphers = ObfCiphers {
            send: Some(send),
            recv: Some(recv),
        };
        let hello = build_hello(&[0x11u8; 16], 4662, 4672, "tester", true);
        write_frame(&mut stream, &mut ciphers, OP_HELLO, &hello)
            .await
            .unwrap();
        let (_p, opcode, payload) = read_frame(&mut stream, &mut ciphers).await.unwrap();
        assert_eq!(opcode, OP_HELLOANSWER);
        assert_eq!(payload, hello, "payload must round-trip through RC4");

        server.await.unwrap();
    }

    /// A plaintext stream (first byte is a protocol header) is detected as such:
    /// the negotiator consumes nothing and returns no-op ciphers, so the regular
    /// frame reader sees the untouched frame.
    #[tokio::test]
    async fn inbound_plaintext_passthrough() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut ciphers = negotiate_inbound_obfuscation(
                &mut stream,
                &[0u8; 16],
                None,
                Duration::from_secs(5),
            )
            .await
            .unwrap();
            assert!(!ciphers.is_obfuscated(), "0xe3 first byte is plaintext");
            let (proto, opcode, _payload) = read_frame(&mut stream, &mut ciphers).await.unwrap();
            assert_eq!(proto, PROTO_ED2K);
            assert_eq!(opcode, OP_HELLO);
        });

        let mut stream = TcpStream::connect(addr).await.unwrap();
        let mut ciphers = ObfCiphers::default();
        let hello = build_hello(&[0u8; 16], 4662, 4672, "", true);
        write_frame(&mut stream, &mut ciphers, OP_HELLO, &hello)
            .await
            .unwrap();
        server.await.unwrap();
    }

    /// Regression guard for contested-slot downloads: a peer that grants an
    /// upload slot and then rotates us back onto its queue with OP_OUTOFPARTREQS
    /// (eMule's score/time slot rotation) must not stall the transfer. Before the
    /// fix, `download_range` treated 0x57 as an unknown opcode, blocked until the
    /// read timed out, and the caller reconnected — resetting our queue position
    /// forever. Now it must re-enter the queue on the same connection and resume.
    #[tokio::test]
    async fn download_range_recovers_from_out_of_part_reqs() {
        let data = sample_payload(100_000);
        let len = data.len() as u64;
        let hash = [0u8; 16];

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        // Peer: on the first REQUESTPARTS, bump us (OP_OUTOFPARTREQS). Like real
        // eMule (`SendOutOfPartReqsAndAddToWaitingQueue` → `AddClientToQueue`),
        // the uploader re-queues us itself and re-ranks/re-grants spontaneously —
        // the downloader must NOT re-send STARTUPLOAD_REQ (that would trip the
        // reask-abuse ban), so the peer never waits for one here.
        let peer_data = data.clone();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut ciphers = ObfCiphers::default();

            let (_p, opcode, _payload) = read_frame(&mut stream, &mut ciphers).await.unwrap();
            assert_eq!(opcode, OP_REQUESTPARTS, "downloader asks for parts first");
            write_frame(&mut stream, &mut ciphers, OP_OUTOFPARTREQS, &[])
                .await
                .unwrap();

            // Rank the downloader on the extended protocol (OP_QUEUERANKING),
            // as the failing peer does, before finally granting the slot. The
            // downloader must recognise 0x60 as "still queued", not skip it.
            let mut ranking = vec![0u8; 12];
            ranking[..2].copy_from_slice(&3u16.to_le_bytes()); // rank 3
            write_frame_proto(
                &mut stream,
                &mut ciphers,
                PROTO_EMULE,
                OP_QUEUERANKING,
                &ranking,
            )
            .await
            .unwrap();
            write_frame(&mut stream, &mut ciphers, OP_ACCEPTUPLOAD_REQ, &[])
                .await
                .unwrap();

            let (_p, opcode, _payload) = read_frame(&mut stream, &mut ciphers).await.unwrap();
            assert_eq!(
                opcode, OP_REQUESTPARTS,
                "downloader re-requests after re-grant"
            );
            let mut part = Vec::with_capacity(24 + peer_data.len());
            part.extend_from_slice(&hash);
            part.extend_from_slice(&0u32.to_le_bytes()); // range start
            part.extend_from_slice(&(peer_data.len() as u32).to_le_bytes()); // range end
            part.extend_from_slice(&peer_data);
            write_frame(&mut stream, &mut ciphers, OP_SENDINGPART, &part)
                .await
                .unwrap();
        });

        let stream = TcpStream::connect(addr).await.unwrap();
        let mut session = Session {
            peer: "127.0.0.1:0".parse().unwrap(),
            download_id: 0,
            stream,
            op_timeout: Duration::from_secs(5),
            hash: Ed2kHash::from_bytes(hash),
            file_size: len,
            ciphers: ObfCiphers::default(),
            min_speed_bytes_per_sec: 0,
            plain_bytes: 0,
            compressed_file_bytes: 0,
            compressed_wire_bytes: 0,
            part_status: None,
        };

        let mut out = tokio::fs::File::from_std(tempfile::tempfile().unwrap());
        let received = session
            .download_range(0, len, None, &mut out, &mut |_| {}, || false)
            .await
            .expect("download must recover from OP_OUTOFPARTREQS and complete");
        assert_eq!(received, len);

        // The whole range must have landed on disk intact.
        out.seek(std::io::SeekFrom::Start(0)).await.unwrap();
        let mut got = Vec::new();
        out.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, data, "recovered transfer must reproduce the data");

        server.await.unwrap();
    }

    /// A4AF: after downloading file A, `switch_file` must fetch a *different*
    /// file B over the SAME connection (no new HELLO), resetting all per-file
    /// state. Mirrors eMule's instant re-accept for an already-downloading client
    /// that asks for another file (UploadQueue.cpp).
    #[tokio::test]
    async fn switch_file_serves_two_files_on_one_connection() {
        let data_a = sample_payload(50_000);
        let data_b = sample_payload(70_000);
        let (len_a, len_b) = (data_a.len() as u64, data_b.len() as u64);
        let hash_a = [0x0au8; 16];
        let hash_b = [0x0bu8; 16];

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accepts_srv = accepts.clone();
        let (da, db) = (data_a.clone(), data_b.clone());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            accepts_srv.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut ciphers = ObfCiphers::default();

            let send_part = |part_hash: &[u8; 16], payload: &[u8]| {
                let mut p = Vec::with_capacity(24 + payload.len());
                p.extend_from_slice(part_hash);
                p.extend_from_slice(&0u32.to_le_bytes()); // range start
                p.extend_from_slice(&(payload.len() as u32).to_le_bytes()); // range end
                p.extend_from_slice(payload);
                p
            };

            // File A: answer the parts request.
            let (_p, op, _) = read_frame(&mut stream, &mut ciphers).await.unwrap();
            assert_eq!(op, OP_REQUESTPARTS, "downloads A first");
            write_frame(
                &mut stream,
                &mut ciphers,
                OP_SENDINGPART,
                &send_part(&hash_a, &da),
            )
            .await
            .unwrap();

            // switch_file(B): FILEREQUEST(B) → ANSWER, STARTUPLOAD(B) → ACCEPT.
            let (_p, op, payload) = read_frame(&mut stream, &mut ciphers).await.unwrap();
            assert_eq!(op, OP_FILEREQUEST, "switch_file asks for the new file");
            assert_eq!(&payload, &hash_b, "FILEREQUEST carries B's hash");
            write_frame(&mut stream, &mut ciphers, OP_FILEREQUEST_ANSWER, &hash_b)
                .await
                .unwrap();
            let (_p, op, payload) = read_frame(&mut stream, &mut ciphers).await.unwrap();
            assert_eq!(
                op, OP_STARTUPLOAD_REQ,
                "switch_file requests the slot for B"
            );
            assert_eq!(&payload, &hash_b, "STARTUPLOAD carries B's hash");
            write_frame(&mut stream, &mut ciphers, OP_ACCEPTUPLOAD_REQ, &[])
                .await
                .unwrap();

            // File B: answer the parts request on the same stream.
            let (_p, op, _) = read_frame(&mut stream, &mut ciphers).await.unwrap();
            assert_eq!(op, OP_REQUESTPARTS, "downloads B on the reused connection");
            write_frame(
                &mut stream,
                &mut ciphers,
                OP_SENDINGPART,
                &send_part(&hash_b, &db),
            )
            .await
            .unwrap();
        });

        let stream = TcpStream::connect(addr).await.unwrap();
        let mut session = Session {
            peer: "127.0.0.1:0".parse().unwrap(),
            download_id: 0,
            stream,
            op_timeout: Duration::from_secs(5),
            hash: Ed2kHash::from_bytes(hash_a),
            file_size: len_a,
            ciphers: ObfCiphers::default(),
            min_speed_bytes_per_sec: 0,
            plain_bytes: 0,
            compressed_file_bytes: 0,
            compressed_wire_bytes: 0,
            part_status: None,
        };

        let mut out_a = tokio::fs::File::from_std(tempfile::tempfile().unwrap());
        assert_eq!(
            session
                .download_range(0, len_a, None, &mut out_a, &mut |_| {}, || false)
                .await
                .unwrap(),
            len_a
        );

        // Switch to file B on the SAME connection.
        session
            .switch_file(Ed2kHash::from_bytes(hash_b), len_b, 2, &mut |_| {})
            .await
            .expect("switch_file must ready file B on the warm connection");

        // Per-file state must have been reset by the switch.
        assert_eq!(session.hash.as_bytes(), &hash_b, "hash switched to B");
        assert_eq!(session.file_size, len_b, "file_size switched to B");
        assert!(session.part_status.is_none(), "part_status reset");

        let mut out_b = tokio::fs::File::from_std(tempfile::tempfile().unwrap());
        assert_eq!(
            session
                .download_range(0, len_b, None, &mut out_b, &mut |_| {}, || false)
                .await
                .unwrap(),
            len_b
        );
        // Byte counters are per-file: only B's bytes remain (A's were reset), so a
        // stale accumulation from A would show up here.
        assert_eq!(session.plain_bytes, len_b, "byte counters reset on switch");

        out_b.seek(std::io::SeekFrom::Start(0)).await.unwrap();
        let mut got_b = Vec::new();
        out_b.read_to_end(&mut got_b).await.unwrap();
        assert_eq!(
            got_b, data_b,
            "file B reproduced intact over the reused connection"
        );

        assert_eq!(
            accepts.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "both files served over a single accepted connection"
        );
        server.await.unwrap();
    }

    /// End-to-end proof of the *obfuscated data path*: a peer that speaks RC4 in
    /// both directions (as a real eMule does once the handshake agrees a key)
    /// must deliver OP_SENDINGPART bytes that decrypt intact. The handshake is
    /// already covered by the round-trip tests; this guards the transfer itself,
    /// where the keystream must stay aligned across a large, multi-block payload.
    #[tokio::test]
    async fn download_range_transfers_over_obfuscation() {
        let data = sample_payload(200_000); // spans several 10 KiB blocks
        let len = data.len() as u64;
        let hash = [0u8; 16];

        // Both sides derive the same two keys from a shared peer hash + rand and
        // discard the first 1024 keystream bytes, exactly like connect_obfuscated.
        // The peer's send key is the downloader's recv key, and vice versa.
        let peer_hash = [0x33u8; 16];
        let rand = [0x01u8, 0x02, 0x03, 0x04];
        let req_key = tcp_obf_rc4_key(&peer_hash, MAGIC_REQUESTER, &rand);
        let srv_key = tcp_obf_rc4_key(&peer_hash, MAGIC_SERVER, &rand);
        // Fresh keystream from key bytes, with eMule's 1024-byte TCP discard.
        fn stream_from(key: &[u8; 16]) -> Rc4 {
            let mut c = Rc4::new(key);
            c.discard(1024);
            c
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let peer_data = data.clone();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            // Peer side: send with the server key, receive with the requester key.
            let mut ciphers = ObfCiphers {
                send: Some(stream_from(&srv_key)),
                recv: Some(stream_from(&req_key)),
            };
            let (_p, opcode, _payload) = read_frame(&mut stream, &mut ciphers).await.unwrap();
            assert_eq!(opcode, OP_REQUESTPARTS, "downloader asks for parts first");
            let mut part = Vec::with_capacity(24 + peer_data.len());
            part.extend_from_slice(&hash);
            part.extend_from_slice(&0u32.to_le_bytes()); // range start
            part.extend_from_slice(&(peer_data.len() as u32).to_le_bytes()); // range end
            part.extend_from_slice(&peer_data);
            write_frame(&mut stream, &mut ciphers, OP_SENDINGPART, &part)
                .await
                .unwrap();
        });

        let stream = TcpStream::connect(addr).await.unwrap();
        let mut session = Session {
            peer: "127.0.0.1:0".parse().unwrap(),
            download_id: 0,
            stream,
            op_timeout: Duration::from_secs(5),
            hash: Ed2kHash::from_bytes(hash),
            file_size: len,
            // Downloader side: send with the requester key, receive with the server key.
            ciphers: ObfCiphers {
                send: Some(stream_from(&req_key)),
                recv: Some(stream_from(&srv_key)),
            },
            min_speed_bytes_per_sec: 0,
            plain_bytes: 0,
            compressed_file_bytes: 0,
            compressed_wire_bytes: 0,
            part_status: None,
        };
        assert!(
            session.is_obfuscated(),
            "test must exercise the obfuscated path"
        );

        let mut out = tokio::fs::File::from_std(tempfile::tempfile().unwrap());
        let received = session
            .download_range(0, len, None, &mut out, &mut |_| {}, || false)
            .await
            .expect("obfuscated transfer must complete");
        assert_eq!(received, len);

        out.seek(std::io::SeekFrom::Start(0)).await.unwrap();
        let mut got = Vec::new();
        out.read_to_end(&mut got).await.unwrap();
        assert_eq!(
            got, data,
            "obfuscated transfer must reproduce the data exactly"
        );

        server.await.unwrap();
    }

    #[tokio::test]
    async fn download_range_stops_cleanly_when_superseded() {
        // File spans more than one request batch (3 * 180 KiB), so there is a
        // window boundary where `superseded` is polled.
        let batch = 3 * 180 * 1024usize;
        let len = (batch + 60_000) as u64;
        let data = sample_payload(len as usize);
        let hash = [0u8; 16];

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let peer_data = data.clone();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut ciphers = ObfCiphers::default();
            let (_p, opcode, _payload) = read_frame(&mut stream, &mut ciphers).await.unwrap();
            assert_eq!(
                opcode, OP_REQUESTPARTS,
                "downloader asks for the first batch"
            );
            // Serve exactly the first batch, then go quiet. A superseded downloader
            // must stop at the boundary and never ask for the rest.
            let mut part = Vec::with_capacity(24 + batch);
            part.extend_from_slice(&hash);
            part.extend_from_slice(&0u32.to_le_bytes());
            part.extend_from_slice(&(batch as u32).to_le_bytes());
            part.extend_from_slice(&peer_data[..batch]);
            write_frame(&mut stream, &mut ciphers, OP_SENDINGPART, &part)
                .await
                .unwrap();
        });

        let stream = TcpStream::connect(addr).await.unwrap();
        let mut session = Session {
            peer: "127.0.0.1:0".parse().unwrap(),
            download_id: 0,
            stream,
            op_timeout: Duration::from_secs(5),
            hash: Ed2kHash::from_bytes(hash),
            file_size: len,
            ciphers: ObfCiphers::default(),
            min_speed_bytes_per_sec: 0,
            plain_bytes: 0,
            compressed_file_bytes: 0,
            compressed_wire_bytes: 0,
            part_status: None,
        };

        let mut out = tokio::fs::File::from_std(tempfile::tempfile().unwrap());
        // `superseded` reports another worker already finished this slice: the
        // download must stop at the first window boundary with `Superseded`.
        let err = session
            .download_range(0, len, None, &mut out, &mut |_| {}, || true)
            .await
            .expect_err("download must stop when superseded");
        assert!(err.is::<Superseded>(), "expected Superseded, got: {err}");
        server.abort();
    }

    // ── PackedReassembler ──────────────────────────────────────────────────

    use flate2::Compression;
    use flate2::write::ZlibEncoder;
    use std::io::Write as _;

    /// zlib-compress `data` the way an eMule peer would before fragmenting it.
    fn zlib_compress(data: &[u8]) -> Vec<u8> {
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(data).unwrap();
        enc.finish().unwrap()
    }

    /// Build a sample payload that barely compresses (incompressible), the
    /// real-world case where eMule still sends OP_PACKEDPART and the stream
    /// spans many fragments.
    fn sample_payload(len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
            .collect()
    }

    #[test]
    fn packed_reassembler_rejoins_fragments() {
        let original = sample_payload(200_000);
        let packed = zlib_compress(&original);
        let packed_size = packed.len();

        // Split into ~10 KB fragments, like eMule's CreatePackedPackets.
        let mut r = PackedReassembler::default();
        let mut out = None;
        let mut chunks = packed.chunks(10_240).peekable();
        while let Some(chunk) = chunks.next() {
            let res = r.push(4096, packed_size, chunk).unwrap();
            if chunks.peek().is_some() {
                // Not the last fragment — nothing decompressed yet.
                assert!(res.is_none(), "decompressed before all fragments arrived");
            } else {
                out = res;
            }
        }
        assert_eq!(out.as_deref(), Some(original.as_slice()));
    }

    #[test]
    fn packed_reassembler_handles_single_fragment() {
        let original = sample_payload(500);
        let packed = zlib_compress(&original);
        let mut r = PackedReassembler::default();
        let out = r.push(0, packed.len(), &packed).unwrap();
        assert_eq!(out.as_deref(), Some(original.as_slice()));
    }

    #[test]
    fn packed_reassembler_discards_incomplete_block_on_new_key() {
        let block_a = zlib_compress(&sample_payload(50_000));
        let block_b_data = sample_payload(20_000);
        let block_b = zlib_compress(&block_b_data);

        let mut r = PackedReassembler::default();
        // Feed only the first fragment of block A — it stays incomplete.
        assert!(
            r.push(0, block_a.len(), &block_a[..1024])
                .unwrap()
                .is_none()
        );

        // A different (start, packed_size) starts block B, discarding A.
        let mut out = None;
        let mut chunks = block_b.chunks(4096).peekable();
        while let Some(chunk) = chunks.next() {
            let res = r.push(99_999, block_b.len(), chunk).unwrap();
            if chunks.peek().is_none() {
                out = res;
            }
        }
        assert_eq!(out.as_deref(), Some(block_b_data.as_slice()));
    }

    #[test]
    fn packed_reassembler_errors_on_corrupt_stream() {
        // Bytes that are not a valid zlib stream must surface as an error.
        let garbage = vec![0xde, 0xad, 0xbe, 0xef, 0x00, 0x11, 0x22, 0x33];
        let mut r = PackedReassembler::default();
        let res = r.push(0, garbage.len(), &garbage);
        assert!(res.is_err(), "expected corrupt stream to error");
        // After an error the reassembler is reset and ready for a new block.
        let good = zlib_compress(b"hello world");
        let out = r.push(0, good.len(), &good).unwrap();
        assert_eq!(out.as_deref(), Some(b"hello world".as_slice()));
    }

    #[test]
    fn packed_reassembler_rejects_decompression_bomb() {
        // A tiny zlib stream that inflates far beyond a legitimate block (a
        // highly-compressible payload well over MAX_PACKED_UNPACKED). The
        // reassembler must reject it instead of growing the output unbounded.
        let bomb = zlib_compress(&vec![0u8; MAX_PACKED_UNPACKED + 50_000]);
        assert!(
            bomb.len() <= MAX_PACKED_PACKED,
            "the compressed bomb must be small enough to pass the packed-size gate"
        );
        let mut r = PackedReassembler::default();
        let res = r.push(0, bomb.len(), &bomb);
        assert!(
            res.is_err(),
            "expected an over-expanding stream to be rejected"
        );
        // The reassembler is reset and still works for a legitimate block.
        let good = zlib_compress(b"after the bomb");
        let out = r.push(0, good.len(), &good).unwrap();
        assert_eq!(out.as_deref(), Some(b"after the bomb".as_slice()));
    }

    #[test]
    fn packed_reassembler_rejects_oversized_declared_size() {
        // A declared packed size beyond the cap is refused before any buffering,
        // so a peer cannot grow the reassembly buffer by dribbling fragments.
        let mut r = PackedReassembler::default();
        let res = r.push(0, MAX_PACKED_PACKED + 1, &[0u8; 16]);
        assert!(
            res.is_err(),
            "expected an oversized packed_size to be rejected"
        );
        assert!(r.buf.is_empty(), "nothing should have been buffered");
    }

    #[test]
    fn packed_reassembler_accepts_largest_legitimate_block() {
        // Three full ~180 KB windows served as one contiguous block is the
        // largest a well-behaved peer sends; it must still be accepted.
        let original = sample_payload(3 * 180 * 1024);
        let packed = zlib_compress(&original);
        let mut r = PackedReassembler::default();
        let out = r.push(0, packed.len(), &packed).unwrap();
        assert_eq!(out.as_deref(), Some(original.as_slice()));
    }

    // ── place_block (out-of-order assembly) ─────────────────────────────────

    /// Regression test for the bug where eMule blocks arriving out of order
    /// corrupted the assembled file. `place_block` seeks to each block's
    /// absolute offset, so the on-disk bytes must end up in order regardless of
    /// the arrival order.
    #[tokio::test]
    async fn place_block_reorders_out_of_order_blocks() {
        let data = sample_payload(1000);
        let expected_part_hash: Option<[u8; 16]> = Some(Md4::digest(&data).into());

        // Single small part: start = 0, end = 1000.
        let start = 0u64;
        let end = 1000u64;
        let mut cursor = std::io::Cursor::new(Vec::<u8>::new());

        let mut current_part_start = 0u64;
        let mut part_end = 1000u64;
        let mut part_len = 1000usize;
        let mut part_buf = vec![0u8; 1000];
        let mut part_filled = 0u64;
        let mut total_filled = 0u64;

        let mut events: Vec<DownloadEvent> = Vec::new();
        let mut on_event = |e| events.push(e);

        // Deliver 10 blocks of 100 bytes each, in reverse order (offset 900
        // first, ..., offset 0 last).
        for off in (0..1000usize).step_by(100).rev() {
            let range_start = off as u64;
            place_block(
                &mut cursor,
                start,
                end,
                expected_part_hash,
                range_start,
                &data[off..off + 100],
                &mut current_part_start,
                &mut part_end,
                &mut part_len,
                &mut part_buf,
                &mut part_filled,
                &mut total_filled,
                &mut on_event,
            )
            .await
            .unwrap();
        }

        // 1. The file holds `data` in the correct order despite reverse arrival.
        assert_eq!(cursor.get_ref(), &data);

        // 2. Byte counters reflect a fully completed part: the part is done and
        //    we have advanced past the end of the range. (`part_filled` is only
        //    reset when a *next* part starts; here the part is the last one, so
        //    it stays at the full part length.)
        assert_eq!(total_filled, 1000);
        assert_eq!(current_part_start, 1000);
        assert_eq!(current_part_start, end, "advanced past the final part");

        // 3. Exactly one ChunkVerified for part 0 and no ChunkFailed.
        let verified: Vec<usize> = events
            .iter()
            .filter_map(|e| match e {
                DownloadEvent::ChunkVerified { part_index } => Some(*part_index),
                _ => None,
            })
            .collect();
        assert_eq!(verified, vec![0]);
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, DownloadEvent::ChunkFailed { .. })),
            "no ChunkFailed expected on a good part"
        );
    }

    /// A wrong expected hash for the completed part must surface a
    /// [`ChunkHashMismatch`] error and emit [`DownloadEvent::ChunkFailed`].
    #[tokio::test]
    async fn place_block_detects_corrupt_part() {
        let data = sample_payload(1000);
        let expected_part_hash: Option<[u8; 16]> = Some([0xAA; 16]); // wrong hash

        let start = 0u64;
        let end = 1000u64;
        let mut cursor = std::io::Cursor::new(Vec::<u8>::new());

        let mut current_part_start = 0u64;
        let mut part_end = 1000u64;
        let mut part_len = 1000usize;
        let mut part_buf = vec![0u8; 1000];
        let mut part_filled = 0u64;
        let mut total_filled = 0u64;

        let mut events: Vec<DownloadEvent> = Vec::new();
        let mut on_event = |e| events.push(e);

        let mut result = Ok(());
        for off in (0..1000usize).step_by(100).rev() {
            let range_start = off as u64;
            result = place_block(
                &mut cursor,
                start,
                end,
                expected_part_hash,
                range_start,
                &data[off..off + 100],
                &mut current_part_start,
                &mut part_end,
                &mut part_len,
                &mut part_buf,
                &mut part_filled,
                &mut total_filled,
                &mut on_event,
            )
            .await;
        }

        // The call completing the part must fail with ChunkHashMismatch.
        let err = result.expect_err("corrupt part must error");
        let mismatch = err
            .downcast_ref::<ChunkHashMismatch>()
            .expect("error should be a ChunkHashMismatch");
        assert_eq!(mismatch.part_index, 0);

        // And a ChunkFailed event for part 0 must have been emitted.
        assert!(
            events
                .iter()
                .any(|e| matches!(e, DownloadEvent::ChunkFailed { part_index: 0 })),
            "expected ChunkFailed {{ part_index: 0 }}"
        );
    }
}
