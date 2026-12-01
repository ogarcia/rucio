//! Regression guard for the published protocol test vectors.
//!
//! Re-encodes the canonical sample messages and asserts the bytes still match
//! `tests/protocol-vectors.json` (referenced by `PROTOCOL.md`, Appendix C). If
//! this fails, the wire format changed: regenerate the vectors with
//! `cargo run -p rucio-core --example gen_protocol_vectors > tests/protocol-vectors.json`,
//! review `PROTOCOL.md`, and bump the affected protocol version if the change
//! is breaking.

use rucio_core::protocol::chunk::Hash;
use rucio_core::protocol::have::HaveResponse;
use rucio_core::protocol::manifest::{ManifestRequest, ManifestResponse};
use rucio_core::protocol::outboard::OutboardResponse;
use rucio_core::protocol::pinset::{PinsetEntry, PinsetRequest, PinsetResponse};
use rucio_core::protocol::transfer::{ChunkRequest, ChunkResponse};
use serde::Serialize;
use serde_json::Value;

const SAMPLE_INPUT: &[u8] = b"rucio protocol test vector v1";

fn vectors() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../tests/protocol-vectors.json"
    );
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("reading {path}: {e} (regenerate the vectors?)"));
    serde_json::from_str(&text).expect("protocol-vectors.json is valid JSON")
}

fn root() -> [u8; 32] {
    Hash::from_bytes(SAMPLE_INPUT).0
}

#[track_caller]
fn assert_pc<T: Serialize>(vectors: &Value, key: &str, value: &T) {
    let expected = vectors["postcard"][key]
        .as_str()
        .unwrap_or_else(|| panic!("missing postcard vector {key}"));
    let got = hex::encode(postcard::to_allocvec(value).expect("postcard encode"));
    assert_eq!(got, expected, "postcard encoding drifted for {key}");
}

#[test]
fn blake3_sample_root_matches() {
    let v = vectors();
    assert_eq!(
        v["blake3"]["root_hex"].as_str().unwrap(),
        hex::encode(root()),
        "blake3 of the sample input drifted"
    );
}

#[test]
fn postcard_vectors_match() {
    let v = vectors();
    let root = root();

    assert_pc(&v, "ManifestRequest", &ManifestRequest { root_hash: root });
    assert_pc(
        &v,
        "ManifestResponse.Ok",
        &ManifestResponse::Ok {
            root_hash: root,
            name: "ubuntu-24.04.iso".into(),
            total_size: 6_203_355_136,
            chunk_size: 4 * 1024 * 1024,
            chunk_count: 1479,
        },
    );
    assert_pc(&v, "ManifestResponse.NotFound", &ManifestResponse::NotFound);
    assert_pc(
        &v,
        "ManifestResponse.Error",
        &ManifestResponse::Error("no such file".into()),
    );
    assert_pc(
        &v,
        "ChunkRequest",
        &ChunkRequest {
            root_hash: root,
            chunk_idx: 5,
        },
    );
    assert_pc(
        &v,
        "ChunkResponse.Ok",
        &ChunkResponse::Ok {
            data: vec![0xde, 0xad, 0xbe, 0xef],
            peers: vec!["12D3KooWProviderExamplePeerIdAAA".into()],
        },
    );
    assert_pc(&v, "ChunkResponse.NotFound", &ChunkResponse::NotFound);
    assert_pc(
        &v,
        "HaveResponse.Ok",
        &HaveResponse::Ok {
            root_hash: root,
            pieces_total: 10,
            bitmap: vec![0x0b],
        },
    );
    assert_pc(
        &v,
        "OutboardResponse.Ok",
        &OutboardResponse::Ok {
            root_hash: root,
            outboard: vec![0x01, 0x02, 0x03, 0x04],
        },
    );
    assert_pc(&v, "PinsetRequest", &PinsetRequest);
    assert_pc(
        &v,
        "PinsetResponse.Ok",
        &PinsetResponse::Ok {
            version: 42,
            entries: vec![PinsetEntry {
                root_hash: root,
                size: 1024,
                name: "readme.txt".into(),
                collection: Some("docs".into()),
            }],
        },
    );
}
