//! Domain-separated binary Merkle proof verification — mirrors
//! `packages/app/src/app.rs::leaf_hash`/`merkle_path` and
//! `contracts/light-client/src/merkle.rs` byte-for-byte. Any divergence
//! breaks membership proofs; keep the three implementations in lockstep.
//!
//!   leaf = sha256(0x00 || key || value)
//!   node = sha256(0x01 || left || right)   (odd nodes promote unchanged)

use sha2::{Digest, Sha256};

pub fn leaf_hash(key: &[u8], value: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update([0x00u8]);
    h.update(key);
    h.update(value);
    h.finalize().into()
}

/// Walk a sibling path bottom-up. `None` marks a promotion level (odd node
/// count — the node moves up unchanged). `leaf_index` bits select hash order.
pub fn compute_root(leaf: [u8; 32], leaf_index: u64, siblings: &[Option<[u8; 32]>]) -> [u8; 32] {
    let mut cur = leaf;
    let mut idx = leaf_index;
    for s in siblings {
        if let Some(sib) = s {
            let mut h = Sha256::new();
            h.update([0x01u8]);
            if idx % 2 == 0 {
                h.update(cur);
                h.update(sib);
            } else {
                h.update(sib);
                h.update(cur);
            }
            cur = h.finalize().into();
        }
        idx /= 2;
    }
    cur
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn four_leaf_tree_matches_manual_construction() {
        let leaves: Vec<[u8; 32]> = (0..4u8).map(|i| leaf_hash(&[i], &[i * 10])).collect();
        let node = |l: [u8; 32], r: [u8; 32]| {
            let mut h = Sha256::new();
            h.update([0x01u8]);
            h.update(l);
            h.update(r);
            let out: [u8; 32] = h.finalize().into();
            out
        };
        let root = node(node(leaves[0], leaves[1]), node(leaves[2], leaves[3]));
        for i in 0..4u64 {
            let (a, b) = match i {
                0 => (leaves[1], node(leaves[2], leaves[3])),
                1 => (leaves[0], node(leaves[2], leaves[3])),
                2 => (leaves[3], node(leaves[0], leaves[1])),
                _ => (leaves[2], node(leaves[0], leaves[1])),
            };
            let path = vec![Some(a), Some(b)];
            assert_eq!(compute_root(leaves[i as usize], i, &path), root, "leaf {i}");
        }
    }

    #[test]
    fn odd_leaf_promotes_unchanged() {
        let l0 = leaf_hash(b"a", b"1");
        let l1 = leaf_hash(b"b", b"2");
        let l2 = leaf_hash(b"c", b"3");
        let node = |l: [u8; 32], r: [u8; 32]| {
            let mut h = Sha256::new();
            h.update([0x01u8]);
            h.update(l);
            h.update(r);
            let out: [u8; 32] = h.finalize().into();
            out
        };
        // Three leaves: root = node(node(l0,l1), l2) — l2 promotes.
        let root = node(node(l0, l1), l2);
        assert_eq!(compute_root(l2, 2, &[None, Some(node(l0, l1))]), root);
        assert_eq!(compute_root(l0, 0, &[Some(l1), Some(l2)]), root);
    }
}
