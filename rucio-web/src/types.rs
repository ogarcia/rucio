use rust_i18n::t;
use serde::{Deserialize, Serialize};

// ── Status ───────────────────────────────────────────────────────────────────

#[derive(Deserialize, Clone, Debug)]
pub struct StatusResponse {
    pub peer_id: String,
    pub class: String,
    /// AutoNAT reachability state ("Confirmed" / "Verifying" / "NoServers").
    /// Only meaningful while the node is LowID — see [`reachability_hint`].
    #[serde(default)]
    pub reachability: String,
    pub connected_peers: usize,
    pub listen_addrs: Vec<String>,
    pub observed_addrs: Vec<String>,
    pub uptime_secs: u64,
    pub version: String,
    #[serde(default)]
    pub commit: String,
    #[serde(default)]
    pub active_downloads: usize,
    #[serde(default)]
    pub active_uploads: usize,
    #[serde(default)]
    pub external_ip: Option<String>,
}

/// One entry of GET /api/v1/peers (a recently-seen peer from the local DB).
#[derive(Deserialize, Clone, Debug)]
pub struct PeerInfo {
    pub peer_id: String,
    pub addresses: Vec<String>,
    pub class: String,
    /// Identify agent string (e.g. `Rucio/0.28.0 (Linux x86_64) libp2p/0.56.0`).
    /// Absent until the peer has completed an Identify exchange.
    #[serde(default)]
    pub agent_version: Option<String>,
}

#[derive(Deserialize, Clone, Debug)]
pub struct PeersResponse {
    pub peers: Vec<PeerInfo>,
}

// ── Filesystem browser (GET /api/v1/fs/list) ─────────────────────────────────

/// One sub-directory in a server-side directory listing.
#[derive(Deserialize, Clone, Debug)]
pub struct FsEntry {
    pub name: String,
    pub path: String,
}

/// One level of the daemon host's filesystem, for the share folder picker.
#[derive(Deserialize, Clone, Debug)]
pub struct FsListResponse {
    pub path: String,
    #[serde(default)]
    pub parent: Option<String>,
    #[serde(default)]
    pub roots: Vec<String>,
    #[serde(default)]
    pub entries: Vec<FsEntry>,
}

// ── eMule status ───────────────────────────────────────────────────────────

#[derive(Deserialize, Clone, Copy, Debug, Default, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum EmuleConnectivity {
    Open,
    Firewalled,
    #[default]
    Unknown,
}

#[derive(Deserialize, Clone, Debug)]
pub struct EmuleStatusResponse {
    pub feature_enabled: bool,
    #[serde(default)]
    pub runtime_enabled: bool,
    #[serde(default)]
    pub nodes_dat_present: bool,
    #[serde(default)]
    pub contacts: usize,
    #[serde(default)]
    pub connected_peers: usize,
    #[serde(default)]
    pub external_ip: Option<String>,
    #[serde(default)]
    pub tcp_port: Option<u16>,
    #[serde(default)]
    pub udp_port: Option<u16>,
    #[serde(default)]
    pub connectivity: EmuleConnectivity,
    #[serde(default)]
    pub active_downloads: usize,
    #[serde(default)]
    pub upload_slots_total: usize,
    #[serde(default)]
    pub upload_slots_in_use: usize,
    #[serde(default)]
    pub inbound_connections: u64,
}

/// ed3k node status, from `GET /api/v1/ed3k/status`. The route only exists on
/// builds with the `ed3k` feature, so a missing route (404) also means "off".
#[derive(Deserialize, Clone, Debug, Default)]
pub struct Ed3kStatusResponse {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub node_id: Option<String>,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub bootstrap_peers: usize,
    #[serde(default)]
    pub active_downloads: usize,
    #[serde(default)]
    pub active_uploads: usize,
}

// ── Shares ─────────────────────────────────────────────────────────────────

/// Why a watched directory exists — drives the badge in the Shares tab.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum SharedDirKind {
    /// A folder the user added through the app; removable.
    #[default]
    User,
    /// The global download directory.
    Downloads,
    /// The pin directory.
    Pins,
    /// A category's destination directory.
    Category,
    /// Declared in `[storage].shared_dirs` in the config file.
    Config,
}

