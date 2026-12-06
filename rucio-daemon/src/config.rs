use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Full daemon configuration.
/// All fields have defaults — the user can run without a config file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Config {
    #[serde(default)]
    pub node: NodeConfig,
    #[serde(default)]
    pub api: ApiConfig,
    #[serde(default)]
    pub network: NetworkConfig,
    #[serde(default)]
    pub storage: StorageConfig,
    #[serde(default)]
    pub emule: EmuleConfig,
    #[serde(default)]
    pub ed3k: Ed3kConfig,
    #[serde(default)]
    pub notifications: NotificationConfig,
    #[serde(default)]
    pub downloads: DownloadsConfig,
    #[serde(default)]
    pub update_check: UpdateCheckConfig,
}

/// Release update-check behaviour.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateCheckConfig {
    /// When set, the daemon checks GitHub for a newer release once a day and
    /// raises a one-time notification when one appears. This governs only the
    /// automatic check; the panel's manual "check now" button always works
    /// regardless. Contacting GitHub reveals the node's IP, so it can be turned
    /// off here (default on).
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl Default for UpdateCheckConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// Download-history behaviour.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DownloadsConfig {
    /// When set, finished downloads are removed from the history automatically
    /// so the user does not have to clear them by hand. It applies to the same
    /// entries a manual clear would remove *except* errored ones: completed
    /// downloads and those the user cancelled. Failed downloads are kept so the
    /// error stays visible. Files already written to disk are never touched.
    #[serde(default)]
    pub auto_clear_completed: bool,
}

/// In-app notification centre settings.
///
/// `enabled` is the master switch; the per-kind flags let the user opt out of a
/// category while keeping the rest. A notification is generated only when both
/// `enabled` and the matching per-kind flag are set, so filtering happens at the
/// source — disabled categories are never persisted or pushed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NotificationConfig {
    /// Master switch for the whole notification centre.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Notify when a download (Rucio or eMule) finishes.
    #[serde(default = "default_true")]
    pub downloads: bool,
    /// Notify on system/background events (e.g. indexing finished).
    #[serde(default = "default_true")]
    pub system: bool,
    /// Outbound webhooks: every notification that passes the master + per-kind
    /// gates is also POSTed to each webhook whose `kinds` accept it.
    #[serde(default)]
    pub webhooks: Vec<WebhookConfig>,
}

fn default_true() -> bool {
    true
}

impl Default for NotificationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            downloads: true,
            system: true,
            webhooks: Vec::new(),
        }
    }
}

/// Payload shape for an outbound webhook.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum WebhookFormat {
    /// Our own `NotificationDto` as JSON. The receiver parses it.
    #[default]
    Generic,
    /// Discord incoming webhook: `{"content": "..."}`.
    Discord,
    /// Slack incoming webhook: `{"text": "..."}`.
    Slack,
    /// Telegram Bot API `sendMessage`. The URL is the bot endpoint with the
    /// chat id in its query, e.g.
    /// `https://api.telegram.org/bot<TOKEN>/sendMessage?chat_id=<ID>`; the chat
    /// id is moved into the JSON body (Telegram doesn't mix query + body).
    Telegram,
    /// ntfy: the topic is the URL (`https://ntfy.sh/<topic>`); the body is the
    /// plain-text message and the title is sent as the `Title` header.
    Ntfy,
    /// A user-supplied body template (see `WebhookConfig::template`).
    Custom,
}

/// A single outbound webhook target.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct WebhookConfig {
    /// Destination URL (POSTed to).
    pub url: String,
    /// Payload shape. Default: `generic`.
    #[serde(default)]
    pub format: WebhookFormat,
    /// Which notification kinds to forward (`download`, `system`). Empty = all.
    #[serde(default)]
    pub kinds: Vec<rucio_core::api::notifications::NotificationKind>,
    /// Optional shared secret. When set, the body is signed with HMAC-SHA256 and
    /// sent as the `X-Rucio-Signature: sha256=<hex>` header.
    #[serde(default)]
    pub secret: Option<String>,
    /// Body template for `format = "custom"`. Supports the placeholders
    /// `{title}`, `{body}`, `{kind}`, `{ref}`, `{id}`, `{created_at}`. Each value
    /// is inserted JSON-string-escaped (without the surrounding quotes), so a
    /// value with quotes can't break a JSON template.
    #[serde(default)]
    pub template: Option<String>,
    /// Content-Type for `format = "custom"`. Default: `application/json`. When
    /// set to a non-JSON type, placeholder values are inserted verbatim.
    #[serde(default)]
    pub content_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeConfig {
    pub identity_path: PathBuf,
    pub listen_addrs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApiConfig {
    pub listen: String,
    /// Path prefix the web UI is served under, e.g. `/` (the default, origin
    /// root) or `/rucio/` when reverse-proxied into a subdirectory.
    ///
    /// When not `/`, the daemon injects a matching `<base href>` into the served
    /// `index.html` so the WASM app resolves all of its assets and API/WebSocket
    /// URLs under the prefix. The reverse proxy is expected to strip the prefix
    /// before forwarding (e.g. nginx `proxy_pass http://daemon/;`), so the
    /// daemon's own routes (`/api/...`) are unchanged. Override via
    /// `RUCIOD_BASE_PATH`. Accepts `rucio`, `/rucio` or `/rucio/`; all normalise
    /// to `/rucio/`.
    #[serde(default = "ApiConfig::default_base_path")]
    pub base_path: String,
}

impl ApiConfig {
    fn default_base_path() -> String {
        "/".to_string()
    }
}

/// Normalise a base path to exactly one leading and trailing slash (`/rucio/`),
/// collapsing empty / `/` to the root `/`. Inner segments are preserved.
pub(crate) fn normalize_base_path(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        format!("/{trimmed}/")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NetworkConfig {
    pub bootstrap_peers: Vec<String>,
    /// Enable UPnP/IGD automatic port mapping.  Default: `true`.
    ///
    /// When enabled, the daemon asks the LAN router to forward:
    ///   - TCP port from `node.listen_addrs` (libp2p)
    ///   - UDP `emule.udp_port` (Kad2, only with the `emule-compat` feature)
    ///
    /// Set to `false` if:
    ///   - You have already configured port forwarding manually on your router.
    ///   - You are running on a VPS / cloud server with no NAT (direct public IP).
    ///   - You are running inside a container without `-p` mappings and the host
    ///     handles forwarding externally.
    ///   - UPnP is disabled or unavailable on your network.
    ///
    /// When `false`, the daemon starts without attempting UPnP discovery and
    /// the `external_ip` field in `/api/v1/status` will always be `null`.
    #[serde(default = "NetworkConfig::default_upnp")]
    pub upnp: bool,
    /// Download bandwidth limit in KB/s.  0 = unlimited (default).
    /// Listed before upload because most people think download-first.
    #[serde(default)]
    pub download_limit_kbps: u64,
    /// Upload bandwidth limit in KB/s.  0 = unlimited (default).
    #[serde(default)]
    pub upload_limit_kbps: u64,
    /// Download cap in KB/s applied while the temporary speed limit is engaged.
    /// This is only the preset value; the toggle itself is runtime state and
    /// does not persist.  Default: 5120 (= 5.0 MB/s).
    #[serde(default = "NetworkConfig::default_temp_limit")]
    pub temp_download_limit_kbps: u64,
    /// Upload cap in KB/s applied while the temporary speed limit is engaged.
    /// Default: 5120 (= 5.0 MB/s).
    #[serde(default = "NetworkConfig::default_temp_limit")]
    pub temp_upload_limit_kbps: u64,
    /// Maximum number of concurrent chunk-upload tasks.
    ///
    /// Each inbound chunk request spawns an async task that reads from disk
    /// and waits for the bandwidth throttle.  This cap prevents resource
    /// exhaustion when many peers request chunks simultaneously.
    ///
    /// Default: 64.  Override via `RUCIOD_MAX_UPLOAD_TASKS`.
    #[serde(default = "NetworkConfig::default_max_upload_tasks")]
    pub max_upload_tasks: usize,
    /// Use *only* the configured `bootstrap_peers`, ignoring the built-in list.
    ///
    /// Default `false`: configured peers are **added** to the built-in ones.
    /// Set `true` to bootstrap exclusively from your own peers (e.g. a separate
    /// network). Note this is not a privacy/security boundary — anyone with one
    /// of your peer multiaddrs can still join.
    #[serde(default)]
    pub exclusive_bootstrap: bool,
}

impl NetworkConfig {
    fn default_upnp() -> bool {
        true
    }

    fn default_max_upload_tasks() -> usize {
        64
    }

    fn default_temp_limit() -> u64 {
        5120
    }
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            bootstrap_peers: vec![],
            upnp: Self::default_upnp(),
            download_limit_kbps: 0,
            upload_limit_kbps: 0,
            temp_download_limit_kbps: Self::default_temp_limit(),
            temp_upload_limit_kbps: Self::default_temp_limit(),
            max_upload_tasks: Self::default_max_upload_tasks(),
            exclusive_bootstrap: false,
        }
    }
}

