pub(crate) mod encryption;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use anyhow::{Context as _, Result, bail};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf, WriteHalf};

use crate::config::model::TransportConfig;

use super::connector::{BoxProxyStream, Outbound};
use super::pool::ConnPool;
use super::stream_datagram::Framing;
use super::transport::TlsConnFactory;

pub(crate) const PACKET_ENCODING: &str = "vless_packet_encoding";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PacketEncoding {
    Raw,
    Xudp,
    PacketAddr,
}

impl PacketEncoding {
    pub(super) fn parse(value: Option<&str>, flow: Option<&str>) -> Result<Self> {
        match value.unwrap_or_default() {
            "" | "none" | "raw" => Ok(Self::Raw),
            "xudp" => Ok(Self::Xudp),
            "packetaddr" if flow == Some(super::vision::FLOW) => {
                bail!("VLESS Vision requires XUDP")
            }
            "packetaddr" => Ok(Self::PacketAddr),
            _ => bail!("Unsupported VLESS UDP packet encoding"),
        }
    }

    fn request(self, uuid: &[u8; 16], host: &str, port: u16) -> Result<(Vec<u8>, Framing)> {
        // VLESS command 3 omits the address. XUDP carries it in each frame.
        if self == Self::Xudp {
            let mut header = build_vless_request(uuid, host, port)?;
            header[18] = 3;
            let address = header.split_off(19);
            return Ok((header, Framing::Xudp(address)));
        }
        let (mut header, framing) = if self == Self::PacketAddr {
            // PacketAddr accepts IPs only. Do not resolve a tunneled hostname
            // via local DNS merely to obtain a wire address.
            let mut address = Vec::with_capacity(19);
            match host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .map_err(|_| {
                    super::connector::UdpUnsupported::new("PacketAddr requires an IP destination")
                })? {
                std::net::IpAddr::V4(ip) => {
                    address.push(1);
                    address.extend_from_slice(&ip.octets());
                }
                std::net::IpAddr::V6(ip) => {
                    address.push(2);
                    address.extend_from_slice(&ip.octets());
                }
            }
            address.extend_from_slice(&port.to_be_bytes());
            (
                build_vless_request(uuid, "sp.packet-addr.v2fly.arpa", 0)?,
                Framing::PacketAddr(address),
            )
        } else {
            (build_vless_request(uuid, host, port)?, Framing::Length16)
        };
        header[18] = 2;
        Ok((header, framing))
    }
}

pub(crate) fn set_packet_encoding(
    extra: &mut std::collections::HashMap<String, String>,
    value: Option<&str>,
    flow: Option<&str>,
) -> Result<()> {
    let encoding = match PacketEncoding::parse(value, flow)? {
        PacketEncoding::Raw => return Ok(()),
        PacketEncoding::Xudp => "xudp",
        PacketEncoding::PacketAddr => "packetaddr",
    };
    extra.insert(PACKET_ENCODING.into(), encoding.into());
    Ok(())
}

type VisionTlsStream = super::vision::OuterTls<tokio::net::TcpStream>;

struct VisionFactory(Arc<TlsConnFactory>);

impl super::pool::ConnFactory<VisionTlsStream> for VisionFactory {
    fn create(&self) -> Pin<Box<dyn Future<Output = Result<VisionTlsStream>> + Send + '_>> {
        Box::pin(self.0.connect_vision())
    }
}

/// Factory that creates TCP+TLS connections to the VLESS proxy server.
/// VLESS outbound connector.
pub struct VlessOutbound {
    server: String,
    port: u16,
    uuid: [u8; 16],
    pool: ConnPool,
    pub(super) encryption: Option<encryption::ClientInstance>,
    pub(super) packet_encoding: PacketEncoding,
    vision: Option<ConnPool<VisionTlsStream>>,
}

impl VlessOutbound {
    async fn open_stream(&self) -> Result<BoxProxyStream> {
        let stream = self.pool.get().await?;
        match &self.encryption {
            Some(client) => {
                tokio::time::timeout(std::time::Duration::from_secs(15), client.handshake(stream))
                    .await
                    .context("VLESS Encryption handshake timed out")?
            }
            None => Ok(stream),
        }
    }
    pub fn new(
        server: &str,
        port: u16,
        uuid_str: &str,
        transport: Option<&TransportConfig>,
    ) -> Result<Self> {
        Self::build(server, port, uuid_str, transport, true, None)
    }

