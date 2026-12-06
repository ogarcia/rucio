//! The ed3k QUIC transport: QUIC (quinn) running over the obfuscated UDP
//! datagram layer of [`crate::obfs`] (§4.1–4.5).
//!
//! quinn never touches the wire directly. [`ObfsSocket`] implements quinn's
//! [`AsyncUdpSocket`] by wrapping a tokio UDP socket: every datagram quinn sends
//! is sealed, and every datagram received is unmasked before quinn sees it. The
//! obfuscation key is always keyed to the **acceptor's** `obf_id`, with the
//! direction byte telling the two flows apart (§4.3), so a socket is created with
//! the role it plays:
//!
//! - an [`ObfsSocket::acceptor`] keys datagrams to its own `obf_id`, sends
//!   `dir = FROM` and receives `dir = TO`;
//! - an [`ObfsSocket::initiator`] keys to the server's `obf_id`, sends `dir = TO`
//!   and receives `dir = FROM`.
//!
//! This covers one role per socket, which is what a dial or a listen needs. The
//! full §4.5 demultiplex of inbound and outbound flows on one shared port, plus
//! the §4.4 anti-flood bounds and fragment reassembly, come with the node
//! integration; here the point is a working, authenticated ed3k QUIC connection.

use std::fmt;
use std::io::{self, IoSliceMut};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use quinn::udp::{RecvMeta, Transmit};
use quinn::{AsyncUdpSocket, UdpPoller};
use ring::rand::SecureRandom;
use tokio::io::ReadBuf;
use tokio::net::UdpSocket;

use crate::obfs::{self, DIR_FROM, DIR_TO, Kind};
use crate::tls::NodeKey;

/// eD2K/eMule UDP plaintext header first bytes a salt must avoid, so a legacy
/// node at a stale address never parses a stray ed3k datagram as one (§4.3).
const SALT_FORBIDDEN_FIRST: [u8; 7] = [0xE3, 0xE4, 0xE5, 0xC5, 0xD4, 0xA3, 0xB2];

/// A quinn [`AsyncUdpSocket`] that obfuscates every datagram (§4.3).
pub struct ObfsSocket {
    inner: UdpSocket,
    /// The network id entering the key: empty on the public network (§4.3).
    net_id: Vec<u8>,
    /// The acceptor's `obf_id` — our own when accepting, the server's when
    /// dialing.
    obf_id: [u8; 12],
    send_dir: u8,
    recv_dir: u8,
}

impl fmt::Debug for ObfsSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ObfsSocket")
            .field("local", &self.inner.local_addr().ok())
            .field("send_dir", &self.send_dir)
            .finish()
    }
}

impl ObfsSocket {
    /// A socket that accepts ed3k connections: datagrams are keyed to our own
    /// `obf_id`. `net_id` is empty on the public network.
    pub fn acceptor(inner: UdpSocket, net_id: Vec<u8>, own_obf_id: [u8; 12]) -> Self {
        Self {
            inner,
            net_id,
            obf_id: own_obf_id,
            send_dir: DIR_FROM,
            recv_dir: DIR_TO,
        }
    }

    /// A socket that dials one server whose `obf_id` is known (from its node ID).
    pub fn initiator(inner: UdpSocket, net_id: Vec<u8>, server_obf_id: [u8; 12]) -> Self {
        Self {
            inner,
            net_id,
            obf_id: server_obf_id,
            send_dir: DIR_TO,
            recv_dir: DIR_FROM,
        }
    }

    fn fresh_salt() -> [u8; 8] {
        let rng = ring::rand::SystemRandom::new();
        let mut salt = [0u8; 8];
        // SystemRandom::fill does not fail in practice; fall back to a fixed byte
        // only to stay infallible here (the salt is not a secret, §4.3).
        let _ = rng.fill(&mut salt);
        while SALT_FORBIDDEN_FIRST.contains(&salt[0]) {
            salt[0] = salt[0].wrapping_add(1);
        }
        salt
    }
}