/// How a directory's extension list is applied, mirrored from the daemon.
#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ExtFilterMode {
    #[default]
    All,
    Only,
    Except,
}

/// Which files under a shared directory are shared, mirrored from the daemon.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
pub struct ShareFilter {
    #[serde(default = "default_recursive")]
    pub recursive: bool,
    #[serde(default)]
    pub ext_mode: ExtFilterMode,
    #[serde(default)]
    pub extensions: Option<String>,
}

fn default_recursive() -> bool {
    true
}

impl Default for ShareFilter {
    fn default() -> Self {
        Self {
            recursive: true,
            ext_mode: ExtFilterMode::All,
            extensions: None,
        }
    }
}

/// A watched directory (the unit of add/remove). GET /api/v1/shares.
#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct SharedDir {
    pub path: String,
    pub protected: bool,
    #[serde(default)]
    pub kind: SharedDirKind,
    pub file_count: u64,
    pub total_size: u64,
    /// Bytes free on the filesystem hosting this dir, or `None` when the daemon
    /// couldn't determine it (stat error, or a platform without `statvfs`).
    #[serde(default)]
    pub free_space: Option<u64>,
    #[serde(default)]
    pub filter: ShareFilter,
}

#[derive(Deserialize, Clone, Debug)]
pub struct SharedDirsResponse {
    pub dirs: Vec<SharedDir>,
}

/// A single shared file. GET /api/v1/shares/files.
#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct ShareFile {
    pub root_hash: String,
    pub name: String,
    pub size: u64,
    pub path: String,
    pub magnet: String,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub chunk_count: u64,
    /// eMule `ed2k://` link, present once the file has been hashed for eMule
    /// seeding (absent until then, or when eMule support is off).
    #[serde(default)]
    pub ed2k: Option<String>,
}

#[derive(Deserialize, Clone, Debug)]
pub struct SharesFilesResponse {
    pub shares: Vec<ShareFile>,
    /// Total files matching the filter (server-side), for "N of TOTAL" + paging.
    pub total: u64,
}

/// A pinned item (content kept available on purpose). GET /api/v1/pins.
/// `state` is `available` (present and shared), `fetching`, or `missing`.
#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct Pin {
    pub root_hash: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub size: Option<u64>,
    pub state: String,
    /// Publishing collection this pin is filed under, if any.
    #[serde(default)]
    pub collection: Option<String>,
    pub added_at: i64,
}

#[derive(Deserialize, Clone, Debug)]
pub struct PinsResponse {
    pub pins: Vec<Pin>,
    /// Distinct collection labels in use, for the picker.
    #[serde(default)]
    pub collections: Vec<String>,
}

/// Anonymous count of distinct peers that recently fetched our pin-set.
/// GET /api/v1/pinset/probes.
#[derive(Deserialize, Clone, Debug)]
pub struct PinsetProbes {
    pub count: u64,
}

/// A subscription: another node's pin-set we mirror within a quota.
/// GET /api/v1/subscriptions.
#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct Subscription {
    pub peer_id: String,
    pub quota_bytes: u64,
    /// Bytes selected within quota (present + still-fetching).
    pub used_bytes: u64,
    /// Bytes actually on disk so far.
    #[serde(default)]
    pub present_bytes: u64,
    pub wanted_count: usize,
    /// Wanted entries already on disk; `wanted_count - present_count` are fetching.
    #[serde(default)]
    pub present_count: usize,
    pub skipped_count: usize,
    pub last_version: i64,
    pub last_synced_at: i64,
    pub added_at: i64,
    /// true = mirror the whole peer; false = only `followed_collections`.
    #[serde(default = "default_true")]
    pub follow_all: bool,
    /// Collections of this peer we follow ("" = uncollected pins).
    #[serde(default)]
    pub followed_collections: Vec<String>,
    /// Collections seen in this peer's synced pin-set ("" = uncollected).
    #[serde(default)]
    pub available_collections: Vec<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize, Clone, Debug)]
