//! The ed3k hash tree and range proof (§7.2, §12.4).
//!
//! ed3k identifies a file by the plain BLAKE3 root of its contents (§7.1) — the
//! same value Rucio stores as `root_hash`. For transfer it exchanges, per 256 KiB
//! block, that block's BLAKE3 chaining value, plus a `proof` of sibling values
//! linking a requested range back to the root (`HashRequest`/`HashAnswer`, §12.4).
//!
//! This module produces those block chaining values and proofs. It is the
//! foundation of the future `HashAnswer` encoder; here it exists so the interop
//! can be checked against ed3k's published test vectors before any wire code is
//! written. Rucio's own transfers keep using `rucio-core`'s `bao` helpers at
//! 1 MiB blocks; this is the 256 KiB view ed3k peers speak.
//!
//! The §12.4 tree is BLAKE3's own tree, built level by level from the block
//! chaining values: adjacent nodes are merged into a parent, and a partnerless
//! last node is carried up unchanged. Every parent below the root is a non-root
//! (chaining-value) node; only the single top node is finalised as the root.

use blake3::hazmat::{HasherExt, Mode, merge_subtrees_non_root, merge_subtrees_root};

/// ed3k block size (§7.2): 256 KiB = `2^8` BLAKE3 chunks of 1 KiB.
pub const BLOCK_LEN: usize = 256 * 1024;

/// The file root (§7.1): the plain BLAKE3 hash of the whole content, equal to
/// Rucio's `root_hash` and to what `b3sum` prints. Present so the equivalence is
/// explicit and testable; it needs no ed3k-specific computation.
pub fn root(data: &[u8]) -> blake3::Hash {
    blake3::hash(data)
}

/// Chaining value of block `index` (§12.4). A block's chaining value is that of
/// its 256 KiB subtree, hashed with the chunk counter of its first chunk in the
/// whole file — block `b` starts at chunk `256·b`, i.e. byte offset `b·256 KiB` —
/// not from zero. `bytes` is the block's content: 256 KiB, or shorter for the
/// file's last block.
pub fn block_cv(index: u64, bytes: &[u8]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.set_input_offset(index * BLOCK_LEN as u64);
    hasher.update(bytes);
    hasher.finalize_non_root()
}

/// Level 0 of the §12.4 tree: every 256 KiB block's chaining value, in order. The
/// last block may be shorter. Empty input yields no blocks. A file of one block
/// needs no hash exchange, but its single chaining value is still returned for
/// completeness.
pub fn block_cvs(data: &[u8]) -> Vec<[u8; 32]> {
    data.chunks(BLOCK_LEN)
        .enumerate()
        .map(|(i, b)| block_cv(i as u64, b))
        .collect()
}

/// Build the §12.4 tree levels from the block chaining values. `levels[0]` is the
/// input; each level above halves the count, carrying a partnerless last node up
/// unchanged. The top level holds the single node that *would* become the root
/// (computed here as a plain chaining value, since the proof never references it;
/// the real root is [`root`]). Returns an empty stack for a file of one block or
/// fewer, which needs no hash exchange.
pub fn tree_levels(block_cvs: &[[u8; 32]]) -> Vec<Vec<[u8; 32]>> {
    if block_cvs.len() <= 1 {
        return Vec::new();
    }
    let mut levels = vec![block_cvs.to_vec()];
    while levels.last().unwrap().len() > 1 {
        let cur = levels.last().unwrap();
        let mut next = Vec::with_capacity(cur.len().div_ceil(2));
        let mut j = 0;
        while j < cur.len() {
            if j + 1 < cur.len() {
                next.push(merge_subtrees_non_root(&cur[j], &cur[j + 1], Mode::Hash));
                j += 2;
            } else {
                next.push(cur[j]); // partnerless last node carried up unchanged
                j += 1;
            }
        }
        levels.push(next);
    }
    levels
}

/// Compute the §12.4 `proof` for the block range `first .. first + count`: the
/// sibling chaining values that link the range to the root, in the spec's order
/// (level by level from the leaves, left sibling before right at each level). A
/// level the range spans whole contributes nothing. `levels` comes from
/// [`tree_levels`]; `first + count` must not exceed the block count.
pub fn hash_proof(levels: &[Vec<[u8; 32]>], first: u64, count: u64) -> Vec<[u8; 32]> {
    debug_assert!(count >= 1);
    let mut proof = Vec::new();
    let mut a = first;
    let mut b = first + count - 1;
    // Iterate every level below the root (the last entry of `levels` is the
    // single root-level node, which has no sibling to contribute).
    let below_root = levels.len().saturating_sub(1);
    for level in &levels[..below_root] {
        if !a.is_multiple_of(2) {
            proof.push(level[(a - 1) as usize]); // left sibling of the range's first node
        }
        if b.is_multiple_of(2) && (b as usize + 1) < level.len() {
            proof.push(level[(b + 1) as usize]); // right sibling of the range's last node
        }
        a /= 2;
        b /= 2;
    }
    proof
}

