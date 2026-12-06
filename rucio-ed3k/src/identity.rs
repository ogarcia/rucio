//! ed3k node identity and the derived eD2K user hash (§6.1, §14.2).
//!
//! For file-exchange interop Rucio needs only two things from ed3k's identity
//! layer:
//!
//! 1. derive an ed3k node ID from an Ed25519 public key (§6.1), and
//! 2. recognise, in an eD2K user hash its eMule bridge already receives, that the
//!    peer also speaks ed3k and where to reach it (§14.2).
//!
//! No signing or key exchange happens here — that belongs to the transport in a
//! later milestone. `H` in the spec is BLAKE3 in `derive_key` mode with the given
//! context string.

/// A 16-byte ed3k node ID (§6.1).
pub type NodeId = [u8; 16];

/// A 16-byte eD2K user hash.
pub type UserHash = [u8; 16];

/// Derive the ed3k node ID from a 32-byte Ed25519 public key (§6.1):
/// the first 128 bits of `derive_key("ed3k v1 node id", public_key)`.
pub fn node_id(public_key: &[u8; 32]) -> NodeId {
    let h = blake3::derive_key("ed3k v1 node id", public_key);
    let mut id = [0u8; 16];
    id.copy_from_slice(&h[..16]);
    id
}

/// The `obf_id` (§4.3): the first 12 bytes of the node ID. It keys the
/// obfuscation keystream and is the prefix recoverable from an eD2K user hash
/// (§14.2), which is why the node ID is used 12 bytes wide there.
pub fn obf_id(node_id: &NodeId) -> [u8; 12] {
    let mut o = [0u8; 12];
    o.copy_from_slice(&node_id[..12]);
    o
}

/// Build the derived eD2K user hash a dual-protocol node advertises (§14.2).
///
/// Layout (byte indices):
/// ```text
///   0  1  2  3  4   5   6  7  8  9 10  11  12  13  14  15
///  N0 N1 N2 N3 N4  14  N5 N6 N7 N8 N9 N10 N11  c0 111  c1
/// ```
/// where `N` is the node ID and `(c0, c1) = derive_key("ed3k v1 ed2k user hash",
/// N[0..12))[0..2)`. Bytes 5 and 14 carry eMule's own client markers (14, 111),
/// so every eD2K client still classifies the peer as eMule.
pub fn derived_ed2k_user_hash(node_id: &NodeId) -> UserHash {
    let check = blake3::derive_key("ed3k v1 ed2k user hash", &node_id[..12]);
    let mut u = [0u8; 16];
    u[0..5].copy_from_slice(&node_id[0..5]);
    u[5] = 14;
    u[6..13].copy_from_slice(&node_id[5..12]);
    u[13] = check[0];
    u[14] = 111;
    u[15] = check[1];
    u
}

/// Try to recognise an eD2K user hash as an ed3k-capable peer's derived hash
/// (§14.2). On a match, returns the recovered 12-byte node-ID prefix (`obf_id`),
/// enough to build the first obfuscated datagram to that peer.
///
/// This is only a *hint*: one legacy hash in 65,536 matches by accident. A caller
/// MUST still fall back to eD2K when the ed3k handshake does not answer and MUST
/// NOT drop the source for a miss. After the ed3k handshake, the peer's real node
/// ID MUST start with the returned prefix (else it is not that peer).
pub fn recognise_ed2k_user_hash(u: &UserHash) -> Option<[u8; 12]> {
    if u[5] != 14 || u[14] != 111 {
        return None;
    }
    let mut n = [0u8; 12];
    n[0..5].copy_from_slice(&u[0..5]);
    n[5..12].copy_from_slice(&u[6..13]);
    let check = blake3::derive_key("ed3k v1 ed2k user hash", &n);
    if check[0] == u[13] && check[1] == u[15] {
        Some(n)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Reference values from ed3k-spec tests/vectors-v1.md (§6.1, §14.2), computed
    // against the sample public key (RFC 8032 test 1).
    const PUBKEY_HEX: &str = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
    const NODE_ID_HEX: &str = "cf617f4479e97358c9d31741900a90ae";
    const OBF_ID_HEX: &str = "cf617f4479e97358c9d31741";
    const USER_HASH_HEX: &str = "cf617f44790ee97358c9d31741c16f2e";

    fn pubkey() -> [u8; 32] {
        hex::decode(PUBKEY_HEX).unwrap().try_into().unwrap()
    }

    #[test]
    fn node_id_matches_vector() {
        let id = node_id(&pubkey());
        assert_eq!(hex::encode(id), NODE_ID_HEX);
        assert_eq!(hex::encode(obf_id(&id)), OBF_ID_HEX);
    }

    #[test]
    fn derived_user_hash_matches_vector() {
        let id = node_id(&pubkey());
        let u = derived_ed2k_user_hash(&id);
        assert_eq!(hex::encode(u), USER_HASH_HEX);
        // The eMule client markers the spec keeps as-is.
        assert_eq!(u[5], 14);
        assert_eq!(u[14], 111);
    }

    #[test]
    fn recognise_roundtrips_and_recovers_obf_id() {
        let id = node_id(&pubkey());
        let u = derived_ed2k_user_hash(&id);
        let recovered = recognise_ed2k_user_hash(&u).expect("own derived hash must be recognised");
        assert_eq!(recovered, obf_id(&id));
    }

    #[test]
    fn recognise_rejects_corrupted_hashes() {
        let id = node_id(&pubkey());
        let good = derived_ed2k_user_hash(&id);

        // A wrong check byte breaks the match (this is what makes a false positive
        // a 1-in-65,536 accident rather than a certainty).
        let mut bad_check = good;
        bad_check[13] ^= 0xFF;
        assert!(recognise_ed2k_user_hash(&bad_check).is_none());

        // A missing eMule marker is rejected outright.
        let mut bad_marker = good;
        bad_marker[5] = 0;
        assert!(recognise_ed2k_user_hash(&bad_marker).is_none());
    }
}