    /// Probe/latency variant: the connection pool never warms in the
    /// background, so a one-shot latency test doesn't pre-connect a full
    /// pool of TLS handshakes at the server.
    #[cfg(test)]
    pub(crate) fn new_unwarmed(
        server: &str,
        port: u16,
        uuid_str: &str,
        transport: Option<&TransportConfig>,
    ) -> Result<Self> {
        Self::build(server, port, uuid_str, transport, false, None)
    }

    pub(crate) fn new_vision(
        server: &str,
        port: u16,
        uuid_str: &str,
        transport: Option<&TransportConfig>,
        warm_pool: bool,
        ech: Option<crate::config::ech::EchSource>,
    ) -> Result<Self> {
        use crate::config::model::TransportType;
        let transport =
            transport.ok_or_else(|| anyhow::anyhow!("Vision requires TLS or REALITY"))?;
        anyhow::ensure!(
            matches!(
                transport.transport_type,
                TransportType::Tcp | TransportType::Tls | TransportType::Reality
            ) && transport.ws.is_none()
                && (transport.reality.is_some() || transport.tls.is_some()),
            "Vision requires native TLS or REALITY over TCP"
        );
        let factory = Arc::new(TlsConnFactory::from_transport_ech(
            server,
            port,
            Some(transport),
            true,
            ech,
        ));
        Ok(Self {
            server: server.into(),
            port,
            uuid: *uuid::Uuid::parse_str(uuid_str)?.as_bytes(),
            pool: ConnPool::lazy(factory.clone()),
            encryption: None,
            packet_encoding: PacketEncoding::Xudp,
            vision: Some(if warm_pool {
                // Keep the concrete TLS stream: Vision later needs raw TCP access.
                // Share the global warm budget with ordinary transport pools.
                let (_, capacity, _) = crate::resources::connection_pool_limits();
                ConnPool::with_capacity(Arc::new(VisionFactory(factory)), capacity.min(2))
            } else {
                ConnPool::lazy(Arc::new(VisionFactory(factory)))
            }),
        })
    }

    pub(super) fn build(
        server: &str,
        port: u16,
        uuid_str: &str,
        transport: Option<&TransportConfig>,
        warm_pool: bool,
        ech: Option<crate::config::ech::EchSource>,
    ) -> Result<Self> {
        let uuid = uuid::Uuid::parse_str(uuid_str)?;

        let factory = Arc::new(TlsConnFactory::from_transport_ech(
            server, port, transport, false, ech,
        ));
        let is_xhttp = transport
            .is_some_and(|t| t.transport_type == crate::config::model::TransportType::Xhttp);
        let websocket = transport
            .is_some_and(|t| t.transport_type == crate::config::model::TransportType::WebSocket);
        let pool = if warm_pool && websocket {
            // Upgraded sockets can be closed while waiting for their first VLESS header.
            ConnPool::with_max_age(factory, std::time::Duration::from_secs(2))
        } else if warm_pool && !is_xhttp {
            ConnPool::new(factory)
        } else {
            ConnPool::lazy(factory)
        };

        Ok(Self {
            server: server.to_string(),
            port,
            uuid: *uuid.as_bytes(),
            pool,
            encryption: None,
            packet_encoding: PacketEncoding::Raw,
            vision: None,
        })
    }
}

impl Outbound for VlessOutbound {
    fn connect(
        &self,
        host: &str,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = Result<BoxProxyStream>> + Send + '_>> {
        let target_host = host.to_string();
        Box::pin(async move {
            if let Some(pool) = &self.vision {
                let mut tls = pool.get().await?;
                let mut header = build_vless_request(&self.uuid, &target_host, port)?;
                let flow = super::vision::FLOW.as_bytes();
                let mut addon = vec![0x0a, flow.len() as u8];
                addon.extend_from_slice(flow);
                header[17] = addon.len() as u8;
                header.splice(18..18, addon);
                tls.write_all(&header).await?;
                tls.flush().await?;
                return Ok(
                    Box::new(super::vision::VisionStream::new(tls, self.uuid)) as BoxProxyStream
                );
            }
            let mut stream = self.open_stream().await.with_context(|| {
                format!(
                    "VLESS: failed to connect to {}:{} (target: {}:{})",
                    self.server, self.port, target_host, port
                )
            })?;

            let header = build_vless_request(&self.uuid, &target_host, port)?;
            stream.write_all(&header).await?;
            stream.flush().await?;

            // Lazy response header: the 2-byte response header (+ addons) is
            // consumed on the first read instead of blocking connect() for an
            // extra RTT. A malformed header still surfaces as a read error.
            Ok(Box::new(VlessStream::new(stream)) as BoxProxyStream)
        })
    }

