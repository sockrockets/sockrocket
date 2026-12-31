// An in-memory UDP pair lets the real QUIC and HTTP/3 implementations exchange
// packets without external endpoints or router networking.
use super::*;
use bytes::Bytes;
use quinn::udp::{RecvMeta, Transmit};
use quinn::{AsyncUdpSocket, UdpPoller};
use std::{
    io::IoSliceMut,
    net::SocketAddr,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
mod gso;

#[derive(Debug)]
struct MemoryUdp {
    rejected_batch: Option<Arc<tokio::sync::Notify>>,
    drop_next: Option<Arc<AtomicBool>>,
    local: SocketAddr,
    peer: SocketAddr,
    delay: Duration,
    send: UnboundedSender<Vec<u8>>,
    recv: Mutex<UnboundedReceiver<Vec<u8>>>,
}

#[derive(Debug)]
struct Writable;
impl UdpPoller for Writable {
    fn poll_writable(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

impl AsyncUdpSocket for MemoryUdp {
    fn max_transmit_segments(&self) -> usize {
        if self.rejected_batch.is_some() { 8 } else { 1 }
    }
    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.local)
    }
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Box::pin(Writable)
    }
    fn try_send(&self, tx: &Transmit<'_>) -> io::Result<()> {
        assert_eq!(tx.destination, self.peer);
        if let Some(rejected) = &self.rejected_batch
            && tx.segment_size.is_some_and(|size| size < tx.contents.len())
        {
            // The standard Quinn UDP socket absorbs EMSGSIZE as a lost packet.
            rejected.notify_one();
            return Ok(());
        }
        if tx.contents.len() > 1000
            && self
                .drop_next
                .as_ref()
                .is_some_and(|drop| drop.swap(false, Ordering::Relaxed))
        {
            // Lose a data packet, not a pure ACK, while reporting a successful send.
            return Ok(());
        }
        let packet = tx.contents.to_vec();
        if self.delay.is_zero() {
            let _ = self.send.send(packet);
        } else {
            let deadline = tokio::time::Instant::now() + self.delay;
            let sender = self.send.clone();
            tokio::spawn(async move {
                tokio::time::sleep_until(deadline).await;
                let _ = sender.send(packet);
            });
        }
        Ok(())
    }
    fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let mut recv = self.recv.lock().unwrap();
        let Some(bytes) = std::task::ready!(recv.poll_recv(cx)) else {
            return Poll::Pending;
        };
        bufs[0][..bytes.len()].copy_from_slice(&bytes);
        meta[0] = RecvMeta {
            addr: self.peer,
            len: bytes.len(),
            stride: bytes.len(),
            ecn: None,
            dst_ip: Some(self.local.ip()),
        };
        Poll::Ready(Ok(1))
    }
}

fn endpoints() -> (quinn::Endpoint, quinn::Endpoint) {
    endpoints_with_delay(Duration::ZERO)
}

fn endpoints_with_delay(delay: Duration) -> (quinn::Endpoint, quinn::Endpoint) {
    memory_endpoints(delay, None)
}

fn memory_endpoints(
    delay: Duration,
    rejected_client_batch: Option<Arc<tokio::sync::Notify>>,
) -> (quinn::Endpoint, quinn::Endpoint) {
    memory_endpoints_with_loss(delay, rejected_client_batch, None)
}

pub(in crate::proxy) fn memory_endpoints_with_loss(
    delay: Duration,
    rejected_client_batch: Option<Arc<tokio::sync::Notify>>,
    drop_client_packet: Option<Arc<AtomicBool>>,
) -> (quinn::Endpoint, quinn::Endpoint) {
    configured_endpoints(delay, rejected_client_batch, drop_client_packet, true)
}