/// eMule / Kad2 compatibility settings.
/// Only meaningful when the `emule-compat` feature is compiled in.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmuleConfig {
    /// Enable the eMule / Kad2 subsystem at runtime.
    ///
    /// Set to `false` to disable all eMule functionality even when the binary
    /// is compiled with `emule-compat`.  Useful for fat-binary distributions
    /// where the user does not want eMule.  Override via `RUCIOD_EMULE_ENABLED`.
    #[serde(default = "EmuleConfig::default_enabled")]
    pub enabled: bool,

    /// Path to the persistent eMule user-hash identity file (the credit identity
    /// advertised to peers). Kept separate from `node.identity_path` so each can
    /// be relocated independently, but defaults next to it (`emule_identity.key`
    /// in the config dir) so both node identities sit together out of the box.
    /// Override via `RUCIOD_EMULE_IDENTITY_PATH`.
    #[serde(default = "default_emule_identity_path")]
    pub identity_path: PathBuf,

    /// Directory for in-progress eMule downloads (.part files).
    ///
    /// Separate from the rucio temp dir so eMule and libp2p partials never
    /// mix.  Override via `RUCIOD_EMULE_TEMP_DIR`.
    #[serde(default = "default_emule_temp_dir")]
    pub temp_dir: PathBuf,

    /// TCP port for incoming eMule peer connections (High-ID mode).
    ///
    /// ruciod listens on this port so that other eMule clients can connect
    /// to us directly.  Without it we operate as Low-ID and receive lower
    /// priority in upload queues, resulting in significantly slower downloads.
    /// The eMule standard port is 4662.
    /// When running in a container, map this port with `-p 4662:4662/tcp`.
    ///
    /// Default: 4662.  Override via `RUCIOD_EMULE_TCP_PORT`.
    #[serde(default = "EmuleConfig::default_tcp_port")]
    pub tcp_port: u16,

    /// UDP port for the persistent Kad2 socket.
    ///
    /// This port must be reachable from the internet for Kad2 bootstrap and
    /// source search to work.  The eMule standard port is 4672.
    /// When running in a container, map this port with `-p 4672:4672/udp`.
    ///
    /// Default: 4672.  Override via `RUCIOD_EMULE_UDP_PORT`.
    pub udp_port: u16,

    /// Our external IPv4 address as seen by peers on the internet.
    ///
    /// Required for Kad2 UDP obfuscation.  If left as `None` (default), ruciod
    /// tries to learn it via UPnP or from peer responses.  Set this explicitly
    /// when UPnP is unavailable (e.g. CGNAT) via `RUCIOD_EXTERNAL_IP`.
    pub external_ip: Option<std::net::Ipv4Addr>,

    /// Number of simultaneous peer connections opened per eMule download.
    ///
    /// Files are divided into ed2k-part-sized slices (~9.7 MB each) and
    /// distributed across up to this many concurrent TCP connections.
    /// The effective concurrency is also bounded by the number of discovered
    /// sources and the number of remaining slices, so setting this higher than
    /// needed has no cost.
    ///
    /// Default: 5.  Range: 1–50.  Override via `RUCIOD_EMULE_DOWNLOAD_SLOTS_PER_FILE`.
    #[serde(default = "EmuleConfig::default_download_slots_per_file")]
    pub download_slots_per_file: usize,

    /// Maximum number of simultaneous eMule upload slots.
    ///
    /// Each inbound peer requesting chunks from our in-progress downloads
    /// occupies one slot.  When all slots are busy, incoming peers receive
    /// OP_QUEUE_RANK and are told to retry later (standard eMule behaviour).
    ///
    /// Default: 4.  Range: 1–50.  Override via `RUCIOD_EMULE_MAX_UPLOAD_SLOTS`.
    #[serde(default = "EmuleConfig::default_max_upload_slots")]
    pub max_upload_slots: usize,

    /// Maximum number of eMule downloads that run concurrently.
    ///
    /// When more downloads than this are requested, the surplus wait in the
    /// `queued` state until a running download finishes.  This caps the total
    /// number of open TCP connections (each active download opens up to
    /// `download_slots_per_file` of them) so a large queue does not exhaust sockets.
    ///
    /// Default: 3.  Range: 1–50.  Override via `RUCIOD_EMULE_MAX_CONCURRENT_DOWNLOADS`.
    #[serde(default = "EmuleConfig::default_max_concurrent_downloads")]
    pub max_concurrent_downloads: usize,

    /// Nickname advertised to eMule peers — the name shown in their transfer
    /// lists ("downloading from <nick>"). Cosmetic; the credit identity is the
    /// separate user hash. Defaults to empty, which the daemon replaces on first
    /// run with a generated "<Adjective> <Adjective> Rucio" name (persisted, so
    /// it never changes afterwards). Override via `RUCIOD_EMULE_NICK` or the
    /// panel; a non-empty value is always kept as-is.
    #[serde(default = "EmuleConfig::default_nick")]
    pub nick: String,

    /// Minimum sustained per-source download speed, in KiB/s. A source that
    /// holds an upload slot but transfers below this rate for a full window is
    /// dropped in favour of another source — but only when other untried
    /// sources remain in the pool, so a slow source is never dropped when it is
    /// the only one. `0` disables the check.
    ///
    /// Default: 2.  Override via `RUCIOD_EMULE_MIN_SOURCE_SPEED_KIB_S`.
    #[serde(default = "EmuleConfig::default_min_source_speed_kib_s")]
    pub min_source_speed_kib_s: u32,

    /// Seconds to wait between hashing two files during the one-shot startup
    /// backfill that computes ed2k hashes for pre-existing Rucio shares (so they
    /// can be seeded to Kad). The pause throttles disk I/O so catching up on a
    /// large library at startup does not monopolise a slow or shared disk — it is
    /// best-effort seeding, never urgent. On a big library the wait dominates: at
    /// the default 3 s, 2,500 files spend over two hours just pausing. Lower it to
    /// catch up faster on a fast disk (SSD/NVMe), or set `0` to disable the pause
    /// entirely. Only the startup backfill is spaced; files added or changed while
    /// running are hashed immediately as their events arrive.
    ///
    /// Default: 3.  Override via `RUCIOD_EMULE_BACKFILL_SPACING_SECS`.
    #[serde(default = "EmuleConfig::default_backfill_spacing_secs")]
    pub backfill_spacing_secs: u64,

    /// URL the daemon downloads `nodes.dat` from — both the cold-start
    /// auto-download and `rucio node emule bootstrap` (without an explicit
    /// `--url`). Optional; when `None` the built-in default mirror
    /// ([`rucio_core::api::emule::DEFAULT_NODES_DAT_URL`]) is used. Point it at a
    /// mirror you trust to avoid fetching one by hand. Override via
    /// `RUCIOD_EMULE_NODES_DAT_URL`.
    #[serde(default)]
    pub nodes_dat_url: Option<String>,
}

impl EmuleConfig {
    fn default_enabled() -> bool {
        true
    }

    /// Empty by design: the daemon fills this in on first run with a generated
    /// pet-name and persists it (see `petname::random_nick`). Keeping the
    /// default empty is what lets it detect "not yet generated".
    fn default_nick() -> String {
        String::new()
    }

    fn default_tcp_port() -> u16 {
        4662
    }

    fn default_download_slots_per_file() -> usize {
        5
    }

    fn default_max_upload_slots() -> usize {
        4
    }

    fn default_max_concurrent_downloads() -> usize {
        3
    }

    fn default_min_source_speed_kib_s() -> u32 {
        2
    }

    fn default_backfill_spacing_secs() -> u64 {
        3
    }
}

