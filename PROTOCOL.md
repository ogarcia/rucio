# Rucio Protocol Specification

**Version:** `1.0.0` · **Status:** DRAFT (pre-1.0; subject to change) · Derived
from the reference implementation.

This document specifies the Rucio peer-to-peer file-sharing protocol in enough
detail to build an interoperable client **without reading the reference
source**. It covers the wire format of every message, the transport stack, how
files are identified and verified, how peers and content are discovered, and how
transfers work.

Rucio is an evolution of eMule/ed2k rebuilt on [libp2p](https://libp2p.io/):
serverless, content-addressed files found through a Kademlia DHT and keyword
search, transferred directly between peers. This specification describes
**Rucio's own network only**. The optional eMule/Kad2 bridge speaks the
unmodified eMule protocols and is out of scope here.

> **Implementers, please coordinate.** The protocol is pre-1.0 and the version
> tags below (`/rucio/.../1.0.0`) will be bumped on any breaking change. If you
> are writing a client, open an issue at
> <https://github.com/ogarcia/rucio> so we can keep interop working and version
> bumps coordinated.

---

## 1. Conventions

- **Byte order.** Rucio's own framing and encodings are **little-endian** unless
  stated otherwise. (Protobuf-based libp2p sub-protocols use their own rules.)
- **Hashes.** Every file hash is a 32-byte **BLAKE3** root (§2). On binary paths
  it travels as a fixed `[u8; 32]`; in text (magnets, JSON) as lowercase hex.
- **PeerId.** A libp2p PeerId derived from an Ed25519 public key (§3). In text
  it is the standard libp2p base58btc multihash form (e.g. `12D3KooW…`).
- **"varint"** means the postcard variable-length integer (§5.2), not the
  Protobuf or unsigned-varint encoding.
- Code-level type names are given for precision but are not normative; the
  **wire bytes** are what matter.

---

## 2. Content identity and verified streaming

### 2.1 File hash (the identifier)

A file is identified by the **BLAKE3 hash of its contents** — exactly the
standard `blake3::hash(content)` / `b3sum` value, 32 bytes. Two files with
identical bytes have the same identifier regardless of name or location. This is
the *root hash* used everywhere: the DHT key, the magnet identifier, the
manifest/chunk key.

The BLAKE3 root is **independent of any block or chunk size** — it is a property
of the content alone. (This is what makes file identity interoperable with other
BLAKE3-based systems such as ed3k, which use a different block size but the same
root.)

### 2.2 Chunks

For transfer, a file is divided into fixed-size **chunks** of **4 MiB**
(`4 * 1024 * 1024` bytes); the last chunk may be smaller. Chunks are numbered
from zero. The chunk count is `ceil(total_size / chunk_size)`.

The chunk size is **per-file metadata**, carried in the manifest
(`chunk_size`), not a hard constant: a client MUST use the value from the
manifest rather than assuming 4 MiB. The reference producer always emits 4 MiB.

### 2.3 Verified streaming (bao)

Rucio uses **[Bao](https://github.com/oconnor663/bao)** verified streaming so
that any byte range can be verified against the root hash alone, with no
per-chunk hash list to distribute or trust.

- The BLAKE3 tree is materialised with a **block size of 1 MiB** (`2^10` BLAKE3
  base chunks of 1 KiB — "chunk_log 10"). The table of interior hashes is the
  **outboard**.
- A **transfer chunk (4 MiB) is exactly four 1 MiB bao blocks**, so every chunk
  request covers whole subtrees. This alignment is what lets a peer serve a
  chunk from a *partially* downloaded file and lets each chunk be verified in
  isolation.
- A chunk is transferred as a **bao slice**: the chunk's bytes interleaved with
  the Merkle proof nodes needed to verify them against the root. The byte layout
  of a slice is defined by the Bao spec; a client encodes it with the equivalent
  of `bao::encode_slice` over the file + outboard and verifies it with
  `bao::decode_slice`. A slice that does not validate against the root MUST be
  rejected.

Because every slice self-verifies, **the manifest carries no per-chunk hashes**
and none are trusted.

---

## 3. Node identity

Each node has a persistent **Ed25519** keypair, generated once on first start.
Its libp2p **PeerId** is derived from the public key. The key is used only for
peer identity and transport encryption; it is **not** derived from any content.

The reference stores the key on disk as the libp2p `Keypair` protobuf encoding;
that storage format is a local detail and not part of the wire protocol.

---

## 4. Transport and connection establishment

Rucio nodes are libp2p peers. Connection setup follows standard libp2p; a client
can use any conformant libp2p stack. The specifics Rucio pins:

| Layer | Value | Reference spec |
|---|---|---|
| Transport (primary) | **TCP** | — |
| Transport (optional) | **QUIC v1** (`quic-v1`) | libp2p QUIC |
| Security (over TCP) | **Noise** (`/noise`) | libp2p Noise |
| Stream muxer (over TCP) | **yamux** (`/yamux/1.0.0`) | libp2p yamux |
| Protocol negotiation | **multistream-select 1.0** (`/multistream/1.0.0`) | multistream-select |
| Name resolution | DNS (`/dns4`, `/dns6` multiaddrs resolved) | — |

Notes:

- The reference **listens on TCP port 4321** by default (`/ip4/0.0.0.0/tcp/4321`
  and `/ip6/::/tcp/4321`). QUIC is enabled in the transport but **not** in the
  default listen set, so inbound connections are TCP in practice. A client MUST
  support TCP+Noise+yamux; QUIC is optional.
- QUIC connections use QUIC's built-in TLS 1.3 with the libp2p peer-identity
  extension (no Noise, no yamux — QUIC provides its own streams). No custom ALPN
  is set.
- Idle connections are kept for **60 s** before being closed.
- Each peer connection allows up to 8 concurrent established connections and 128
  pending inbound.

Once connected, peers run **Identify** and then open streams for the
application protocols below, each negotiated by its protocol id via
multistream-select.

### 4.1 Identify

Protocol `/ipfs/id/1.0.0` (standard libp2p Identify). Rucio sets:

- **`protocolVersion` = `/rucio/1.0.0`.** This is the **network-compatibility
  gate**: a peer advertising a different `/rucio/<x>` is a different/incompatible
  network and SHOULD NOT be used for Rucio transfers. A conformant client MUST
  advertise `/rucio/1.0.0`.
- **`agentVersion`** = a free-form diagnostic string of the form
  `Rucio/<version> (<platform>) libp2p/<version>`, optionally with a role token
  (`; bootstrap`, `; indexer`) before the closing paren. Informational only;
  never gate on it.

Identify is also how a node learns a peer's listen addresses (added to the
Kademlia routing table) and its own observed external address (used for
connectivity classification).

### 4.2 NAT traversal (optional to implement)

Rucio mounts the standard libp2p behaviours for reachability; a minimal client
can ignore them and still download, but will be unreachable (LowID) behind NAT:

- **Circuit Relay v2** (`/libp2p/circuit/relay/0.2.0/hop`) — every full node is a
  relay *hop* server (with libp2p's default resource limits). Used only to carry
  a **connection**, never bulk data (see §8: once direct, data never transits a
  relay).
- **DCUtR** (`/libp2p/dcutr`) — hole-punching to upgrade a relayed connection to
  a direct one.
- **AutoNAT v2** (`/libp2p/autonat/2/dial-request`) — dial-back reachability
  probes that promote a node to HighID.

---

## 5. Message framing and encoding

Rucio uses **two distinct serialization schemes**. Do not conflate them.

| Channel | Framing | Body encoding |
|---|---|---|
| request/response protocols (§8) | 4-byte LE length prefix | **postcard** |
| Gossipsub search (§7) | none (gossipsub message payload) | **JSON** |

### 5.1 request/response framing

Every request and every response on a `/rucio/*` request-response stream is a
single frame:

```
+------------------+----------------------------------+
| length (u32, LE) | postcard-encoded payload (length)|
+------------------+----------------------------------+
     4 bytes               `length` bytes
```

- `length` is an unsigned 32-bit **little-endian** integer: the exact byte
  count of the postcard payload that follows. (This is a raw manual prefix, not
  libp2p's unsigned-varint `read_length_prefixed`.)
- **Maximum frame size is 8 MiB** (`8 * 1024 * 1024`). A frame whose length
  exceeds this MUST be rejected (both on send and receive). Note this comfortably
  holds one 4 MiB chunk plus its bao proof and PEX list.
- Exactly one frame per request and one per response, then the stream is done.

### 5.2 postcard encoding

Request/response payloads are encoded with
**[postcard](https://postcard.jamesmunns.com/)** (the stable, versioned
Rust-agnostic wire format — see its spec for the authoritative rules). The
subset Rucio uses:

- **`u8`** → 1 byte. **`bool`** → 1 byte (`0`/`1`).
- **`u16`/`u32`/`u64`** → **varint**: little-endian base-128, 7 data bits per
  byte, high bit = "more bytes follow". (So values 0–127 are a single byte.)
- **Fixed array `[u8; 32]`** → the 32 bytes verbatim, **no length prefix**.
- **`Vec<u8>` / `Vec<T>`** → `varint(len)` followed by the elements.
- **`String`** → `varint(byte_len)` followed by the UTF-8 bytes.
- **`Option<T>`** → 1 byte: `0` = none (nothing follows), `1` = some (a `T`
  follows).
- **struct** → its fields concatenated **in declared order**, no names, no
  framing.
- **enum** → `varint(variant_index)` (zero-based, in declared order) followed by
  that variant's fields (as a struct/tuple). **Variant order is therefore
  normative** and is given for every enum in §8.

A short worked example — `ChunkRequest { root_hash, chunk_idx: 5 }`:

```
<32 bytes of root_hash> 05
└─ [u8;32], verbatim ──┘ └ varint(5) = 0x05
```

And `ManifestResponse::NotFound` is a single byte `0x01` (variant index 1).

### 5.3 Gossipsub payloads

Search messages are **JSON** (UTF-8), handed directly to Gossipsub as the
message payload — no length prefix, no postcard. JSON object keys are exactly
the field names given in §7. Rationale: debuggability; a future binary codec
would come with a protocol-version bump.

---

## 6. Peer and content discovery (Kademlia DHT)

Rucio runs a **Kademlia DHT**, protocol id **`/rucio/kad/1.0.0`** (this
overrides the libp2p default `/ipfs/kad/1.0.0`; a peer on the default id is not
a Rucio peer). Messages are the standard libp2p Kademlia protobuf records over
that protocol id. Every node runs in Kademlia **server** mode.

Plus **mDNS** (standard libp2p, `_p2p._udp.local`) for zero-config discovery of
peers on the same LAN.

### 6.1 Provider records — "who has this file"

Content is located with Kademlia **provider records**:

- To announce a file you hold, `ADD_PROVIDER` for the key.
- To find holders, `GET_PROVIDERS` for the key.
- **The key is the raw 32 bytes of the file's BLAKE3 root hash** — used directly
  as the Kademlia record key, with **no multihash wrapping and no rehash**.
  (libp2p internally SHA-256-hashes the key only to compute XOR routing distance;
  the key identity on the wire is the raw 32 bytes.)

A provider record resolves to the provider's PeerId and addresses, per standard
Kademlia. It carries **no file metadata** — name, size and chunk count come from
the Manifest protocol (§8.1), not from the DHT.

Provider records must be **re-announced before their TTL expires** (libp2p's
default provider TTL is ~48 h). The reference re-announces every 12 h.

### 6.2 Signed peer-address records — "how do I dial this PeerId"

Separately from provider records, a node publishes its own dial addresses as a
Kademlia **value record** (`PUT_VALUE` / `GET_VALUE`):

- **Key:** `RecordKey` over the publisher's **PeerId bytes**
  (`peer_id.to_bytes()`).
- **Value:** a libp2p **signed `PeerRecord`** — a `SignedEnvelope` wrapping the
  PeerId and its addresses, **protobuf-encoded** (the standard libp2p
  `PeerRecord`/`SignedEnvelope` formats). On retrieval the envelope signature
  MUST be verified against the PeerId before the addresses are used.

This lets a client turn a PeerId (e.g. a magnet `provider=`) into dialable
addresses when they are not already known from PEX or Identify.

---

## 7. Keyword search (Gossipsub)

Search uses **Gossipsub** with two topics (IdentTopic, i.e. the topic string is
used verbatim as its hash):

| Purpose | Topic string |
|---|---|
| Queries | `/rucio/search/1.0.0` |
| Results | `/rucio/search/result/1.0.0` |

Gossipsub configuration a client must match to interoperate:

- **Message authenticity: Signed.** Every message is signed by the publisher's
  key (libp2p Gossipsub signing). Peers run **Strict** validation and will
  reject unsigned/unverified messages.
- Heartbeat interval 10 s.
- Message-id = SipHash (`DefaultHasher`) of the raw payload bytes, as 8
  big-endian bytes. (Only affects local dedup; match it to avoid redundant
  propagation.)

### 7.1 Query — published on `/rucio/search/1.0.0`

JSON object:

```json
{
  "id": "e5b1…-uuid-v4",
  "keywords": ["blade", "runner"],
  "ttl": 7,
  "requester": "12D3KooW…"
}
```

| Field | Type | Meaning |
|---|---|---|
| `id` | string | Query id; a UUIDv4 string. Correlates results to the query. |
| `keywords` | array of string | Keywords to match (reference matches case/accent-folded against shared file names). |
| `ttl` | integer (0–255) | Hop limit; starts at **7**, decremented on relay, dropped at 0. |
| `requester` | string | PeerId (base58) of the originator. |

A node receiving a query matches it against its own shared files and publishes a
result per match; it may also re-propagate the query with `ttl-1` (gossip
already floods, so forwarding is optional).

### 7.2 Result — published on `/rucio/search/result/1.0.0`

JSON object:

```json
{
  "query_id": "e5b1…-uuid-v4",
  "root_hash": "9f86d0818…64hex",
  "name": "blade.runner.1982.mkv",
  "size": 1734000000,
  "chunk_count": 414,
  "mime_type": "video/x-matroska",
  "magnet": "rucio:9f86d0818…?name=…&size=…",
  "provider": "12D3KooW…"
}
```

| Field | Type | Meaning |
|---|---|---|
| `query_id` | string | The `id` of the query this answers. |
| `root_hash` | string | File BLAKE3 root, **lowercase hex** (64 chars). |
| `name` | string | File name. |
| `size` | integer (u64) | File size in bytes. |
| `chunk_count` | integer | Number of 4 MiB chunks. |
| `mime_type` | string or null | Detected MIME type, or null. |
| `magnet` | string | A ready-made `rucio:` magnet (§9). |
| `provider` | string | PeerId (base58) holding the file. |

Results are collected by the requester for its query id. There is no separate
"end of results" marker; a client stops after an idle window.

---

## 8. File transfer

File exchange uses libp2p **request/response** protocols, each a single
`[u32-LE length][postcard]` request frame answered by one response frame (§5.1).
All payload types are postcard-encoded (§5.2). Root hashes are `[u8; 32]`.

| Protocol | Protocol id | Purpose |
|---|---|---|
| Manifest | `/rucio/manifest/1.0.0` | File metadata |
| Transfer | `/rucio/transfer/1.0.0` | A chunk (bao slice) + PEX |
| Outboard | `/rucio/outboard/1.0.0` | The full bao outboard (optional) |
| Have | `/rucio/have/1.0.0` | Which chunks a peer holds |
| Pinset | `/rucio/pinset/1.0.0` | A peer's published collection |

The Transfer protocol uses a 120 s request timeout in the reference; the others
use the libp2p default.

### 8.1 Manifest — `/rucio/manifest/1.0.0`

**Request:**

```
ManifestRequest {
    root_hash: [u8; 32]
}
```

**Response** — enum, variant index in **bold**:

```
ManifestResponse =
  **0** Ok {
        root_hash:   [u8; 32],
        name:        String,
        total_size:  u64,
        chunk_size:  u32,   // transfer chunk size in bytes (4 MiB)
        chunk_count: u32,   // ceil(total_size / chunk_size)
      }
  **1** NotFound
  **2** Error(String)
```

A node still downloading a file MAY answer `Ok`, deriving the metadata from its
own in-progress state, so a fresh downloader can bootstrap metadata from a peer
that does not yet hold the whole file.

### 8.2 Transfer — `/rucio/transfer/1.0.0`

**Request:**

```
ChunkRequest {
    root_hash: [u8; 32],
    chunk_idx: u32          // zero-based
}
```

**Response** — enum:

```
ChunkResponse =
  **0** Ok {
        data:  Vec<u8>,      // a self-verifying bao slice (proof nodes + bytes)
        peers: Vec<String>,  // PEX: PeerIds (base58), capped at 8, may be empty
      }
  **1** NotFound
  **2** Error(String)
```

- `data` is a **bao slice** for the 4 MiB chunk (= four 1 MiB blocks) at
  `chunk_idx`, not raw bytes (§2.3). The receiver verifies it against the file's
  root hash and writes the verified bytes at offset `chunk_idx * chunk_size`.
  A slice that fails verification MUST be rejected and the chunk retried
  elsewhere.
- `peers` is **Peer Exchange**: other providers the responder knows for the same
  file (PeerIds), which the downloader may resolve (§6.2) and dial for more
  parallel sources. This is the only provider-gossip outside the DHT.
- `NotFound` means the responder does not (yet) hold that chunk — e.g. a
  partially-complete peer that has not verified it. A peer never returns bytes
  from a chunk it has not itself verified.

### 8.3 Outboard — `/rucio/outboard/1.0.0`

Lets a peer fetch the whole bao outboard for a file in one shot (an
optimisation; the outboard can also be rebuilt incrementally from the proof
nodes in each chunk slice).

```
OutboardRequest { root_hash: [u8; 32] }

OutboardResponse =
  **0** Ok { root_hash: [u8; 32], outboard: Vec<u8> }   // full-file holders only
  **1** NotFound
  **2** Error(String)
```

### 8.4 Have — `/rucio/have/1.0.0`

Lets a downloader learn which chunks a peer can serve, to schedule requests.

```
HaveRequest { root_hash: [u8; 32] }

HaveResponse =
  **0** Ok {
        root_hash:    [u8; 32],
        pieces_total: u64,       // total chunk count
        bitmap:       Vec<u8>,   // availability bitmap
      }
  **1** NotFound
```

**Bitmap format:** LSB-first. Chunk `i` is available iff
`bitmap[i / 8] & (1 << (i % 8))` is set. Length is `ceil(pieces_total / 8)`
bytes.

### 8.5 Pinset — `/rucio/pinset/1.0.0`

Lets a node fetch another node's published **collection** (the basis for
subscriptions / cooperative pinning).

```
PinsetRequest   // unit — empty payload (zero-length postcard struct)

PinsetEntry {
    root_hash:  [u8; 32],
    size:       u64,
    name:       String,
    collection: Option<String>   // optional grouping label
}

PinsetResponse =
  **0** Ok { version: u64, entries: Vec<PinsetEntry> }   // version = content fingerprint
  **1** Error(String)
```

`version` is a fingerprint of the set so a subscriber can detect changes cheaply.

### 8.6 Download flow

```
downloader                              provider(s)
    |  -- Manifest request ----------->  |
    |  <- Manifest::Ok ---------------- |   (name, size, chunk_size, chunk_count)
    |                                    |
    |  (optional: Have / Outboard)       |
    |  (dial PEX / provider peers)        |
    |                                    |
    |  -- Chunk 0 request ------------>  |   (pipelined across chunks and peers)
    |  -- Chunk 1 request ------------>  |
    |  <- Chunk 0 Ok{slice, peers} ---- |
    |  <- Chunk 1 Ok{slice, peers} ---- |
    |      ... verify each on arrival    |
    |  -- Chunk N request ------------>  |
    |  <- Chunk N Ok ------------------ |
```

1. Resolve providers from the DHT (§6.1), a magnet's `provider=` (§9), or a
   search result, then dial them.
2. Fetch the manifest (§8.1).
3. Request chunks, pipelined and interleaved across providers. Each bao slice is
   verified on arrival against the root hash, so when the last chunk lands the
   file is integral by construction — there is **no** separate final re-hash.
4. On a verification failure, re-queue the chunk to another provider and
   deprioritise the offending peer. If a provider drops, redistribute its
   pending chunks. If no providers remain, the download fails.

**Partial sharing.** A client SHOULD begin providing a file (§6.1) after its
first chunk verifies, and serve already-verified chunks to others (returning
`NotFound` for chunks not yet held), so a file spreads before any one peer has
all of it.

---

## 9. Magnet links

A Rucio magnet identifies a file out-of-band:

```
rucio:<root_hash_hex>[?name=<urlenc>&size=<bytes>&provider=<peerid>&provider=<peerid>…]
```

- **Scheme** is `rucio:` (a colon, **not** `rucio://`). Chosen to be distinct
  from BitTorrent `magnet:` links and grep-friendly; Rucio never parses
  `magnet:`.
- `<root_hash_hex>` is the 32-byte BLAKE3 root as **lowercase hex** (64 chars),
  and is the only mandatory part. `rucio:<hex>` alone is valid.
- Query parameters, all optional, `&`-separated after a `?`:
  - **`name`** — the file name, URL-encoded (percent-encoding).
  - **`size`** — the file size in bytes (decimal).
  - **`provider`** — a **PeerId** (base58) of a known holder. **Repeatable**:
    one `provider=` per hinted provider.
- Unknown parameters are ignored by the reference parser (forward-compatible).

> Note: the parameter is **`provider`** and its value is a **PeerId**, not a
> multiaddr. (A PeerId is resolved to addresses via §6.2 / PEX / Identify.)

Example:

```
rucio:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08?name=ubuntu-24.04.iso&size=6203355136&provider=12D3KooWABC…
```

---

## 10. Connectivity classes

A node is **HighID** (publicly reachable) or **LowID** (behind NAT), decided by
AutoNAT v2 (§4.2) confirming an external address. LowID nodes can still download
and can be reached via circuit relay + DCUtR hole punching. Relayed
(`/p2p-circuit`) addresses do **not** count toward HighID (they only prove the
relay path works). This classification is informational; it does not change any
wire format above.

---

## Appendix A — Protocol-id registry

| Protocol id / topic | Role | §|
|---|---|---|
| `/rucio/1.0.0` | Identify `protocolVersion` — network gate | 4.1 |
| `/rucio/kad/1.0.0` | Kademlia DHT | 6 |
| `/rucio/search/1.0.0` | Gossipsub — search queries | 7 |
| `/rucio/search/result/1.0.0` | Gossipsub — search results | 7 |
| `/rucio/manifest/1.0.0` | request/response — file metadata | 8.1 |
| `/rucio/transfer/1.0.0` | request/response — chunk + PEX | 8.2 |
| `/rucio/outboard/1.0.0` | request/response — bao outboard | 8.3 |
| `/rucio/have/1.0.0` | request/response — chunk availability | 8.4 |
| `/rucio/pinset/1.0.0` | request/response — published collection | 8.5 |
| `/ipfs/id/1.0.0` | libp2p Identify | 4.1 |
| `/noise`, `/yamux/1.0.0`, `/multistream/1.0.0` | libp2p transport | 4 |
| `/libp2p/circuit/relay/0.2.0/hop`, `/libp2p/dcutr`, `/libp2p/autonat/2/dial-request` | libp2p NAT traversal | 4.2 |

## Appendix B — Message type summary

Request/response (postcard, in a `[u32-LE len][payload]` frame; enum variant
indices shown):

| Type | Shape |
|---|---|
| `ManifestRequest` | `{ root_hash:[u8;32] }` |
| `ManifestResponse` | `0 Ok{root_hash:[u8;32],name:String,total_size:u64,chunk_size:u32,chunk_count:u32}` · `1 NotFound` · `2 Error(String)` |
| `ChunkRequest` | `{ root_hash:[u8;32], chunk_idx:u32 }` |
| `ChunkResponse` | `0 Ok{data:Vec<u8>,peers:Vec<String>}` · `1 NotFound` · `2 Error(String)` |
| `OutboardRequest` | `{ root_hash:[u8;32] }` |
| `OutboardResponse` | `0 Ok{root_hash:[u8;32],outboard:Vec<u8>}` · `1 NotFound` · `2 Error(String)` |
| `HaveRequest` | `{ root_hash:[u8;32] }` |
| `HaveResponse` | `0 Ok{root_hash:[u8;32],pieces_total:u64,bitmap:Vec<u8>}` · `1 NotFound` |
| `PinsetRequest` | unit (empty) |
| `PinsetResponse` | `0 Ok{version:u64,entries:Vec<PinsetEntry>}` · `1 Error(String)`; `PinsetEntry{root_hash:[u8;32],size:u64,name:String,collection:Option<String>}` |

Gossipsub (JSON): `SearchQuery{id,keywords,ttl,requester}`,
`SearchResult{query_id,root_hash,name,size,chunk_count,mime_type,magnet,provider}`.

## Appendix C — Test vectors

Byte-exact vectors are published in
[`tests/protocol-vectors.json`](tests/protocol-vectors.json), generated from the
reference implementation (`cargo run -p rucio-core --example gen_protocol_vectors`)
and guarded by a regression test so they cannot drift. Validate your encoder
against them.

Sample BLAKE3 root — `blake3("rucio protocol test vector v1")`:

```
3ca3d40f4fbde970079f2d9904ecc1b2127f4eb3bd13b9dfa322bbfe906d60b7
```

Selected postcard payloads (hex, **payload only** — prepend the 4-byte LE length
to form the frame). `R` = the 32-byte root above:

| Message | postcard payload (hex) |
|---|---|
| `ManifestRequest{root_hash:R}` | `R` (the 32 bytes) |
| `ManifestResponse::NotFound` | `01` |
| `ManifestResponse::Error("no such file")` | `02 0c 6e6f20737563682066696c65` |
| `ManifestResponse::Ok{R,"ubuntu-24.04.iso",6203355136,4194304,1479}` | `00 R 10 7562756e74752d32342e30342e69736f 80e0fe8d17 80808002 c70b` |
| `ChunkRequest{R, chunk_idx:5}` | `R 05` |
| `ChunkResponse::NotFound` | `01` |
| `HaveResponse::Ok{R, pieces_total:10, bitmap:[0x0b]}` | `00 R 0a 01 0b` |
| `PinsetRequest` (unit) | *(empty)* |

Reading `ManifestResponse::Ok`: `00` variant tag, 32-byte root, `10` = name
length 16, the UTF-8 name, then varints `80e0fe8d17` = 6203355136 (size),
`80808002` = 4194304 (chunk_size), `c70b` = 1479 (chunk_count).

Magnet (`MagnetLink::Display`):

```
rucio:3ca3d40f4fbde970079f2d9904ecc1b2127f4eb3bd13b9dfa322bbfe906d60b7?name=ubuntu-24.04.iso&size=6203355136&provider=12D3KooWProviderExamplePeerIdAAA
```

A `tests/protocol-vectors.json` entry also gives the JSON forms of `SearchQuery`
and `SearchResult`. Normative **bao slice** vectors for the Transfer protocol are
defined by the [Bao](https://github.com/oconnor663/bao) spec and are not
duplicated here.

---

*This specification is derived from the Rucio reference implementation and is
released under the same terms as the project. Corrections and client reports
are welcome via GitHub issues.*
