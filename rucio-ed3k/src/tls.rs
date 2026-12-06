//! ed3k's TLS identity and QUIC TLS configuration (§4.1, §6.1).
//!
//! ed3k authenticates peers with **raw Ed25519 public keys** (RFC 7250), not
//! X.509 — a certificate would add hundreds of bytes per handshake and carry
//! nothing the key does not. Each side sends its key and proves possession in the
//! TLS 1.3 handshake (QUIC is TLS 1.3 only). The node ID is derived from that key
//! (§6.1); after the handshake the dialer compares the peer's node ID with the
//! one it expected (§4.1), which happens at the application layer using
//! [`peer_public_key`].
//!
//! Everything here is built on the crypto already in Rucio's tree: `rustls` with
//! the `ring` provider and `quinn`'s QUIC. No new dependency, and no X.509.

use std::sync::Arc;

use rustls::DigitallySignedStruct;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{
    CryptoProvider, WebPkiSupportedAlgorithms, verify_tls13_signature_with_raw_key,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, SubjectPublicKeyInfoDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};

use ring::signature::KeyPair;

use crate::identity::{self, NodeId};

/// The ALPN protocol identifier for ed3k wire version 1 (§4.1).
pub const ALPN: &[u8] = b"ed3k/1";

/// DER prefix of an Ed25519 `SubjectPublicKeyInfo`: the 12 bytes before the raw
/// 32-byte key (SEQUENCE, AlgorithmIdentifier for OID 1.3.101.112, BIT STRING
/// header). A full SPKI is these 12 bytes followed by the key, 44 bytes total.
const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

/// Wrap a 32-byte Ed25519 public key in its DER `SubjectPublicKeyInfo` (44 bytes).
fn spki_der(public: &[u8; 32]) -> Vec<u8> {
    let mut der = Vec::with_capacity(44);
    der.extend_from_slice(&ED25519_SPKI_PREFIX);
    der.extend_from_slice(public);
    der
}

/// Recover the 32-byte Ed25519 public key from a DER `SubjectPublicKeyInfo`, or
/// `None` if it is not a well-formed Ed25519 SPKI. Used both to validate a peer's
/// raw key and, after the handshake, to compute its node ID for the §4.1 check.
pub fn peer_public_key(cert: &CertificateDer<'_>) -> Option<[u8; 32]> {
    let der = cert.as_ref();
    if der.len() != 44 || der[..12] != ED25519_SPKI_PREFIX {
        return None;
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&der[12..]);
    Some(key)
}

/// An ed3k node's Ed25519 key pair: the private key (PKCS#8) and its public key.
/// A node derives its ed3k identity from this key alone (§6.1); it is separate
/// from Rucio's libp2p key, so the two networks are not linked by a shared key.
pub struct NodeKey {
    pkcs8: Vec<u8>,
    public: [u8; 32],
}

impl NodeKey {
    /// Generate a fresh random node key.
    pub fn generate() -> Result<Self, ring::error::Unspecified> {
        let rng = ring::rand::SystemRandom::new();
        let doc = ring::signature::Ed25519KeyPair::generate_pkcs8(&rng)?;
        Self::from_pkcs8(doc.as_ref()).map_err(|_| ring::error::Unspecified)
    }

    /// Load a node key from its PKCS#8 bytes (as persisted between runs).
    pub fn from_pkcs8(pkcs8: &[u8]) -> Result<Self, ring::error::KeyRejected> {
        let kp = ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8)?;
        let mut public = [0u8; 32];
        public.copy_from_slice(kp.public_key().as_ref());
        Ok(Self {
            pkcs8: pkcs8.to_vec(),
            public,
        })
    }

    /// The 32-byte Ed25519 public key.
    pub fn public_key(&self) -> &[u8; 32] {
        &self.public
    }

    /// The PKCS#8 private key bytes, to persist.
    pub fn pkcs8(&self) -> &[u8] {
        &self.pkcs8
    }

    /// This node's ed3k node ID (§6.1).
    pub fn node_id(&self) -> NodeId {
        identity::node_id(&self.public)
    }
}

/// Build the rustls `CertifiedKey` presenting this node's raw public key.
fn certified_key(
    key: &NodeKey,
    provider: &CryptoProvider,
) -> Result<Arc<rustls::sign::CertifiedKey>, rustls::Error> {
    let signing_key = provider
        .key_provider
        .load_private_key(PrivateKeyDer::Pkcs8(key.pkcs8.clone().into()))?;
    let spki = CertificateDer::from(spki_der(&key.public));
    Ok(Arc::new(rustls::sign::CertifiedKey::new(
        vec![spki],
        signing_key,
    )))
}