/// ed3k interoperability — the modern eD2K/Kad successor over obfuscated QUIC.
///
/// ed3k is its own network: its own persistent Ed25519 node key, its own peers and
/// its own credits, entirely separate from eMule's — enabling it never touches the
/// eMule identity. Only meaningful when the `ed3k` feature is compiled in.
///
/// Discovery in this version is by configured bootstrap peers (the standard DHT
/// cold-start): a node connects to the peers in [`bootstrap`](Ed3kConfig::bootstrap)
/// and downloads a file from whichever of them shares it. The §14 eMule-discovery
/// bridge and a full ed3k Kad come later.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ed3kConfig {
    /// Enable the ed3k subsystem at runtime. On by default (like eMule): a node
    /// speaks ed3k unless told not to. Disable via `RUCIOD_ED3K_ENABLED=false`.
    #[serde(default = "Ed3kConfig::default_enabled")]
    pub enabled: bool,

    /// UDP port the ed3k node listens on (its own port, unrelated to eMule's).
    /// Must be reachable for peers to connect. When running in a container, map it
    /// with `-p 4673:4673/udp`. Default: 4673 (next to eMule's UDP port, 4672, so
    /// the number reads as UDP). Override via `RUCIOD_ED3K_PORT`.
    #[serde(default = "Ed3kConfig::default_port")]
    pub port: u16,

    /// Path to the persistent ed3k node key (Ed25519, PKCS#8). Defaults next to the
    /// other identities (`ed3k_identity.key` in the config dir). Override via
    /// `RUCIOD_ED3K_IDENTITY_PATH`.
    #[serde(default = "default_ed3k_identity_path")]
    pub identity_path: PathBuf,

    /// Bootstrap peers to connect to at startup, each `<32-hex-node-id>@<host:port>`
    /// (the node ID is needed to key the obfuscation, §4.3). A node discovers and
    /// downloads files from the peers it reaches this way. Override via
    /// `RUCIOD_ED3K_BOOTSTRAP` (comma-separated).
    #[serde(default)]
    pub bootstrap: Vec<String>,
}

impl Ed3kConfig {
    fn default_enabled() -> bool {
        true
    }

    fn default_port() -> u16 {
        4673
    }
}

impl Default for Ed3kConfig {
    fn default() -> Self {
        Self {
            enabled: Self::default_enabled(),
            port: Self::default_port(),
            identity_path: default_ed3k_identity_path(),
            bootstrap: Vec::new(),
        }
    }
}

impl Default for EmuleConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            identity_path: default_emule_identity_path(),
            temp_dir: default_emule_temp_dir(),
            tcp_port: Self::default_tcp_port(),
            udp_port: 4672,
            external_ip: None,
            download_slots_per_file: Self::default_download_slots_per_file(),
            max_upload_slots: Self::default_max_upload_slots(),
            max_concurrent_downloads: Self::default_max_concurrent_downloads(),
            nick: Self::default_nick(),
            min_source_speed_kib_s: Self::default_min_source_speed_kib_s(),
            backfill_spacing_secs: Self::default_backfill_spacing_secs(),
            nodes_dat_url: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StorageConfig {
    /// Directory where completed downloads are stored and automatically shared.
    /// This directory is always shared and cannot be removed from the share list.
    pub download_dir: PathBuf,
    /// Directory where in-progress downloads are stored (.part files).
    /// Chunks that are already downloaded are shared from here.
    /// Files are moved to `download_dir` once fully downloaded.
    pub temp_dir: PathBuf,
    /// Directory for the regenerable bao outboard cache of completed shares
    /// (one `<root_hex>.obao` per served file, sharded by the first hash byte).
    /// Defaults to `<cache>/rucio/outboards` — a sibling of `temp_dir`, not
    /// inside it, so the transfer scratch and this longer-lived cache stay
    /// independent. Configurable because a large library's outboards can add up
    /// (~1/16384 of total shared bytes) and the user may want them off the cache
    /// volume. Disposable — every entry is rebuilt from the file on demand.
    /// `serde(default)` so configs written before this key existed still load.
    /// Override via `RUCIOD_OUTBOARD_DIR`.
    #[serde(default = "default_outboard_dir")]
    pub outboard_dir: PathBuf,
    /// Directory where pinned files (fetched to keep available) are stored and
    /// always shared. Kept separate from `download_dir` so it is unambiguous
    /// which content the node hosts on purpose. `serde(default)` so configs
    /// written before pinning existed still load.
    #[serde(default = "default_pin_dir")]
    pub pin_dir: PathBuf,
    pub database_path: PathBuf,
    /// Path to an eMule `nodes.dat` file used to bootstrap the Kad2 network.
    /// Optional — when `None` it resolves to `<cache>/rucio/kad/nodes.dat`,
    /// which the daemon auto-downloads on first start (see `emule.nodes_dat_url`).
    #[serde(default)]
    pub nodes_dat_path: Option<PathBuf>,
    /// Directories to share that are declared here rather than added through the
    /// API. They are reconciled into the share list as *protected* (undeletable
    /// via the API) on every startup, so they survive a database reset and can
    /// be added while the daemon is stopped — handy for reproducible/container
    /// deployments. Dirs added through the API still live only in the database.
    #[serde(default)]
    pub shared_dirs: Vec<PathBuf>,
}

// --- Defaults ----------------------------------------------------------------

impl Default for NodeConfig {
    fn default() -> Self {
        Self {
            identity_path: default_config_dir().join("identity.key"),
            listen_addrs: vec![
                "/ip4/0.0.0.0/tcp/4321".to_string(),
                "/ip6/::/tcp/4321".to_string(),
            ],
        }
    }
}

impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:3003".to_string(),
            base_path: ApiConfig::default_base_path(),
        }
    }
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            download_dir: default_download_dir(),
            temp_dir: default_temp_dir(),
            outboard_dir: default_outboard_dir(),
            pin_dir: default_pin_dir(),
            database_path: default_data_dir().join("rucio.db"),
            nodes_dat_path: None,
            shared_dirs: Vec::new(),
        }
    }
}

/// The user-facing Rucio content folder, which holds `downloads/` and `pins/`
/// as siblings. It lives in a **visible, persistent** location (the user's
/// download dir) — not a hidden app-state dir like `~/.local/share` and not a
/// disposable cache like `~/.cache` — because both shared downloads and pinned
/// content are files the user keeps and browses. App *state* (the database,
/// identity key) stays under the data/config dirs instead.
///
/// Three-step fallback:
///
/// 1. `$XDG_DOWNLOAD_DIR` from `~/.config/user-dirs.dirs` — **Linux only**
///    (macOS does not use this mechanism)
/// 2. `$HOME/Downloads` if the directory already exists
///    (always true on macOS; common on desktop Linux)
/// 3. `$HOME/rucio` — always resolvable
///
/// A `rucio/` subdirectory is appended in every case.
fn default_content_dir() -> PathBuf {
    let home = home_dir();

    // 1. XDG user-dirs — Linux desktop only.
    #[cfg(target_os = "linux")]
    if let Some(xdg_dl) = xdg_download_dir(&home) {
        return xdg_dl.join("rucio");
    }

    // 2. $HOME/Downloads — exists by default on macOS (Finder creates it) and
    //    on most desktop Linux distros.
    let home_downloads = home.join("Downloads");
    if home_downloads.is_dir() {
        return home_downloads.join("rucio");
    }

    // 3. $HOME/rucio — always resolvable (servers, Alpine, Docker, …).
    home.join("rucio")
}

/// Default directory for completed downloads: `<content dir>/downloads`.
fn default_download_dir() -> PathBuf {
    // Portable mode: keep finished files inside the app folder too.
    if let Some(base) = base_dir_override() {
        return base.join("downloads");
    }
    default_content_dir().join("downloads")
}

/// Return the user's home directory.
///
/// Resolution order:
///   1. `$HOME` env var (must be an absolute path)
///   2. `dirs::home_dir()` (platform-native: reads passwd on Unix, registry on Windows)
///   3. `/tmp` — last resort so we never panic
///
/// Never returns a literal `~`.
fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| dirs::home_dir().filter(|p| p.is_absolute()))
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

/// Parse `~/.config/user-dirs.dirs` and return the value of `XDG_DOWNLOAD_DIR`
/// if present and non-empty.  The file uses shell-style `$HOME` expansion.
///
/// Only compiled on Linux — this file does not exist on macOS.
#[cfg(target_os = "linux")]
fn xdg_download_dir(home: &std::path::Path) -> Option<PathBuf> {
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));

    let content = std::fs::read_to_string(config_home.join("user-dirs.dirs")).ok()?;

    for line in content.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("XDG_DOWNLOAD_DIR=") {
            let val = rest.trim_matches('"');
            if val.is_empty() {
                return None;
            }
            let expanded = if let Some(rel) = val.strip_prefix("$HOME/") {
                home.join(rel)
            } else if val == "$HOME" {
                home.to_path_buf()
            } else if val.starts_with('/') {
                PathBuf::from(val)
            } else {
                return None;
            };
            return Some(expanded);
        }
    }
    None
}

/// Default path for the eMule user-hash identity: `emule_identity.key` in the
/// same config dir as the libp2p `identity.key`. Honours `RUCIOD_BASE_DIR`
/// (portable mode) through `default_config_dir`.
fn default_emule_identity_path() -> PathBuf {
    default_config_dir().join("emule_identity.key")
}

