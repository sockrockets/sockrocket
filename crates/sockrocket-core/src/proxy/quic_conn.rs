//! Shared QUIC/TLS infrastructure for TUIC and Hysteria2.
//!
//! Centralises the common QUIC connection management, TLS configuration,
//! and DNS resolution logic shared across QUIC-based proxy protocols.

use std::future::Future;
use std::net::SocketAddr;
use std::sync::{Arc, Once};

use anyhow::Result;

/// Native proxy streams share a connection-wide receive budget. A single
/// download can use up to a quarter of it before waiting for more credit.
pub(super) fn proxy_receive_windows(transport: &mut quinn::TransportConfig) {
    transport
        .receive_window(quinn::VarInt::from_u32(16 * 1024 * 1024))
        .stream_receive_window(quinn::VarInt::from_u32(4 * 1024 * 1024));
}

/// Bind QUIC's own UDP socket before handing it to the transport runtime.
/// Endpoint::client alone follows the TUN default route after a node switch.
pub(super) fn client_endpoint(address: SocketAddr) -> Result<quinn::Endpoint> {
    client_endpoint_with_config(address, quinn::EndpointConfig::default())
}

pub(super) fn client_endpoint_with_config(
    address: SocketAddr,
    config: quinn::EndpointConfig,
) -> Result<quinn::Endpoint> {
    let socket = std::net::UdpSocket::bind(address)?;
    super::outbound_bind::apply_to_std_udp_socket(&socket, address.is_ipv6())?;
    socket.set_nonblocking(true)?;
    Ok(quinn::Endpoint::new(
        config,
        None,
        socket,
        Arc::new(quinn::TokioRuntime),
    )?)
}

/// Hard budget for a single connection-setup attempt inside the single-flight
/// critical section (QUIC handshake + protocol auth + bootstrap DNS).
const CONNECT_BUDGET: std::time::Duration = std::time::Duration::from_secs(30);
const FAILURE_BACKOFF: std::time::Duration = std::time::Duration::from_millis(250);

struct RecentFailure {
    retry_at: tokio::time::Instant,
    error: Arc<dyn std::error::Error + Send + Sync>,
}

/// Single-flight cache for an expensive-to-create, cloneable value (typically
/// a QUIC connection tuple).
///
/// Concurrent `get_or_connect` calls race on the fast path read; the first to
/// miss takes an exclusive lock, re-checks under the lock, and only then runs
/// the (potentially slow) `connect` closure. Queued callers share failures too.
/// Cancelling a dial drops the guard without publishing a failure, so a waiter
/// can take over immediately even if its predecessor had a shorter deadline.
pub(crate) struct SingleFlight<V> {
    state: tokio::sync::RwLock<Option<V>>,
    dial: tokio::sync::Mutex<Option<RecentFailure>>,
}

impl<V: Clone> SingleFlight<V> {
    pub(super) fn new() -> Self {
        Self {
            state: tokio::sync::RwLock::new(None),
            dial: tokio::sync::Mutex::new(None),
        }
    }

    /// Fast path: return the cached value if it is live.
    async fn get_existing(&self, is_live: impl Fn(&V) -> bool) -> Option<V> {
        let guard = self.state.read().await;
        guard.as_ref().filter(|v| is_live(v)).cloned()
    }

