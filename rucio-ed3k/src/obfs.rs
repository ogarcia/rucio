//! The `quic-obfs` datagram layer (§4.3–4.5).
//!
//! Every ed3k UDP datagram is wrapped so that QUIC's fixed bytes disappear and
//! the handshake size can be shaped: QUIC never sees the wire bytes directly.
//! The wrapper is
//!
//! ```text
//!   salt(8) ‖ mask( magic(4) ‖ kp(1) ‖ pad(pad_len) ‖ body )
//! ```
//!
//! where the mask is a BLAKE3 keyed-XOF keystream derived from the receiver's
//! node-ID prefix (`obf_id`), the direction and the per-datagram salt. It is
//! obfuscation, not secrecy — the key material is public; confidentiality comes
//! from TLS inside QUIC. Unmasking only demultiplexes.
//!
//! This module is pure codec + key derivation, checked against ed3k's published
//! test vectors. Binding it to a real UDP socket (and the per-source
//! anti-flood accounting of §4.4) happens when QUIC is attached in a later
//! milestone.

use std::collections::BTreeMap;

/// `magic` (§4.3): `"e3k"` and the wire version byte, checked after unmasking.
pub const MAGIC: [u8; 4] = [0x65, 0x33, 0x6b, 0x01];

/// Direction byte entering the key: `0x00` for a datagram **to** the node that
/// accepted the connection, `0x01` for one **from** it. A `PROBE` is always keyed
/// to its receiver with [`DIR_TO`].
pub const DIR_TO: u8 = 0x00;
/// See [`DIR_TO`].
pub const DIR_FROM: u8 = 0x01;

/// Datagram kind (`kp` bits 7-6, §4.3).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// One QUIC datagram holding one short-header packet (bulk data).
    Data = 0,
    /// One QUIC datagram containing a long-header packet (handshake).
    Handshake = 1,
    /// A piece of a `Handshake` datagram, for size shaping (§4.4).
    Fragment = 2,
    /// `nonce(8)`, for hole punching and reachability tests (§9).
    Probe = 3,
}

impl Kind {
    fn from_bits(v: u8) -> Kind {
        match v & 0b11 {
            0 => Kind::Data,
            1 => Kind::Handshake,
            2 => Kind::Fragment,
            _ => Kind::Probe,
        }
    }
}

/// The 16-byte network id (§4.3): `derive_key("ed3k v1 net", name)[0..16)`. The
/// public network has no name and contributes nothing to the key, so callers pass
/// an empty slice as `net_id` there rather than this value.
pub fn net_id(name: &[u8]) -> [u8; 16] {
    let h = blake3::derive_key("ed3k v1 net", name);
    let mut id = [0u8; 16];
    id.copy_from_slice(&h[..16]);
    id
}

/// Derive a datagram's obfuscation key (§4.3):
/// `derive_key("ed3k v1 obfs", net_id ‖ obf_id ‖ dir ‖ salt)`. For the public
/// network `net_id` is empty.
pub fn obfs_key(net_id: &[u8], obf_id: &[u8; 12], dir: u8, salt: &[u8; 8]) -> [u8; 32] {
    let mut preimage = Vec::with_capacity(net_id.len() + 12 + 1 + 8);
    preimage.extend_from_slice(net_id);
    preimage.extend_from_slice(obf_id);
    preimage.push(dir);
    preimage.extend_from_slice(salt);
    blake3::derive_key("ed3k v1 obfs", &preimage)
}

/// Fill `out` with the masking keystream: BLAKE3 keyed-XOF over an empty message
/// with `key` (§4.3).
pub fn keystream(key: &[u8; 32], out: &mut [u8]) {
    blake3::Hasher::new_keyed(key).finalize_xof().fill(out);
}

/// Bytes of `plain` (`magic ‖ kp ‖ pad ‖ body`) that are masked. Every kind masks
/// the whole plaintext except `Data`, which masks only the 5-byte header, the
/// padding and the first 64 bytes of the QUIC packet — the rest is AEAD
/// ciphertext already (§4.3).
fn mask_len(kind: Kind, pad_len: usize, body_len: usize) -> usize {
    let header = MAGIC.len() + 1; // magic ‖ kp
    match kind {
        Kind::Data => header + pad_len + body_len.min(64),
        _ => header + pad_len + body_len,
    }
}