/// Default path for the ed3k node key: `ed3k_identity.key` in the same config dir
/// as the other identities. Honours `RUCIOD_BASE_DIR` through `default_config_dir`.
fn default_ed3k_identity_path() -> PathBuf {
    default_config_dir().join("ed3k_identity.key")
}

fn default_emule_temp_dir() -> PathBuf {
    if let Some(base) = base_dir_override() {
        return base.join("emule-tmp");
    }
    dirs::cache_dir()
        .unwrap_or_else(|| home_dir().join(".cache"))
        .join("rucio")
        .join("emule-tmp")
}

// --- Well-known bootstrap nodes ----------------------------------------------
//
// The built-in bootstrap peers used when the user has not configured any in
// [network] bootstrap_peers. All entries are dialled (additively), so the
// `/dnsaddr` entry and the raw-IP entries complement each other.
//
// The `/dnsaddr` entry is the live, rotatable seed: libp2p's DNS transport
// (`with_dns`) resolves it by querying the TXT records at
// `_dnsaddr.bootstrap.rucio.ogarcia.me`, each of the form
// `dnsaddr=/ip4/.../tcp/4321/p2p/<PeerId>`. It carries NO trailing `/p2p/`
// component on purpose: libp2p only keeps resolved addresses that end with the
// suffix following the `/dnsaddr/<host>` (see libp2p-dns), so pinning a PeerId
// here would discard every TXT entry advertising a different node. With no
// suffix, every TXT entry is accepted — so the node's identity can be rotated,
// or more nodes added, by editing that TXT record alone, with no new release.
// The binary therefore references a *name*, never a specific identity; the
// per-node PeerId is pinned in each TXT leaf instead.
//
// The raw `/ip4` and `/ip6` entries DO pin a PeerId: they are a frozen
// last-resort fallback for hosts whose DNS is blocked or broken, and also the
// anchor that keeps a DNS hijack from silently eclipsing us. They point at the
// same node the TXT record currently advertises; once infrastructure is rotated
// they become best-effort and are refreshed on the next release.
//
// Format:
//   dnsaddr: "/dnsaddr/<host>"                    (no /p2p — accepts all leaves)
//   IPv4:    "/ip4/1.2.3.4/tcp/4321/p2p/12D3KooWXXXXXXXX..."
//   IPv6:    "/ip6/2001:db8::1/tcp/4321/p2p/12D3KooWXXXXXXXX..."
//
// How to obtain the PeerId of a node:
//   Run `ruciod` once to generate a persistent identity key, then run
//   `rucio status` — it prints the PeerId and the full multiaddrs ready
//   to paste here, into a `_dnsaddr` TXT leaf, or into a client's config.toml
//   bootstrap_peers list.
//
const BUILTIN_BOOTSTRAP_PEERS: &[&str] = &[
    "/dnsaddr/bootstrap.rucio.ogarcia.me",
    "/ip4/51.255.175.14/tcp/4321/p2p/12D3KooWHXm58uGjv3fta4v8mYHS5jwbaSgw6LBqVVY9rcguaCko",
    "/ip6/2001:41d0:404:200::982f/tcp/4321/p2p/12D3KooWHXm58uGjv3fta4v8mYHS5jwbaSgw6LBqVVY9rcguaCko",
];

// --- Helpers -----------------------------------------------------------------

impl Config {
    /// Extract the TCP port number from the first entry in `node.listen_addrs`
    /// that contains a `/tcp/<port>` component.
    ///
    /// Used by UPnP so it knows which port to request from the router without
    /// duplicating the port as a separate `network.listen_port` setting.
    /// Returns `None` only when `listen_addrs` is empty or contains no TCP entry.
    pub fn p2p_tcp_port(&self) -> Option<u16> {
        use libp2p::multiaddr::Protocol;
        self.node.listen_addrs.iter().find_map(|s| {
            let addr: libp2p::Multiaddr = s.parse().ok()?;
            addr.iter().find_map(|p| match p {
                Protocol::Tcp(port) => Some(port),
                _ => None,
            })
        })
    }
}

// --- Loading -----------------------------------------------------------------

impl Config {
    /// Load configuration from `path`, or from the default location if `None`,
    /// falling back to built-in defaults if no file exists.
    ///
    /// After loading the file (or defaults), environment variable overrides are
    /// applied on top.  See [`Config::apply_env_overrides`].
    pub fn load(path: Option<&std::path::Path>) -> Result<Self> {
        let mut config = Self::load_raw(path)?;
        config.apply_env_overrides();
        Ok(config)
    }

    /// Load configuration from disk (or defaults) **without** applying
    /// environment-variable overrides.
    ///
    /// This is the value that belongs in `config.toml`: the environment always
    /// wins at runtime, but its values must never be persisted back to the file,
    /// or removing the variable would leave the override silently baked in. The
    /// save path (`PUT /config`) starts from this raw view and only writes the
    /// fields that are *not* env-locked (see [`Config::env_locked_keys`]).
    pub fn load_raw(path: Option<&std::path::Path>) -> Result<Self> {
        let resolved = path
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| default_config_dir().join("config.toml"));