pub struct SubscriptionsResponse {
    pub subscriptions: Vec<Subscription>,
}

/// One file in a subscription's mirror set. GET /subscriptions/{peer}/files.
/// `state` is `present`, `fetching`, `missing` or `skipped`.
#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct MirrorFile {
    pub root_hash: String,
    #[serde(default)]
    pub name: Option<String>,
    pub size: u64,
    pub state: String,
}

#[derive(Deserialize, Clone, Debug)]
pub struct SubscriptionFilesResponse {
    pub files: Vec<MirrorFile>,
}

/// Response to POST /api/v1/shares.
#[derive(Deserialize, Clone, Debug)]
pub struct AddShareResponse {
    pub queued: usize,
    pub errors: Vec<String>,
}

// ── Downloads ────────────────────────────────────────────────────────────────

#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum DownloadState {
    FindingProviders,
    Queued,
    Downloading,
    Stalled,
    Paused,
    Completed,
    Failed,
    Cancelled,
}

/// User-set download priority, mirrored from the daemon.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum DownloadPriority {
    Low,
    #[default]
    Medium,
    High,
}

impl DownloadPriority {
    /// Wire value used by the API (`low` | `medium` | `high`).
    pub fn as_str(self) -> &'static str {
        match self {
            DownloadPriority::Low => "low",
            DownloadPriority::Medium => "medium",
            DownloadPriority::High => "high",
        }
    }
}

#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct DownloadResponse {
    pub id: i64,
    pub root_hash: String,
    pub name: Option<String>,
    pub size: Option<u64>,
    pub bytes_done: u64,
    pub state: DownloadState,
    pub error: Option<String>,
    /// Live: smoothed download speed in bytes/s (non-zero only while transferring).
    #[serde(default)]
    pub speed_bps: Option<u64>,
    /// Live: estimated seconds to completion.
    #[serde(default)]
    pub eta_secs: Option<u64>,
    /// Live: total sources/providers known (shown while finding peers / queued).
    #[serde(default)]
    pub sources_total: Option<u32>,
    /// Live (eMule): best upload-queue rank across sources, when queued for a slot.
    #[serde(default)]
    pub best_queue_rank: Option<u32>,
    #[serde(default)]
    pub category_id: Option<i64>,
    #[serde(default)]
    pub priority: DownloadPriority,
}

#[derive(Deserialize, Clone, Debug)]
pub struct DownloadsResponse {
    pub downloads: Vec<DownloadResponse>,
}

#[derive(Deserialize, Clone, Debug)]
pub struct DownloadDetailResponse {
    pub id: i64,
    pub kind: String,
    pub root_hash: String,
    pub name: Option<String>,
    pub size: Option<u64>,
    pub bytes_done: u64,
    pub state: DownloadState,
    pub error: Option<String>,
    pub dest_path: Option<String>,
    pub link: Option<String>,
    #[serde(default)]
    pub sources_total: Option<u32>,
    #[serde(default)]
    pub sources_active: Option<u32>,
    #[serde(default)]
    pub speed_bps: Option<u64>,
    #[serde(default)]
    pub eta_secs: Option<u64>,
    #[serde(default)]
    pub peers: Vec<DownloadPeerDetail>,
    #[serde(default)]
    pub queued_sources: Option<u32>,
    #[serde(default)]
    pub best_queue_rank: Option<u32>,
    #[serde(default)]
    pub category_id: Option<i64>,
    #[serde(default)]
    pub priority: DownloadPriority,
}

/// One source we are downloading from (libp2p), mirrored from the daemon.
#[derive(Deserialize, Clone, Debug)]
pub struct DownloadPeerDetail {
    pub peer_id: String,
    pub address: Option<String>,
    pub bytes_downloaded: u64,
    pub chunks_in_flight: u32,
    pub rate_bps: u64,
}

/// Which network an active upload is served over.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UploadNetwork {
    Rucio,
    Emule,
}