fn configured_endpoints(
    delay: Duration,
    rejected_client_batch: Option<Arc<tokio::sync::Notify>>,
    drop_client_packet: Option<Arc<AtomicBool>>,
    datagrams: bool,
) -> (quinn::Endpoint, quinn::Endpoint) {
    ensure_quic_crypto_provider();
    let cert = rustls::pki_types::CertificateDer::from(
        include_bytes!("../testdata/localhost-cert.der").to_vec(),
    );
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(
        include_bytes!("../testdata/localhost-key.der").to_vec(),
    );
    let mut tls = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key.into())
        .unwrap();
    tls.alpn_protocols = vec![b"hysteria".to_vec(), b"h3".to_vec()];
    let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls).unwrap();
    let (to_server, from_client) = mpsc::unbounded_channel();
    let (to_client, from_server) = mpsc::unbounded_channel();
    let server = "127.0.0.1:9443".parse().unwrap();
    let client = "127.0.0.1:9444".parse().unwrap();
    let endpoint = |config, local, peer, send, recv, rejected_batch| {
        quinn::Endpoint::new_with_abstract_socket(
            Default::default(),
            config,
            Arc::new(MemoryUdp {
                rejected_batch,
                drop_next: if local == client {
                    drop_client_packet.clone()
                } else {
                    None
                },
                local,
                peer,
                delay,
                send,
                recv: Mutex::new(recv),
            }),
            Arc::new(quinn::TokioRuntime),
        )
        .unwrap()
    };
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    if !datagrams {
        let mut transport = quinn::TransportConfig::default();
        transport.datagram_receive_buffer_size(None);
        config.transport_config(Arc::new(transport));
    }
    (
        endpoint(Some(config), server, client, to_client, from_client, None),
        endpoint(
            None,
            client,
            server,
            to_server,
            from_server,
            rejected_client_batch,
        ),
    )
}

async fn authenticate_peer(
    conn: &quinn::Connection,
) -> (h3::server::Connection<h3_quinn::Connection, Bytes>, bool) {
    authenticate_peer_with_udp(conn, None).await
}

async fn authenticate_peer_with_udp(
    conn: &quinn::Connection,
    udp: Option<&str>,
) -> (h3::server::Connection<h3_quinn::Connection, Bytes>, bool) {
    let negotiated = conn
        .handshake_data()
        .unwrap()
        .downcast::<quinn::crypto::rustls::HandshakeData>()
        .unwrap();
    let accepted = negotiated.protocol.as_deref() == Some(b"h3");
    let mut h3 = h3::server::Connection::<_, Bytes>::new(h3_quinn::Connection::new(conn.clone()))
        .await
        .unwrap();
    let (req, mut stream) = h3
        .accept()
        .await
        .unwrap()
        .unwrap()
        .resolve_request()
        .await
        .unwrap();
    assert_eq!(req.uri().path(), "/auth");
    assert_eq!(req.headers()["Hysteria-Auth"], "fixture");
    let status = if accepted { 233 } else { 404 };
    let mut response = http::Response::builder().status(status);
    if let Some(value) = udp {
        response = response.header("Hysteria-UDP", value);
    }
    stream
        .send_response(response.body(()).unwrap())
        .await
        .unwrap();
    stream.finish().await.unwrap();
    (h3, accepted)
}

#[tokio::test]
async fn udp_negotiation_follows_each_new_session_and_transport() {
    let mut outbound = Hysteria2Outbound::new("127.0.0.1", 9443, "fixture", None).unwrap();
    outbound.alpn_candidates = vec!["h3".to_owned()];
    outbound.skip_cert_verify = true;
    for datagrams in [true, false] {
        for header in [Some("false"), Some("true"), None] {
            let (server, client) = configured_endpoints(Duration::ZERO, None, None, datagrams);
            let peer = async {
                let conn = server.accept().await.unwrap().await.unwrap();
                let (_control, accepted) = authenticate_peer_with_udp(&conn, header).await;
                assert!(accepted);
                conn.closed().await;
            };
            let exercise = async {
                let session = outbound
                    .get_session_with(&|_| Ok(client.clone()))
                    .await
                    .unwrap();
                assert_eq!(session.connection.max_datagram_size().is_some(), datagrams);
                let result = outbound.connect_datagram("echo.invalid", 53).await;
                if datagrams && header != Some("false") {
                    assert!(result.is_ok());
                } else {
                    assert!(crate::proxy::connector::udp_unsupported(
                        &result.err().unwrap()
                    ));
                }
                session.connection.close(0u32.into(), b"reconnect");
            };
            tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(exercise, peer);
            })
            .await
            .unwrap();
        }
    }
}

#[tokio::test]
async fn udp_refusal_overrides_quic_datagrams_without_breaking_tcp() {
    let (server, client) = endpoints();
    let mut outbound = Hysteria2Outbound::new("127.0.0.1", 9443, "fixture", None).unwrap();
    outbound.alpn_candidates = vec!["h3".to_owned()];
    outbound.skip_cert_verify = true;
    let peer = async {
        let conn = server.accept().await.unwrap().await.unwrap();
        let (_h3, accepted) = authenticate_peer_with_udp(&conn, Some("false")).await;
        assert!(accepted);
        let (mut send, _recv) = accept_tcp(&conn).await;
        send.write_all(b"\x00\x00\x00ok").await.unwrap();
        send.finish().unwrap();
        conn.closed().await;
    };
    let exercise = async {
        let session = outbound
            .get_session_with(&|_| Ok(client.clone()))
            .await
            .unwrap();
        assert!(session.connection.max_datagram_size().is_some());
        let err = outbound
            .connect_datagram("echo.invalid", 53)
            .await
            .err()
            .unwrap();
        assert!(crate::proxy::connector::udp_unsupported(&err));
        assert!(session.udp_hub.get().is_none());
        let mut tcp = outbound.connect("echo.invalid", 443).await.unwrap();
        let mut reply = [0; 2];
        tcp.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"ok");
        session.connection.close(0u32.into(), b"done");
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(exercise, peer)
    })
    .await
    .unwrap();
}