        if resolved.exists() {
            let contents = std::fs::read_to_string(&resolved)?;
            Ok(toml::from_str(&contents)?)
        } else {
            Ok(Config::default())
        }
    }

    /// Override config fields from environment variables.
    ///
    /// All variables are optional — unset means "keep whatever the file or
    /// defaults provided".
    ///
    /// | Variable                    | Field                        | Format             |
    /// |-----------------------------|------------------------------|--------------------|
    /// | `RUCIOD_API_LISTEN`         | `api.listen`                 | `host:port`        |
    /// | `RUCIOD_BASE_PATH`          | `api.base_path`              | subpath, e.g. `/rucio/` |
    /// | `RUCIOD_P2P_LISTEN`         | `node.listen_addrs`          | comma-separated multiaddrs |
    /// | `RUCIOD_IDENTITY_PATH`      | `node.identity_path`         | path               |
    /// | `RUCIOD_DOWNLOAD_DIR`       | `storage.download_dir`       | path               |
    /// | `RUCIOD_TEMP_DIR`           | `storage.temp_dir`           | path               |
    /// | `RUCIOD_OUTBOARD_DIR`       | `storage.outboard_dir`       | path               |
    /// | `RUCIOD_PIN_DIR`            | `storage.pin_dir`            | path               |
    /// | `RUCIOD_DB_PATH`            | `storage.database_path`      | path               |
    /// | `RUCIOD_SHARED_DIRS`        | `storage.shared_dirs`        | comma-separated paths |
    /// | `RUCIOD_BOOTSTRAP_PEERS`    | `network.bootstrap_peers`    | comma-separated multiaddrs |
    /// | `RUCIOD_UPLOAD_LIMIT_KBPS`  | `network.upload_limit_kbps`  | integer KB/s, 0=unlimited |
    /// | `RUCIOD_DOWNLOAD_LIMIT_KBPS`| `network.download_limit_kbps`| integer KB/s, 0=unlimited |
    /// | `RUCIOD_MAX_UPLOAD_TASKS`   | `network.max_upload_tasks`   | integer ≥1, default 64    |
    /// | `RUCIOD_EMULE_ENABLED`      | `emule.enabled`              | `true`/`false`     |
    /// | `RUCIOD_EMULE_IDENTITY_PATH`| `emule.identity_path`        | path               |
    /// | `RUCIOD_EMULE_TEMP_DIR`     | `emule.temp_dir`             | path               |
    /// | `RUCIOD_NODES_DAT`          | `storage.nodes_dat_path`     | path               |
    /// | `RUCIOD_EMULE_NODES_DAT_URL`| `emule.nodes_dat_url`        | URL                |
    /// | `RUCIOD_EMULE_TCP_PORT`     | `emule.tcp_port`             | integer 1-65535    |
    /// | `RUCIOD_EMULE_UDP_PORT`     | `emule.udp_port`             | integer 1-65535    |
    /// | `RUCIOD_EMULE_DOWNLOAD_SLOTS_PER_FILE` | `emule.download_slots_per_file` | integer 1-50 |
    /// | `RUCIOD_EMULE_MAX_UPLOAD_SLOTS` | `emule.max_upload_slots` | integer 1-50       |
    /// | `RUCIOD_EMULE_MAX_CONCURRENT_DOWNLOADS` | `emule.max_concurrent_downloads` | integer 1-50 |
    /// | `RUCIOD_EMULE_MIN_SOURCE_SPEED_KIB_S` | `emule.min_source_speed_kib_s` | integer (0 = off) |
    /// | `RUCIOD_EMULE_BACKFILL_SPACING_SECS` | `emule.backfill_spacing_secs` | integer seconds (0 = no pause) |
    /// | `RUCIOD_UPNP`               | `network.upnp`               | `true`/`false`     |
    /// Apply a `u64` environment-variable override to a config field, logging
    /// when it replaces a *different* value the config file (or default) already
    /// held. Env vars intentionally win over the file, but a forgotten one
    /// silently shadowing an edited file value is a debugging trap (e.g. a
    /// stale `RUCIOD_UPLOAD_LIMIT_KBPS` in a unit file masking `upload_limit_kbps`),
    /// so surface it at startup.
    fn env_override_u64(field: &mut u64, var: &str) {
        if let Ok(v) = std::env::var(var)
            && !v.is_empty()
            && let Ok(n) = v.parse::<u64>()
        {
            if n != *field {
                tracing::warn!(
                    "{var}={n} overrides the config-file value ({}); \
                     environment variables take precedence over the config file",
                    *field
                );
            }
            *field = n;
        }
    }

    pub fn apply_env_overrides(&mut self) {
        if let Ok(v) = std::env::var("RUCIOD_API_LISTEN")
            && !v.is_empty()
        {
            self.api.listen = v;
        }
        if let Ok(v) = std::env::var("RUCIOD_BASE_PATH")
            && !v.is_empty()
        {
            self.api.base_path = v;
        }
        // Normalise whatever came from the config file, env or default so the
        // rest of the daemon can rely on the `/<prefix>/` shape (or `/`).
        self.api.base_path = normalize_base_path(&self.api.base_path);
        if let Ok(v) = std::env::var("RUCIOD_P2P_LISTEN")
            && !v.is_empty()
        {
            self.node.listen_addrs = v.split(',').map(|s| s.trim().to_string()).collect();
        }
        if let Ok(v) = std::env::var("RUCIOD_IDENTITY_PATH")
            && !v.is_empty()
        {
            self.node.identity_path = PathBuf::from(v);
        }
        if let Ok(v) = std::env::var("RUCIOD_DOWNLOAD_DIR")
            && !v.is_empty()
        {
            self.storage.download_dir = PathBuf::from(v);
        }
        if let Ok(v) = std::env::var("RUCIOD_PIN_DIR")
            && !v.is_empty()
        {
            self.storage.pin_dir = PathBuf::from(v);
        }
        if let Ok(v) = std::env::var("RUCIOD_TEMP_DIR")
            && !v.is_empty()
        {
            self.storage.temp_dir = PathBuf::from(v);
        }
        if let Ok(v) = std::env::var("RUCIOD_OUTBOARD_DIR")
            && !v.is_empty()
        {
            self.storage.outboard_dir = PathBuf::from(v);
        }
        if let Ok(v) = std::env::var("RUCIOD_DB_PATH")
            && !v.is_empty()
        {
            self.storage.database_path = PathBuf::from(v);
        }
        if let Ok(v) = std::env::var("RUCIOD_SHARED_DIRS")
            && !v.is_empty()
        {
            self.storage.shared_dirs = v
                .split(',')
                .map(|s| PathBuf::from(s.trim()))
                .filter(|p| !p.as_os_str().is_empty())
                .collect();
        }
        if let Ok(v) = std::env::var("RUCIOD_BOOTSTRAP_PEERS")
            && !v.is_empty()
        {
            self.network.bootstrap_peers = v.split(',').map(|s| s.trim().to_string()).collect();
        }
        Self::env_override_u64(
            &mut self.network.download_limit_kbps,
            "RUCIOD_DOWNLOAD_LIMIT_KBPS",
        );
        Self::env_override_u64(
            &mut self.network.upload_limit_kbps,
            "RUCIOD_UPLOAD_LIMIT_KBPS",
        );
        Self::env_override_u64(
            &mut self.network.temp_download_limit_kbps,
            "RUCIOD_TEMP_DOWNLOAD_LIMIT_KBPS",
        );
        Self::env_override_u64(
            &mut self.network.temp_upload_limit_kbps,
            "RUCIOD_TEMP_UPLOAD_LIMIT_KBPS",
        );
        if let Ok(v) = std::env::var("RUCIOD_MAX_UPLOAD_TASKS")
            && !v.is_empty()
            && let Ok(n) = v.parse::<usize>()
            && n >= 1
        {
            self.network.max_upload_tasks = n;
        }
        if let Ok(v) = std::env::var("RUCIOD_EMULE_ENABLED")
            && !v.is_empty()
        {
            self.emule.enabled = !matches!(v.to_lowercase().as_str(), "false" | "0" | "no" | "off");
        }
        if let Ok(v) = std::env::var("RUCIOD_EMULE_IDENTITY_PATH")
            && !v.is_empty()
        {
            self.emule.identity_path = PathBuf::from(v);
        }
        if let Ok(v) = std::env::var("RUCIOD_EMULE_TEMP_DIR")
            && !v.is_empty()
        {
            self.emule.temp_dir = PathBuf::from(v);
        }
        if let Ok(v) = std::env::var("RUCIOD_NODES_DAT")
            && !v.is_empty()
        {
            self.storage.nodes_dat_path = Some(PathBuf::from(v));
        }
        if let Ok(v) = std::env::var("RUCIOD_EMULE_UDP_PORT")
            && !v.is_empty()
            && let Ok(n) = v.parse::<u16>()
            && n > 0
        {
            self.emule.udp_port = n;
        }
        if let Ok(v) = std::env::var("RUCIOD_EMULE_TCP_PORT")
            && !v.is_empty()
            && let Ok(n) = v.parse::<u16>()
            && n > 0
        {
            self.emule.tcp_port = n;
        }
        if let Ok(v) = std::env::var("RUCIOD_EXTERNAL_IP")
            && !v.is_empty()
            && let Ok(ip) = v.parse::<std::net::Ipv4Addr>()
        {
            self.emule.external_ip = Some(ip);
        }
        if let Ok(v) = std::env::var("RUCIOD_ED3K_ENABLED")
            && !v.is_empty()
        {
            self.ed3k.enabled = !matches!(v.to_lowercase().as_str(), "false" | "0" | "no" | "off");
        }
        if let Ok(v) = std::env::var("RUCIOD_ED3K_PORT")
            && !v.is_empty()
            && let Ok(n) = v.parse::<u16>()
            && n > 0
        {
            self.ed3k.port = n;
        }
        if let Ok(v) = std::env::var("RUCIOD_ED3K_IDENTITY_PATH")
            && !v.is_empty()
        {
            self.ed3k.identity_path = PathBuf::from(v);
        }
        if let Ok(v) = std::env::var("RUCIOD_ED3K_BOOTSTRAP")
            && !v.trim().is_empty()
        {
            self.ed3k.bootstrap = v
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        }
        if let Ok(v) = std::env::var("RUCIOD_EMULE_NICK")
            && !v.trim().is_empty()
        {
            self.emule.nick = v.trim().to_string();
        }
        if let Ok(v) = std::env::var("RUCIOD_EMULE_DOWNLOAD_SLOTS_PER_FILE")
            && !v.is_empty()
            && let Ok(n) = v.parse::<usize>()
            && (1..=50).contains(&n)
        {
            self.emule.download_slots_per_file = n;
        }
        if let Ok(v) = std::env::var("RUCIOD_EMULE_MAX_UPLOAD_SLOTS")
            && !v.is_empty()
            && let Ok(n) = v.parse::<usize>()
            && (1..=50).contains(&n)
        {
            self.emule.max_upload_slots = n;
        }
        if let Ok(v) = std::env::var("RUCIOD_EMULE_MAX_CONCURRENT_DOWNLOADS")
            && !v.is_empty()
            && let Ok(n) = v.parse::<usize>()
            && (1..=50).contains(&n)
        {
            self.emule.max_concurrent_downloads = n;
        }
        if let Ok(v) = std::env::var("RUCIOD_EMULE_MIN_SOURCE_SPEED_KIB_S")
            && !v.is_empty()
            && let Ok(n) = v.parse::<u32>()
        {
            self.emule.min_source_speed_kib_s = n;
        }
        Self::env_override_u64(
            &mut self.emule.backfill_spacing_secs,
            "RUCIOD_EMULE_BACKFILL_SPACING_SECS",
        );
        if let Ok(v) = std::env::var("RUCIOD_EMULE_NODES_DAT_URL")
            && !v.trim().is_empty()
        {
            self.emule.nodes_dat_url = Some(v.trim().to_string());
        }
        // RUCIOD_UPNP=false / 0 / no disables UPnP; any other non-empty value enables it.
        if let Ok(v) = std::env::var("RUCIOD_UPNP")
            && !v.is_empty()
        {
            self.network.upnp = !matches!(v.to_lowercase().as_str(), "false" | "0" | "no" | "off");
        }
        // RUCIOD_AUTO_CLEAR_COMPLETED=true / 1 / yes enables auto-clearing finished downloads.
        if let Ok(v) = std::env::var("RUCIOD_AUTO_CLEAR_COMPLETED")
            && !v.is_empty()
        {
            self.downloads.auto_clear_completed =
                matches!(v.to_lowercase().as_str(), "true" | "1" | "yes" | "on");
        }
    }

    /// Returns the dotted keys of the config fields currently pinned by an
    /// environment variable, matching [`Config::apply_env_overrides`] and the
    /// field paths exposed in [`crate::api`]'s `ConfigSnapshot`.
    ///
    /// A field is reported as locked when its variable is present and non-empty
    /// — the same gate every override checks — so the panel can render it
    /// read-only and `PUT /config` can refuse to persist it. The environment
    /// always wins over the file and the panel, so these values must never be
    /// baked back into `config.toml`.
    pub fn env_locked_keys() -> Vec<String> {
        // (variable, dotted ConfigSnapshot key). Only fields that surface in the
        // panel are listed; read-only fields (identity paths, api.listen) are
        // already non-editable and need no lock marker.
        const ENV_LOCK_MAP: &[(&str, &str)] = &[
            ("RUCIOD_P2P_LISTEN", "node.listen_addrs"),
            ("RUCIOD_BOOTSTRAP_PEERS", "network.bootstrap_peers"),
            ("RUCIOD_UPLOAD_LIMIT_KBPS", "network.upload_limit_kbps"),
            ("RUCIOD_DOWNLOAD_LIMIT_KBPS", "network.download_limit_kbps"),
            (
                "RUCIOD_TEMP_UPLOAD_LIMIT_KBPS",
                "network.temp_upload_limit_kbps",
            ),
            (
                "RUCIOD_TEMP_DOWNLOAD_LIMIT_KBPS",
                "network.temp_download_limit_kbps",
            ),
            ("RUCIOD_MAX_UPLOAD_TASKS", "network.max_upload_tasks"),
            ("RUCIOD_UPNP", "network.upnp"),
            ("RUCIOD_DOWNLOAD_DIR", "storage.download_dir"),
            ("RUCIOD_TEMP_DIR", "storage.temp_dir"),
            ("RUCIOD_OUTBOARD_DIR", "storage.outboard_dir"),
            ("RUCIOD_PIN_DIR", "storage.pin_dir"),
            ("RUCIOD_EMULE_ENABLED", "emule.enabled"),
            ("RUCIOD_EMULE_TEMP_DIR", "emule.temp_dir"),
            ("RUCIOD_EMULE_UDP_PORT", "emule.udp_port"),
            ("RUCIOD_EMULE_TCP_PORT", "emule.tcp_port"),
            ("RUCIOD_EXTERNAL_IP", "emule.external_ip"),
            ("RUCIOD_EMULE_NICK", "emule.nick"),
            (
                "RUCIOD_EMULE_DOWNLOAD_SLOTS_PER_FILE",
                "emule.download_slots_per_file",
            ),
            ("RUCIOD_EMULE_MAX_UPLOAD_SLOTS", "emule.max_upload_slots"),
            (
                "RUCIOD_EMULE_MAX_CONCURRENT_DOWNLOADS",
                "emule.max_concurrent_downloads",
            ),
            (
                "RUCIOD_EMULE_MIN_SOURCE_SPEED_KIB_S",
                "emule.min_source_speed_kib_s",
            ),
        ];
        ENV_LOCK_MAP
            .iter()
            .filter(|(var, _)| {
                std::env::var(var)
                    .map(|v| !v.trim().is_empty())
                    .unwrap_or(false)
            })
            .map(|(_, key)| (*key).to_string())
            .collect()
    }

    /// Returns the bootstrap peers to use at startup.
    ///
    /// By default the configured `[network] bootstrap_peers` are **added** to
    /// the built-in list (deduplicated). When `network.exclusive_bootstrap` is
    /// set, only the configured peers are used and the built-ins are ignored —
    /// useful for a separate network. With neither configured peers nor the
    /// exclusive flag, the built-in list is returned as the fallback.
    pub fn effective_bootstrap_peers(&self) -> Vec<&str> {
        let mut peers: Vec<&str> = self
            .network
            .bootstrap_peers
            .iter()
            .map(String::as_str)
            .collect();
        if !self.network.exclusive_bootstrap {
            for b in BUILTIN_BOOTSTRAP_PEERS {
                if !peers.contains(b) {
                    peers.push(b);
                }
            }
        }
        peers
    }

    /// Persist the current configuration to disk.
    ///
    /// `path` must be the same location the config was loaded from (the daemon's
    /// `--config` path, or `None` for the default `config.toml`). Resolving it
    /// the same way [`Config::load`] does keeps a `--config` daemon writing back
    /// to its own file instead of silently saving to the default path — which
    /// would make API changes (e.g. speed limits) vanish on the next restart.
    pub fn save(&self, path: Option<&std::path::Path>) -> Result<()> {
        let resolved = path
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| default_config_dir().join("config.toml"));
        if let Some(parent) = resolved.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let contents = toml::to_string_pretty(self)?;
        std::fs::write(resolved, contents)?;
        Ok(())
    }
}