/// Build a wire datagram (§4.3): choose `salt` and `pad` (the caller supplies
/// both, random on the wire), frame `body`, and mask. `pad` must be at most 63
/// bytes.
pub fn seal(
    kind: Kind,
    net_id: &[u8],
    obf_id: &[u8; 12],
    dir: u8,
    salt: &[u8; 8],
    pad: &[u8],
    body: &[u8],
) -> Vec<u8> {
    assert!(pad.len() <= 63, "pad_len must fit in 6 bits");
    let kp = ((kind as u8) << 6) | pad.len() as u8;

    let mut plain = Vec::with_capacity(MAGIC.len() + 1 + pad.len() + body.len());
    plain.extend_from_slice(&MAGIC);
    plain.push(kp);
    plain.extend_from_slice(pad);
    plain.extend_from_slice(body);

    let ml = mask_len(kind, pad.len(), body.len());
    let mut ks = vec![0u8; ml];
    keystream(&obfs_key(net_id, obf_id, dir, salt), &mut ks);
    for (p, k) in plain[..ml].iter_mut().zip(&ks) {
        *p ^= *k;
    }

    let mut datagram = Vec::with_capacity(salt.len() + plain.len());
    datagram.extend_from_slice(salt);
    datagram.extend_from_slice(&plain);
    datagram
}

/// A datagram unmasked with a candidate key.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Opened {
    /// The datagram kind.
    pub kind: Kind,
    /// The random padding (its length is `kp`'s low 6 bits).
    pub pad: Vec<u8>,
    /// The payload after the padding: a QUIC datagram, a fragment body or a
    /// probe nonce, depending on `kind`.
    pub body: Vec<u8>,
}

/// Unmask a wire datagram with a candidate key (receiver side, §4.5). Returns
/// `None` when the datagram is too short or does not carry [`MAGIC`] under this
/// key — i.e. it is not ours under this key and the caller tries the next step.
pub fn open(datagram: &[u8], net_id: &[u8], obf_id: &[u8; 12], dir: u8) -> Option<Opened> {
    const HEADER: usize = MAGIC.len() + 1;
    if datagram.len() < 8 + HEADER {
        return None;
    }
    let salt: [u8; 8] = datagram[0..8].try_into().ok()?;
    let masked = &datagram[8..];

    let key = obfs_key(net_id, obf_id, dir, &salt);
    let mut ks = vec![0u8; masked.len()];
    keystream(&key, &mut ks);

    // Unmask the header first (steps of §4.5 only need the first 5 bytes to check
    // magic and read kp).
    let mut header = [0u8; HEADER];
    for i in 0..HEADER {
        header[i] = masked[i] ^ ks[i];
    }
    if header[..MAGIC.len()] != MAGIC {
        return None;
    }
    let kp = header[MAGIC.len()];
    let kind = Kind::from_bits(kp >> 6);
    let pad_len = (kp & 0b0011_1111) as usize;
    let body_len = masked.len().checked_sub(HEADER + pad_len)?;

    let ml = mask_len(kind, pad_len, body_len);
    let mut plain = masked.to_vec();
    for (p, k) in plain[..ml].iter_mut().zip(&ks) {
        *p ^= *k;
    }

    Some(Opened {
        kind,
        pad: plain[HEADER..HEADER + pad_len].to_vec(),
        body: plain[HEADER + pad_len..].to_vec(),
    })
}

/// Build a `Fragment` body (§4.3): `msg_id ‖ frag ‖ piece`, where `frag` packs
/// `idx` in bits 7-4 and `total` in bits 3-0. The caller seals this as a
/// [`Kind::Fragment`] datagram. `total` must be 2..=15 and `idx` below `total`.
pub fn fragment_body(msg_id: u8, idx: u8, total: u8, piece: &[u8]) -> Vec<u8> {
    debug_assert!((2..=15).contains(&total) && idx < total);
    let mut b = Vec::with_capacity(2 + piece.len());
    b.push(msg_id);
    b.push((idx << 4) | total);
    b.extend_from_slice(piece);
    b
}