/// A peer currently downloading a file from us (GET /api/v1/uploads,
/// WsEvent::UploadProgress).
#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct ActiveUpload {
    pub network: UploadNetwork,
    pub peer: String,
    /// eMule-only: the remote user's chosen nick, when they sent one.
    #[serde(default)]
    pub nick: Option<String>,
    pub file_hash: String,
    pub file_name: Option<String>,
    pub bytes_sent: u64,
    pub rate_bps: u64,
    pub started_at: u64,
}

#[derive(Deserialize, Clone, Debug)]
pub struct UploadsResponse {
    pub uploads: Vec<ActiveUpload>,
}

/// GET /api/v1/downloads/{id}/pieces — per-piece state for a block bar.
#[derive(Deserialize, Clone, Debug)]
pub struct DownloadPiecesResponse {
    pub pieces_total: u64,
    /// base64 LSB-first bitmap, 1 bit/piece, set when done.
    pub done_bitmap: String,
    /// Indices being fetched right now.
    pub in_flight: Vec<u32>,
    /// base64 LSB-first bitmap of pieces available across all known providers
    /// (the OR of their "have" sets). Empty when not probed yet.
    #[serde(default)]
    pub available_bitmap: String,
}

/// State of a single piece for rendering.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PieceState {
    /// Not held by us yet, but a provider currently offers it (or availability
    /// hasn't been probed, so we can't say it's missing).
    Pending,
    /// Not held by us and no current provider offers it — a gap in the swarm.
    Missing,
    InFlight,
    Done,
}

/// LSB-first bit test against a decoded bitmap; out-of-range bits read false.
fn bit_set(bytes: &[u8], i: usize) -> bool {
    bytes
        .get(i / 8)
        .map(|b| (b >> (i % 8)) & 1 == 1)
        .unwrap_or(false)
}

impl DownloadPiecesResponse {
    /// Decode the bitmaps + in-flight list into a per-piece state vector.
    /// Returns an empty vector if the done bitmap is malformed.
    pub fn piece_states(&self) -> Vec<PieceState> {
        use base64::Engine;
        let total = self.pieces_total as usize;
        let done = base64::engine::general_purpose::STANDARD
            .decode(&self.done_bitmap)
            .unwrap_or_default();
        let available = base64::engine::general_purpose::STANDARD
            .decode(&self.available_bitmap)
            .unwrap_or_default();
        // Only flag gaps once we actually have availability data; before the
        // first probe everything pending is just "pending", not "missing".
        let know_availability = !available.is_empty();
        let mut states = Vec::with_capacity(total);
        for i in 0..total {
            states.push(if bit_set(&done, i) {
                PieceState::Done
            } else if know_availability && !bit_set(&available, i) {
                PieceState::Missing
            } else {
                PieceState::Pending
            });
        }
        for &idx in &self.in_flight {
            if let Some(s) = states.get_mut(idx as usize)
                && *s != PieceState::Done
            {
                *s = PieceState::InFlight;
            }
        }
        states
    }

    /// Fraction of the file obtainable right now: pieces we already hold plus
    /// pieces a provider offers, over the total. `None` until availability has
    /// been probed (so callers can hide the figure rather than show a wrong
    /// "0%"). `1.0` means the whole file is reachable across the swarm.
    pub fn availability(&self) -> Option<f64> {
        use base64::Engine;
        let total = self.pieces_total as usize;
        if total == 0 {
            return None;
        }
        let available = base64::engine::general_purpose::STANDARD
            .decode(&self.available_bitmap)
            .unwrap_or_default();
        if available.is_empty() {
            return None;
        }
        let done = base64::engine::general_purpose::STANDARD
            .decode(&self.done_bitmap)
            .unwrap_or_default();
        let reachable = (0..total)
            .filter(|&i| bit_set(&done, i) || bit_set(&available, i))
            .count();
        Some(reachable as f64 / total as f64)
    }
}

/// States the daemon streams in `DownloadProgress`. A download that leaves
/// this set has reached a terminal or paused state the WS omits.
pub fn is_streamed_state(s: &DownloadState) -> bool {
    matches!(
        s,
        DownloadState::FindingProviders
            | DownloadState::Queued
            | DownloadState::Downloading
            | DownloadState::Stalled
    )
}

// ── Metrics ──────────────────────────────────────────────────────────────────