/// Reconstruct the file root from the complete list of block chaining values
/// (§12.4, receiver side) — the inverse of [`block_cvs`] plus the tree. A
/// downloader that fetched every block's chaining value (a `HashRequest` with an
/// empty `proof`) checks the set against the file's known root with this, then
/// trusts each block's data by comparing its own [`block_cv`] to the matching
/// entry. `cvs` must hold at least two blocks: a file of one block (or fewer)
/// needs no hash exchange, its root being the plain block hash ([`root`]).
pub fn root_from_block_cvs(cvs: &[[u8; 32]]) -> blake3::Hash {
    assert!(cvs.len() >= 2, "a file of one block needs no hash exchange");
    let split = largest_pow2_below(cvs.len());
    let left = subtree_cv(&cvs[..split]);
    let right = subtree_cv(&cvs[split..]);
    merge_subtrees_root(&left, &right, Mode::Hash)
}

/// The chaining value of the BLAKE3 subtree covering `cvs` (a left-balanced tree:
/// the left child is the largest power-of-two prefix). A single node is its own
/// chaining value.
fn subtree_cv(cvs: &[[u8; 32]]) -> [u8; 32] {
    if cvs.len() == 1 {
        return cvs[0];
    }
    let split = largest_pow2_below(cvs.len());
    let left = subtree_cv(&cvs[..split]);
    let right = subtree_cv(&cvs[split..]);
    merge_subtrees_non_root(&left, &right, Mode::Hash)
}

/// The largest power of two strictly less than `n` (for `n >= 2`): the leaf count
/// of a BLAKE3 subtree's left child.
fn largest_pow2_below(n: usize) -> usize {
    let mut p = 1;
    while p < n {
        p <<= 1;
    }
    p >> 1
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The byte pattern every §12.4 vector uses: byte `i` = `(i / 256) mod 251`.
    fn ramp(len: usize) -> Vec<u8> {
        (0..len).map(|i| ((i / 256) % 251) as u8).collect()
    }

    fn cv(hex_str: &str) -> [u8; 32] {
        hex::decode(hex_str).unwrap().try_into().unwrap()
    }

    // ed3k-spec tests/vectors-v1.md, "Hash tree and proof (§12.4)":
    // a 5-block file of 1,310,720 bytes.
    #[test]
    fn five_block_tree_matches_vector() {
        let data = ramp(1_310_720);
        let cvs = block_cvs(&data);

        let expected = [
            "55fa1e24fe29ec733b4284907b56f6edbd29953e05ddeda395c1884a29c4f629",
            "c2327d70dd6e9a16c8051575c71c3adae1af7d9b0736f4c570dcaffe1f843217",
            "c72ee4be107d937ea63c084d0096fc27e88db20f1227969b81d5e78df4e26106",
            "4fdce0b1b798a557dc132967756a01110658514a0318049cf95a782e67723c5b",
            "ef30e2d4dcfd7ba4a87bd65cb623dec592128ef71fe9f249c8e6c9d9fa362454",
        ];
        assert_eq!(cvs.len(), 5);
        for (got, want) in cvs.iter().zip(expected) {
            assert_eq!(hex::encode(got), want);
        }

        // The root is the plain BLAKE3 hash of the content.
        assert_eq!(
            root(&data).to_hex().as_str(),
            "103f4e723c6f36531b9d0be6e48c8c9187dfd7a6f98917a9ca878b43bc52859b"
        );

        // HashRequest{first=1, count=3}: proof = block 0 cv ‖ block 4 cv.
        let levels = tree_levels(&cvs);
        let proof = hash_proof(&levels, 1, 3);
        assert_eq!(proof, vec![cv(expected[0]), cv(expected[4])]);

        // Receiver side: the full chaining-value set rebuilds the very root a
        // downloader checks against (§12.4).
        assert_eq!(root_from_block_cvs(&cvs), root(&data));
    }

    // "Other sizes" in the same vector file.
    #[test]
    fn single_block_root_matches_vector() {
        // n = 1, 100,000 bytes: no hash exchange, root is the file hash.
        let data = ramp(100_000);
        assert_eq!(
            root(&data).to_hex().as_str(),
            "f3eadfdb1a885faeaf4de1e409a3bc50ad12c2f6f9264014b208d4ed87233318"
        );
        assert!(tree_levels(&block_cvs(&data)).is_empty());
    }

    #[test]
    fn two_block_short_tail_matches_vector() {
        // n = 2, last block of 1 byte: 262,145 bytes.
        let data = ramp(262_145);
        let cvs = block_cvs(&data);
        assert_eq!(cvs.len(), 2);
        assert_eq!(
            hex::encode(cvs[1]),
            "008be304b1866b26902531c83fedb08abe9562846894bdabd10b65dc1e7d4092"
        );
        assert_eq!(
            root(&data).to_hex().as_str(),
            "fad1c29152879b677f8ca0b2f7cae5a934bc0ebfb5ee642095723f09e5caa752"
        );
        assert_eq!(root_from_block_cvs(&cvs), root(&data));
    }
}