    fn connect_datagram(
        &self,
        host: &str,
        port: u16,
    ) -> super::datagram::DatagramFuture<'_, super::datagram::BoxDatagram> {
        let host = host.to_owned();
        Box::pin(async move {
            if let Some(pool) = &self.vision {
                if port == 443 {
                    return Err(super::connector::UdpUnsupported::new(
                        "Vision blocks UDP/443 so clients can fall back to HTTPS over TCP",
                    )
                    .into());
                }
                let mut tls = pool.get().await?;
                // Vision UDP travels as XUDP inside a Vision-framed mux
                // connection; sending a plain UDP command loses the flow.
                let request = build_vless_request(&self.uuid, &host, port)?;
                let address = request[19..].to_vec();
                let flow = super::vision::FLOW.as_bytes();
                let mut header = vec![0];
                header.extend_from_slice(&self.uuid);
                header.push((flow.len() + 2) as u8);
                header.extend_from_slice(&[0x0a, flow.len() as u8]);
                header.extend_from_slice(flow);
                header.push(3);
                tls.write_all(&header).await?;
                tls.flush().await?;
                return Ok(super::stream_datagram::StreamDatagram::boxed(
                    Box::new(super::vision::VisionStream::new(tls, self.uuid)),
                    super::stream_datagram::Framing::Xudp(address),
                ));
            }
            let (header, framing) = self.packet_encoding.request(&self.uuid, &host, port)?;
            let mut stream = self.open_stream().await?;
            stream.write_all(&header).await?;
            stream.flush().await?;
            Ok(super::stream_datagram::StreamDatagram::boxed(
                Box::new(VlessStream::new(stream)),
                framing,
            ))
        })
    }

    fn name(&self) -> &str {
        "vless"
    }
}

/// Build VLESS request header.
///
/// Format:
/// [version(1)] [UUID(16)] [addon_len(1)] [addons...]
/// [command(1)] [port(2, big-endian)] [addr_type(1)] [addr_data...]
fn build_vless_request(uuid: &[u8; 16], host: &str, port: u16) -> Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(64);

    // Version
    buf.push(0x00);
    // UUID
    buf.extend_from_slice(uuid);
    // Addon length (no addons)
    buf.push(0x00);
    // Command: TCP (0x01)
    buf.push(0x01);
    // Port (big-endian)
    buf.extend_from_slice(&port.to_be_bytes());

    // Address
    if let Ok(ipv4) = host.parse::<std::net::Ipv4Addr>() {
        buf.push(0x01); // IPv4
        buf.extend_from_slice(&ipv4.octets());
    } else if let Ok(ipv6) = host.parse::<std::net::Ipv6Addr>() {
        buf.push(0x03); // IPv6
        buf.extend_from_slice(&ipv6.octets());
    } else {
        // Domain name
        buf.push(0x02); // Domain
        let domain_bytes = host.as_bytes();
        anyhow::ensure!(
            domain_bytes.len() <= 255,
            "Domain name too long for VLESS: {} bytes (max 255)",
            domain_bytes.len()
        );
        buf.push(domain_bytes.len() as u8);
        buf.extend_from_slice(domain_bytes);
    }

    Ok(buf)
}

/// Read VLESS response header.
///
/// Format: [version(1)] [addon_len(1)] [addons...]
async fn read_vless_response<R: AsyncRead + Unpin>(reader: &mut R) -> Result<()> {
    let version = reader.read_u8().await?;
    if version != 0x00 {
        bail!("Unexpected VLESS response version: {}", version);
    }
    let addon_len = reader.read_u8().await?;
    if addon_len > 0 {
        let mut addon = vec![0u8; addon_len as usize];
        reader.read_exact(&mut addon).await?;
    }
    Ok(())
}