/// GET /api/v1/metrics — transfer counters for current session and all time.
#[derive(Deserialize, Clone, Debug)]
pub struct MetricsResponse {
    pub session: SessionMetrics,
    pub total: TotalMetrics,
    #[serde(default)]
    pub download_conns: usize,
    #[serde(default)]
    pub upload_conns: usize,
    /// eMule-only slice of `session` (rucio = `session` − this). `Some` only when
    /// the daemon has eMule active; drives the per-network split in the stats view.
    #[serde(default)]
    pub session_emule: Option<SessionMetrics>,
    #[serde(default)]
    pub download_conns_emule: Option<usize>,
    #[serde(default)]
    pub upload_conns_emule: Option<usize>,
    /// ed3k-only slice of `session` (rucio = `session` − every slice). `Some` only
    /// when the ed3k node is running; adds its own column to the split.
    #[serde(default)]
    pub session_ed3k: Option<SessionMetrics>,
    #[serde(default)]
    pub download_conns_ed3k: Option<usize>,
    #[serde(default)]
    pub upload_conns_ed3k: Option<usize>,
}

#[derive(Deserialize, Clone, Debug)]
pub struct SessionMetrics {
    pub uploaded_bytes: u64,
    pub downloaded_bytes: u64,
    pub upload_speed: u64,
    pub download_speed: u64,
    pub chunks_served: u64,
    pub chunks_received: u64,
    pub chunks_rejected: u64,
    pub ratio: Option<f64>,
    pub started_at: u64,
}

impl SessionMetrics {
    /// Seconds elapsed since the daemon started, derived from the JS clock.
    pub fn uptime_secs(&self) -> u64 {
        let now_ms = js_sys::Date::now();
        let now_secs = (now_ms / 1000.0) as u64;
        now_secs.saturating_sub(self.started_at)
    }
}

#[derive(Deserialize, Clone, Debug)]
pub struct TotalMetrics {
    pub uploaded_bytes: u64,
    pub downloaded_bytes: u64,
    pub chunks_served: u64,
    pub chunks_received: u64,
    pub chunks_rejected: u64,
    pub uptime_seconds: u64,
    pub ratio: Option<f64>,
}

// ── Temporary speed limit ─────────────────────────────────────────────────────

#[derive(Deserialize, Clone, Debug)]
pub struct TempLimitStatus {
    pub active: bool,
    pub upload_kbps: u64,
    pub download_kbps: u64,
}

#[derive(Serialize)]
pub struct RenameDownloadRequest {
    pub name: String,
}

#[derive(Serialize)]
pub struct TempLimitRequest {
    pub active: bool,
}

/// `GET`/`PUT /api/v1/config/downloads`: download-history behaviour toggles.
#[derive(Serialize, Deserialize, Clone, Copy, Debug)]
pub struct DownloadSettings {
    pub auto_clear_completed: bool,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug)]
pub struct SpeedLimits {
    pub upload_kbps: u64,
    pub download_kbps: u64,
}

/// Render a KB/s rate as a human-readable cap: `Unlimited` at 0, `KB/s` below
/// 1 MB/s, `MB/s` above (whole when round, else one decimal).
pub fn format_rate_kbps(kbps: u64) -> String {
    if kbps == 0 {
        t!("common.unlimited").to_string()
    } else if kbps >= 1024 {
        let mb = kbps as f64 / 1024.0;
        if mb.fract().abs() < 0.05 {
            format!("{mb:.0} MB/s")
        } else {
            format!("{mb:.1} MB/s")
        }
    } else {
        format!("{kbps} KB/s")
    }
}

/// Approximate a KB/s cap (binary KiB/s — the app's limit unit) as an ISP-style
/// *decimal bitrate*, for the read-only "≈" mirror under the speed inputs. ISPs
/// advertise links in bits per second (decimal), while the cap itself is bytes,
/// so showing both lets a user sanity-check a value against their plan without
/// the app ever storing or displaying anything but bytes elsewhere.
pub fn format_rate_bits(kbps: u64) -> String {
    let bits = kbps as f64 * 1024.0 * 8.0;
    let (val, unit) = if bits >= 1e9 {
        (bits / 1e9, "Gbps")
    } else if bits >= 1e6 {
        (bits / 1e6, "Mbps")
    } else {
        (bits / 1e3, "kbps")
    };
    if val.fract().abs() < 0.05 {
        format!("{val:.0} {unit}")
    } else {
        format!("{val:.1} {unit}")
    }
}