async fn accept_tcp(conn: &quinn::Connection) -> (quinn::SendStream, quinn::RecvStream) {
    let (send, mut recv) = conn.accept_bi().await.unwrap();
    assert_eq!(read_varint(&mut recv).await.unwrap(), 0x401);
    let len = read_varint(&mut recv).await.unwrap() as usize;
    let mut address = vec![0; len];
    recv.read_exact(&mut address).await.unwrap();
    assert_eq!(address, b"echo.invalid:443");
    let padding = read_varint(&mut recv).await.unwrap();
    skip_exact(&mut recv, padding as usize).await.unwrap();
    (send, recv)
}

async fn handle_auth(server: quinn::Endpoint) {
    let conn = server.accept().await.unwrap().await.unwrap();
    let (mut h3, accepted) = authenticate_peer(&conn).await;
    if accepted {
        // A strict H3 peer notices FIN on any critical stream here.
        let packet = tokio::select! {
            biased;
            result = h3.accept() => panic!("HTTP/3 ended during the HY2 session: {:?}", result.err()),
            packet = conn.read_datagram() => packet.unwrap(),
        };
        assert!(packet.ends_with(b"udp-echo"));
        conn.send_datagram(packet).unwrap();
        let (mut send, _recv) = accept_tcp(&conn).await;
        send.write_all(b"\x00\x00\x00tcp-echo").await.unwrap();
        send.finish().unwrap();
        let packet = tokio::select! {
            biased;
            result = h3.accept() => panic!("HTTP/3 ended while UDP was active: {:?}", result.err()),
            packet = conn.read_datagram() => packet.unwrap(),
        };
        conn.send_datagram(packet).unwrap();
    }
    conn.closed().await;
}

