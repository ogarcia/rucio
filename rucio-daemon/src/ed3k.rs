//! The ed3k node: its own obfuscated-QUIC network, independent of eMule.
//!
//! When `ed3k.enabled` is set, the daemon runs an ed3k node with its own persistent
//! identity ([`crate::ed3k_identity`]). It listens on `ed3k.port`, serving the files
//! this node already shares (the Rucio share table, keyed by BLAKE3 root — which is
//! exactly an ed3k file ID), and it downloads a file from the configured bootstrap
//! peers, verifying every block against the root.
//!
//! Discovery here is the standard DHT cold-start: a node reaches the peers listed in
//! `ed3k.bootstrap` and downloads from whichever of them serves the file. The §14
//! eMule-discovery bridge and a full ed3k Kad come later; none of this touches the
//! eMule identity or credits.

use std::collections::HashMap;
use std::io::{Seek, SeekFrom, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::net::UdpSocket;
use tracing::{debug, info, warn};

use rucio_ed3k::discovery::{self, DialHint};
use rucio_ed3k::identity::obf_id;
use rucio_ed3k::tls::NodeKey;
use rucio_ed3k::transfer::{self, BlockSink, DownloadSummary, ServedFile};
use rucio_ed3k::transport;

use crate::config::Config;
use crate::db::{self, Db};
use crate::metrics::Metrics;
use crate::transfer::Ed3kPartContext;

/// Live traffic accounting for the ed3k network. Every byte and chunk is recorded
/// into both the global session metrics (so the daemon's combined totals include
/// ed3k) and an ed3k-only slice (so the stats view can break the session down by
/// network). Also holds the active-connection gauges in each direction.
#[derive(Clone)]
pub struct Ed3kMetrics {
    /// The global session metrics (shared with the rest of the daemon).
    session: Arc<Metrics>,
    /// The ed3k-only slice.
    slice: Arc<Metrics>,
    active_downloads: Arc<AtomicUsize>,
    active_uploads: Arc<AtomicUsize>,
}

impl Ed3kMetrics {
    /// Build the accounting over the global metrics and a dedicated ed3k slice.
    pub fn new(session: Arc<Metrics>, slice: Arc<Metrics>) -> Self {
        Self {
            session,
            slice,
            active_downloads: Arc::new(AtomicUsize::new(0)),
            active_uploads: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Record one block served to a peer, by its plaintext length.
    fn record_upload(&self, bytes: u64) {
        self.session.record_upload(bytes);
        self.slice.record_upload(bytes);
    }

    /// Record one block received and verified, by its plaintext length.
    fn record_download(&self, bytes: u64) {
        self.session.record_download(bytes);
        self.slice.record_download(bytes);
    }

    /// Live count of in-flight download connections.
    pub fn active_downloads(&self) -> usize {
        self.active_downloads.load(Ordering::Relaxed)
    }

    /// Live count of peers currently being served.
    pub fn active_uploads(&self) -> usize {
        self.active_uploads.load(Ordering::Relaxed)
    }
}

/// Increments a counter for its lifetime, decrementing on drop — so an active-
/// connection gauge is correct even if the transfer errors out early.
struct ActiveGuard(Arc<AtomicUsize>);

impl ActiveGuard {
    fn new(counter: &Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        Self(counter.clone())
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A bootstrap peer to dial: its node ID (to key the obfuscation, §4.3) and address.
#[derive(Clone, Copy, Debug)]
pub struct BootstrapPeer {
    node_id: [u8; 16],
    addr: SocketAddr,
}

/// Parse one `<32-hex-node-id>@<host:port>` bootstrap entry.
fn parse_bootstrap(entry: &str) -> Option<BootstrapPeer> {
    let (id_hex, addr) = entry.split_once('@')?;
    let bytes = hex_decode16(id_hex.trim())?;
    let addr: SocketAddr = addr.trim().parse().ok()?;
    Some(BootstrapPeer {
        node_id: bytes,
        addr,
    })
}

/// Decode exactly 16 bytes (32 hex chars) from a hex string.
fn hex_decode16(s: &str) -> Option<[u8; 16]> {
    if s.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

/// A running ed3k node: its identity, its bootstrap peers, and the live listener.
pub struct Ed3kHandle {
    key: Arc<NodeKey>,
    bootstrap: Vec<BootstrapPeer>,
    metrics: Ed3kMetrics,
    /// The listening endpoint, held so it stays open for the accept loop's lifetime.
    _endpoint: quinn::Endpoint,
}

impl Ed3kHandle {
    /// This node's 16-byte ed3k node ID.
    pub fn node_id(&self) -> [u8; 16] {
        self.key.node_id()
    }

    /// How many bootstrap peers this node can dial for downloads.
    pub fn bootstrap_count(&self) -> usize {
        self.bootstrap.len()
    }

    /// Live count of in-flight ed3k download connections.
    pub fn active_downloads(&self) -> usize {
        self.metrics.active_downloads()
    }

    /// Live count of peers currently downloading from us over ed3k.
    pub fn active_uploads(&self) -> usize {
        self.metrics.active_uploads()
    }
}

/// Start the ed3k node: load the identity, bind the listener on `ed3k.port`, and
/// spawn the accept loop that serves shared files. Returns a handle for downloads.
pub async fn start(config: &Config, db: Db, metrics: Ed3kMetrics) -> Result<Ed3kHandle> {
    let key = Arc::new(crate::ed3k_identity::load_or_create(
        &config.ed3k.identity_path,
    ));

    let bind: SocketAddr = format!("0.0.0.0:{}", config.ed3k.port).parse()?;
    let udp = UdpSocket::bind(bind)
        .await
        .with_context(|| format!("binding ed3k UDP socket on {bind}"))?;
    let endpoint = transport::listener(&key, udp).context("building the ed3k listener")?;

    let bootstrap: Vec<BootstrapPeer> = config
        .ed3k
        .bootstrap
        .iter()
        .filter_map(|e| {
            let parsed = parse_bootstrap(e);
            if parsed.is_none() {
                warn!(entry = %e, "ignoring malformed ed3k bootstrap entry");
            }
            parsed
        })
        .collect();

    info!(
        node_id = %hex16(&key.node_id()),
        port = config.ed3k.port,
        bootstrap = bootstrap.len(),
        "ed3k node started",
    );

    spawn_accept_loop(endpoint.clone(), db, metrics.clone());

    Ok(Ed3kHandle {
        key,
        bootstrap,
        metrics,
        _endpoint: endpoint,
    })
}

/// Accept inbound connections forever, serving each from the share table.
fn spawn_accept_loop(endpoint: quinn::Endpoint, db: Db, metrics: Ed3kMetrics) {
    tokio::spawn(async move {
        while let Some(incoming) = endpoint.accept().await {
            let db = db.clone();
            let metrics = metrics.clone();
            tokio::spawn(async move {
                let conn = match incoming.await {
                    Ok(c) => c,
                    Err(e) => {
                        debug!(error = %e, "ed3k inbound connection failed");
                        return;
                    }
                };
                if let Err(e) = serve_conn(&conn, &db, &metrics).await {
                    debug!(error = %e, "ed3k serve failed");
                }
            });
        }
    });
}

/// Serve one inbound file stream: read the requested root, look it up in the share
/// table, and serve it from disk — or answer NOT_FOUND.
async fn serve_conn(conn: &quinn::Connection, db: &Db, metrics: &Ed3kMetrics) -> Result<()> {
    let (send, recv, root) = transfer::accept_request(conn).await?;
    match db::shares::get_by_hash(db, root.as_bytes()).await? {
        Some(row) => {
            let path = std::path::PathBuf::from(row.path);
            let name = row.name;
            // Hashing the file to build its tree is blocking work; keep it off the
            // async worker.
            let file = tokio::task::spawn_blocking(move || ServedFile::open(&path, name)).await??;
            let _active = ActiveGuard::new(&metrics.active_uploads);
            transfer::serve_file_with(send, recv, &file, &mut |bytes| metrics.record_upload(bytes))
                .await?;
        }
        None => transfer::reject_not_found(send).await?,
    }
    Ok(())
}

/// A [`BlockSink`] that writes verified blocks into a partial file on disk at their
/// offsets, so a download is never held in memory.
struct PartSink {
    file: std::fs::File,
    metrics: Ed3kMetrics,
}

impl BlockSink for PartSink {
    fn put(&mut self, offset: u64, bytes: &[u8]) -> std::io::Result<()> {
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.write_all(bytes)?;
        self.metrics.record_download(bytes.len() as u64);
        Ok(())
    }
}

/// Download the file named by `root` into `part_path`, trying each bootstrap peer
/// until one serves it. Returns the file's size and advertised name. The caller
/// finalizes the `.part` (move into place, index as a share) as for any download.
pub async fn download_to_part(
    handle: &Ed3kHandle,
    root: blake3::Hash,
    part_path: &Path,
) -> Result<DownloadSummary> {
    if handle.bootstrap.is_empty() {
        anyhow::bail!("no ed3k bootstrap peers configured");
    }
    let _active = ActiveGuard::new(&handle.metrics.active_downloads);
    for peer in &handle.bootstrap {
        match dial_and_download(&handle.key, peer, root, part_path, &handle.metrics).await {
            Ok(summary) => {
                info!(peer = %peer.addr, bytes = summary.size, "ed3k download complete");
                return Ok(summary);
            }
            Err(e) => {
                debug!(peer = %peer.addr, error = %e, "ed3k peer did not serve the file");
            }
        }
    }
    anyhow::bail!("no ed3k peer served {}", root.to_hex())
}

/// Download the file named by `root` over ed3k and place it in the download
/// directory, indexed as a share (so it can itself be served). Returns the final
/// path and its BLAKE3 root (which, being block-size independent, equals `root`).
pub async fn download_and_finalize(
    handle: &Ed3kHandle,
    config: &Config,
    db: &Db,
    root: blake3::Hash,
) -> Result<(std::path::PathBuf, [u8; 32])> {
    let part = config
        .storage
        .temp_dir
        .join(format!("{}.ed3k.part", root.to_hex()));
    let summary = download_to_part(handle, root, &part).await?;

    let name = safe_name(&summary.name).unwrap_or_else(|| format!("{}.bin", root.to_hex()));
    std::fs::create_dir_all(&config.storage.download_dir)?;
    let dest = config.storage.download_dir.join(&name);
    crate::fsutil::move_file(&part, &dest).await?;

    let got = crate::api::shares::index_file(db, &dest, Some(&config.storage.outboard_dir)).await?;
    info!(path = %dest.display(), root = %root.to_hex(), "ed3k download finalized");
    Ok((dest, got))
}

/// The final path component of an untrusted peer-supplied name, rejecting anything
/// that is empty or tries to escape the download directory.
fn safe_name(name: &str) -> Option<String> {
    let base = Path::new(name).file_name()?.to_str()?;
    if base.is_empty() || base == "." || base == ".." {
        return None;
    }
    Some(base.to_string())
}

/// Dial one peer and stream the file to `part_path`, verifying the peer's identity
/// against the node ID we dialed (§4.1).
async fn dial_and_download(
    key: &NodeKey,
    peer: &BootstrapPeer,
    root: blake3::Hash,
    part_path: &Path,
    metrics: &Ed3kMetrics,
) -> Result<DownloadSummary> {
    let udp = UdpSocket::bind("0.0.0.0:0").await?;
    let endpoint = transport::dialer(udp, obf_id(&peer.node_id))?;
    let conn = transport::connect(&endpoint, key, peer.addr).await?;

    // The peer that answered must be the one we dialed (§4.1).
    let presented = peer_node_id(&conn).context("peer presented no usable identity")?;
    if presented != peer.node_id {
        anyhow::bail!("ed3k peer node ID mismatch at {}", peer.addr);
    }

    if let Some(parent) = part_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(part_path)?;
    let mut sink = PartSink {
        file,
        metrics: metrics.clone(),
    };
    let summary = transfer::download_to(&conn, root, &mut sink).await?;
    sink.file.sync_all()?;
    Ok(summary)
}

/// A [`BlockSink`] writing verified blocks into an existing shared `.part` at their
/// offsets, without truncating it: the file is pre-sized and the Rucio engine writes
/// its own (disjoint) regions in parallel.
struct SharedPartSink<'a> {
    file: &'a mut std::fs::File,
    metrics: &'a Ed3kMetrics,
}

impl BlockSink for SharedPartSink<'_> {
    fn put(&mut self, offset: u64, bytes: &[u8]) -> std::io::Result<()> {
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.write_all(bytes)?;
        self.metrics.record_download(bytes.len() as u64);
        Ok(())
    }
}

/// The 256 KiB block indices a transfer chunk covers, clamped to the file. Chunk
/// and block sizes are both powers of two with the chunk a multiple of the block,
/// so the ranges line up and a chunk maps to a whole run of blocks.
fn chunk_blocks(chunk_idx: u32, chunk_size: u32, total_size: u64) -> Vec<u64> {
    let bl = rucio_ed3k::hashes::BLOCK_LEN as u64;
    let start = chunk_idx as u64 * chunk_size as u64;
    let end = (start + chunk_size as u64).min(total_size);
    (start / bl..end.div_ceil(bl)).collect()
}

/// An ed3k dial target: a configured bootstrap peer (whose full node ID we know) or
/// a §14-discovered peer (known only by its `obf_id` prefix, derived from an eD2K
/// user hash). Both dial with the `obf_id`; a bootstrap peer is verified exactly
/// against its node ID, a discovered one by the 12-byte prefix match (§14.2).
#[derive(Clone, Copy)]
struct Ed3kSource {
    addr: SocketAddr,
    obf_id: [u8; 12],
    node_id: Option<[u8; 16]>,
}

impl Ed3kSource {
    fn from_bootstrap(p: &BootstrapPeer) -> Self {
        Self {
            addr: p.addr,
            obf_id: obf_id(&p.node_id),
            node_id: Some(p.node_id),
        }
    }

    fn from_hint(h: &DialHint) -> Self {
        Self {
            addr: h.addr,
            obf_id: h.obf_id,
            node_id: None,
        }
    }

    /// Whether the peer that answered is the one this source pointed to: an exact
    /// node-ID match for a bootstrap peer, a §14.2 obf_id-prefix match otherwise.
    fn verify(&self, presented: &[u8; 16]) -> bool {
        match self.node_id {
            Some(id) => presented == &id,
            None => presented[..12] == self.obf_id,
        }
    }
}

/// How long a §14-discovered ed3k peer stays a candidate after its eD2K source
/// record was last seen.
const ED3K_PEER_TTL: Duration = Duration::from_secs(30 * 60);
/// Cap on remembered discovered peers, so a flood of eD2K sources can't grow the
/// set without bound (oldest-to-expire dropped first).
const ED3K_PEER_MAX: usize = 256;
/// At most this many ed3k peers are dialed in one fetch round, so a large candidate
/// set can't turn a round into a long sweep of handshakes.
const ED3K_DIAL_CAP: usize = 8;

/// Ed3k peers discovered through the eD2K bridge (§14), keyed by endpoint and
/// obf_id, each with an expiry. Shared process-wide so the eMule worker can record
/// them without threading a handle through its machinery.
type DiscoveredPeers = Mutex<HashMap<(SocketAddr, [u8; 12]), Instant>>;
static DISCOVERED: OnceLock<DiscoveredPeers> = OnceLock::new();

fn discovered() -> &'static DiscoveredPeers {
    DISCOVERED.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Record an eD2K source the eMule bridge saw: if its user hash is a §14.2 derived
/// ed3k hash, remember the peer's ed3k endpoint for [`ED3K_PEER_TTL`] so a
/// multi-network download can try it. A no-op for a plain eD2K source.
pub fn note_ed2k_source(user_hash: &[u8; 16], ip: IpAddr, tcp_port: u16) {
    let Some(hint) = discovery::recognise_source(user_hash, ip, tcp_port) else {
        return;
    };
    let now = Instant::now();
    let mut g = discovered().lock().unwrap();
    g.retain(|_, until| *until > now);
    g.insert((hint.addr, hint.obf_id), now + ED3K_PEER_TTL);
    // Keep the set bounded: drop the soonest-to-expire beyond the cap.
    if g.len() > ED3K_PEER_MAX {
        let mut by_exp: Vec<_> = g.iter().map(|(k, v)| (*v, *k)).collect();
        by_exp.sort_unstable_by_key(|(exp, _)| *exp);
        let excess = g.len() - ED3K_PEER_MAX;
        for (_, k) in by_exp.into_iter().take(excess) {
            g.remove(&k);
        }
    }
}

/// Live §14-discovered ed3k peers, expired entries pruned.
fn discovered_hints() -> Vec<DialHint> {
    let now = Instant::now();
    let mut g = discovered().lock().unwrap();
    g.retain(|_, until| *until > now);
    g.keys()
        .map(|(addr, obf_id)| DialHint {
            addr: *addr,
            obf_id: *obf_id,
        })
        .collect()
}

/// Fetch the reserved transfer `chunks` of `root` from one ed3k `src` into the
/// shared `.part`, pulling each chunk's 256 KiB blocks and verifying them against
/// the root (§12.4). Returns the chunks fully written, in order — the caller folds
/// those into the download and re-queues the rest. Dials the source and opens one
/// file stream (fetching the chaining values once), then fetches chunk by chunk so
/// a mid-stream failure still banks what already arrived.
async fn fetch_reserved_chunks(
    handle: &Ed3kHandle,
    src: &Ed3kSource,
    root: blake3::Hash,
    ctx: &Ed3kPartContext,
    chunks: &[u32],
) -> Result<Vec<u32>> {
    let _active = ActiveGuard::new(&handle.metrics.active_downloads);

    let udp = UdpSocket::bind("0.0.0.0:0").await?;
    let endpoint = transport::dialer(udp, src.obf_id)?;
    let conn = transport::connect(&endpoint, &handle.key, src.addr).await?;

    // The peer that answered must be the one the source pointed to (§4.1, §14.2).
    let presented = peer_node_id(&conn).context("peer presented no usable identity")?;
    if !src.verify(&presented) {
        anyhow::bail!("ed3k peer identity mismatch at {}", src.addr);
    }

    let mut dl = transfer::open_download(&conn, root).await?;
    if dl.size() != ctx.total_size {
        anyhow::bail!(
            "ed3k peer reports size {} for {}, expected {}",
            dl.size(),
            root.to_hex(),
            ctx.total_size
        );
    }

    // Open the shared `.part` without truncating: Rucio pre-sized it and writes
    // its own regions; ed3k only fills the (disjoint) reserved chunks.
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(&ctx.part_path)?;
    let mut done = Vec::new();
    for &chunk in chunks {
        let blocks = chunk_blocks(chunk, ctx.chunk_size, ctx.total_size);
        let mut sink = SharedPartSink {
            file: &mut file,
            metrics: &handle.metrics,
        };
        match dl.fetch_blocks(&blocks, &mut sink).await {
            Ok(()) => {
                // Flush before reporting: a chunk marked done in the DB is trusted
                // on resume without re-reading its bytes.
                file.flush().ok();
                done.push(chunk);
            }
            Err(e) => {
                debug!(addr = %src.addr, chunk, error = %e, "ed3k chunk fetch failed");
                break;
            }
        }
    }
    dl.finish().await.ok();
    Ok(done)
}

/// The result of one ed3k fetch attempt for a multi-network download, carried back
/// to the download loop: the chunks it had `reserved` for ed3k and the subset it
/// actually `done` (wrote and verified). The loop folds `done` into the download
/// and returns the rest to the Rucio queue.
pub struct Ed3kFetchOutcome {
    pub root: [u8; 32],
    pub reserved: Vec<u32>,
    pub done: Vec<u32>,
}

/// Try the known ed3k peers in turn for the reserved `chunks` of `root`, returning
/// the chunks the first peer that has the file supplies. Candidates are the
/// configured bootstrap peers plus the ed3k peers discovered through the eD2K bridge
/// (§14), capped at [`ED3K_DIAL_CAP`] dials per round. Empty if none serves the file.
pub async fn fetch_reserved(
    handle: &Ed3kHandle,
    root: blake3::Hash,
    ctx: &Ed3kPartContext,
    chunks: &[u32],
) -> Vec<u32> {
    let mut sources: Vec<Ed3kSource> = handle
        .bootstrap
        .iter()
        .map(Ed3kSource::from_bootstrap)
        .collect();
    sources.extend(discovered_hints().iter().map(Ed3kSource::from_hint));

    for src in sources.iter().take(ED3K_DIAL_CAP) {
        match fetch_reserved_chunks(handle, src, root, ctx, chunks).await {
            Ok(done) if !done.is_empty() => {
                info!(
                    addr = %src.addr,
                    root = %root.to_hex(),
                    got = done.len(),
                    "ed3k supplied chunks for a multi-network download"
                );
                return done;
            }
            Ok(_) => {}
            Err(e) => debug!(addr = %src.addr, error = %e, "ed3k source attempt failed"),
        }
    }
    Vec::new()
}

/// The 16-byte ed3k node ID of a connected peer, from the raw Ed25519 key it
/// presented in the TLS handshake (RFC 7250).
fn peer_node_id(conn: &quinn::Connection) -> Option<[u8; 16]> {
    let certs = conn
        .peer_identity()?
        .downcast::<Vec<rustls::pki_types::CertificateDer<'static>>>()
        .ok()?;
    let key = rucio_ed3k::tls::peer_public_key(certs.first()?)?;
    Some(rucio_ed3k::identity::node_id(&key))
}

/// Lowercase hex of a 16-byte ID, for logging.
fn hex16(id: &[u8; 16]) -> String {
    id.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn note_ed2k_source_records_only_derived_ed3k_peers() {
        use rucio_ed3k::identity;
        use rucio_ed3k::tls::NodeKey;

        // A source whose eD2K user hash is derived from an ed3k node ID (§14.2) is
        // remembered as a dial hint pointing at its UDP = TCP port (§14.1).
        let key = NodeKey::generate().unwrap();
        let node_id = key.node_id();
        let hash = identity::derived_ed2k_user_hash(&node_id);
        let ip = IpAddr::V4(std::net::Ipv4Addr::new(198, 51, 100, 23));
        note_ed2k_source(&hash, ip, 4662);
        assert!(discovered_hints().iter().any(|h| {
            h.addr == SocketAddr::new(ip, 4662) && h.obf_id == identity::obf_id(&node_id)
        }));

        // A plain (non-derived) user hash is ignored — unique IP so the shared
        // process-wide registry can't let another test's entry mask the check.
        let plain_ip = IpAddr::V4(std::net::Ipv4Addr::new(198, 51, 100, 99));
        note_ed2k_source(&[0u8; 16], plain_ip, 4662);
        assert!(
            !discovered_hints()
                .iter()
                .any(|h| h.addr == SocketAddr::new(plain_ip, 4662))
        );
    }

    #[test]
    fn ed3k_source_verification_matches_its_origin() {
        let node_id = [0xABu8; 16];
        let addr = SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 4673);

        // A bootstrap source is verified against the full node ID.
        let boot = Ed3kSource::from_bootstrap(&BootstrapPeer { node_id, addr });
        assert!(boot.verify(&node_id));
        let mut other = node_id;
        other[15] ^= 1;
        assert!(!boot.verify(&other));

        // A discovered source accepts any node ID sharing its 12-byte obf_id (§14.2).
        let hint = DialHint {
            addr,
            obf_id: obf_id(&node_id),
        };
        let disc = Ed3kSource::from_hint(&hint);
        assert!(disc.verify(&node_id)); // prefix matches
        assert!(disc.verify(&other)); // differs only past the obf_id prefix
        let mut off_prefix = node_id;
        off_prefix[0] ^= 1;
        assert!(!disc.verify(&off_prefix));
    }

    #[test]
    fn parses_a_valid_bootstrap_entry() {
        let id = "cf617f4479e97358c9d31741900a90ae";
        let peer = parse_bootstrap(&format!("{id}@203.0.113.7:4673")).unwrap();
        assert_eq!(hex16(&peer.node_id), id);
        assert_eq!(peer.addr.port(), 4673);
    }

    #[test]
    fn rejects_malformed_bootstrap_entries() {
        assert!(parse_bootstrap("no-at-sign").is_none());
        assert!(parse_bootstrap("short@203.0.113.7:4673").is_none());
        assert!(parse_bootstrap("cf617f4479e97358c9d31741900a90ae@not-an-addr").is_none());
    }

    #[test]
    fn safe_name_strips_paths_and_rejects_traversal() {
        assert_eq!(safe_name("movie.mkv").as_deref(), Some("movie.mkv"));
        // A peer cannot escape the download directory.
        assert_eq!(safe_name("/etc/passwd").as_deref(), Some("passwd"));
        assert_eq!(safe_name("../../secret").as_deref(), Some("secret"));
        assert!(safe_name("").is_none());
        assert!(safe_name("..").is_none());
    }

    #[test]
    fn chunk_blocks_maps_transfer_chunks_to_256k_blocks() {
        let mib = 1024 * 1024u32;
        let chunk = 4 * mib; // Rucio transfer chunk = 16 ed3k blocks
        // A full interior chunk covers its 16 aligned 256 KiB blocks.
        assert_eq!(
            chunk_blocks(0, chunk, 100 * mib as u64),
            (0..16).collect::<Vec<_>>()
        );
        assert_eq!(
            chunk_blocks(2, chunk, 100 * mib as u64),
            (32..48).collect::<Vec<_>>()
        );
        // The last, ragged chunk is clamped to the file's final (partial) block.
        let total = 9 * mib as u64 + 1; // chunk 2 holds 1 MiB + 1 byte
        assert_eq!(chunk_blocks(2, chunk, total), (32..37).collect::<Vec<_>>());
    }

    /// Spin up a real ed3k node serving `file` on a fresh obfuscated-QUIC listener,
    /// accepting one connection. Returns the listen address, the server node ID, and
    /// the join handle (held so the endpoint stays open for the download's lifetime).
    async fn serve_one(file: ServedFile) -> (SocketAddr, [u8; 16], tokio::task::JoinHandle<()>) {
        let key = NodeKey::generate().unwrap();
        let node_id = key.node_id();
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = udp.local_addr().unwrap();
        let endpoint = transport::listener(&key, udp).unwrap();
        let task = tokio::spawn(async move {
            let incoming = endpoint.accept().await.expect("no inbound connection");
            let conn = incoming.await.expect("handshake failed");
            transfer::serve(&conn, &file).await.expect("serve failed");
            // Hold the endpoint open until the transfer completes.
            drop(endpoint);
        });
        (addr, node_id, task)
    }

    /// Build a client-side [`Ed3kHandle`] whose only bootstrap peer is `addr`/`node_id`.
    /// Its own listener exists only to satisfy the struct; `fetch_reserved` dials out
    /// on a fresh socket per attempt and never uses it.
    async fn test_handle(addr: SocketAddr, node_id: [u8; 16]) -> Ed3kHandle {
        let key = NodeKey::generate().unwrap();
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let endpoint = transport::listener(&key, udp).unwrap();
        let metrics = Ed3kMetrics::new(Arc::new(Metrics::default()), Arc::new(Metrics::default()));
        Ed3kHandle {
            key: Arc::new(key),
            bootstrap: vec![BootstrapPeer { node_id, addr }],
            metrics,
            _endpoint: endpoint,
        }
    }

    /// End-to-end over the real obfuscated-QUIC transport: a bootstrap peer serves a
    /// 3-block file, and `fetch_reserved` pulls only the chunks reserved for ed3k
    /// ([0] and [2]) into the shared `.part`, verifying each 256 KiB block against the
    /// root (§12.4), while the unreserved chunk's region stays a hole for Rucio.
    #[tokio::test]
    async fn fetch_reserved_pulls_chunks_over_real_transport() {
        // 660_000 bytes = blocks 0, 1 and a ragged 2; chunk size = one 256 KiB block,
        // so transfer chunk k maps exactly to block k.
        let data: Vec<u8> = (0..660_000usize)
            .map(|i| (i.wrapping_mul(131) ^ (i >> 3)) as u8)
            .collect();
        let total_size = data.len() as u64;
        let chunk_size = rucio_ed3k::hashes::BLOCK_LEN as u32; // 256 KiB
        let bl = chunk_size as usize;

        let file = ServedFile::new(data.clone(), "e2e.bin");
        let root = file.root();
        let (addr, node_id, server) = serve_one(file).await;
        let handle = test_handle(addr, node_id).await;

        // Rucio pre-sizes the `.part`; ed3k writes its reserved regions into it.
        let mut part_path = std::env::temp_dir();
        part_path.push(format!("rucio-ed3k-e2e-{}.part", std::process::id()));
        std::fs::write(&part_path, vec![0u8; data.len()]).unwrap();
        let ctx = Ed3kPartContext {
            part_path: part_path.clone(),
            total_size,
            chunk_size,
        };

        // Reserve chunks 0 and 2 for ed3k; leave chunk 1 to Rucio.
        let done = fetch_reserved(&handle, root, &ctx, &[0, 2]).await;
        server.await.unwrap();
        assert_eq!(done, vec![0, 2]);

        let got = std::fs::read(&part_path).unwrap();
        std::fs::remove_file(&part_path).ok();
        // Chunk 0 and the ragged chunk 2 arrived, byte-exact and root-verified…
        assert_eq!(&got[..bl], &data[..bl]);
        assert_eq!(&got[2 * bl..], &data[2 * bl..]);
        // …while chunk 1 was never reserved for ed3k, so its region stays a hole.
        assert!(got[bl..2 * bl].iter().all(|&b| b == 0));
    }
}