// ── Configuration ──────────────────────────────────────────────────────────

// Mirror of the daemon's GET/PUT /api/v1/config payloads.

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct NodeConfig {
    pub identity_path: String,
    pub listen_addrs: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ApiConfig {
    pub listen: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct NetworkConfig {
    pub bootstrap_peers: Vec<String>,
    #[serde(default)]
    pub download_limit_kbps: u64,
    #[serde(default)]
    pub upload_limit_kbps: u64,
    #[serde(default)]
    pub temp_download_limit_kbps: u64,
    #[serde(default)]
    pub temp_upload_limit_kbps: u64,
    #[serde(default)]
    pub max_upload_tasks: usize,
    #[serde(default)]
    pub exclusive_bootstrap: bool,
    #[serde(default = "default_upnp")]
    pub upnp: bool,
}

fn default_upnp() -> bool {
    true
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct StorageConfig {
    pub download_dir: String,
    pub temp_dir: String,
    #[serde(default)]
    pub outboard_dir: String,
    #[serde(default)]
    pub pin_dir: String,
    pub database_path: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct EmuleConfig {
    pub enabled: bool,
    /// Read-only (like `node.identity_path`); kept for a lossless round-trip.
    #[serde(default)]
    pub identity_path: String,
    pub temp_dir: String,
    pub udp_port: u16,
    pub tcp_port: u16,
    #[serde(default)]
    pub external_ip: Option<String>,
    pub download_slots_per_file: usize,
    pub max_upload_slots: usize,
    pub max_concurrent_downloads: usize,
    #[serde(default)]
    pub nick: String,
    #[serde(default)]
    pub min_source_speed_kib_s: u32,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ConfigSnapshot {
    pub node: NodeConfig,
    pub api: ApiConfig,
    pub network: NetworkConfig,
    pub storage: StorageConfig,
    pub emule: EmuleConfig,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ConfigResponse {
    pub current: ConfigSnapshot,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub pending: Option<Box<ConfigSnapshot>>,
    /// Dotted keys of fields pinned by an environment variable (server-computed).
    /// These render read-only; the daemon ignores any change to them on PUT.
    #[serde(default)]
    pub locked: Vec<String>,
}

// ── Searches ─────────────────────────────────────────────────────────────────

#[derive(Serialize)]
pub struct StartSearchRequest {
    pub keywords: Vec<String>,
}

#[derive(Deserialize, Clone, Debug)]
pub struct SearchStartedResponse {
    pub id: u64,
}

#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum SearchState {
    Running,
    Done,
    Cancelled,
}

#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum ResultSource {
    Rucio,
    Emule,
}

#[derive(Deserialize, Clone, Debug)]
pub struct SearchResult {
    pub result_id: usize,
    pub name: String,
    pub size: u64,
    pub source: ResultSource,
    #[serde(default)]
    pub download_link: Option<String>,
    #[serde(default)]
    pub providers: Option<Vec<String>>,
    #[serde(default)]
    pub peer_count: u32,
}

#[derive(Deserialize, Clone, Debug)]
pub struct SearchDetailResponse {
    pub state: SearchState,
    pub results: Vec<SearchResult>,
    #[serde(default)]
    pub emule_queued: bool,
}

#[derive(Deserialize, Clone, Debug)]
pub struct SearchSummary {
    pub id: u64,
    pub keywords: Vec<String>,
    pub state: SearchState,
    pub result_count: usize,
    /// True while the eMule/Kad2 leg is queued waiting for its turn.
    #[serde(default)]
    pub emule_queued: bool,
}

#[derive(Deserialize, Clone, Debug)]
pub struct SearchListResponse {
    pub searches: Vec<SearchSummary>,
}

// ── Categories ─────────────────────────────────────────────────────────────

/// A download category (GET /api/v1/categories). `Serialize` too so the same
/// struct backs create/update request bodies.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct Category {
    #[serde(default)]
    pub id: i64,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_keywords: Option<String>,
}

#[derive(Deserialize, Clone, Debug)]
pub struct CategoriesResponse {
    pub categories: Vec<Category>,
}

/// Colour used to render a category that has no colour of its own. The web
/// can't express "no colour" with an `<input type="color">`, so a colourless
/// category is shown as this neutral grey — consistently in both the list badge
/// and the Settings colour picker. A mid grey stays legible on light and dark.
pub const NEUTRAL_CATEGORY_COLOR: &str = "#64748b";

/// Pick a readable text colour (`#000`/`#fff`) for a `#rrggbb` badge background
/// by perceived luminance. Falls back to white for anything else.
pub fn contrast_text(hex: &str) -> &'static str {
    let h = hex.trim_start_matches('#');
    if h.len() == 6
        && let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&h[0..2], 16),
            u8::from_str_radix(&h[2..4], 16),
            u8::from_str_radix(&h[4..6], 16),
        )
    {
        let lum = 0.299 * r as f64 + 0.587 * g as f64 + 0.114 * b as f64;
        return if lum > 150.0 { "#000" } else { "#fff" };
    }
    "#fff"
}

