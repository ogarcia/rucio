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

use std::io::{Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use tokio::net::UdpSocket;
use tracing::{debug, info, warn};

use rucio_ed3k::identity::obf_id;
use rucio_ed3k::tls::NodeKey;
use rucio_ed3k::transfer::{self, BlockSink, DownloadSummary, ServedFile};
use rucio_ed3k::transport;

use crate::config::Config;
use crate::db::{self, Db};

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
}

/// Start the ed3k node: load the identity, bind the listener on `ed3k.port`, and
/// spawn the accept loop that serves shared files. Returns a handle for downloads.
pub async fn start(config: &Config, db: Db) -> Result<Ed3kHandle> {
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

    spawn_accept_loop(endpoint.clone(), db);

    Ok(Ed3kHandle {
        key,
        bootstrap,
        _endpoint: endpoint,
    })
}

/// Accept inbound connections forever, serving each from the share table.
fn spawn_accept_loop(endpoint: quinn::Endpoint, db: Db) {
    tokio::spawn(async move {
        while let Some(incoming) = endpoint.accept().await {
            let db = db.clone();
            tokio::spawn(async move {
                let conn = match incoming.await {
                    Ok(c) => c,
                    Err(e) => {
                        debug!(error = %e, "ed3k inbound connection failed");
                        return;
                    }
                };
                if let Err(e) = serve_conn(&conn, &db).await {
                    debug!(error = %e, "ed3k serve failed");
                }
            });
        }
    });
}

/// Serve one inbound file stream: read the requested root, look it up in the share
/// table, and serve it from disk — or answer NOT_FOUND.
async fn serve_conn(conn: &quinn::Connection, db: &Db) -> Result<()> {
    let (send, recv, root) = transfer::accept_request(conn).await?;
    match db::shares::get_by_hash(db, root.as_bytes()).await? {
        Some(row) => {
            let path = std::path::PathBuf::from(row.path);
            let name = row.name;
            // Hashing the file to build its tree is blocking work; keep it off the
            // async worker.
            let file = tokio::task::spawn_blocking(move || ServedFile::open(&path, name)).await??;
            transfer::serve_file(send, recv, &file).await?;
        }
        None => transfer::reject_not_found(send).await?,
    }
    Ok(())
}

/// A [`BlockSink`] that writes verified blocks into a partial file on disk at their
/// offsets, so a download is never held in memory.
struct PartSink {
    file: std::fs::File,
}

impl BlockSink for PartSink {
    fn put(&mut self, offset: u64, bytes: &[u8]) -> std::io::Result<()> {
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.write_all(bytes)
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
    for peer in &handle.bootstrap {
        match dial_and_download(&handle.key, peer, root, part_path).await {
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
    let mut sink = PartSink { file };
    let summary = transfer::download_to(&conn, root, &mut sink).await?;
    sink.file.sync_all()?;
    Ok(summary)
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
    fn parses_a_valid_bootstrap_entry() {
        let id = "cf617f4479e97358c9d31741900a90ae";
        let peer = parse_bootstrap(&format!("{id}@203.0.113.7:4663")).unwrap();
        assert_eq!(hex16(&peer.node_id), id);
        assert_eq!(peer.addr.port(), 4663);
    }

    #[test]
    fn rejects_malformed_bootstrap_entries() {
        assert!(parse_bootstrap("no-at-sign").is_none());
        assert!(parse_bootstrap("short@203.0.113.7:4663").is_none());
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
}