#[tokio::test]
async fn authenticated_alpn_keeps_http3_control_alive_for_tcp_and_udp() {
    let exercise = async {
        let address: SocketAddr = "127.0.0.1:9443".parse().unwrap();
        let servers = Mutex::new(tokio::task::JoinSet::new());
        let endpoint = |_| {
            let (server, client) = endpoints();
            servers.lock().unwrap().spawn(handle_auth(server));
            Ok(client)
        };
        let mut outbound =
            Hysteria2Outbound::new("127.0.0.1", address.port(), "fixture", None).unwrap();
        outbound.skip_cert_verify = true;
        outbound.dial.lock().unwrap().working_alpn = Some("hysteria".into());
        outbound.get_session_with(&endpoint).await.unwrap();
        assert_eq!(
            outbound.dial.lock().unwrap().working_alpn.as_deref(),
            Some("h3"),
            "a stale ALPN must not prevent authenticated fallback"
        );
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        let udp = outbound.connect_datagram("echo.invalid", 53).await.unwrap();
        udp.send(b"udp-echo").await.unwrap();
        let mut packet = [0; 32];
        let size = udp.recv(&mut packet).await.unwrap();
        assert_eq!(&packet[..size], b"udp-echo");
        let mut tcp = outbound.connect("echo.invalid", 443).await.unwrap();
        let mut reply = [0; 8];
        tcp.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"tcp-echo");
        drop(outbound);
        drop(tcp);
        udp.send(b"still-active").await.unwrap();
        let size = udp.recv(&mut packet).await.unwrap();
        assert_eq!(&packet[..size], b"still-active");
        drop(udp);
        let mut servers = servers.into_inner().unwrap();
        assert_eq!(servers.len(), 2);
        while let Some(result) = servers.join_next().await {
            result.unwrap();
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), exercise)
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn cancelled_dial_rechecks_rotating_dns_without_discarding_the_shared_cache() {
    use crate::dns::{DnsConfig, DnsResolver, DnsServer};
    use crate::proxy::connector::SharedOutbound;
    use std::sync::atomic::AtomicUsize;

    // Simulate a 300s TTL on a dead address. Only an uncached retry can
    // obtain the next answer. Use duplex streams so no host DNS is involved.
    struct RotatingDns(Arc<AtomicUsize>);
    impl Outbound for RotatingDns {
        fn name(&self) -> &str {
            "rotating test DNS"
        }
        fn connect(
            &self,
            _: &str,
            _: u16,
        ) -> crate::proxy::datagram::DatagramFuture<'_, BoxProxyStream> {
            let (client, mut peer) = tokio::io::duplex(1024);
            let calls = self.0.clone();
            tokio::spawn(async move {
                while let Ok(len) = peer.read_u16().await {
                    let mut query = vec![0; usize::from(len)];
                    peer.read_exact(&mut query).await.unwrap();
                    let index = calls.fetch_add(1, Ordering::Relaxed);
                    let ip = IpAddr::from([192, 0, 2, 1 + index as u8]);
                    let reply = crate::dns::build_dns_response(&query, &[ip]).unwrap();
                    peer.write_u16(reply.len() as u16).await.unwrap();
                    peer.write_all(&reply).await.unwrap();
                }
            });
            Box::pin(async move { Ok(Box::new(client) as BoxProxyStream) })
        }
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let mut dns = DnsResolver::with_config(DnsConfig {
        strategy: crate::config::dns::AddressStrategy::Ipv4Only,
        servers: vec![DnsServer::ProxyTcp(([192, 0, 2, 53], 53).into())],
        fallback: vec![],
        ..Default::default()
    });
    dns.set_outbound(SharedOutbound(Arc::new(RotatingDns(calls.clone()))));
    let mut outbound = Hysteria2Outbound::new("node.example.test", 9443, "fixture", None).unwrap();
    outbound.server_dns = Some(Arc::new(dns.clone()));
    let address = |n| SocketAddr::from(([192, 0, 2, n], 9443));
    let cancelled = async {
        assert_eq!(outbound.server_addresses().await.unwrap(), [address(1)]);
        std::future::pending::<()>().await;
    };
    assert!(
        tokio::time::timeout(Duration::from_secs(5), cancelled)
            .await
            .is_err()
    );
    for _ in 0..3 {
        assert_eq!(outbound.server_addresses().await.unwrap(), [address(2)]);
    }
    assert_eq!(
        dns.resolve_addresses(&outbound.server).await.unwrap(),
        [address(1).ip()]
    );
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    tokio::time::advance(DNS_REFRESH_INTERVAL).await;
    assert_eq!(outbound.server_addresses().await.unwrap(), [address(3)]);
}