// ── Notifications ────────────────────────────────────────────────────────────

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NotificationKind {
    Download,
    System,
}

#[derive(Deserialize, Clone, Debug)]
pub struct Notification {
    pub id: i64,
    pub kind: NotificationKind,
    /// English default title/body; shown verbatim when `code` is absent or the
    /// UI doesn't recognise it.
    pub title: String,
    pub body: String,
    /// Stable message code for localisation (see `notifications::localize`).
    #[serde(default)]
    pub code: Option<String>,
    /// Interpolation arguments for the localised message.
    #[serde(default)]
    pub args: std::collections::BTreeMap<String, String>,
    /// The resource a notification is about. Generic across kinds (a download's
    /// blake3 hash, a release URL, …); the UI only treats it as a click target
    /// when it is an `http(s)` URL — e.g. the update notice's release page.
    #[serde(default)]
    pub ref_key: Option<String>,
    pub created_at: i64,
    #[serde(default)]
    pub read: bool,
}

#[derive(Deserialize, Clone, Debug)]
pub struct NotificationList {
    pub items: Vec<Notification>,
    pub unread: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct NotificationSettings {
    pub enabled: bool,
    pub downloads: bool,
    pub system: bool,
    /// Periodic GitHub release check (automatic path only; the manual button in
    /// About always works). Defaults to on for an older daemon that omits it.
    #[serde(default = "default_true")]
    pub update_check: bool,
}

/// Result of the release update check (`GET /api/v1/update`,
/// `POST /api/v1/update/check`). The running version is shown from the status
/// response, so only the comparison fields are read here.
#[derive(Deserialize, Clone, Debug, Default)]
pub struct UpdateInfo {
    #[serde(default)]
    pub latest: Option<String>,
    #[serde(default)]
    pub newer: bool,
    #[serde(default)]
    pub release_url: Option<String>,
}

/// Outcome of `POST /config/notifications/webhooks/test`. The daemon also sends
/// a numeric `status`, but the UI only needs ok + error.
#[derive(Deserialize, Clone, Debug)]
pub struct WebhookTestResult {
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
}

/// A webhook target, round-tripped with `GET`/`PUT /config/notifications/webhooks`.
/// Mirrors the daemon's `WebhookConfig`; `format` is a plain string here so it
/// binds straight to a `<select>`.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct WebhookDef {
    pub url: String,
    pub format: String,
    #[serde(default)]
    pub kinds: Vec<NotificationKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
}

// ── WebSocket events ─────────────────────────────────────────────────────────