impl AsyncUdpSocket for ObfsSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Box::pin(ObfsPoller { socket: self })
    }

    fn try_send(&self, transmit: &Transmit<'_>) -> io::Result<()> {
        // A long-header QUIC packet (high bit set) is a handshake datagram; a
        // short-header one is data (§4.3). GSO is off (max_transmit_segments = 1),
        // but honour segment_size defensively by sealing each datagram on its own.
        let seg = transmit.segment_size.unwrap_or(transmit.contents.len());
        for datagram in transmit.contents.chunks(seg.max(1)) {
            let kind = match datagram.first() {
                Some(b) if b & 0x80 != 0 => Kind::Handshake,
                _ => Kind::Data,
            };
            let sealed = obfs::seal(
                kind,
                &self.net_id,
                &self.obf_id,
                self.send_dir,
                &Self::fresh_salt(),
                &[],
                datagram,
            );
            self.inner.try_send_to(&sealed, transmit.destination)?;
        }
        Ok(())
    }

    fn poll_recv(
        &self,
        cx: &mut Context,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let mut scratch = [0u8; 2048];
        loop {
            let mut rb = ReadBuf::new(&mut scratch);
            match self.inner.poll_recv_from(cx, &mut rb) {
                Poll::Ready(Ok(addr)) => {
                    let Some(opened) =
                        obfs::open(rb.filled(), &self.net_id, &self.obf_id, self.recv_dir)
                    else {
                        continue; // not ours under this key; skip (§4.5)
                    };
                    // Fragment reassembly and probes arrive with the node
                    // integration; a handshake/data body goes straight to quinn.
                    if !matches!(opened.kind, Kind::Data | Kind::Handshake) {
                        continue;
                    }
                    let n = opened.body.len().min(bufs[0].len());
                    bufs[0][..n].copy_from_slice(&opened.body[..n]);
                    meta[0] = RecvMeta {
                        addr,
                        len: n,
                        stride: n,
                        ecn: None,
                        dst_ip: None,
                    };
                    return Poll::Ready(Ok(1));
                }
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => return Poll::Pending,
            }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    fn max_transmit_segments(&self) -> usize {
        1
    }

    fn max_receive_segments(&self) -> usize {
        1
    }

    fn may_fragment(&self) -> bool {
        false
    }
}

#[derive(Debug)]
struct ObfsPoller {
    socket: Arc<ObfsSocket>,
}

impl UdpPoller for ObfsPoller {
    fn poll_writable(self: Pin<&mut Self>, cx: &mut Context) -> Poll<io::Result<()>> {
        self.socket.inner.poll_send_ready(cx)
    }
}

/// A quinn `ServerConfig` for accepting ed3k connections with this node's key.
pub fn quic_server_config(key: &NodeKey) -> Result<quinn::ServerConfig, rustls::Error> {
    let tls = crate::tls::server_config(key)?;
    let quic = quinn::crypto::rustls::QuicServerConfig::try_from(tls)
        .map_err(|e| rustls::Error::General(e.to_string()))?;
    Ok(quinn::ServerConfig::with_crypto(Arc::new(quic)))
}

/// A quinn `ClientConfig` for dialing ed3k peers with this node's key.
pub fn quic_client_config(key: &NodeKey) -> Result<quinn::ClientConfig, rustls::Error> {
    let tls = crate::tls::client_config(key)?;
    let quic = quinn::crypto::rustls::QuicClientConfig::try_from(tls)
        .map_err(|e| rustls::Error::General(e.to_string()))?;
    Ok(quinn::ClientConfig::new(Arc::new(quic)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::obf_id;
    use crate::tls::{ALPN, peer_public_key};

    /// A node ID learned from a quinn connection's peer identity (the raw key).
    fn peer_node_id(conn: &quinn::Connection) -> [u8; 16] {
        let certs = conn
            .peer_identity()
            .expect("peer presented an identity")
            .downcast::<Vec<rustls::pki_types::CertificateDer<'static>>>()
            .expect("identity is a cert chain");
        let key = peer_public_key(&certs[0]).expect("peer key is Ed25519");
        crate::identity::node_id(&key)
    }

    fn alpn(conn: &quinn::Connection) -> Vec<u8> {
        conn.handshake_data()
            .unwrap()
            .downcast::<quinn::crypto::rustls::HandshakeData>()
            .unwrap()
            .protocol
            .expect("ALPN negotiated")
    }

    #[tokio::test]
    async fn two_nodes_connect_over_obfuscated_quic() {
        let server_key = NodeKey::generate().unwrap();
        let client_key = NodeKey::generate().unwrap();
        let server_nid = server_key.node_id();
        let client_nid = client_key.node_id();

        // Server endpoint over an acceptor obfuscated socket.
        let server_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_sock = ObfsSocket::acceptor(server_udp, Vec::new(), obf_id(&server_nid));
        let server = quinn::Endpoint::new_with_abstract_socket(
            quinn::EndpointConfig::default(),
            Some(quic_server_config(&server_key).unwrap()),
            Arc::new(server_sock),
            Arc::new(quinn::TokioRuntime),
        )
        .unwrap();
        let server_addr = server.local_addr().unwrap();

        // Client endpoint over an initiator socket keyed to the server's obf_id.
        let client_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client_sock = ObfsSocket::initiator(client_udp, Vec::new(), obf_id(&server_nid));
        let client = quinn::Endpoint::new_with_abstract_socket(
            quinn::EndpointConfig::default(),
            None,
            Arc::new(client_sock),
            Arc::new(quinn::TokioRuntime),
        )
        .unwrap();

        let server_task = tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            // The server learns the client's node ID from its raw key (§4.1).
            assert_eq!(peer_node_id(&conn), client_nid);
            assert_eq!(alpn(&conn), ALPN);
        });

        let conn = client
            .connect_with(
                quic_client_config(&client_key).unwrap(),
                server_addr,
                "ed3k",
            )
            .unwrap()
            .await
            .unwrap();

        // The dialer verifies the peer is the server it expected (§4.1) and that
        // the ed3k ALPN was negotiated — proof the whole obfuscated QUIC path works.
        assert_eq!(peer_node_id(&conn), server_nid);
        assert_eq!(alpn(&conn), ALPN);

        server_task.await.unwrap();
    }
}