    /// Get the cached value, or create it exactly once even under concurrency.
    ///
    /// `is_live` decides whether a cached value may still be used; `connect`
    /// performs the (slow) creation and must return the new value on success.
    pub(super) async fn get_or_connect<L, C, Fut>(&self, is_live: L, connect: C) -> Result<V>
    where
        L: Fn(&V) -> bool,
        C: FnOnce() -> Fut,
        Fut: Future<Output = Result<V>>,
    {
        if let Some(v) = self.get_existing(&is_live).await {
            return Ok(v);
        }
        // Serialize slow-path creation: concurrent callers that all missed the
        // fast path must not each open their own connection.
        let queued_at = tokio::time::Instant::now();
        let mut failure = self.dial.lock().await;
        if let Some(v) = self.get_existing(&is_live).await {
            return Ok(v);
        }
        if let Some(previous) = failure.as_ref()
            && queued_at < previous.retry_at
        {
            return Err(previous.error.clone().into());
        }
        *failure = None;
        let result = tokio::time::timeout(CONNECT_BUDGET, connect())
            .await
            .unwrap_or_else(|_| {
                Err(anyhow::anyhow!(
                    "connection setup hung beyond {CONNECT_BUDGET:?} budget"
                ))
            });
        match result {
            Ok(value) => {
                *self.state.write().await = Some(value.clone());
                Ok(value)
            }
            Err(error) => {
                let error: Arc<dyn std::error::Error + Send + Sync> =
                    error.into_boxed_dyn_error().into();
                *failure = Some(RecentFailure {
                    retry_at: tokio::time::Instant::now() + FAILURE_BACKOFF,
                    error: error.clone(),
                });
                Err(error.into())
            }
        }
    }
}

/// TUIC TCP streams and UDP associations share this session. A slow
/// connection may still be carrying traffic, so only replace a closed one.
pub struct QuicConnectionState {
    inner: SingleFlight<(quinn::Endpoint, quinn::Connection)>,
}

impl QuicConnectionState {
    pub fn new() -> Self {
        Self {
            inner: SingleFlight::new(),
        }
    }

    /// Get a live cached connection, or establish one (serialized so that
    /// concurrent callers share a single QUIC session).
    ///
    /// `connect` must perform connection setup *and* any protocol-level
    /// authentication; it is only invoked when no live connection is cached.
    pub async fn get_or_connect<C, Fut>(&self, connect: C) -> Result<quinn::Connection>
    where
        C: FnOnce() -> Fut,
        Fut: Future<Output = Result<(quinn::Endpoint, quinn::Connection)>>,
    {
        // The endpoint stays alive inside the cache; the local binding is
        // just the destructure of the cached tuple.
        let (_endpoint, conn) = self
            .inner
            .get_or_connect(|(_, conn)| conn.close_reason().is_none(), connect)
            .await?;
        Ok(conn)
    }
}

impl Default for QuicConnectionState {
    fn default() -> Self {
        Self::new()
    }
}

/// Ensure the rustls ring crypto provider is installed (idempotent).
pub fn ensure_quic_crypto_provider() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Bundled roots used by standard QUIC TLS clients.
pub fn quic_root_certs() -> &'static rustls::RootCertStore {
    &crate::TLS_ROOT_CERTIFICATES
}

/// Build a `quinn::ClientConfig` with TLS settings (reusable across reconnections).
pub fn build_quic_client_config(
    skip_cert_verify: bool,
    alpn: &[String],
) -> Result<quinn::ClientConfig> {
    build_quic_client_config_pinned(skip_cert_verify, alpn, None)
}

pub(super) fn build_quic_client_config_pinned(
    skip_cert_verify: bool,
    alpn: &[String],
    pin: Option<[u8; 32]>,
) -> Result<quinn::ClientConfig> {
    build_quic_client_config_with_early_data(skip_cert_verify, alpn, pin, false)
}

pub(super) fn build_quic_client_config_with_early_data(
    skip_cert_verify: bool,
    alpn: &[String],
    pin: Option<[u8; 32]>,
    early: bool,
) -> Result<quinn::ClientConfig> {
    let mut rustls_config = verified_client(
        rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()?,
        skip_cert_verify,
        pin,
    );
    rustls_config.enable_early_data = early;
    rustls_config.alpn_protocols = alpn.iter().map(|s| s.as_bytes().to_vec()).collect();
    let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(rustls_config)?;
    Ok(quinn::ClientConfig::new(Arc::new(crypto)))
}