#[tokio::test(start_paused = true)]
async fn recovery_address_preserves_sni_and_expires_after_verification() {
    let (server, client) = endpoints();
    let initial = server.local_addr().unwrap();
    let next: SocketAddr = "192.0.2.2:9443".parse().unwrap();
    let host = "node.example.test";
    let mut outbound = Hysteria2Outbound::new(host, initial.port(), "fixture", None).unwrap();
    outbound.skip_cert_verify = true;
    outbound.alpn_candidates = vec!["h3".into()];
    outbound.set_verification_address(Some(initial));
    let mut dns = crate::dns::DnsConfig::default();
    dns.servers.clear();
    dns.hosts.insert(host.into(), vec![next.ip()]);
    outbound.server_dns = Some(Arc::new(crate::dns::DnsResolver::with_config(dns)));

    let peer = async {
        let conn = server.accept().await.unwrap().await.unwrap();
        let handshake = conn
            .handshake_data()
            .unwrap()
            .downcast::<quinn::crypto::rustls::HandshakeData>()
            .unwrap();
        assert_eq!(handshake.server_name.as_deref(), Some(host));
        let (_control, accepted) = authenticate_peer(&conn).await;
        assert!(accepted);
        conn.closed().await;
    };
    let exercise = async {
        let first = outbound
            .get_session_with(&|addr| {
                assert_eq!(addr, initial);
                Ok(client.clone())
            })
            .await
            .unwrap();
        first.connection.close(0u32.into(), b"reconnect");
        assert_eq!(outbound.server_addresses().await.unwrap(), [initial]);
        outbound.set_verification_address(None);
        let redialed = AtomicBool::new(false);
        let result = outbound
            .get_session_with(&|addr| {
                assert_eq!(addr, next);
                redialed.store(true, Ordering::Relaxed);
                anyhow::bail!("stop before dialing the new address")
            })
            .await;
        assert!(result.is_err());
        assert!(redialed.load(Ordering::Relaxed));
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(exercise, peer);
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn slow_live_session_carries_open_stream_and_reconnects_only_after_close() {
    let exercise = async {
        let mut peers = tokio::task::JoinSet::new();
        let mut outbound = Hysteria2Outbound::new("127.0.0.1", 9443, "fixture", None).unwrap();
        outbound.alpn_candidates = vec!["h3".to_owned()];
        outbound.skip_cert_verify = true;

        let (server, client) = endpoints_with_delay(Duration::from_millis(600));
        peers.spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            let (_h3, accepted) = authenticate_peer(&conn).await;
            assert!(accepted);
            let (mut send, mut recv) = accept_tcp(&conn).await;
            send.write_all(b"\x00\x00\x00").await.unwrap();
            let mut bulk = vec![0; 1024 * 1024];
            recv.read_exact(&mut bulk).await.unwrap();
            send.write_all(b"A").await.unwrap();
            let mut last = [0; 1];
            recv.read_exact(&mut last).await.unwrap();
            send.write_all(&last).await.unwrap();
            send.finish().unwrap();
            send.stopped().await.unwrap();
            conn.close(0u32.into(), b"peer shutting down");
        });
        let first = outbound
            .get_session_with(&|_| Ok(client.clone()))
            .await
            .unwrap();
        let mut tcp = outbound.connect("echo.invalid", 443).await.unwrap();
        tcp.write_all(&vec![42; 1024 * 1024]).await.unwrap();
        let mut reply = [0; 1];
        tcp.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, *b"A");

        let path = first.connection.stats().path;
        assert!(path.rtt >= Duration::from_secs(1));
        assert!(path.sent_packets >= 300);
        let no_redial = |_| panic!("a live high-RTT session must be reused");
        let session = outbound.get_session_with(&no_redial).await.unwrap();
        assert!(Arc::ptr_eq(&first, &session));
        // The former retirement timer used std::time::Instant. Run this
        // interval on the wall clock so the test also detects that policy.
        tokio::time::resume();
        tokio::time::sleep(Duration::from_millis(15_100)).await;
        tokio::time::pause();
        let session = outbound.get_session_with(&no_redial).await.unwrap();
        assert!(Arc::ptr_eq(&first, &session));
        tcp.write_all(b"B").await.unwrap();
        tcp.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, *b"B");
        first.connection.closed().await;

        let (server, client) = endpoints();
        peers.spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            let (_h3, accepted) = authenticate_peer(&conn).await;
            assert!(accepted);
            conn.closed().await;
        });
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        let reconnect = |_| {
            assert_eq!(
                attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                0
            );
            Ok(client.clone())
        };
        let (next, concurrent) = tokio::try_join!(
            outbound.get_session_with(&reconnect),
            outbound.get_session_with(&reconnect),
        )
        .unwrap();
        assert!(!Arc::ptr_eq(&first, &next));
        assert!(Arc::ptr_eq(&next, &concurrent));
        next.connection.close(0u32.into(), b"done");
        while let Some(peer) = peers.join_next().await {
            peer.unwrap();
        }
    };
    tokio::time::timeout(Duration::from_secs(300), exercise)
        .await
        .unwrap();
}

#[tokio::test]
async fn one_bulk_stream_can_use_two_mib_of_connection_credit() {
    let (server, mut client) = endpoints();
    let mut outbound = Hysteria2Outbound::new("127.0.0.1", 9443, "fixture", None).unwrap();
    outbound.skip_cert_verify = true;
    client.set_default_client_config(
        outbound
            .build_client_config("h3", HY2_SEGMENTATION_OFFLOAD)
            .await
            .unwrap(),
    );
    let connecting = client
        .connect(server.local_addr().unwrap(), "localhost")
        .unwrap();
    let (peer, connected) = tokio::join!(
        async { server.accept().await.unwrap().await.unwrap() },
        connecting
    );
    let connected = connected.unwrap();
    let payload = Bytes::from(
        (0..2 * 1024 * 1024)
            .map(|i| (i % 251) as u8)
            .collect::<Vec<_>>(),
    );
    let expected = payload.clone();
    let sender = tokio::spawn(async move {
        let mut stream = peer.open_uni().await.unwrap();
        stream.write_all(&payload).await.unwrap();
        stream.finish().unwrap();
        assert_eq!(stream.stopped().await.unwrap(), None);
        peer
    });
    let mut recv = connected.accept_uni().await.unwrap();
    // Until the application reads, only the negotiated initial credit can
    // advance the sender. Wait for acknowledgement of all bytes on the wire.
    let peer = tokio::time::timeout(std::time::Duration::from_secs(5), sender)
        .await
        .expect("2 MiB stream stalled waiting for application reads")
        .unwrap();
    assert_eq!(recv.read_to_end(expected.len()).await.unwrap(), expected);
    peer.close(0u32.into(), b"done");
}