/// In-flight consumption of the VLESS response header; owns the read half
/// until done and returns it once the header has been consumed.
type VlessHandshake =
    Pin<Box<dyn Future<Output = io::Result<tokio::io::ReadHalf<BoxProxyStream>>> + Send>>;

/// VLESS stream that consumes the response header lazily on the first read.
///
/// The read half is split off so writes never wait for the response header
/// (the server may delay it until the target is connected).
struct VlessStream {
    writer: WriteHalf<BoxProxyStream>,
    /// Read half — taken by the handshake future on the first read and
    /// returned once the response header has been consumed.
    reader: Option<tokio::io::ReadHalf<BoxProxyStream>>,
    /// In-flight header consumption; owns the read half until done.
    handshake: Option<VlessHandshake>,
    /// Set once the response header has been consumed.
    handshake_done: bool,
    /// Set after the handshake failed once; subsequent reads return EOF.
    failed: bool,
}

impl VlessStream {
    fn new(stream: BoxProxyStream) -> Self {
        let (reader, writer) = tokio::io::split(stream);
        Self {
            writer,
            reader: Some(reader),
            handshake: None,
            handshake_done: false,
            failed: false,
        }
    }
}

impl AsyncRead for VlessStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            let this = &mut *self;
            if let Some(fut) = &mut this.handshake {
                match fut.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Ok(reader)) => {
                        this.reader = Some(reader);
                        this.handshake = None;
                        this.handshake_done = true;
                    }
                    Poll::Ready(Err(e)) => {
                        this.handshake = None;
                        this.failed = true;
                        return Poll::Ready(Err(e));
                    }
                }
            } else if this.handshake_done {
                let reader = this.reader.as_mut().expect("handshake done implies reader");
                return Pin::new(reader).poll_read(cx, buf);
            } else if this.failed {
                // Handshake already reported its error; read as EOF now.
                return Poll::Ready(Ok(()));
            } else {
                // First read: start consuming the response header.
                let mut reader = this.reader.take().expect("reader present before handshake");
                this.handshake = Some(Box::pin(async move {
                    read_vless_response(&mut reader)
                        .await
                        .map(|_| reader)
                        .map_err(io::Error::other)
                }));
            }
        }
    }
}

impl AsyncWrite for VlessStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.writer).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.writer).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.writer).poll_shutdown(cx)
    }
}