pub(super) fn verified_client(
    builder: rustls::ConfigBuilder<rustls::ClientConfig, rustls::WantsVerifier>,
    skip_cert_verify: bool,
    pin: Option<[u8; 32]>,
) -> rustls::ClientConfig {
    if let Some(pin) = pin {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(PinnedQuicVerifier(pin)))
            .with_no_client_auth()
    } else if skip_cert_verify {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(InsecureQuicVerifier))
            .with_no_client_auth()
    } else {
        builder
            .with_root_certificates(Arc::clone(&crate::TLS_ROOT_CERTIFICATES))
            .with_no_client_auth()
    }
}

pub(crate) fn prefer_socket_addrs(mut addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    addrs.sort_by_key(|addr| if addr.is_ipv4() { 0 } else { 1 });
    addrs.dedup();
    addrs
}

/// Resolve server hostname to `SocketAddr` candidates, preferring IPv4 first.
///
/// Apply the same bootstrap policy as TCP probes. Only the endpoint resolver
/// can decide whether a failed query may fall back to the system resolver.
pub async fn resolve_server_addrs(server: &str, port: u16) -> Result<Vec<SocketAddr>> {
    let ips = super::transport::resolve_proxy_endpoint_ips(server).await?;
    Ok(prefer_socket_addrs(
        ips.into_iter()
            .map(|ip| SocketAddr::new(ip, port))
            .collect(),
    ))
}

