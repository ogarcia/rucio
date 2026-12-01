# How it works

A one-page mental model of what Rucio is and what happens on the network.
No knowledge of distributed systems required — just enough to know what the
ports do and who you are talking to.

## The Rucio network

Rucio is an **evolution of eMule/ed2k**: it keeps what made that network good —
serverless, hash-identified files found through a distributed hash table — and
rebuilds it on a modern foundation. The result is **Rucio's own peer-to-peer
network**, a file-sharing protocol of its own that only Rucio nodes speak.

It is built on [libp2p](https://libp2p.io/) and has three moving parts:

- **Discovery — Kademlia DHT.** Every file is identified by the BLAKE3 hash of
  its contents. When you share a file, your node announces to the DHT "I have
  the file with this hash"; when you download one, your node asks the DHT "who
  has this hash?". There is no tracker and no central index — this is Rucio's
  *own* DHT, separate from eMule's Kad.
- **Search — Gossipsub.** A keyword search is gossiped to the peers you are
  connected to, which answer with the matching files they share. Search is how
  you find a hash in the first place; the DHT is how you then find who has it.
- **Transfer — direct, verified chunks.** Files are pulled in parallel directly
  from the peers that have them, in chunks, each chunk verified against the
  file's hash as it arrives. Data flows peer-to-peer — there is no relay in the
  middle of a transfer.

**Everything is public.** Shares are open offers to host files and your node's
address is visible to peers, exactly as in any P2P network. Rucio is not an
anonymity tool — see [Scope and non-goals](11-scope.md).

## What runs on which port

| Port | Protocol | Who talks to it |
|---|---|---|
| **4321/TCP** | The **Rucio network** (libp2p) | Other Rucio nodes only |
| 3003/TCP | Web panel + REST API | You (local, or behind your own proxy) |
| 4662/TCP + 4672/UDP | **eMule / Kad2 bridge** *(optional)* | eMule/aMule nodes — only if you enable eMule support |

`4321` is the one that matters for the Rucio network itself. Map it on your
router (or let UPnP do it) so other peers can reach you directly — without it
you can still download, just more slowly and via relayed connections. The web
panel on `3003` is a local control surface, not part of the P2P network.

## Rucio's network vs. the eMule bridge

These are two different things, and it's worth keeping them straight:

- The **Rucio network** (port 4321) is the actual product — its own protocol,
  its own DHT, BLAKE3 content hashes, reachable only by Rucio nodes.
- The **eMule / Kad2 bridge** (ports 4662/4672, opt-in) lets Rucio also search
  the existing eMule Kad network and download `ed2k://` files, so you can reach
  the large eMule user base from the same app. It is a separate, optional
  bridge — not the same network, and off unless you turn it on.

## What Rucio is *not* compatible with

Rucio is deliberately **not** interoperable with BitTorrent (no `.torrent`
files, no `magnet:?xt=urn:btih:…` links, no BitTorrent swarms) and does not
connect to classic eD2K servers. That incompatibility is a design choice: by not
being tied to SHA1 (BitTorrent) or MD4 (eD2K), Rucio can use BLAKE3 and a
simpler, more efficient chunk protocol. Rucio shares files with its own
`rucio:` [magnet links](07-magnet-links.md) instead.

For the full list of deliberate non-goals, see
[Scope and non-goals](11-scope.md).