impl Unpin for VlessStream {}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn vision_latency_probe_does_not_preconnect() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let transport = TransportConfig {
            grpc: None,
            transport_type: crate::config::model::TransportType::Tls,
            tls: Some(crate::config::model::TlsConfig {
                sni: Some("localhost".into()),
                skip_cert_verify: true,
                alpn: None,
                fingerprint: None,
            }),
            ws: None,
            reality: None,
            xhttp: None,
        };
        let outbound = VlessOutbound::new_vision(
            "127.0.0.1",
            listener.local_addr().unwrap().port(),
            "00000000-0000-0000-0000-000000000000",
            Some(&transport),
            false,
            None,
        )
        .unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(30), listener.accept())
                .await
                .is_err()
        );
        assert_eq!(outbound.vision.as_ref().unwrap().len().await, 0);
    }

    #[tokio::test]
    async fn udp_command_and_length_framing_work_over_transport() {
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = server.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (mut stream, _) = server.accept().await.unwrap();
            let mut header = [0; 26];
            stream.read_exact(&mut header).await.unwrap();
            assert_eq!(header[18], 2);
            stream.write_all(&[0, 0]).await.unwrap();
            for _ in 0..2 {
                let len = stream.read_u16().await.unwrap();
                let mut packet = vec![0; len as usize];
                stream.read_exact(&mut packet).await.unwrap();
                stream.write_u16(len).await.unwrap();
                stream.write_all(&packet).await.unwrap();
            }
        });
        let outbound = VlessOutbound::new_unwarmed(
            "127.0.0.1",
            address.port(),
            "00000000-0000-0000-0000-000000000000",
            None,
        )
        .unwrap();
        let udp = outbound.connect_datagram("192.0.2.1", 53).await.unwrap();
        for packet in [&b"hello"[..], &b""[..]] {
            udp.send(packet).await.unwrap();
            let mut reply = [0; 64];
            let len = udp.recv(&mut reply).await.unwrap();
            assert_eq!(&reply[..len], packet);
        }
        task.await.unwrap();
    }

    #[test]
    fn vless_packet_encoding_survives_import_identity_and_exports() {
        use crate::{
            export_clash_config, node_fingerprint, node_to_share_uri, parse_clash_config,
            parse_singbox_outbound, parse_vless_uri,
        };
        let mut outbound = serde_json::json!({"type":"vless","server":"vpn.example.invalid","server_port":443,"uuid":"00000000-0000-4000-8000-000000000001"});
        let parse =
            |v: &serde_json::Value| parse_singbox_outbound(&v.to_string()).unwrap().unwrap();
        let xudp = parse(&outbound);
        assert_eq!(xudp.extra[PACKET_ENCODING], "xudp");
        outbound["packet_encoding"] = "".into();
        let raw = parse(&outbound);
        assert!(!raw.extra.contains_key(PACKET_ENCODING));
        let mut ids = std::collections::HashSet::new();
        assert!(ids.insert(node_fingerprint(&raw)));
        for kind in ["xudp", "packetaddr"] {
            outbound["packet_encoding"] = kind.into();
            let node = parse(&outbound);
            assert!(ids.insert(node_fingerprint(&node)));
            let native: crate::Node =
                serde_yaml::from_str(&serde_yaml::to_string(&node).unwrap()).unwrap();
            let clash = export_clash_config(std::slice::from_ref(&node));
            assert!(clash.contains(&format!("packet-encoding: {kind}")));
            let imported = parse_clash_config(&clash).unwrap().remove(0);
            let shared = parse_vless_uri(&node_to_share_uri(&node)).unwrap();
            for restored in [&native, &imported, &shared] {
                assert_eq!(restored.extra[PACKET_ENCODING], kind);
                assert_eq!(node_fingerprint(restored), node_fingerprint(&node));
            }
        }
        outbound["packet_encoding"] = "unknown".into();
        assert!(parse_singbox_outbound(&outbound.to_string()).is_err());
        assert!(
            PacketEncoding::parse(Some("packetaddr"), Some(super::super::vision::FLOW)).is_err()
        );
    }

    #[test]
    fn vless_packet_encoding_selects_udp_or_mux_command() {
        let id = [0x21; 16];
        let (raw, framing) = PacketEncoding::Raw.request(&id, "192.0.2.1", 53).unwrap();
        assert_eq!(&raw[17..], &[0, 2, 0, 53, 1, 192, 0, 2, 1]);
        assert!(matches!(framing, Framing::Length16));
        let (mux, framing) = PacketEncoding::Xudp
            .request(&id, "example.org", 443)
            .unwrap();
        assert_eq!(&mux[17..], &[0, 3]);
        let Framing::Xudp(target) = framing else {
            panic!("expected XUDP")
        };
        assert_eq!(&target[..], b"\x01\xbb\x02\x0bexample.org");
        let Err(error) = PacketEncoding::PacketAddr.request(&id, "example.org", 53) else {
            panic!("PacketAddr must not accept a domain target");
        };
        assert!(super::super::connector::udp_unsupported(&error));
    }

    #[tokio::test]
    async fn vless_packetaddr_preserves_boundaries_and_rejects_unexpected_peers() {
        use super::super::stream_datagram::StreamDatagram;
        for (host, addr) in [
            ("192.0.2.1", vec![1, 192, 0, 2, 1, 0x01, 0xbb]),
            (
                "2001:db8::1",
                vec![
                    2, 0x20, 1, 0xd, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0x01, 0xbb,
                ],
            ),
        ] {
            let (header, framing) = PacketEncoding::PacketAddr
                .request(&[1; 16], host, 443)
                .unwrap();
            assert_eq!(
                &header[17..],
                b"\x00\x02\x00\x00\x02\x19sp.packet-addr.v2fly.arpa"
            );
            let (stream, mut peer) = tokio::io::duplex(128);
            let client = StreamDatagram::boxed(Box::new(stream), framing);
            let mut buf = [0; 32];
            // An oversized frame must leave the association usable.
            assert!(client.send(&vec![0; 65535]).await.is_err());
            for body in [b"hello".as_slice(), b""] {
                client.send(body).await.unwrap();
                let len = peer.read_u16().await.unwrap() as usize;
                assert_eq!(len, addr.len() + body.len());
                peer.read_exact(&mut buf[..len]).await.unwrap();
                assert_eq!(&buf[..addr.len()], &addr);
                assert_eq!(&buf[addr.len()..len], body);
                peer.write_u16(len as u16).await.unwrap();
                peer.write_all(&buf[..len]).await.unwrap();
                let n = client.recv(&mut buf).await.unwrap();
                assert_eq!(&buf[..n], body);
            }
            let mut wrong = addr;
            *wrong.last_mut().unwrap() += 1;
            peer.write_u16(wrong.len() as u16).await.unwrap();
            peer.write_all(&wrong).await.unwrap();
            assert!(client.recv(&mut buf).await.is_err());
        }
    }

    #[test]
    fn test_build_vless_request_domain() {
        let uuid = [0x01u8; 16];
        let buf = build_vless_request(&uuid, "example.com", 443).unwrap();

        assert_eq!(buf[0], 0x00); // version
        assert_eq!(&buf[1..17], &[0x01u8; 16]); // UUID
        assert_eq!(buf[17], 0x00); // no addons
        assert_eq!(buf[18], 0x01); // TCP command
        assert_eq!(u16::from_be_bytes([buf[19], buf[20]]), 443); // port
        assert_eq!(buf[21], 0x02); // domain type
        assert_eq!(buf[22], 11); // "example.com" length
        assert_eq!(&buf[23..34], b"example.com");
    }

    #[test]
    fn test_build_vless_request_ipv4() {
        let uuid = [0xAA; 16];
        let buf = build_vless_request(&uuid, "1.2.3.4", 80).unwrap();

        assert_eq!(buf[21], 0x01); // IPv4 type
        assert_eq!(&buf[22..26], &[1, 2, 3, 4]); // IPv4 addr
    }

    #[test]
    fn test_build_vless_request_ipv6() {
        let uuid = [0xBB; 16];
        let buf = build_vless_request(&uuid, "::1", 8080).unwrap();

        assert_eq!(buf[21], 0x03); // IPv6 type
        let expected_ipv6 = std::net::Ipv6Addr::new(0, 0, 0, 0, 0, 0, 0, 1).octets();
        assert_eq!(&buf[22..38], &expected_ipv6);
    }

    /// The lazy response header: the stream is usable immediately after the
    /// request header is written; the first read transparently consumes the
    /// response header (version + addon_len + addons) before the payload.
    #[tokio::test]
    async fn vless_stream_consumes_response_header_lazily() {
        let (client, mut server) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(async move {
            // Response: version 0, addon_len 2, addon bytes, then payload.
            server.write_all(&[0x00, 0x02, 0xAA, 0xBB]).await.unwrap();
            server.write_all(b"hello").await.unwrap();
        });

        let mut stream = VlessStream::new(Box::new(client) as BoxProxyStream);

        // Writes work before any read (never blocked on the response header).
        stream.write_all(b"ping").await.unwrap();

        let mut buf = [0u8; 5];
        stream.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"hello");

        server_task.await.unwrap();
    }

    /// A bad response header must surface as an error on the first read,
    /// not a silent EOF.
    #[tokio::test]
    async fn vless_stream_bad_response_version_errors_on_first_read() {
        let (client, mut server) = tokio::io::duplex(1024);
        let server_task = tokio::spawn(async move {
            server.write_all(&[0x01, 0x00]).await.unwrap(); // version 1: invalid
        });

        let mut stream = VlessStream::new(Box::new(client) as BoxProxyStream);
        let mut buf = [0u8; 16];
        let err = stream.read(&mut buf).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("Unexpected VLESS response version"),
            "unexpected error: {err}"
        );
        server_task.await.unwrap();
    }
}

#[cfg(test)]
mod reference_tests;