// Mirrors the daemon's WsEvent: { "type": "...", "data": ... }
#[derive(Deserialize, Clone, Debug)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum WsEvent {
    Ping,
    SessionStats {
        download_speed: u64,
        upload_speed: u64,
    },
    DownloadProgress(Vec<DownloadResponse>),
    UploadProgress(Vec<ActiveUpload>),
    IndexingCount {
        pending: usize,
        #[serde(default)]
        ed2k_pending: usize,
    },
    SearchResult {
        search_id: u64,
        result: SearchResult,
    },
    SearchStateChanged {
        id: u64,
        state: SearchState,
        result_count: usize,
        #[serde(default)]
        emule_queued: bool,
    },
    // peer_id is part of the WS payload but the client only keeps a count, so
    // it isn't read — kept so the event still deserializes.
    PeerConnected {
        #[allow(dead_code)]
        peer_id: String,
    },
    PeerDisconnected {
        #[allow(dead_code)]
        peer_id: String,
    },
    NodeClassChanged {
        class: String,
    },
    Notification(Notification),
}

// ── Helpers ──────────────────────────────────────────────────────────────────

pub fn format_size(bytes: u64) -> String {
    const KB: f64 = 1_024.0;
    const MB: f64 = KB * 1_024.0;
    const GB: f64 = MB * 1_024.0;
    let b = bytes as f64;
    if b < KB {
        format!("{bytes} B")
    } else if b < MB {
        format!("{:.1} KB", b / KB)
    } else if b < GB {
        format!("{:.1} MB", b / MB)
    } else {
        format!("{:.2} GB", b / GB)
    }
}

pub fn format_speed(bps: u64) -> String {
    if bps == 0 {
        String::new()
    } else {
        format!("{}/s", format_size(bps))
    }
}

/// Like [`format_speed`] but always renders a value, showing `0 KB/s` at rest.
/// Used in panels (e.g. statistics) where an empty string reads as missing data.
pub fn format_speed_full(bps: u64) -> String {
    if bps == 0 {
        "0 KB/s".to_string()
    } else {
        format!("{}/s", format_size(bps))
    }
}

pub fn format_eta(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3_600 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{}h {}m", secs / 3_600, (secs % 3_600) / 60)
    }
}

pub fn format_uptime(secs: u64) -> String {
    let d = secs / 86_400;
    let h = (secs % 86_400) / 3_600;
    let m = (secs % 3_600) / 60;
    // Unit suffixes are localized (they differ per language). Granularity stops
    // at the minute and drops leading zero units: "3d 14h 5m", "14h 5m", "5m".
    let (day, hour, min) = (
        t!("common.uptime_d", n = d),
        t!("common.uptime_h", n = h),
        t!("common.uptime_m", n = m),
    );
    if d > 0 {
        format!("{day} {hour} {min}")
    } else if h > 0 {
        format!("{hour} {min}")
    } else {
        min.to_string()
    }
}

/// Format the upload/download share ratio for display.
///
/// `None` means nothing has been downloaded: show "∞" if we uploaded anything
/// (pure seeding), otherwise a plain zero.
pub fn format_ratio(ratio: Option<f64>, uploaded_bytes: u64) -> String {
    match ratio {
        Some(r) => format!("{r:.2}"),
        None if uploaded_bytes > 0 => "∞".to_string(),
        None => "0.00".to_string(),
    }
}

pub fn class_badge(class: &str) -> (std::borrow::Cow<'static, str>, &'static str) {
    match class {
        // HighID/LowID are eMule jargon, kept verbatim; only Unknown is translated.
        "HighId" => ("HighID".into(), "badge badge-high"),
        "LowId" => ("LowID".into(), "badge badge-low"),
        _ => (t!("common.class_unknown"), "badge badge-unknown"),
    }
}

/// Short hint shown next to the class badge explaining the AutoNAT reachability
/// state. Only returned while the node is LowID — a HighID node is already
/// reachable, so the detail adds nothing. `None` means show nothing extra.
pub fn reachability_hint(
    class: &str,
    reachability: &str,
) -> Option<std::borrow::Cow<'static, str>> {
    if class != "LowId" {
        return None;
    }
    match reachability {
        "Verifying" => Some(t!("overlay.node.reachability_verifying")),
        "NoServers" => Some(t!("overlay.node.reachability_no_servers")),
        _ => None,
    }
}