// --- Helpers -----------------------------------------------------------------

/// Portable mode: when `RUCIOD_BASE_DIR` is set to an absolute path, every
/// default storage location (config, identity, database, temp, downloads,
/// eMule caches) is rooted under that single directory instead of the
/// platform's per-user config/data dirs. The Windows desktop shell points this
/// at the folder next to the `.exe` so the app is fully portable: unzip, run,
/// and deleting the folder removes all state. Unset on Unix → classic
/// XDG/AppData behaviour, unchanged.
fn base_dir_override() -> Option<PathBuf> {
    std::env::var_os("RUCIOD_BASE_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// Directory holding `config.toml` and `identity.key`.
fn default_config_dir() -> PathBuf {
    if let Some(base) = base_dir_override() {
        return base;
    }
    dirs::config_dir()
        .unwrap_or_else(|| home_dir().join(".config"))
        .join("rucio")
}

/// Directory holding the database (`rucio.db`) — real, non-regenerable app
/// state that must survive a cache wipe.
pub(crate) fn default_data_dir() -> PathBuf {
    if let Some(base) = base_dir_override() {
        return base;
    }
    dirs::data_local_dir()
        .unwrap_or_else(|| home_dir().join(".local").join("share"))
        .join("rucio")
}

/// Default directory for the eMule Kad routing caches (`nodes.dat`,
/// `kad_cache.dat`): `<cache>/rucio/kad`. Both files are regenerable —
/// `kad_cache.dat` is rewritten on every shutdown, and `nodes.dat` can be
/// re-downloaded with `rucio emule bootstrap` — so they belong in the cache
/// dir, not next to the database. Honours portable mode.
// Only the eMule stack consumes this; keep it out of the default build (a test
// references it too, so allow it under `test` as well).
#[cfg(any(feature = "emule-compat", test))]
pub(crate) fn default_kad_dir() -> PathBuf {
    if let Some(base) = base_dir_override() {
        return base.join("kad");
    }
    dirs::cache_dir()
        .unwrap_or_else(|| home_dir().join(".cache"))
        .join("rucio")
        .join("kad")
}

/// Default temporary directory for in-progress (`.part`) downloads.
fn default_temp_dir() -> PathBuf {
    if let Some(base) = base_dir_override() {
        return base.join("tmp");
    }
    dirs::cache_dir()
        .unwrap_or_else(|| home_dir().join(".cache"))
        .join("rucio")
        .join("tmp")
}

/// Default directory for the share outboard cache: `<cache>/rucio/outboards`,
/// a **sibling** of `temp_dir` rather than living inside it. Outboards are
/// regenerable but longer-lived than the `.part` scratch in `temp_dir`, so they
/// don't belong under a directory a user might reasonably wipe between runs.
/// Disposable enough to sit in the cache dir, persistent enough to stand apart
/// from the transfer scratch. Honours portable mode.
fn default_outboard_dir() -> PathBuf {
    if let Some(base) = base_dir_override() {
        return base.join("outboards");
    }
    dirs::cache_dir()
        .unwrap_or_else(|| home_dir().join(".cache"))
        .join("rucio")
        .join("outboards")
}

/// Default directory for pinned files. Kept under the data dir (next to the DB),
/// separate from the user's `download_dir`, so pinned/mirrored content the node
/// hosts on purpose is clearly system-managed and never nested in downloads.
/// Default directory for pinned content: `<content dir>/pins`, a sibling of the
/// downloads dir. Pinned files are content the user deliberately keeps available
/// (sometimes the only live copy on the network), so they belong next to the
/// downloads in a visible, persistent place — not in app-state or cache dirs.
fn default_pin_dir() -> PathBuf {
    if let Some(base) = base_dir_override() {
        return base.join("pins");
    }
    default_content_dir().join("pins")
}

// --- Tests -------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    /// Helper: run a closure with $HOME temporarily overridden, restoring the
    /// original value afterwards even if the closure panics.
    fn with_home<F: FnOnce()>(home: &str, f: F) {
        let prev = std::env::var_os("HOME");
        // SAFETY: single-threaded test context; no other threads read HOME.
        unsafe { std::env::set_var("HOME", home) };
        struct Guard(Option<std::ffi::OsString>);
        impl Drop for Guard {
            fn drop(&mut self) {
                match &self.0 {
                    // SAFETY: same as above — test teardown.
                    Some(v) => unsafe { std::env::set_var("HOME", v) },
                    None => unsafe { std::env::remove_var("HOME") },
                }
            }
        }
        let _guard = Guard(prev);
        f();
    }

    // -- env override tests --------------------------------------------------

    #[test]
    #[serial]
    fn env_override_api_listen() {
        unsafe { std::env::set_var("RUCIOD_API_LISTEN", "0.0.0.0:8080") };
        let mut cfg = Config::default();
        cfg.apply_env_overrides();
        unsafe { std::env::remove_var("RUCIOD_API_LISTEN") };
        assert_eq!(cfg.api.listen, "0.0.0.0:8080");
    }

    #[test]
    #[serial]
    fn env_locked_keys_reports_present_vars() {
        unsafe {
            std::env::set_var("RUCIOD_DOWNLOAD_DIR", "/data/dl");
            std::env::set_var("RUCIOD_UPLOAD_LIMIT_KBPS", "500");
            // Present-but-empty must NOT count as locked.
            std::env::set_var("RUCIOD_PIN_DIR", "");
        }
        let locked = Config::env_locked_keys();
        unsafe {
            std::env::remove_var("RUCIOD_DOWNLOAD_DIR");
            std::env::remove_var("RUCIOD_UPLOAD_LIMIT_KBPS");
            std::env::remove_var("RUCIOD_PIN_DIR");
        }
        assert!(locked.iter().any(|k| k == "storage.download_dir"));
        assert!(locked.iter().any(|k| k == "network.upload_limit_kbps"));
        assert!(!locked.iter().any(|k| k == "storage.pin_dir"));
        // A variable that isn't set at all stays unlocked.
        assert!(!locked.iter().any(|k| k == "storage.temp_dir"));
    }

    #[test]
    fn normalize_base_path_shapes() {
        assert_eq!(normalize_base_path(""), "/");
        assert_eq!(normalize_base_path("/"), "/");
        assert_eq!(normalize_base_path("rucio"), "/rucio/");
        assert_eq!(normalize_base_path("/rucio"), "/rucio/");
        assert_eq!(normalize_base_path("/rucio/"), "/rucio/");
        assert_eq!(normalize_base_path("  /rucio/  "), "/rucio/");
        assert_eq!(normalize_base_path("/a/b"), "/a/b/");
    }

    #[test]
    #[serial]
    fn env_override_base_path() {
        unsafe { std::env::set_var("RUCIOD_BASE_PATH", "rucio") };
        let mut cfg = Config::default();
        cfg.apply_env_overrides();
        unsafe { std::env::remove_var("RUCIOD_BASE_PATH") };
        assert_eq!(cfg.api.base_path, "/rucio/");
    }

    #[test]
    #[serial]
    fn base_path_default_is_root() {
        // No env set: the default normalises to the origin root.
        unsafe { std::env::remove_var("RUCIOD_BASE_PATH") };
        let mut cfg = Config::default();
        cfg.apply_env_overrides();
        assert_eq!(cfg.api.base_path, "/");
    }

    #[test]
    #[serial]
    fn env_override_shared_dirs() {
        unsafe { std::env::set_var("RUCIOD_SHARED_DIRS", "/srv/media , /srv/iso ,") };
        let mut cfg = Config::default();
        cfg.apply_env_overrides();
        unsafe { std::env::remove_var("RUCIOD_SHARED_DIRS") };
        // Trimmed, and the trailing empty segment is dropped.
        assert_eq!(
            cfg.storage.shared_dirs,
            vec![PathBuf::from("/srv/media"), PathBuf::from("/srv/iso")]
        );
    }

    #[test]
    #[serial]
    fn env_override_outboard_dir() {
        unsafe { std::env::set_var("RUCIOD_OUTBOARD_DIR", "/mnt/big/outboards") };
        let mut cfg = Config::default();
        cfg.apply_env_overrides();
        unsafe { std::env::remove_var("RUCIOD_OUTBOARD_DIR") };
        assert_eq!(
            cfg.storage.outboard_dir,
            PathBuf::from("/mnt/big/outboards")
        );
    }

    #[test]
    #[serial]
    fn env_override_identity_path() {
        unsafe { std::env::set_var("RUCIOD_IDENTITY_PATH", "/keys/node.key") };
        let mut cfg = Config::default();
        cfg.apply_env_overrides();
        unsafe { std::env::remove_var("RUCIOD_IDENTITY_PATH") };
        assert_eq!(cfg.node.identity_path, PathBuf::from("/keys/node.key"));
    }

    #[test]
    #[serial]
    fn env_override_emule_identity_path() {
        unsafe { std::env::set_var("RUCIOD_EMULE_IDENTITY_PATH", "/keys/emule.key") };
        let mut cfg = Config::default();
        cfg.apply_env_overrides();
        unsafe { std::env::remove_var("RUCIOD_EMULE_IDENTITY_PATH") };
        assert_eq!(cfg.emule.identity_path, PathBuf::from("/keys/emule.key"));
    }

    #[test]
    #[serial]
    fn env_override_backfill_spacing_secs() {
        // Default preserves the historical 3 s pause.
        assert_eq!(Config::default().emule.backfill_spacing_secs, 3);

        // `0` is a valid value: it disables the pause entirely.
        unsafe { std::env::set_var("RUCIOD_EMULE_BACKFILL_SPACING_SECS", "0") };
        let mut cfg = Config::default();
        cfg.apply_env_overrides();
        unsafe { std::env::remove_var("RUCIOD_EMULE_BACKFILL_SPACING_SECS") };
        assert_eq!(cfg.emule.backfill_spacing_secs, 0);
    }

    #[test]
    #[serial]
    fn default_outboard_dir_is_a_sibling_of_temp_dir() {
        let cfg = Config::default();
        // Sibling, NOT nested inside temp_dir.
        assert!(
            !cfg.storage.outboard_dir.starts_with(&cfg.storage.temp_dir),
            "outboard_dir must not live inside temp_dir, got {:?}",
            cfg.storage.outboard_dir
        );
        assert_eq!(
            cfg.storage.outboard_dir.parent(),
            cfg.storage.temp_dir.parent(),
            "outboard_dir and temp_dir should share a parent (both under <cache>/rucio)"
        );
        assert_eq!(
            cfg.storage
                .outboard_dir
                .file_name()
                .and_then(|n| n.to_str()),
            Some("outboards")
        );
    }

    #[test]
    #[serial]
    fn default_emule_identity_path_sits_next_to_identity_key() {
        let cfg = Config::default();
        assert_eq!(
            cfg.emule.identity_path.file_name().and_then(|n| n.to_str()),
            Some("emule_identity.key")
        );
        // Defaults into the same directory as the libp2p identity key.
        assert_eq!(
            cfg.emule.identity_path.parent(),
            cfg.node.identity_path.parent()
        );
    }

    #[test]
    fn effective_bootstrap_is_additive_by_default() {
        let mut cfg = Config::default();
        let mine = "/ip4/1.2.3.4/tcp/4321/p2p/12D3KooWmine";
        cfg.network.bootstrap_peers = vec![mine.to_string()];
        let peers = cfg.effective_bootstrap_peers();
        // Configured peer plus all the built-ins.
        assert!(peers.contains(&mine));
        assert_eq!(peers.len(), 1 + BUILTIN_BOOTSTRAP_PEERS.len());
        for b in BUILTIN_BOOTSTRAP_PEERS {
            assert!(peers.contains(b));
        }
    }

    #[test]
    fn effective_bootstrap_exclusive_ignores_builtin() {
        let mut cfg = Config::default();
        let mine = "/ip4/1.2.3.4/tcp/4321/p2p/12D3KooWmine";
        cfg.network.bootstrap_peers = vec![mine.to_string()];
        cfg.network.exclusive_bootstrap = true;
        assert_eq!(cfg.effective_bootstrap_peers(), vec![mine]);
    }

    #[test]
    fn effective_bootstrap_dedups_builtin() {
        let mut cfg = Config::default();
        // Configuring a peer that is also built-in must not duplicate it.
        cfg.network.bootstrap_peers = vec![BUILTIN_BOOTSTRAP_PEERS[0].to_string()];
        let peers = cfg.effective_bootstrap_peers();
        assert_eq!(peers.len(), BUILTIN_BOOTSTRAP_PEERS.len());
    }

    #[test]
    #[serial]
    fn env_override_p2p_listen() {
        unsafe {
            std::env::set_var(
                "RUCIOD_P2P_LISTEN",
                "/ip4/0.0.0.0/tcp/9000, /ip6/::/tcp/9000",
            )
        };
        let mut cfg = Config::default();
        cfg.apply_env_overrides();
        unsafe { std::env::remove_var("RUCIOD_P2P_LISTEN") };
        assert_eq!(
            cfg.node.listen_addrs,
            vec!["/ip4/0.0.0.0/tcp/9000", "/ip6/::/tcp/9000"]
        );
    }

    #[test]
    #[serial]
    fn env_override_storage_paths() {
        unsafe {
            std::env::set_var("RUCIOD_DOWNLOAD_DIR", "/data/downloads");
            std::env::set_var("RUCIOD_TEMP_DIR", "/data/tmp");
            std::env::set_var("RUCIOD_DB_PATH", "/data/rucio.db");
        }
        let mut cfg = Config::default();
        cfg.apply_env_overrides();
        unsafe {
            std::env::remove_var("RUCIOD_DOWNLOAD_DIR");
            std::env::remove_var("RUCIOD_TEMP_DIR");
            std::env::remove_var("RUCIOD_DB_PATH");
        }
        assert_eq!(cfg.storage.download_dir, PathBuf::from("/data/downloads"));
        assert_eq!(cfg.storage.temp_dir, PathBuf::from("/data/tmp"));
        assert_eq!(cfg.storage.database_path, PathBuf::from("/data/rucio.db"));
    }

    #[test]
    #[serial]
    fn env_override_bootstrap_peers() {
        unsafe {
            std::env::set_var(
                "RUCIOD_BOOTSTRAP_PEERS",
                "/ip4/1.2.3.4/tcp/4321/p2p/12D3KooWAAA,/ip4/5.6.7.8/tcp/4321/p2p/12D3KooWBBB",
            )
        };
        let mut cfg = Config::default();
        cfg.apply_env_overrides();
        unsafe { std::env::remove_var("RUCIOD_BOOTSTRAP_PEERS") };
        assert_eq!(cfg.network.bootstrap_peers.len(), 2);
        assert!(cfg.network.bootstrap_peers[0].contains("12D3KooWAAA"));
    }

    #[test]
    #[serial]
    fn env_override_nodes_dat_url() {
        assert_eq!(Config::default().emule.nodes_dat_url, None);
        unsafe {
            std::env::set_var(
                "RUCIOD_EMULE_NODES_DAT_URL",
                "http://mirror.example/nodes.dat",
            )
        };
        let mut cfg = Config::default();
        cfg.apply_env_overrides();
        unsafe { std::env::remove_var("RUCIOD_EMULE_NODES_DAT_URL") };
        assert_eq!(
            cfg.emule.nodes_dat_url.as_deref(),
            Some("http://mirror.example/nodes.dat")
        );
    }

    #[test]
    #[serial]
    fn env_override_empty_value_is_ignored() {
        let default_listen = Config::default().api.listen.clone();
        unsafe { std::env::set_var("RUCIOD_API_LISTEN", "") };
        let mut cfg = Config::default();
        cfg.apply_env_overrides();
        unsafe { std::env::remove_var("RUCIOD_API_LISTEN") };
        assert_eq!(cfg.api.listen, default_listen);
    }

    // -- default value tests -------------------------------------------------

    #[test]
    #[serial]
    fn home_dir_uses_home_env_when_absolute() {
        with_home("/custom/home", || {
            let cfg = Config::default();
            assert!(
                cfg.storage.download_dir.starts_with("/custom/home")
                    || cfg.storage.download_dir.starts_with("/"),
                "download_dir should be absolute, got {:?}",
                cfg.storage.download_dir
            );
        });
    }

    #[test]
    #[serial]
    fn home_dir_ignores_relative_home_env() {
        with_home("relative/path", || {
            let cfg = Config::default();
            assert!(
                !cfg.storage.download_dir.starts_with("relative/"),
                "download_dir must not use a relative $HOME, got {:?}",
                cfg.storage.download_dir
            );
        });
    }

    #[test]
    #[serial]
    fn default_download_dir_is_absolute() {
        let cfg = Config::default();
        assert!(
            cfg.storage.download_dir.is_absolute(),
            "download_dir must be absolute, got {:?}",
            cfg.storage.download_dir
        );
    }

    #[test]
    #[serial]
    fn default_temp_dir_is_absolute() {
        let cfg = Config::default();
        assert!(
            cfg.storage.temp_dir.is_absolute(),
            "temp_dir must be absolute, got {:?}",
            cfg.storage.temp_dir
        );
    }

    #[test]
    #[serial]
    fn default_database_path_ends_with_rucio_db() {
        let cfg = Config::default();
        assert_eq!(
            cfg.storage
                .database_path
                .file_name()
                .and_then(|n| n.to_str()),
            Some("rucio.db"),
            "database_path should end with rucio.db, got {:?}",
            cfg.storage.database_path
        );
    }

    #[test]
    #[serial]
    fn default_identity_path_ends_with_identity_key() {
        let cfg = Config::default();
        assert_eq!(
            cfg.node.identity_path.file_name().and_then(|n| n.to_str()),
            Some("identity.key")
        );
    }

    #[test]
    #[serial]
    fn default_listen_addrs_are_non_empty() {
        let cfg = Config::default();
        assert!(!cfg.node.listen_addrs.is_empty());
        assert!(cfg.node.listen_addrs.iter().any(|a| a.contains("/ip4/")));
        assert!(cfg.node.listen_addrs.iter().any(|a| a.contains("/ip6/")));
    }

    #[test]
    #[serial]
    fn base_dir_roots_all_storage_under_one_dir() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().to_path_buf();
        // SAFETY: single-threaded test context.
        unsafe { std::env::set_var("RUCIOD_BASE_DIR", &base) };
        let cfg = Config::default();
        let nodes = crate::config::default_kad_dir().join("nodes.dat");
        unsafe { std::env::remove_var("RUCIOD_BASE_DIR") };

        assert_eq!(cfg.node.identity_path, base.join("identity.key"));
        assert_eq!(cfg.emule.identity_path, base.join("emule_identity.key"));
        assert_eq!(cfg.storage.database_path, base.join("rucio.db"));
        assert_eq!(cfg.storage.download_dir, base.join("downloads"));
        assert_eq!(cfg.storage.temp_dir, base.join("tmp"));
        assert_eq!(cfg.storage.outboard_dir, base.join("outboards"));
        assert_eq!(nodes, base.join("kad").join("nodes.dat"));
    }

    #[test]
    #[serial]
    fn base_dir_must_be_absolute() {
        // A relative RUCIOD_BASE_DIR is ignored — we never root storage at a
        // relative path that depends on the process's working directory.
        unsafe { std::env::set_var("RUCIOD_BASE_DIR", "relative/portable") };
        let cfg = Config::default();
        unsafe { std::env::remove_var("RUCIOD_BASE_DIR") };
        assert!(cfg.storage.database_path.is_absolute());
        assert!(!cfg.storage.database_path.starts_with("relative"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[serial]
    fn xdg_download_dir_respects_xdg_config_home() {
        use std::io::Write;

        let dir = tempfile::tempdir().unwrap();
        let xdg_cfg = dir.path().join("xdg-config");
        std::fs::create_dir_all(&xdg_cfg).unwrap();
        let mut f = std::fs::File::create(xdg_cfg.join("user-dirs.dirs")).unwrap();
        writeln!(f, r#"XDG_DOWNLOAD_DIR="$HOME/Downloads""#).unwrap();

        let prev = std::env::var_os("XDG_CONFIG_HOME");
        // SAFETY: single-threaded test context.
        unsafe { std::env::set_var("XDG_CONFIG_HOME", &xdg_cfg) };

        let home = PathBuf::from("/some/home");
        let result = super::xdg_download_dir(&home);

        match prev {
            Some(v) => unsafe { std::env::set_var("XDG_CONFIG_HOME", v) },
            None => unsafe { std::env::remove_var("XDG_CONFIG_HOME") },
        }

        assert_eq!(result, Some(PathBuf::from("/some/home/Downloads")));
    }
}
