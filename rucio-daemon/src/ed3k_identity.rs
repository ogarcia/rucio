//! Our persistent ed3k node key (Ed25519), stored on disk.
//!
//! ed3k identifies a node by the BLAKE3-derived node ID of its Ed25519 public key
//! (§6.1). That key is the node's ed3k identity and the root of its ed3k credits —
//! wholly separate from the eMule user hash (see [`crate::emule_identity`]): ed3k
//! is its own network, so enabling it never touches the eMule identity.
//!
//! The key is persisted as PKCS#8 so the identity (and any credit earned under it)
//! survives restarts, and lives at `ed3k.identity_path`, not in the database, like
//! the other long-lived identities (the DB holds only reconstructible state).

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::Path;

use rucio_ed3k::tls::NodeKey;
use tracing::{info, warn};

/// Load the ed3k node key from `path`, creating it on first run.
///
/// Infallible by design, mirroring [`crate::emule_identity::load_or_create`]: it
/// always returns a usable key, and concurrent callers converge on the same
/// on-disk identity (the file is created exclusively, so a caller that loses the
/// race adopts the winner's key). If the file cannot be persisted (e.g. a
/// read-only config dir) it logs and falls back to a session-only key.
pub fn load_or_create(path: &Path) -> NodeKey {
    if let Some(key) = read_key(path) {
        info!("Loaded ed3k node key from disk");
        return key;
    }

    if path.exists() {
        // Present but unparseable — treat as corrupt and overwrite with a fresh key.
        warn!(path = %path.display(), "ed3k identity file malformed — regenerating");
        let key = NodeKey::generate().expect("ed25519 key generation");
        if let Err(e) = write_key(&key, path, false) {
            warn!(path = %path.display(), error = %e,
                "could not rewrite ed3k identity — using a session-only key");
        }
        return key;
    }

    // Missing — create it exclusively so concurrent callers converge on one key.
    info!(path = %path.display(), "ed3k identity file not found — generating new node key");
    let key = NodeKey::generate().expect("ed25519 key generation");
    match write_key(&key, path, true) {
        Ok(()) => {
            info!("Generated new ed3k node key");
            key
        }
        // Another caller created it first; adopt theirs so every subsystem agrees.
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => read_key(path).unwrap_or(key),
        Err(e) => {
            warn!(path = %path.display(), error = %e,
                "could not persist ed3k identity — using a session-only key");
            key
        }
    }
}

/// Read and validate a node key (PKCS#8) from `path`; `None` if missing/malformed.
fn read_key(path: &Path) -> Option<NodeKey> {
    let bytes = std::fs::read(path).ok()?;
    NodeKey::from_pkcs8(&bytes).ok()
}

/// Write the node key (PKCS#8) to `path`, creating parent directories as needed.
/// `exclusive` uses `create_new` so a concurrent creator is detected
/// (`AlreadyExists`) instead of silently clobbered.
fn write_key(key: &NodeKey, path: &Path, exclusive: bool) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut opts = OpenOptions::new();
    opts.write(true);
    if exclusive {
        opts.create_new(true);
    } else {
        opts.create(true).truncate(true);
    }
    opts.open(path)?.write_all(key.pkcs8())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_then_load_is_stable() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("ed3k_identity.key");

        let first = load_or_create(&p).node_id();
        // A second load returns the same identity (persisted, not regenerated).
        let second = load_or_create(&p).node_id();
        assert_eq!(first, second);
    }

    #[test]
    fn malformed_file_is_regenerated() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("ed3k_identity.key");
        std::fs::write(&p, b"not a pkcs8 key").unwrap();

        let id = load_or_create(&p).node_id();
        // The file now holds a valid key, and a reload is stable.
        assert_eq!(load_or_create(&p).node_id(), id);
    }
}