/// Reassembles the pieces of one fragmented handshake into the QUIC datagram they
/// carry (§4.4). It holds the pieces of a single `(source, msg_id)`; the caller
/// keys a map by source address and port and applies the §4.4 anti-flood bounds
/// around it when the socket is wired up.
#[derive(Default)]
pub struct Reassembler {
    msg_id: Option<u8>,
    total: Option<u8>,
    pieces: BTreeMap<u8, Vec<u8>>,
}

impl Reassembler {
    /// A fresh, empty reassembler.
    pub fn new() -> Self {
        Self::default()
    }

    /// Offer a `Fragment` body (as [`Opened::body`]). Returns the joined QUIC
    /// datagram once every `idx` of the set has arrived, else `None`. A body with
    /// `total < 2`, `idx >= total`, or a `msg_id`/`total` disagreeing with the
    /// pieces already held is dropped (§4.4); the first piece fixes both.
    pub fn offer(&mut self, body: &[u8]) -> Option<Vec<u8>> {
        if body.len() < 2 {
            return None;
        }
        let msg_id = body[0];
        let frag = body[1];
        let idx = frag >> 4;
        let total = frag & 0x0f;
        if total < 2 || idx >= total {
            return None;
        }
        if *self.msg_id.get_or_insert(msg_id) != msg_id || *self.total.get_or_insert(total) != total
        {
            return None;
        }
        // Of two pieces with one idx the first counts (§4.4).
        self.pieces.entry(idx).or_insert_with(|| body[2..].to_vec());

        if self.pieces.len() as u8 != total {
            return None;
        }
        Some(self.pieces.values().flatten().copied().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::{node_id, obf_id};

    // The sample node whose obf_id keys every datagram vector (§6.1, §4.3).
    fn sample_obf_id() -> [u8; 12] {
        let pk = hex::decode("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a")
            .unwrap();
        obf_id(&node_id(&pk.try_into().unwrap()))
    }

    fn salt(h: &str) -> [u8; 8] {
        hex::decode(h).unwrap().try_into().unwrap()
    }

    #[test]
    fn net_id_matches_vector() {
        assert_eq!(
            hex::encode(net_id(b"ed3k test")),
            "19f07e3be153aed603e15b7c7c50ee13"
        );
    }

    #[test]
    fn keys_and_streams_match_vector() {
        let oid = sample_obf_id();
        let s = salt("0102030405060708");

        // Public network, dir 0x00.
        let k = obfs_key(&[], &oid, DIR_TO, &s);
        assert_eq!(
            hex::encode(k),
            "015bc0e543423a9ede489325944e161ff19848369026217d2944ecd547e08588"
        );
        let mut st = [0u8; 16];
        keystream(&k, &mut st);
        assert_eq!(hex::encode(st), "a2fc1a781aeacf37ad1b0d2e1112db08");

        // Public network, dir 0x01.
        let k = obfs_key(&[], &oid, DIR_FROM, &s);
        assert_eq!(
            hex::encode(k),
            "044d7656afac36bcaf6015a915045f7c3ce8f1da93d2cde4edfcde8285b62fe2"
        );
        keystream(&k, &mut st);
        assert_eq!(hex::encode(st), "483efeb0ed02110f46e2e17ffb58c1ee");

        // Test network "ed3k test", dir 0x00.
        let k = obfs_key(&net_id(b"ed3k test"), &oid, DIR_TO, &s);
        assert_eq!(
            hex::encode(k),
            "cf09d12875ae26aa9753d30b2841f2114549a29eb7e82ea736bc60f223c5009a"
        );
        keystream(&k, &mut st);
        assert_eq!(hex::encode(st), "465a4533e297e694061ded909b6cc21a");
    }

    /// Seal `plain = magic ‖ kp ‖ pad ‖ body` and compare the whole wire datagram,
    /// then open it back to the original body.
    fn check_datagram(
        kind: Kind,
        dir: u8,
        salt_hex: &str,
        pad_hex: &str,
        body_hex: &str,
        dg_hex: &str,
    ) {
        let oid = sample_obf_id();
        let s = salt(salt_hex);
        let pad = hex::decode(pad_hex).unwrap();
        let body = hex::decode(body_hex).unwrap();

        let dg = seal(kind, &[], &oid, dir, &s, &pad, &body);
        assert_eq!(hex::encode(&dg), dg_hex, "sealed datagram mismatch");

        let opened = open(&dg, &[], &oid, dir).expect("must open under its own key");
        assert_eq!(opened.kind, kind);
        assert_eq!(opened.pad, pad);
        assert_eq!(opened.body, body);
    }

    #[test]
    fn handshake_datagram_matches_vector() {
        check_datagram(
            Kind::Handshake,
            DIR_TO,
            "0102030405060708",
            "aabbcc",
            "c30102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f2021222324252627",
            "0102030405060708c7cf7179594074fb6e1a0f2d1517dd0fc6ac011ab50118d11530787ba50a25e1c3b67728c5e44ded1e3831c44199cce8",
        );
    }

    #[test]
    fn data_datagram_partial_mask_matches_vector() {
        // 80-byte packet: only header + pad + first 64 bytes are masked.
        check_datagram(
            Kind::Data,
            DIR_FROM,
            "3132333435363738",
            "f00f",
            "400102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f404142434445464748494a4b4c4d4e4f",
            "313233343536373859688f3efab84209604dd4fd78a27e225d9ee2a2a657f09908f07d24c828bba0d4f507ad8a6023682e43353f3168ba6744fbaf11f4265723f45897db07a553529bb86c05f5e723404142434445464748494a4b4c4d4e4f",
        );
    }

    #[test]
    fn probe_datagram_matches_vector() {
        check_datagram(
            Kind::Probe,
            DIR_TO,
            "4142434445464748",
            "99",
            "a1a2a3a4a5a6a7a8",
            "414243444546474860859be56816b55f2f5d527512f3",
        );
    }

    #[test]
    fn fragments_match_vector_and_reassemble() {
        let oid = sample_obf_id();
        let body = hex::decode(
            "c30102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f2021222324252627",
        )
        .unwrap();

        // Piece 0 of 2: first 15 bytes, msg_id 5c, pad dd ee.
        let f0 = fragment_body(0x5c, 0, 2, &body[..15]);
        let dg0 = seal(
            Kind::Fragment,
            &[],
            &oid,
            DIR_TO,
            &salt("1112131415161718"),
            &hex::decode("ddee").unwrap(),
            &f0,
        );
        assert_eq!(
            hex::encode(&dg0),
            "11121314151617187465c88fdaad03a9b0d3143a5d81e2e0c07e666be20cccf3"
        );

        // Piece 1 of 2: the other 25 bytes, msg_id 5c, no pad.
        let f1 = fragment_body(0x5c, 1, 2, &body[15..]);
        let dg1 = seal(
            Kind::Fragment,
            &[],
            &oid,
            DIR_TO,
            &salt("2122232425262728"),
            &[],
            &f1,
        );
        assert_eq!(
            hex::encode(&dg1),
            "2122232425262728f46df8f16fb1babe6be0094bff77f58100c67e8956f37dc665d51fade09f5560"
        );

        // Reassembling the two fragment bodies yields the handshake's QUIC datagram.
        let mut r = Reassembler::new();
        assert!(
            r.offer(&open(&dg1, &[], &oid, DIR_TO).unwrap().body)
                .is_none()
        );
        let joined = r
            .offer(&open(&dg0, &[], &oid, DIR_TO).unwrap().body)
            .expect("set complete after both pieces");
        assert_eq!(joined, body);
    }

    #[test]
    fn open_rejects_a_foreign_key() {
        // A datagram sealed to one obf_id does not carry magic under another.
        let oid = sample_obf_id();
        let dg = seal(
            Kind::Probe,
            &[],
            &oid,
            DIR_TO,
            &salt("4142434445464748"),
            &[0x99],
            &[0u8; 8],
        );
        let mut other = oid;
        other[0] ^= 0xFF;
        assert!(open(&dg, &[], &other, DIR_TO).is_none());
    }
}