fn ring_provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// A rustls `ServerConfig` for accepting ed3k connections: raw Ed25519 keys both
/// ways, TLS 1.3, ALPN `ed3k/1`.
pub fn server_config(key: &NodeKey) -> Result<rustls::ServerConfig, rustls::Error> {
    let provider = ring_provider();
    let certified = certified_key(key, &provider)?;
    let verifier = Arc::new(RawEd25519Verifier::new(&provider));
    let mut cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(verifier)
        .with_cert_resolver(Arc::new(
            rustls::server::AlwaysResolvesServerRawPublicKeys::new(certified),
        ));
    cfg.alpn_protocols = vec![ALPN.to_vec()];
    Ok(cfg)
}

/// A rustls `ClientConfig` for dialing ed3k peers: raw Ed25519 keys both ways,
/// TLS 1.3, ALPN `ed3k/1`.
pub fn client_config(key: &NodeKey) -> Result<rustls::ClientConfig, rustls::Error> {
    let provider = ring_provider();
    let certified = certified_key(key, &provider)?;
    let verifier = Arc::new(RawEd25519Verifier::new(&provider));
    let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_cert_resolver(Arc::new(
            rustls::client::AlwaysResolvesClientRawPublicKeys::new(certified),
        ));
    cfg.alpn_protocols = vec![ALPN.to_vec()];
    Ok(cfg)
}

/// Verifies a peer's TLS 1.3 handshake signature against its raw Ed25519 key,
/// proving key possession (transport contract T1). It accepts *any* well-formed
/// Ed25519 raw key: ed3k has no PKI, and the peer's identity (its node ID) is
/// checked by the application after the handshake (§4.1). The same verifier is
/// used by both sides.
#[derive(Debug)]
struct RawEd25519Verifier {
    algorithms: WebPkiSupportedAlgorithms,
}

impl RawEd25519Verifier {
    fn new(provider: &CryptoProvider) -> Self {
        Self {
            algorithms: provider.signature_verification_algorithms,
        }
    }

    /// Both sides reject anything that is not a valid Ed25519 raw public key.
    fn check_raw_key(cert: &CertificateDer<'_>) -> Result<(), rustls::Error> {
        if peer_public_key(cert).is_some() {
            Ok(())
        } else {
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::BadEncoding,
            ))
        }
    }

    fn verify_tls13(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let spki = SubjectPublicKeyInfoDer::from(cert.as_ref());
        verify_tls13_signature_with_raw_key(message, &spki, dss, &self.algorithms)
    }
}

/// ed3k never uses TLS 1.2 (QUIC is TLS 1.3 only); this error is unreachable in
/// practice but the trait requires the method.
fn no_tls12() -> rustls::Error {
    rustls::Error::General("ed3k uses TLS 1.3 only (QUIC)".into())
}

impl ServerCertVerifier for RawEd25519Verifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Self::check_raw_key(end_entity)?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(no_tls12())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.verify_tls13(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![rustls::SignatureScheme::ED25519]
    }

    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

impl ClientCertVerifier for RawEd25519Verifier {
    fn root_hint_subjects(&self) -> &[rustls::DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        Self::check_raw_key(end_entity)?;
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(no_tls12())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.verify_tls13(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![rustls::SignatureScheme::ED25519]
    }

    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_key_derives_identity_and_spki_roundtrips() {
        let key = NodeKey::generate().unwrap();

        // The node ID is exactly identity::node_id of the public key (§6.1).
        assert_eq!(key.node_id(), identity::node_id(key.public_key()));

        // PKCS#8 round-trips to the same public key.
        let reloaded = NodeKey::from_pkcs8(key.pkcs8()).unwrap();
        assert_eq!(reloaded.public_key(), key.public_key());

        // The SPKI wrapping round-trips back to the raw key.
        let cert = CertificateDer::from(spki_der(key.public_key()));
        assert_eq!(peer_public_key(&cert).as_ref(), Some(key.public_key()));
    }

    #[test]
    fn peer_public_key_rejects_non_ed25519() {
        // Wrong length and a flipped prefix byte are both rejected.
        assert!(peer_public_key(&CertificateDer::from(vec![0u8; 40])).is_none());
        let mut der = spki_der(&[7u8; 32]);
        der[0] ^= 0xFF;
        assert!(peer_public_key(&CertificateDer::from(der)).is_none());
    }

    #[test]
    fn configs_build_with_alpn() {
        let key = NodeKey::generate().unwrap();
        let sc = server_config(&key).unwrap();
        let cc = client_config(&key).unwrap();
        assert_eq!(sc.alpn_protocols, vec![ALPN.to_vec()]);
        assert_eq!(cc.alpn_protocols, vec![ALPN.to_vec()]);
    }
}
