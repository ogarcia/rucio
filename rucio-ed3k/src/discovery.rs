//! Finding an ed3k peer through the eD2K network it already shares (§14).
//!
//! A dual-protocol peer advertises an eD2K user hash derived from its ed3k node ID
//! (§14.2) and listens for ed3k on the UDP port equal to its eD2K TCP port (§14.1).
//! Rucio's eMule bridge already receives those user hashes (in Kad results, source
//! exchange, server answers), so recognising one tells Rucio, before any
//! connection, that the source also speaks ed3k and exactly how to reach it: the
//! address it already knows, and the peer's `obf_id` to key the first datagram.
//!
//! This module is the bridge between the two: an observed eD2K source becomes an
//! ed3k [`DialHint`], and a dialed peer is checked back against the hint that led
//! to it. The recognition itself lives in [`crate::identity`]; discovery of the
//! source record (Kad, source exchange) belongs to the eMule side.

use std::net::{IpAddr, SocketAddr};

use crate::identity::{self, NodeId, UserHash};

/// A recognised ed3k dial target derived from an eD2K source (§14).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DialHint {
    /// Where to reach the peer's ed3k endpoint: its eD2K address at the UDP port
    /// equal to its advertised eD2K TCP port (§14.1).
    pub addr: SocketAddr,
    /// The peer's 12-byte node-ID prefix, which is its `obf_id` (§4.3): it keys the
    /// first datagram, and the peer's real node ID must start with it (§14.2).
    pub obf_id: [u8; 12],
}

/// Recognise an eD2K source as an ed3k-capable peer and say how to dial it (§14).
///
/// `user_hash` is the source's eD2K user hash — carried by Kad source results,
/// source exchange v2 and up, and obfuscated server answers — and `ip` / `tcp_port`
/// its advertised eD2K address. Returns a hint only when the hash matches the
/// §14.2 derivation; `None` means "treat as a plain eD2K source".
///
/// The hint is advisory: one legacy hash in 65,536 matches by accident, so a caller
/// MUST fall back to eD2K when the ed3k handshake stays silent and MUST NOT drop the
/// source for a miss. On a real match the peer's node ID will start with
/// [`DialHint::obf_id`]; confirm it after connecting with [`verify_dialed_peer`].
pub fn recognise_source(user_hash: &UserHash, ip: IpAddr, tcp_port: u16) -> Option<DialHint> {
    let obf_id = identity::recognise_ed2k_user_hash(user_hash)?;
    Some(DialHint {
        addr: SocketAddr::new(ip, tcp_port), // UDP port = TCP port (§14.1)
        obf_id,
    })
}

/// Check a dialed peer's real node ID against the hint that led to it (§14.2): it
/// MUST start with the hint's `obf_id`, or the peer is not the one the hash pointed
/// to (a false hint, or a peer at a stale address) and the connection MUST be
/// closed. A mismatch is not an offence; the caller keeps the eD2K source.
pub fn verify_dialed_peer(hint: &DialHint, peer_node_id: &NodeId) -> bool {
    peer_node_id[..12] == hint.obf_id
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};

    use tokio::net::UdpSocket;

    use super::*;
    use crate::hashes;
    use crate::tls::NodeKey;
    use crate::transfer::{self, ServedFile};
    use crate::transport::{self, testsupport::peer_node_id};

    /// A reproducible, non-uniform content of `len` bytes.
    fn content(len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| (i.wrapping_mul(131) ^ (i >> 3)) as u8)
            .collect()
    }

    #[test]
    fn recognises_a_derived_source_and_points_at_the_udp_port() {
        let key = NodeKey::generate().unwrap();
        let node_id = key.node_id();
        let hash = identity::derived_ed2k_user_hash(&node_id);
        let ip = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7));

        let hint = recognise_source(&hash, ip, 4662).expect("derived hash recognised");
        // §14.1: dial the same address at UDP port = TCP port.
        assert_eq!(hint.addr, SocketAddr::new(ip, 4662));
        // §14.2: the obf_id is the node ID's first 12 bytes.
        assert_eq!(hint.obf_id, identity::obf_id(&node_id));
        assert!(verify_dialed_peer(&hint, &node_id));

        // A plain (non-derived) eD2K user hash is not an ed3k hint.
        assert!(recognise_source(&[0u8; 16], ip, 4662).is_none());
    }

    #[test]
    fn rejects_a_peer_whose_node_id_breaks_the_hint() {
        let key = NodeKey::generate().unwrap();
        let hash = identity::derived_ed2k_user_hash(&key.node_id());
        let hint = recognise_source(&hash, IpAddr::V4(Ipv4Addr::LOCALHOST), 4662).unwrap();

        // A different node answering at that address does not match the hint (§14.2).
        let other = NodeKey::generate().unwrap();
        assert!(!verify_dialed_peer(&hint, &other.node_id()));
    }

    /// The whole file-exchange story: an eD2K user hash leads to an ed3k peer, we
    /// dial the obf_id and UDP port it points to, confirm the peer, and download a
    /// file fully verified against its BLAKE3 root (§14 → §4 → §12).
    #[tokio::test]
    async fn discovers_and_downloads_from_a_peer() {
        // The uploader: a listening ed3k node sharing one file.
        let server_key = NodeKey::generate().unwrap();
        let server_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let listener = transport::listener(&server_key, server_udp).unwrap();
        // The port it listens on stands in for its advertised eD2K TCP port (§14.1).
        let listen_addr = listener.local_addr().unwrap();
        let advertised_hash = identity::derived_ed2k_user_hash(&server_key.node_id());

        let file = ServedFile::new(content(660_000), "shared.bin");
        let root = file.root();
        let serve = tokio::spawn(async move {
            let conn = listener.accept().await.unwrap().await.unwrap();
            transfer::serve(&conn, &file).await.unwrap();
            // Hold the listener until the transfer is done.
            drop(listener);
        });

        // The downloader has only what an eD2K source record carries: the user
        // hash and the address. It recognises the ed3k hint (§14.2).
        let hint = recognise_source(&advertised_hash, listen_addr.ip(), listen_addr.port())
            .expect("a derived hash must be recognised");

        // It dials the obf_id and port the hint names, then confirms the peer.
        let client_key = NodeKey::generate().unwrap();
        let client_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client = transport::dialer(client_udp, hint.obf_id).unwrap();
        let conn = transport::connect(&client, &client_key, hint.addr)
            .await
            .unwrap();
        assert!(verify_dialed_peer(&hint, &peer_node_id(&conn)));

        // And downloads the file, verified end to end.
        let got = transfer::download(&conn, root).await.unwrap();
        serve.await.unwrap();
        assert_eq!(got, content(660_000));
        assert_eq!(hashes::root(&got), root);
    }
}
