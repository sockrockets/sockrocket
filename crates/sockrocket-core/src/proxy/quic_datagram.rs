//! Multiplexed, bounded QUIC datagram associations for Hysteria2 and TUIC v5.
use super::datagram::{BoxDatagram, Datagram, DatagramFuture};
use anyhow::{Result, bail, ensure};
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU16, AtomicU32, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc},
    time::Instant,
};
#[derive(Clone, Copy)]
pub(super) enum Protocol {
    Hysteria2,
    Tuic,
}
// Absorb QUIC bursts without letting a stalled LAN client monopolize RAM.
// 32 associations share at most 4 MiB of queued payload, plus reassembly.
// A video burst can exceed 64 MTU-sized packets before its relay is scheduled.
// Keep the byte cap unchanged: more slots must not grant more payload memory.
const RECEIVE_QUEUE_PACKETS: usize = 256;
const RECEIVE_QUEUE_BYTES: usize = 128 * 1024;
struct QueuedDatagram {
    data: Vec<u8>,
    _bytes: OwnedSemaphorePermit,
}
struct Channel {
    tx: mpsc::Sender<QueuedDatagram>,
    bytes: Arc<Semaphore>,
    dropped: u64,
    packet_drops: u64,
    byte_drops: u64,
    assembly: Reassembler,
}
impl Channel {
    fn new() -> (Self, mpsc::Receiver<QueuedDatagram>) {
        let (tx, rx) = mpsc::channel(RECEIVE_QUEUE_PACKETS);
        (
            Self {
                tx,
                bytes: Arc::new(Semaphore::new(RECEIVE_QUEUE_BYTES)),
                dropped: 0,
                packet_drops: 0,
                byte_drops: 0,
                assembly: Reassembler::default(),
            },
            rx,
        )
    }
    fn deliver(&mut self, data: Vec<u8>) {
        if self.tx.is_closed() {
            return;
        }
        let permit = self
            .bytes
            .clone()
            .try_acquire_many_owned(data.len().max(1) as u32);
        let reason = match permit {
            Ok(permit) => match self.tx.try_send(QueuedDatagram {
                data,
                _bytes: permit,
            }) {
                Ok(()) => return,
                Err(mpsc::error::TrySendError::Closed(_)) => return,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    self.packet_drops = self.packet_drops.saturating_add(1);
                    "packet_limit"
                }
            },
            Err(_) => {
                self.byte_drops = self.byte_drops.saturating_add(1);
                "byte_limit"
            }
        };
        if !self.tx.is_closed() {
            self.dropped = self.dropped.saturating_add(1);
            // Logarithmic reporting bounds log volume, with no destination,
            // client address, subscription or packet contents in diagnostics.
            if self.dropped.is_power_of_two() {
                tracing::warn!(
                    dropped_packets = self.dropped,
                    drop_reason = reason,
                    packet_limit_drops = self.packet_drops,
                    byte_limit_drops = self.byte_drops,
                    queued_packets = self.tx.max_capacity() - self.tx.capacity(),
                    packet_limit = RECEIVE_QUEUE_PACKETS,
                    queued_bytes = RECEIVE_QUEUE_BYTES - self.bytes.available_permits(),
                    byte_limit = RECEIVE_QUEUE_BYTES,
                    "QUIC UDP receive queue saturated; packets dropped"
                );
            }
        }
    }
}
type Registry = Arc<Mutex<HashMap<u32, Channel>>>;
pub(super) struct Hub {
    connection: quinn::Connection,
    protocol: Protocol,
    reliable: bool,
    sessions: Registry,
    next: AtomicU32,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Hub {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Hub {
    pub fn new(connection: quinn::Connection, protocol: Protocol) -> Arc<Self> {
        Self::with_relay(connection, protocol, false)
    }
    pub fn with_relay(
        connection: quinn::Connection,
        protocol: Protocol,
        reliable: bool,
    ) -> Arc<Self> {
        let sessions: Registry = Arc::new(Mutex::new(HashMap::new()));
        let registry = sessions.clone();
        let conn = connection.clone();
        let task = tokio::spawn(async move {
            if reliable {
                // A slow or incomplete stream must not block other associations.
                let mut reads = tokio::task::JoinSet::new();
                loop {
                    tokio::select! {
                        stream = conn.accept_uni(), if reads.len() < 16 => {
                            let Ok(mut stream) = stream else { break };
                            reads.spawn(async move {
                                tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(65535 + 269)).await
                            });
                        }
                        packet = reads.join_next(), if !reads.is_empty() => {
                            if let Some(Ok(Ok(Ok(bytes)))) = packet {
                                deliver(&registry, protocol, &bytes);
                            }
                        }
                        _ = conn.closed() => break,
                    }
                }
            } else {
                let mut batch = 0;
                while let Ok(packet) = conn.read_datagram().await {
                    deliver(&registry, protocol, &packet);
                    batch += 1;
                    if batch == 16 {
                        batch = 0;
                        tokio::task::yield_now().await;
                    }
                }
            }
            registry.lock().unwrap().clear();
        });
        Arc::new(Self {
            connection,
            protocol,
            reliable,
            sessions,
            next: AtomicU32::new(rand::random()),
            task,
        })
    }
    pub fn matches(&self, connection: &quinn::Connection) -> bool {
        self.connection.stable_id() == connection.stable_id()
            && self.connection.close_reason().is_none()
    }
    pub fn associate(self: &Arc<Self>, host: &str, port: u16) -> Result<BoxDatagram> {
        self.associate_with_guard(host, port, ())
    }
    pub fn associate_with_guard(
        self: &Arc<Self>,
        host: &str,
        port: u16,
        guard: impl Send + Sync + 'static,
    ) -> Result<BoxDatagram> {
        if !self.reliable && self.connection.max_datagram_size().is_none() {
            return Err(super::connector::UdpUnsupported::new(
                "Server did not enable QUIC datagrams",
            )
            .into());
        }
        let address = address(self.protocol, host, port)?;
        let (channel, rx) = Channel::new();
        let mut sessions = self.sessions.lock().unwrap();
        ensure!(sessions.len() < 32, "QUIC UDP session limit reached");
        let id = loop {
            let mut id = self.next.fetch_add(1, Ordering::Relaxed);
            if matches!(self.protocol, Protocol::Tuic) {
                id &= 0xffff;
            }
            if !sessions.contains_key(&id) {
                break id;
            }
        };
        sessions.insert(id, channel);
        Ok(Box::new(Session {
            hub: self.clone(),
            _guard: guard,
            id,
            address,
            packet: AtomicU16::new(rand::random()),
            received: tokio::sync::Mutex::new(rx),
        }))
    }
}
fn deliver(registry: &Registry, protocol: Protocol, bytes: &[u8]) {
    if let Ok(fragment) = decode(protocol, bytes) {
        let mut channels = registry.lock().unwrap();
        if let Some(channel) = channels.get_mut(&fragment.session)
            && let Ok(Some(packet)) = channel.assembly.assemble(fragment)
        {
            channel.deliver(packet);
        }
    }
}
struct Session<G> {
    hub: Arc<Hub>,
    _guard: G,
    id: u32,
    address: Vec<u8>,
    packet: AtomicU16,
    received: tokio::sync::Mutex<mpsc::Receiver<QueuedDatagram>>,
}
impl<G> Drop for Session<G> {
    fn drop(&mut self) {
        self.hub.sessions.lock().unwrap().remove(&self.id);
        if matches!(self.hub.protocol, Protocol::Tuic) {
            // Dissociate is a unidirectional command, not a QUIC datagram.
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let connection = self.hub.connection.clone();
                let id = self.id as u16;
                runtime.spawn(async move {
                    let _ = tokio::time::timeout(Duration::from_secs(1), async move {
                        let mut stream = connection.open_uni().await?;
                        let mut command = vec![5, 3];
                        command.extend(id.to_be_bytes());
                        stream.write_all(&command).await?;
                        stream.finish()?;
                        Ok::<_, anyhow::Error>(())
                    })
                    .await;
                });
            }
        }
    }
}
struct Assembly {
    packet: u16,
    created: Instant,
    bytes: usize,
    received: u8,
    parts: Vec<Option<Vec<u8>>>,
}
// Keep the former two maximum-sized messages' payload budget. Small messages
// may interleave more deeply, with fragment slots charged to the same budget.
const REASSEMBLY_BYTES: usize = 128 * 1024;
const REASSEMBLY_PACKETS: usize = 16;
const REASSEMBLY_TTL: Duration = Duration::from_secs(5);
#[derive(Default)]
struct Reassembler {
    pending: VecDeque<Assembly>,
    used: usize,
    timeouts: u64,
    evictions: u64,
}
impl Reassembler {
    fn remove(&mut self, index: usize) -> Assembly {
        let item = self.pending.remove(index).unwrap();
        self.used -= item.bytes + std::mem::size_of_val(item.parts.as_slice());
        item
    }
    fn discard(&mut self, index: usize, expired: bool) {
        self.remove(index);
        let (counter, reason) = if expired {
            (&mut self.timeouts, "timeout")
        } else {
            (&mut self.evictions, "capacity")
        };
        *counter = counter.saturating_add(1);
        if counter.is_power_of_two() {
            tracing::warn!(
                drop_reason = reason,
                reassembly_timeouts = self.timeouts,
                reassembly_evictions = self.evictions,
                pending_packets = self.pending.len(),
                pending_bytes = self.used,
                "QUIC UDP incomplete packet discarded"
            );
        }
    }
    fn assemble(&mut self, fragment: Fragment<'_>) -> Result<Option<Vec<u8>>> {
        while self
            .pending
            .front()
            .is_some_and(|a| a.created.elapsed() >= REASSEMBLY_TTL)
        {
            self.discard(0, true);
        }
        if fragment.total == 1 {
            return Ok(Some(fragment.data.to_vec()));
        }
        let slot = fragment.index as usize;
        let mut index = self
            .pending
            .iter()
            .position(|a| a.packet == fragment.packet);
        let mut needed = fragment.data.len();
        if let Some(i) = index {
            let item = &self.pending[i];
            ensure!(
                item.parts.len() == fragment.total as usize,
                "UDP fragment count changed"
            );
            if item.parts[slot].is_some() {
                return Ok(None);
            }
            ensure!(item.bytes + needed <= 65535, "Oversized UDP fragments");
            if item.received + 1 == fragment.total {
                // Copy the last fragment directly into the output, without
                // charging it to the incomplete queue or evicting a neighbour.
                let item = self.remove(i);
                let mut packet = Vec::with_capacity(item.bytes + needed);
                for part in item.parts {
                    packet.extend_from_slice(part.as_deref().unwrap_or(fragment.data));
                }
                return Ok(Some(packet));
            }
        } else {
            needed += fragment.total as usize * std::mem::size_of::<Option<Vec<u8>>>();
        }
        // Reserve before allocating. A valid assembly always fits by itself.
        while (index.is_none() && self.pending.len() >= REASSEMBLY_PACKETS)
            || self.used + needed > REASSEMBLY_BYTES
        {
            let victim = usize::from(index == Some(0));
            self.discard(victim, false);
            index = index.map(|i| i.saturating_sub(1));
        }
        let item = if let Some(i) = index {
            &mut self.pending[i]
        } else {
            self.pending.push_back(Assembly {
                packet: fragment.packet,
                created: Instant::now(),
                bytes: 0,
                received: 0,
                parts: vec![None; fragment.total as usize],
            });
            self.pending.back_mut().unwrap()
        };
        item.bytes += fragment.data.len();
        item.parts[slot] = Some(fragment.data.to_vec());
        item.received += 1;
        self.used += needed;
        Ok(None)
    }
}
impl<G: Send + Sync> Datagram for Session<G> {
    fn send<'a>(&'a self, packet: &'a [u8]) -> DatagramFuture<'a, ()> {
        Box::pin(async move {
            ensure!(packet.len() <= 65535, "UDP payload too large");
            if self.hub.reliable {
                let id = self.packet.fetch_add(1, Ordering::Relaxed);
                let prefix = header(
                    self.hub.protocol,
                    self.id,
                    id,
                    0,
                    1,
                    &self.address,
                    packet.len(),
                );
                let mut stream = self.hub.connection.open_uni().await?;
                stream.write_all(&prefix).await?;
                stream.write_all(packet).await?;
                stream.finish()?;
                return Ok(());
            }
            let max = self
                .hub
                .connection
                .max_datagram_size()
                .ok_or_else(|| anyhow::anyhow!("UDP unavailable"))?;
            let overhead = header(self.hub.protocol, self.id, 0, 0, 1, &self.address, 0).len();
            ensure!(max > overhead, "UDP address exceeds QUIC MTU");
            let chunk = max - overhead;
            let total = packet.len().max(1).div_ceil(chunk);
            ensure!(total <= 255, "Too many UDP fragments");
            let id = self.packet.fetch_add(1, Ordering::Relaxed);
            for index in 0..total {
                let start = (index * chunk).min(packet.len());
                let end = (start + chunk).min(packet.len());
                let data = &packet[start..end];
                let mut frame = header(
                    self.hub.protocol,
                    self.id,
                    id,
                    index as u8,
                    total as u8,
                    if index > 0 && matches!(self.hub.protocol, Protocol::Tuic) {
                        &[0xff]
                    } else {
                        &self.address
                    },
                    data.len(),
                );
                frame.extend_from_slice(data);
                self.hub.connection.send_datagram(frame.into())?;
            }
            Ok(())
        })
    }
    fn recv<'a>(&'a self, buffer: &'a mut [u8]) -> DatagramFuture<'a, usize> {
        Box::pin(async move {
            let packet = self
                .received
                .lock()
                .await
                .recv()
                .await
                .ok_or_else(|| anyhow::anyhow!("UDP association closed"))?;
            super::datagram::copy_received(&packet.data, buffer)
        })
    }
}
fn address(protocol: Protocol, host: &str, port: u16) -> Result<Vec<u8>> {
    if matches!(protocol, Protocol::Hysteria2) {
        let address = super::transport::format_host_port(host, port).into_bytes();
        ensure!(address.len() < 16384, "UDP address too long");
        let len = quinn::VarInt::from_u32(address.len() as u32);
        let mut data = Vec::new();
        put_varint(&mut data, len.into_inner());
        data.extend(address);
        return Ok(data);
    }
    let mut data = Vec::new();
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => {
            data.push(1);
            data.extend(ip.octets());
        }
        Ok(std::net::IpAddr::V6(ip)) => {
            data.push(2);
            data.extend(ip.octets());
        }
        Err(_) => {
            ensure!(host.len() <= 255, "UDP domain too long");
            data.extend([0, host.len() as u8]);
            data.extend(host.as_bytes());
        }
    }
    data.extend(port.to_be_bytes());
    Ok(data)
}
fn put_varint(out: &mut Vec<u8>, value: u64) {
    if value < 64 {
        out.push(value as u8);
    } else {
        out.extend(((value as u16) | 0x4000).to_be_bytes());
    }
}
fn header(
    protocol: Protocol,
    session: u32,
    packet: u16,
    index: u8,
    total: u8,
    address: &[u8],
    len: usize,
) -> Vec<u8> {
    let mut frame = Vec::new();
    match protocol {
        Protocol::Hysteria2 => frame.extend(session.to_be_bytes()),
        Protocol::Tuic => {
            frame.extend([5, 2]);
            frame.extend((session as u16).to_be_bytes());
        }
    }
    frame.extend(packet.to_be_bytes());
    match protocol {
        Protocol::Hysteria2 => frame.extend([index, total]),
        Protocol::Tuic => {
            frame.extend([total, index]);
            frame.extend((len as u16).to_be_bytes());
        }
    }
    frame.extend(address);
    frame
}
struct Fragment<'a> {
    session: u32,
    packet: u16,
    index: u8,
    total: u8,
    data: &'a [u8],
}
fn decode(protocol: Protocol, frame: &[u8]) -> Result<Fragment<'_>> {
    ensure!(frame.len() >= 9, "Truncated UDP header");
    let session = match protocol {
        Protocol::Hysteria2 => u32::from_be_bytes(frame[..4].try_into()?),
        Protocol::Tuic => {
            ensure!(frame[..2] == [5, 2], "Unexpected TUIC command");
            u16::from_be_bytes(frame[2..4].try_into()?) as u32
        }
    };
    let packet = u16::from_be_bytes(frame[4..6].try_into()?);
    let (index, total, pos, expected) = match protocol {
        Protocol::Hysteria2 => {
            let n = 1usize << (frame[8] >> 6);
            ensure!(8 + n <= frame.len(), "Truncated address length");
            let mut len = u64::from(frame[8] & 63);
            for b in &frame[9..8 + n] {
                len = (len << 8) | u64::from(*b);
            }
            ensure!(len <= 65535, "Oversized address");
            (frame[6], frame[7], 8 + n + len as usize, None)
        }
        Protocol::Tuic => {
            ensure!(frame.len() >= 11, "Truncated TUIC header");
            let len = u16::from_be_bytes(frame[8..10].try_into()?) as usize;
            let end = match frame[10] {
                0 => {
                    ensure!(frame.len() >= 12, "Missing domain length");
                    12 + frame[11] as usize + 2
                }
                1 => 17,
                2 => 29,
                0xff if frame[7] > 0 => 11,
                _ => bail!("Invalid TUIC address"),
            };
            (frame[7], frame[6], end, Some(len))
        }
    };
    ensure!(
        total > 0 && index < total && pos <= frame.len(),
        "Invalid UDP fragment"
    );
    let data = &frame[pos..];
    ensure!(
        data.len() <= 65535 && expected.is_none_or(|len| len == data.len()),
        "Invalid UDP payload length"
    );
    Ok(Fragment {
        session,
        packet,
        index,
        total,
        data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn bounded_receive_queue_drains_during_stalled_upload_and_releases_on_cancel() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        struct StalledUpload {
            rx: tokio::sync::Mutex<mpsc::Receiver<QueuedDatagram>>,
            started: Arc<tokio::sync::Notify>,
        }
        impl Datagram for StalledUpload {
            fn send<'a>(&'a self, _: &'a [u8]) -> DatagramFuture<'a, ()> {
                Box::pin(async move {
                    self.started.notify_one();
                    std::future::pending().await
                })
            }
            fn recv<'a>(&'a self, buffer: &'a mut [u8]) -> DatagramFuture<'a, usize> {
                Box::pin(async move {
                    let packet = self.rx.lock().await.recv().await.unwrap();
                    buffer[..packet.data.len()].copy_from_slice(&packet.data);
                    Ok(packet.data.len())
                })
            }
        }
        let (mut channel, rx) = Channel::new();
        let started = Arc::new(tokio::sync::Notify::new());
        let remote = StalledUpload {
            rx: tokio::sync::Mutex::new(rx),
            started: started.clone(),
        };
        let (mut local, mut peer) = tokio::io::duplex(512 * 1024);
        let task =
            tokio::spawn(async move { super::super::datagram::relay(&mut local, &remote).await });
        peer.write_all(b"upload").await.unwrap();
        started.notified().await;
        // Match the router's 1294-byte datagrams and the hub's yield every
        // 16 packets. The burst exceeds the unchanged 128 KiB queue budget.
        for index in 0..192u8 {
            channel.deliver(vec![index; 1294]);
            if index % 16 == 15 {
                tokio::task::yield_now().await;
            }
        }
        let mut received = vec![0; 192 * 1294];
        let result =
            tokio::time::timeout(Duration::from_millis(10), peer.read_exact(&mut received)).await;
        task.abort();
        let _ = task.await;
        assert_eq!(
            channel.dropped, 0,
            "relay stopped consuming the receive queue"
        );
        result.expect("downstream burst stalled").unwrap();
        for (index, packet) in received.chunks_exact(1294).enumerate() {
            assert!(packet.iter().all(|byte| *byte == index as u8));
        }
        assert_eq!(channel.bytes.available_permits(), RECEIVE_QUEUE_BYTES);
        assert!(
            channel.tx.is_closed(),
            "cancelled relay retained its receiver"
        );
    }

    #[tokio::test]
    async fn receive_queue_absorbs_video_bursts_and_preserves_packet_order() {
        let (mut channel, mut rx) = Channel::new();
        for n in 0..32u8 {
            channel.deliver(vec![n; 1200]);
        }
        assert_eq!(channel.dropped, 0);
        for n in 0..32u8 {
            let packet = rx.recv().await.unwrap();
            assert_eq!(packet.data, vec![n; 1200]);
        }
        assert_eq!(channel.bytes.available_permits(), RECEIVE_QUEUE_BYTES);
    }
    #[tokio::test]
    async fn mtu_burst_uses_available_byte_budget_before_dropping_packets() {
        let (mut channel, mut rx) = Channel::new();
        // The previous 64-packet cap dropped 32 of these despite spare bytes.
        for n in 0..96u8 {
            channel.deliver(vec![n; 1200]);
        }
        assert_eq!(channel.dropped, 0);
        for n in 0..96u8 {
            assert_eq!(rx.recv().await.unwrap().data, vec![n; 1200]);
        }
        assert_eq!(channel.bytes.available_permits(), RECEIVE_QUEUE_BYTES);
    }
    #[tokio::test]
    async fn tiny_datagrams_still_have_a_packet_cap_and_release_credits() {
        let (mut channel, rx) = Channel::new();
        for _ in 0..RECEIVE_QUEUE_PACKETS + 1 {
            channel.deliver(Vec::new());
        }
        assert_eq!(channel.dropped, 1);
        assert_eq!(channel.packet_drops, 1);
        assert_eq!(channel.byte_drops, 0);
        drop(rx);
        assert_eq!(channel.bytes.available_permits(), RECEIVE_QUEUE_BYTES);
        channel.deliver(vec![1; 1200]);
        assert_eq!(channel.dropped, 1, "closed clients are not saturation");
    }
    #[tokio::test]
    async fn slow_udp_client_has_a_byte_budget_and_cannot_block_another_client() {
        let (mut slow, mut rx) = Channel::new();
        slow.deliver(vec![1; 65535]);
        slow.deliver(vec![2; 65535]);
        slow.deliver(vec![3; 65535]);
        assert_eq!(slow.dropped, 1);
        assert_eq!(slow.byte_drops, 1);
        assert_eq!(slow.packet_drops, 0);
        assert_eq!(slow.bytes.available_permits(), 2);
        let (mut healthy, mut other) = Channel::new();
        healthy.deliver(vec![9; 1200]);
        assert_eq!(other.recv().await.unwrap().data, vec![9; 1200]);
        drop(rx.recv().await.unwrap());
        slow.deliver(vec![4; 1200]);
        assert_eq!(slow.dropped, 1);
        drop(rx);
        assert_eq!(slow.bytes.available_permits(), RECEIVE_QUEUE_BYTES);
    }

    #[tokio::test]
    async fn quic_udp_sessions_do_not_cross_and_large_packets_reassemble() {
        use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
        super::super::quic_conn::ensure_quic_crypto_provider();
        let cert = CertificateDer::from(include_bytes!("testdata/localhost-cert.der").to_vec());
        let key = PrivatePkcs8KeyDer::from(include_bytes!("testdata/localhost-key.der").to_vec());
        let server_config =
            quinn::ServerConfig::with_single_cert(vec![cert.clone()], key.into()).unwrap();
        let server =
            quinn::Endpoint::server(server_config, "127.0.0.1:0".parse().unwrap()).unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert).unwrap();
        let mut client = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        client.set_default_client_config(
            quinn::ClientConfig::with_root_certificates(Arc::new(roots)).unwrap(),
        );
        let address = server.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            for _ in 0..2 {
                let conn = server.accept().await.unwrap().await.unwrap();
                tokio::spawn(async move {
                    while let Ok(packet) = conn.read_datagram().await {
                        if conn.send_datagram(packet).is_err() {
                            break;
                        }
                    }
                });
            }
            server
        });
        for protocol in [Protocol::Hysteria2, Protocol::Tuic] {
            let connection = client.connect(address, "localhost").unwrap().await.unwrap();
            let hub = Hub::new(connection, protocol);
            let first = hub.associate("192.0.2.1", 443).unwrap();
            let second = hub.associate("example.com", 53).unwrap();
            let first_packet = vec![0x51; 5000];
            let second_packet = b"separate association";
            first.send(&first_packet).await.unwrap();
            second.send(second_packet).await.unwrap();
            let mut buffer = vec![0; 65535];
            let n = tokio::time::timeout(Duration::from_secs(3), second.recv(&mut buffer))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(&buffer[..n], second_packet);
            let n = tokio::time::timeout(Duration::from_secs(3), first.recv(&mut buffer))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(&buffer[..n], first_packet);
        }
        let server = server_task.await.unwrap();
        server.close(0u32.into(), b"test complete");
    }

    #[test]
    fn protocol_headers_roundtrip_all_address_families() {
        for protocol in [Protocol::Hysteria2, Protocol::Tuic] {
            for host in ["example.com", "192.0.2.1", "2001:db8::1"] {
                let address = address(protocol, host, 443).unwrap();
                let mut frame = header(protocol, 27, 19, 0, 1, &address, 5);
                frame.extend(b"hello");
                let fragment = decode(protocol, &frame).unwrap();
                assert_eq!(
                    (
                        fragment.session,
                        fragment.packet,
                        fragment.index,
                        fragment.total
                    ),
                    (27, 19, 0, 1)
                );
                assert_eq!(fragment.data, b"hello");
                for n in 0..frame.len() - 5 {
                    assert!(decode(protocol, &frame[..n]).is_err());
                }
            }
        }
    }
    #[test]
    fn fragments_reassemble_out_of_order_and_ignore_duplicates() {
        let mut receiver = Reassembler::default();
        let fragment = |index, data| Fragment {
            session: 1,
            packet: 9,
            index,
            total: 2,
            data,
        };
        assert!(
            receiver
                .assemble(fragment(1, &b"second"[..]))
                .unwrap()
                .is_none()
        );
        assert!(
            receiver
                .assemble(fragment(1, &b"second"[..]))
                .unwrap()
                .is_none()
        );
        assert_eq!(
            receiver
                .assemble(fragment(0, &b"first"[..]))
                .unwrap()
                .unwrap(),
            b"firstsecond"
        );
        assert!(receiver.pending.is_empty());
    }
    #[test]
    fn three_interleaved_packets_reassemble_even_when_the_second_fragments_arrive_first() {
        let mut receiver = Reassembler::default();
        for index in [1, 0] {
            for packet in 1..=3 {
                let result = receiver
                    .assemble(Fragment {
                        session: 1,
                        packet,
                        index,
                        total: 2,
                        data: &[packet as u8, index],
                    })
                    .unwrap();
                if index == 1 {
                    assert!(result.is_none());
                } else {
                    assert_eq!(result.unwrap(), [packet as u8, 0, packet as u8, 1]);
                }
            }
        }
        assert!(receiver.pending.is_empty());
    }

    #[test]
    fn reassembly_evicts_only_the_oldest_packet_under_byte_or_count_pressure() {
        for (size, limit) in [(1, REASSEMBLY_PACKETS), (60_000, 2)] {
            let mut receiver = Reassembler::default();
            let data = vec![1; size];
            for packet in 0..=limit {
                receiver
                    .assemble(Fragment {
                        session: 1,
                        packet: packet as u16,
                        index: 0,
                        total: 2,
                        data: &data,
                    })
                    .unwrap();
            }
            assert_eq!(receiver.evictions, 1);
            assert_eq!(receiver.timeouts, 0);
            assert!(receiver.used <= REASSEMBLY_BYTES);
            assert_eq!(receiver.pending.len(), limit);
            assert_eq!(receiver.pending[0].packet, 1);
            let complete = receiver
                .assemble(Fragment {
                    session: 1,
                    packet: 1,
                    index: 1,
                    total: 2,
                    data: &[2],
                })
                .unwrap()
                .unwrap();
            assert_eq!(complete.len(), size + 1);
            assert_eq!(complete[size], 2);
        }
    }

    #[test]
    fn reassembly_reserves_credit_without_evicting_the_packet_in_progress() {
        for active in [1, 2] {
            let mut receiver = Reassembler::default();
            let mut push = |packet, index, size| {
                receiver
                    .assemble(Fragment {
                        session: 1,
                        packet,
                        index,
                        total: 3,
                        data: &vec![index; size],
                    })
                    .unwrap()
            };
            for packet in 1..=3 {
                assert!(push(packet, 0, 40000).is_none());
            }
            assert!(push(active, 1, 20000).is_none());
            let full = push(active, 2, 1).unwrap();
            assert_eq!(full.len(), 60001);
            assert_eq!(&full[59999..], &[1, 2]);
            assert_eq!(receiver.evictions, 1);
            assert_eq!(receiver.pending.len(), 1);
            assert_eq!(receiver.pending[0].packet, 3);
            assert_eq!(
                receiver.used,
                40000 + std::mem::size_of_val(receiver.pending[0].parts.as_slice())
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn expired_assembly_releases_credit_without_dropping_fresh_packets() {
        let (mut channel, _rx) = Channel::new();
        let receiver = &mut channel.assembly;
        let fragment = |packet, index| Fragment {
            session: 1,
            packet,
            index,
            total: 2,
            data: b"x",
        };
        assert!(receiver.assemble(fragment(1, 0)).unwrap().is_none());
        tokio::time::advance(Duration::from_secs(4)).await;
        assert!(receiver.assemble(fragment(2, 0)).unwrap().is_none());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(receiver.assemble(fragment(2, 1)).unwrap().unwrap(), b"xx");
        assert_eq!(receiver.timeouts, 1);
        assert_eq!(receiver.evictions, 0);
        assert_eq!(receiver.used, 0);
        assert!(receiver.assemble(fragment(1, 1)).unwrap().is_none());
        assert_eq!(channel.dropped, 0);
    }

    #[test]
    fn invalid_fragment_indices_and_sizes_are_rejected() {
        for protocol in [Protocol::Hysteria2, Protocol::Tuic] {
            let address = address(protocol, "example.com", 443).unwrap();
            assert!(decode(protocol, &header(protocol, 1, 1, 1, 1, &address, 0)).is_err());
            assert!(decode(protocol, &header(protocol, 1, 1, 0, 0, &address, 0)).is_err());
        }
    }
}
