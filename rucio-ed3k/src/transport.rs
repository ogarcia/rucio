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

use crate::identity::obf_id;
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

/// What can go wrong binding an endpoint or dialing a peer.
#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    /// Binding the socket or endpoint failed.
    #[error("io: {0}")]
    Io(#[from] io::Error),
    /// Building the TLS configuration failed.
    #[error("tls: {0}")]
    Tls(#[from] rustls::Error),
    /// Starting the connection failed (bad configuration or address).
    #[error("connect: {0}")]
    Connect(#[from] quinn::ConnectError),
    /// The connection failed during the handshake.
    #[error("connection: {0}")]
    Connection(#[from] quinn::ConnectionError),
}

/// Bind a listening ed3k endpoint on `udp` with this node's key. It accepts
/// inbound connections, each keyed to this node's own `obf_id` (§4.3). Per §14.1 a
/// dual-protocol node binds this on the UDP port equal to its advertised eD2K TCP
/// port. Public network only (empty `net_id`).
///
/// This endpoint only accepts; a node that also dials peers uses [`dialer`] on a
/// separate socket. One socket that both accepts and dials many peers needs the
/// §4.5 one-port demultiplex, which comes with the daemon integration.
pub fn listener(key: &NodeKey, udp: UdpSocket) -> Result<quinn::Endpoint, TransportError> {
    let endpoint = quinn::Endpoint::new_with_abstract_socket(
        quinn::EndpointConfig::default(),
        Some(quic_server_config(key)?),
        Arc::new(ObfsSocket::acceptor(
            udp,
            Vec::new(),
            obf_id(&key.node_id()),
        )),
        Arc::new(quinn::TokioRuntime),
    )?;
    Ok(endpoint)
}

/// Build an outbound-only endpoint on `udp` for dialing one peer whose node-ID
/// prefix (`obf_id`) is known — from the §14.2 hash hint or a node record. Every
/// datagram is keyed to that peer (§4.3), so the endpoint dials that peer only;
/// [`connect`] does the dialing. Public network only (empty `net_id`).
pub fn dialer(udp: UdpSocket, peer_obf_id: [u8; 12]) -> Result<quinn::Endpoint, TransportError> {
    let endpoint = quinn::Endpoint::new_with_abstract_socket(
        quinn::EndpointConfig::default(),
        None,
        Arc::new(ObfsSocket::initiator(udp, Vec::new(), peer_obf_id)),
        Arc::new(quinn::TokioRuntime),
    )?;
    Ok(endpoint)
}

/// Dial `addr` over a [`dialer`] endpoint with this node's key, negotiating the
/// ed3k ALPN. The caller MUST check the connected peer's real node ID against the
/// prefix it dialed (§14.2, [`crate::discovery::verify_dialed_peer`]).
pub async fn connect(
    endpoint: &quinn::Endpoint,
    key: &NodeKey,
    addr: SocketAddr,
) -> Result<quinn::Connection, TransportError> {
    // SNI is off (§tls), so the server name is a placeholder quinn still requires.
    let conn = endpoint
        .connect_with(quic_client_config(key)?, addr, "ed3k")?
        .await?;
    Ok(conn)
}

#[cfg(test)]
pub(crate) mod testsupport {
    use super::*;
    use crate::tls::{ALPN, peer_public_key};

    /// Two connected ed3k endpoints, kept alive by holding their endpoints.
    pub(crate) struct Pair {
        pub(crate) client_conn: quinn::Connection,
        pub(crate) server_conn: quinn::Connection,
        pub(crate) server_key: NodeKey,
        pub(crate) client_key: NodeKey,
        _client: quinn::Endpoint,
        _server: quinn::Endpoint,
    }

    /// Stand up two endpoints over obfuscated sockets and connect them.
    pub(crate) async fn connected_pair() -> Pair {
        let server_key = NodeKey::generate().unwrap();
        let client_key = NodeKey::generate().unwrap();
        let server_obf = obf_id(&server_key.node_id());

        let server_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server = super::listener(&server_key, server_udp).unwrap();
        let server_addr = server.local_addr().unwrap();

        let client_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client = super::dialer(client_udp, server_obf).unwrap();

        let accept_ep = server.clone();
        let accept = tokio::spawn(async move { accept_ep.accept().await.unwrap().await.unwrap() });

        let client_conn = super::connect(&client, &client_key, server_addr)
            .await
            .unwrap();
        let server_conn = accept.await.unwrap();

        Pair {
            client_conn,
            server_conn,
            server_key,
            client_key,
            _client: client,
            _server: server,
        }
    }

    /// A node ID learned from a quinn connection's peer identity (the raw key).
    pub(crate) fn peer_node_id(conn: &quinn::Connection) -> [u8; 16] {
        let certs = conn
            .peer_identity()
            .expect("peer presented an identity")
            .downcast::<Vec<rustls::pki_types::CertificateDer<'static>>>()
            .expect("identity is a cert chain");
        let key = peer_public_key(&certs[0]).expect("peer key is Ed25519");
        crate::identity::node_id(&key)
    }

    pub(crate) fn alpn(conn: &quinn::Connection) -> Vec<u8> {
        conn.handshake_data()
            .unwrap()
            .downcast::<quinn::crypto::rustls::HandshakeData>()
            .unwrap()
            .protocol
            .expect("ALPN negotiated")
    }

    #[tokio::test]
    async fn two_nodes_connect_over_obfuscated_quic() {
        let pair = connected_pair().await;

        // Each side verifies the other's node ID from its raw key (§4.1): the
        // dialer against the server it expected, the server learning the client.
        assert_eq!(peer_node_id(&pair.client_conn), pair.server_key.node_id());
        assert_eq!(peer_node_id(&pair.server_conn), pair.client_key.node_id());
        // The ed3k ALPN was negotiated — the whole obfuscated QUIC path works.
        assert_eq!(alpn(&pair.client_conn), ALPN);
        assert_eq!(alpn(&pair.server_conn), ALPN);
    }
}
