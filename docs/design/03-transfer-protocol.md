# Transfer protocol

File exchange uses a family of libp2p `request_response` protocols:

- `/rucio/manifest/1.0.0` — fetch a file's metadata (name, size, chunk count)
- `/rucio/transfer/1.0.0` — fetch individual chunks (carries Peer Exchange too)
- `/rucio/outboard/1.0.0` — fetch the whole bao outboard in one shot
- `/rucio/have/1.0.0` — ask which chunks a peer holds (availability bitmap)
- `/rucio/pinset/1.0.0` — fetch a peer's published collection (subscriptions)

Each message is a single frame — a 4-byte little-endian length prefix followed
by a [postcard](https://github.com/jamesmunns/postcard)-encoded payload, capped
at 8 MiB. This doc covers the manifest and transfer protocols and the download
logic; the **authoritative, byte-level wire format of every protocol** (for
building an interoperable client) lives in [`PROTOCOL.md`](../../PROTOCOL.md).

## Chunk layout

Files are split into fixed-size chunks of **4 MiB**
(`rucio_core::protocol::chunk::CHUNK_SIZE`). The last chunk may be smaller.
Chunks are identified by their zero-based index.

```
file = [chunk_0 | chunk_1 | ... | chunk_n]
          4 MiB     4 MiB          ≤ 4 MiB
```

The total number of chunks for a file of size `S` is `ceil(S / 4_MiB)`.

The chunk size is **per-file** metadata: it is recorded in the manifest
(the `chunk_size` field) and the downloader uses that value rather than
assuming a constant. The producer side (`hashing::hash_file`, used when
indexing a shared file) always splits at `CHUNK_SIZE` (4 MiB), so every
manifest in practice carries 4 MiB — but a future change to the chunk size
stays backward-compatible because each file declares its own.

## Manifest request

Before downloading any data, the downloader fetches the **manifest** from a
provider. The manifest contains the authoritative metadata for the file.

**Request** (`/rucio/manifest/1.0.0`):

```rust
ManifestRequest { root_hash: [u8; 32] }
```

**Response** (an enum — `Ok` shown; otherwise `NotFound` or `Error(String)`):

```rust
ManifestResponse::Ok {
    root_hash:   [u8; 32],
    name:        String,
    total_size:  u64,
    chunk_size:  u32,   // bytes per transfer chunk (4 MiB)
    chunk_count: u32,   // ceil(total_size / chunk_size)
}
```

A node that is still downloading the file can answer too, deriving the metadata
from its own download row — so a fresh downloader can bootstrap from a peer that
doesn't yet have the whole file (see [Partial sharing](#partial-sharing)).

## Chunk request

**Request** (`/rucio/transfer/1.0.0`):

```rust
ChunkRequest { root_hash: [u8; 32], chunk_idx: u32 }
```

**Response** (`Ok` shown; otherwise `NotFound` or `Error(String)`):

```rust
ChunkResponse::Ok {
    data:  Vec<u8>,        // a self-verifying bao slice (proof nodes + bytes)
    peers: Vec<String>,    // PEX: other known providers (base58 PeerIds, capped at 8)
}
```

Every `Ok` response also carries `peers` — Peer Exchange: the responder shares
other providers it knows about, which the downloader may dial for more parallel
sources. The requester correlates the response to its chunk by the libp2p
request id, so the index isn't echoed back.

`data` is **not** raw bytes: it is a BLAKE3 verified-streaming *slice* — the
chunk's bytes interleaved with the Merkle proof nodes needed to check them
against the file's `root_hash`. The producer builds it with `bao::encode_slice`
from the file and its outboard; the downloader checks it with
`bao::decode_slice_into`, which writes the verified bytes to their offset in the
`.part` and folds the proof into the partial outboard. A slice that doesn't
match the root is rejected — so the manifest carries **no** per-chunk hashes and
none have to be trusted. See [06-hashing](06-hashing.md) for the tree details.

## Download flow

```
downloader                          provider(s)
    |                                   |
    |-- Manifest request -------------> |
    |<- Manifest response ------------- |
    |                                   |
    |  (dial PEX peers if available)    |
    |                                   |
    |-- Chunk 0 request --------------> |
    |-- Chunk 1 request --------------> | (pipelined)
    |<- Chunk 0 data ------------------ |
    |<- Chunk 1 data ------------------ |
    |   ...                             |
    |-- Chunk N request --------------> |
    |<- Chunk N slice ----------------- |
    |                                   |
    |  (each slice verified on arrival; |
    |   when complete, move .part)      |
```

Every slice is verified against the root as it arrives, so by the time the last
chunk lands the `.part` is integral by construction — there is no separate
whole-file re-hash step at the end.

Chunk requests to different peers can be interleaved — the download engine
tracks which chunks have been requested and which have been received.

## In-progress storage

While downloading, verified chunk bytes are written to a `.part` file in
`storage.temp_dir`, each at its own offset (not necessarily in order). A
companion `<part>.obao` sidecar holds the partial bao outboard, grown as each
slice's proof nodes arrive; it lets us serve verified chunks (partial sharing)
and resume after a restart.

On completion, the `.part` file is renamed (or copied if on a different
filesystem) to `storage.download_dir/<name>`, and its now-complete outboard is
promoted to the share outboard cache (`<temp_dir>/outboards/<root_hex>.obao`).

## Partial sharing

A download is shared **while still in progress**, so a downloader contributes
to a file's availability from its first verified chunk — important for getting
a freshly introduced file to spread.

- On the **first chunk** that verifies and lands in the `.part`, the engine
  announces the file to the DHT (`StartProviding(root_hash)`), once per
  download.
- Incoming chunk requests for a hash that isn't a completed share fall back to
  the in-progress download: the chunk is served from the `.part` (sliced via its
  `.part.obao` outboard) **only if it is marked `done`** in `download_chunks`
  (i.e. its slice already verified on receipt, so its subtree is present in the
  outboard). A chunk we don't yet hold returns `NotFound` — we never serve bytes
  from a half-written chunk.
- On **completion**, the file moves to `download_dir`, is indexed as an ordinary
  share, and is served by the normal shared-files path; the provider
  announcement carries over.
- On **cancel**, the `.part` is deleted and we `StopProviding`. A **paused**
  download keeps sharing what it has (the `.part` and its `done` chunks remain).

## Resumption

On daemon startup, `DownloadEngine::resume_interrupted()` is called. It
queries the database for all downloads in states `finding_providers`, `queued`
or `downloading` and re-enqueues them.

For a download that was mid-transfer, the engine reads the database to
determine which chunks were already marked as received and only requests the
missing ones. Chunks already written to the `.part` file are not re-downloaded.

## FindingProviders state

When a download is started for a hash that has no known providers yet (e.g.
from a bare magnet link with no `peer=` parameters), the download is
registered in the database immediately with the state `finding_providers`.
This gives the user immediate feedback in `rucio download list`.

The engine queries the Kademlia DHT for providers. Once at least one provider
is found, the download transitions to `queued` and the manifest is fetched.

```
start()  →  create_pending(has_providers=false)  →  state: finding_providers
         →  kad.get_providers(hash)
         →  add_providers()                       →  state: queued
         →  fetch manifest (finalize_pending)
         →  begin chunk transfers                 →  state: downloading
         →  all chunks received                   →  state: completed
```

If providers are already known (from a search result or a magnet link with
`peer=` parameters), the download goes directly to `queued`.

## Error handling

- If a chunk's slice fails verification against the root hash (wrong or
  corrupt data), the decode is rejected, the chunk is re-queued for another
  provider, and the offending peer is deprioritised.
- If a provider disconnects mid-transfer, the engine marks that provider as
  unavailable and redistributes its pending chunks to other providers.
- If no providers remain, the download transitions to `failed`.
