# ed3k interoperability — working roadmap

> **TEMPORARY WORKING DOCUMENT — DELETE BEFORE MERGING `ed3k` INTO `master`.**
> This is a scratch roadmap to track where the `ed3k` branch is going while it is
> built. It describes work that does not exist yet, which is the opposite of what
> design docs in this repo are for. It must not reach `master`: remove it in the
> final commit (or keep it out of the squash).

## Goal and scope

Rucio is a pure peer-to-peer file-sharing client. ed3k
([spec](https://github.com/ed3k-protocol/ed3k-spec), by eMuleQt's author
ModderMule) is a modern eD2K/Kad successor that happens to share Rucio's file
identity exactly. We implement **only the file-exchange subset** so a Rucio node
can discover an ed3k peer and download a file from it, fully interoperable with
the reference implementation (eMuleQt).

Everything the spec layers on top of file exchange is **out of scope** and stays
in eMuleQt: on-chain credit ledger and token contracts, markets, chaintube,
subscriptions, proxy, service routing, mail, rooms, chat, live, pubsub, usenet,
gateways, friends. Rucio shares files; it does not become a platform.

The author gave a scoped green light (issue #1, 2026-12-05) to implement the
file-exchange core now, and asked to review this branch before any binary ships.

## Why ed3k interop is nearly free at the identity layer

The ed3k file ID is the plain BLAKE3 root of the file contents — exactly what
Rucio stores as `root_hash` and what `b3sum` prints. The root is independent of
block size (BLAKE3's tree is fixed at 1 KiB chunks), so Rucio's 1 MiB blocks and
ed3k's 256 KiB blocks produce the *same* root. A Rucio file already carries its
ed3k identity with no rehash. `bao.rs` is already block-size-parametric
(`*_with_block_size` variants, commit `edfb536`), so we can emit/consume ed3k's
256 KiB hash data and verified slices without touching Rucio's own 1 MiB path.

What is *not* free is the wire: ed3k does not speak libp2p. See below.

## Architecture decision: a separate network stack

ed3k's transport is **obfuscated QUIC + protobuf + its own Kad**, with raw
Ed25519 public keys (RFC 7250), ALPN `ed3k/1`, and a mandatory obfuscation layer
*below* QUIC. None of this is a libp2p transport and it cannot be plugged into
one. ed3k support is therefore a **separate stack running in parallel to Rucio's
libp2p node** — its own `quinn` endpoint sitting on top of its own obfuscated UDP
socket — not a new libp2p `Transport`. This is the concrete "parallel stack" cost
and we accept it deliberately, bounded to the file-exchange subset.

## The transport leg (what libp2p does not give us)

Four layers, bottom to top:

1. **Obfuscation (§4.3–4.5)** — the bespoke part. Every UDP datagram is
   `salt(8) ‖ mask(magic(4) ‖ kp(1) ‖ pad ‖ body)`, masked with a BLAKE3
   keyed-XOF keystream derived from the receiver's node-ID prefix (`obf_id`,
   first 12 bytes). It erases QUIC's fixed bytes and shapes handshake size by
   fragmenting the 1,200-byte Initial into 2–4 random-sized pieces
   (`FRAGMENT`). Sits under QUIC: we mask/unmask and fragment/reassemble each
   datagram before/after QUIC sees it. We already have BLAKE3; the test vectors
   cover §4.3, so this is validatable byte-for-byte.
2. **QUIC, ed3k profile (§4.1)** — QUIC v1 + TLS 1.3, raw Ed25519 public keys,
   ALPN `ed3k/1`, no SNI, no X.509. A `quinn` endpoint configured their way,
   riding on the obfuscated socket from layer 1. An "exchange" is one
   bidirectional QUIC stream.
3. **Framing + compression (§5)** — `tag + length + zstd flag` frames carrying
   protobuf messages (`prost`), optional zstd. Mechanical.
4. **Hello + capabilities (§5.5)** — first frame on the first stream is `Hello`
   with capability bits; we advertise only the file-exchange ones.

## The transfer leg (we mostly have this from the eMule bridge)

File transfer (§12) is close to eMule's model, which Rucio already implements:

- `FileRequest`/`FileStatus` replace `OP_REQUESTFILENAME`/`OP_FILESTATUS`/
  `OP_STARTUPLOADREQ`/`OP_QUEUERANKING`/… — file named once, piece bitmaps,
  queue rank (`rank = 0` = upload slot granted).
- `BlockRequest` asks for 256 KiB-aligned ranges; `Block` carries the bytes
  (optionally zstd).
- `HashRequest`/`HashAnswer` (§12.4) is the BLAKE3/Bao tree: block chaining
  values plus a sibling proof up to the root — our `bao.rs`, at `chunk_log` 8
  and their proof encoding.
- Upload queue / slots / scoring: local policy, same shape as eMule's.

So the *semantics* of transfer are understood; the missing work is the transport
underneath plus the protobuf message plumbing.

## NAT traversal (§9) — deferred

ed3k ships its own self-contained NAT-T (`ReachTest`, signalling-only relays,
`PROBE` hole punching). libp2p's AutoNAT/DCUtR/relay do not apply to ed3k's
network. For the first presentable version we **skip §9 entirely** and talk only
to reachable (`ROUTER`) ed3k peers. The eD2K server-callback punch (§14.3), which
the eMule bridge already touches, is a later shortcut; full §9 is later still.

## Discovery (§14) — the hook we almost have

ed3k nodes announce ed3k support *through the eD2K network* via a derived eD2K
user hash (§14.2: eMule 14/111 markers + node-ID prefix; ed3k UDP port = eD2K TCP
port). Rucio's eMule bridge already receives those user hashes (Kad source
results, source exchange v2/3/4, `OP_FOUNDSOURCES_OBFU`). Recognising an
ed3k-capable peer is therefore nearly free; dialling it is the new part.

## Milestones

- **M0 — identity + recognition spike.** Reproduce the §12.4 tree against the
  test vectors (confirm our `root` = ed3k file-id byte-for-byte) and the §14.2
  derived user hash (confirm we can spot ed3k peers among the eD2K user hashes
  the bridge already sees). Pure validation, kept as an interop regression test.
  Transfers nothing.
- **M1 — obfuscation layer.** Masked/fragmented UDP socket (§4.3–4.5), validated
  against the vectors.
- **M2 — ed3k QUIC.** `quinn` endpoint with raw keys + ALPN `ed3k/1` on top of
  M1; connect two nodes, exchange `Hello` (§4.1, §5.5).
- **M3 — framing + messages.** `tag/len/zstd` frames + the file-exchange protobuf
  subset (§5).
- **M4 — transfer.** `FileRequest`/`FileStatus`/`BlockRequest`/`Block` +
  `HashRequest`/`HashAnswer` reusing `bao.rs` (§12.1–12.4).
- **M5 — discovery + dial.** Recognise an ed3k peer via §14.2 and dial it.

**Presentable target: M0 through M5 = connect to an ed3k peer and download a
file, in the ideal case.** Explicit exclusions for that first version:

- Both peers open/reachable (`ROUTER`); **no NAT traversal** (§9 skipped).
- **Single source, no queue contention** (`rank = 0` straight away).
- **No extensions** at all.
- **Public network only** (`net_id` empty).

## Network strategy & go/no-go (2026-12-06)

Honest status after M0–M5: the file-exchange core works **peer to peer** (two
nodes, manual bootstrap, one file, fully BLAKE3-verified), but it is **not
real-world functional**. A node started from empty only *listens* and dials the
bootstrap peers it was handed, on demand, per download. There is **no discovery,
no default bootstrap, and no live ed3k network** to join — adoption is ~0 and no
seed nodes exist. In practice, today, nobody would ever download anything from
"the ed3k network" because there is no network.

The protocol does define the missing layers — connectivity classification and NAT
traversal (§9: `ReachTest` → `open`/`cone`/`symmetric`/`unknown`, relays, hole
punching), a DHT (§10 Kad), index nodes (§11), the upload queue (§12.5) — but we
implement none of them, and they are a multi-month effort.

Two ways forward were weighed:

- **Path A — a full, self-sufficient ed3k stack** (Kad §10 + NAT-T §9 + dual-stack
  §8 + queue §12.5 + running seed infrastructure). **Rejected for now.** It is
  months of work *and still reaches no one*, because a self-sufficient network with
  no seed nodes is an empty network. Building it before there is any adoption signal
  is building a complete stack for an empty pool. **Frozen** until there is real
  evidence of ed3k users.

- **Path B — discovery through the eD2K bridge (§14). Chosen.** Instead of birthing
  a dead ed3k Kad, borrow eMule's **live** eD2K/Kad network — which Rucio already
  speaks — as the rendezvous. Among the eD2K sources our eMule bridge *already*
  finds (Kad source results, source exchange, `OP_FOUNDSOURCES_OBFU`), recognise the
  ones that also speak ed3k (§14.2 derived user hash), derive their ed3k endpoint
  (§14.1: ed3k UDP port = that peer's eD2K TCP port), dial them over ed3k, and pull
  the file by its BLAKE3 root. This needs **no seeds and no ed3k Kad**, reuses the
  dormant `discovery.rs` helpers and the existing eMule source machinery, and is a
  fraction of the code. Honest caveat: it only surfaces ed3k peers who *also* run
  eMule and share that file on eD2K — ~0 today, but a **real, testable** path (vs.
  eMuleQt, the reference impl, which bridges the same way), and infinitely more than
  Path A's zero-reachable.

  Scope of the first B milestone: the **recognition / download** half only (clean;
  touches no identity). The **announce** half — letting others discover us via a
  user hash derived from our ed3k node ID — is deferred, because it rubs against the
  deliberately stable eMule user hash we keep to avoid `DetectHashChanger` bans.

**End goal driving B:** a single download, keyed by BLAKE3 root, whose source pool
is fed by *both* Rucio's own DHT and the eD2K-discovered ed3k sources — pulling
Rucio 1 MiB slices and ed3k 256 KiB slices at the same time (feasible: aligned
block boundaries, self-verifying BLAKE3 slices, progress tracked as a 256 KiB
byte-range set). Rucio and ed3k share one file identity, so a file can arrive part
from Rucio, part from ed3k.

**Phased plan for B and status:**

- **B.1 — coordinator (done).** One download keyed by its BLAKE3 root, fed into a
  shared `.part` by both networks. A transfer chunk is reserved whole by one
  network; ed3k verifies its 256 KiB blocks against the root (§12.4, offset-bound),
  so a reported chunk folds into the same `done` set as Rucio's. finalize
  regenerates the 1 MiB share outboard from the completed file (a whole-file root
  check) whenever ed3k contributed.
- **B.2 — ranged fetch (done).** `FileDownload`/`fetch_blocks` in `rucio-ed3k`
  pulls only the reserved blocks (not the whole file); the daemon's
  `fetch_reserved_chunks` fills them into the shared `.part` through a
  non-truncating sink, returning the chunks it banked.
- **B.3 — loop wiring (done).** A periodic round offers each active download's
  queued chunks to the ed3k network off the loop; outcomes fold back in, the rest
  return to the Rucio queue. In-flight + cooldown guards keep a sourceless file
  from churning its queue. **Sources are the configured bootstrap peers for now.**
- **B.4 — §14 eD2K-bridge sources (done, both sides).** *Recognition:* when the eMule
  worker merges fresh Kad sources it notes each one: a source whose eD2K user hash is
  a §14.2 derived ed3k hash has its ed3k endpoint (address at UDP = eD2K TCP port,
  §14.1) remembered in a TTL'd, bounded, process-wide registry. The multi-network
  fetch dials the bootstrap peers **plus** these discovered peers (capped per round).
  A discovered peer is verified by the §14.2 obf_id prefix — all a derived user hash
  reveals before connecting. *Announce:* when ed3k is enabled we publish a **second**
  user hash, derived from our ed3k node ID (§14.2), as our Kad source owner, so other
  ed3k peers recognise us and dial our ed3k endpoint. The eMule **credit** hash is
  unchanged everywhere else (HELLO, secure-ident, standing) — announcing never resets
  it. Since the published source owner doubles as the TCP-obfuscation key, the upload
  server accepts inbound obfuscation keyed to **either** hash (credit tried first,
  derived as fallback); Kad UDP obfuscation is keyed by node ID, so it is untouched.
  Two hashes from one endpoint is a static discrepancy resolved at HELLO by
  secure-identification, not a temporal change, so it does not trip hash-changer
  protection.

- **B.5 — single add path (done).** A file added by its BLAKE3 root flows through
  the multi-network coordinator, so the standalone ed3k download trigger (its own
  endpoint, modal section and single-network plumbing) is gone. The read-only
  `GET /api/v1/ed3k/status` stays, feeding the node panel (ID, port, activity).

So the multi-network machinery is complete: a Rucio download pulls from Rucio and,
for any peer that both speaks ed3k and shares the file on eD2K, from ed3k too. The
remaining reach limit is adoption, not code — today ≈0 peers run ed3k, so this finds
sources only against eMuleQt (the reference impl, which bridges the same way).

This section is the basis for the go/no-go note to the spec author: we are not
diving into an empty pool. The file-exchange core is done and reviewable; the
network layer waits on adoption, and discovery, when we add it, rides eMule's live
network rather than a non-existent ed3k one.

## Testing

To download from an ed3k peer we need an ed3k peer to download from. Two routes:
two Rucio-ed3k nodes against each other (proves our stack is self-consistent), and
— the real validation — **against eMuleQt**, the reference implementation, which
is also how the author reviews this branch.

The self-consistent route is covered by an in-process end-to-end test
(`fetch_reserved_pulls_chunks_over_real_transport`): one node serves a multi-block
file on a live obfuscated-QUIC listener, and `fetch_reserved` dials it by address
and pulls only the reserved chunks into the shared `.part`, verifying each block
against the root (§12.4), while the unreserved region stays a hole. It exercises the
real dial + obfuscation + ranged-fetch path, not a stub.

## References

- Spec: `Protocol.md` §4 (binding), §5 (framing), §6 (identity), §7 (files),
  §9 (NAT-T), §12 (transfer), §14 (eD2K coexistence).
- Test vectors: `tests/vectors-v1.md` (+ generator `tests/vectors-gen/`), pinned
  to `blake3` 1.8.7, `ed25519-dalek` 2.2.0, `curve25519-dalek` 4.1.3, etc.
- Reusable in Rucio: BLAKE3, `bao.rs` (block-size-parametric), the eMule bridge's
  queue/slot logic, partial-file serving.