/// A pin identifies the leaf certificate, never any CA in its chain. TLS
/// signatures still prove that the peer owns the pinned certificate's key.
#[derive(Debug)]
struct PinnedQuicVerifier([u8; 32]);
impl rustls::client::danger::ServerCertVerifier for PinnedQuicVerifier {
    fn verify_server_cert(
        &self,
        cert: &rustls::pki_types::CertificateDer<'_>,
        _: &[rustls::pki_types::CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        use sha2::{Digest, Sha256};
        if Sha256::digest(cert.as_ref()).as_slice() != self.0 {
            return Err(rustls::Error::General(
                "QUIC certificate pin mismatch".into(),
            ));
        }
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Insecure certificate verifier for the `skip_cert_verify` option.
#[derive(Debug)]
pub struct InsecureQuicVerifier;

impl rustls::client::danger::ServerCertVerifier for InsecureQuicVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![
            rustls::SignatureScheme::RSA_PKCS1_SHA256,
            rustls::SignatureScheme::RSA_PKCS1_SHA384,
            rustls::SignatureScheme::RSA_PKCS1_SHA512,
            rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
            rustls::SignatureScheme::ECDSA_NISTP384_SHA384,
            rustls::SignatureScheme::ECDSA_NISTP521_SHA512,
            rustls::SignatureScheme::RSA_PSS_SHA256,
            rustls::SignatureScheme::RSA_PSS_SHA384,
            rustls::SignatureScheme::RSA_PSS_SHA512,
            rustls::SignatureScheme::ED25519,
            rustls::SignatureScheme::ED448,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pinned_verifier_matches_only_the_leaf_and_rejects_wrong_pins() {
        use rustls::client::danger::ServerCertVerifier;
        use sha2::{Digest, Sha256};
        let leaf = rustls::pki_types::CertificateDer::from(vec![1, 2, 3]);
        let ca = rustls::pki_types::CertificateDer::from(vec![4, 5, 6]);
        let name = rustls::pki_types::ServerName::try_from("example.invalid").unwrap();
        let now = rustls::pki_types::UnixTime::since_unix_epoch(std::time::Duration::ZERO);
        let verifier = super::PinnedQuicVerifier(Sha256::digest(leaf.as_ref()).into());
        assert!(
            verifier
                .verify_server_cert(&leaf, &[ca.clone()], &name, &[], now)
                .is_ok()
        );
        let wrong = super::PinnedQuicVerifier(Sha256::digest(ca.as_ref()).into());
        assert!(
            wrong
                .verify_server_cert(&leaf, &[ca], &name, &[], now)
                .is_err()
        );
    }
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn test_prefer_socket_addrs_prefers_ipv4_and_dedups() {
        let ordered = prefer_socket_addrs(vec![
            "[2001:db8::1]:443".parse().unwrap(),
            "198.51.100.10:443".parse().unwrap(),
            "198.51.100.10:443".parse().unwrap(),
            "[2001:db8::2]:443".parse().unwrap(),
        ]);

        assert_eq!(ordered.len(), 3);
        assert!(ordered[0].is_ipv4());
        assert!(ordered[1].is_ipv6());
        assert!(ordered[2].is_ipv6());
    }

    #[tokio::test]
    async fn quic_endpoint_keeps_ipv4_and_bracketed_ipv6_literals() {
        for host in ["192.0.2.1", "[2001:db8::1]"] {
            let expected: SocketAddr = format!("{host}:9443").parse().unwrap();
            assert_eq!(resolve_server_addrs(host, 9443).await.unwrap(), [expected]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_failed_dials_share_one_result_and_retry_after_backoff() {
        let cache = Arc::new(SingleFlight::<u8>::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..32 {
            let cache = cache.clone();
            let calls = calls.clone();
            tasks.spawn(async move {
                cache
                    .get_or_connect(
                        |_| true,
                        || async {
                            calls.fetch_add(1, Ordering::SeqCst);
                            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                            anyhow::bail!("synthetic dial failure")
                        },
                    )
                    .await
            });
        }
        for result in tasks.join_all().await {
            assert_eq!(result.unwrap_err().to_string(), "synthetic dial failure");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(
            cache
                .get_or_connect(|_| true, || async { Ok(1) })
                .await
                .is_err()
        );
        tokio::time::advance(FAILURE_BACKOFF).await;
        assert_eq!(
            cache
                .get_or_connect(|_| true, || async { Ok(2) })
                .await
                .unwrap(),
            2
        );
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_dial_releases_waiter_without_backoff() {
        use std::time::Duration;
        let cache = SingleFlight::<u8>::new();
        let (cancelled, waiter) = tokio::join!(
            biased;
            tokio::time::timeout(
                Duration::from_millis(10),
                cache.get_or_connect(|_| true, std::future::pending),
            ),
            cache.get_or_connect(|_| true, || async { Ok(7) })
        );
        assert!(cancelled.is_err());
        assert_eq!(waiter.unwrap(), 7);
    }

    #[tokio::test]
    async fn test_singleflight_concurrent_connects_run_once() {
        let cache = Arc::new(SingleFlight::<Arc<()>>::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let mut set = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let cache = Arc::clone(&cache);
            let calls = Arc::clone(&calls);
            set.spawn(async move {
                cache
                    .get_or_connect(
                        |_| true,
                        || async {
                            calls.fetch_add(1, Ordering::SeqCst);
                            // Give the other tasks time to pile up on the lock.
                            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                            Ok::<_, anyhow::Error>(Arc::new(()))
                        },
                    )
                    .await
            });
        }
        let results: Vec<_> = set.join_all().await;
        let first = results[0].as_ref().unwrap().clone();
        for r in &results {
            // Every caller must observe the exact same value.
            assert!(Arc::ptr_eq(&first, r.as_ref().unwrap()));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_singleflight_reconnects_after_death() {
        let cache = SingleFlight::<usize>::new();
        let calls = AtomicUsize::new(0);
        let first = cache
            .get_or_connect(
                |v| *v > 0,
                || async {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, anyhow::Error>(1)
                },
            )
            .await
            .unwrap();
        assert_eq!(first, 1);
        // Poison the cached value: is_live now reports false.
        {
            let mut guard = cache.state.write().await;
            *guard = Some(0);
        }
        let second = cache
            .get_or_connect(
                |v| *v > 0,
                || async {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, anyhow::Error>(2)
                },
            )
            .await
            .unwrap();
        assert_eq!(second, 2);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}
