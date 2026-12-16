//! Fake-IP pool for TUN-mode transparent proxying.
//!
//! Why this exists: some relay/airport exits cannot dial arbitrary public
//! IPs — they work by resolving the DOMAIN server-side (their own
//! hijacked/unlock DNS) and connecting to the resulting unlock address.
//! Transparent proxying breaks that model: the client resolves the name
//! first (getting the real IP), then sends bare-IP packets into the TUN,
//! and the daemon can only ask the node to dial that IP — which the exit
//! cannot reach (observed on a DNS-unlock airport exit:
//! `dial tcp4 <real google ip>:443: connection timed out`, while the same
//! site worked instantly over SOCKS5 where the domain travels upstream).
//!
//! Fake-IP restores the domain path: the DNS layer answers international
//! A-queries with addresses from the fake range and remembers the
//! fake-IP → domain mapping; when TUN traffic arrives for a fake address
//! the stream handler dials the DOMAIN through the outbound, so the node
//! resolves it server-side exactly like the SOCKS5 path.
//!
//! Domestic names never enter the pool: they are answered with real
//! addresses so `geoip:CN → direct` routing keeps them off the proxy.
//!
//! Persistence (Clash Meta / sing-box style): the domain↔fake-IP map is
//! optionally written to disk so a TUN restart reuses the same addresses.
//! Clients that still hold a cached Fake-IP after a toggle then reverse-map
//! correctly instead of waiting for DNS TTL expiry.

use std::collections::HashMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use lru::LruCache;

mod persistence;
use persistence::CoalescingWriter;

/// Fake-IP range: 198.18.0.0/16 — the RFC 2544 benchmarking range, never
/// routed on the public internet and the de-facto standard for this
/// purpose (Clash/sing-box use the same). The router's mangle rules do NOT
/// exempt it, so client traffic to these addresses is steered into the TUN
/// like any other internet destination.
const FAKE_IP_BASE: u32 = 0xC612_0000; // 198.18.0.0
const FAKE_IP_MASK: u32 = 0xFFFF_0000; // /16

/// Start allocating at .2 (.0 is the network address; .1 stays unused so
/// it can never collide with gateway-style uses of the range).
const FIRST_HOST_OFFSET: u32 = 2;
const LAST_HOST_OFFSET: u32 = 0xfffe;
const MAX_ENTRIES: usize = 8192;

/// One lease covers both wire families. Never reuse its token before the
/// advertised DNS TTL expires, even when all slots are occupied.
pub(super) const ANSWER_TTL: u32 = 5;
const LEASE: Duration = Duration::from_secs(ANSWER_TTL as u64);

/// How many recently-seen domestic real IPs to remember. These feed the
/// TUN layer's direct-dial decision, so the table only needs to cover
/// addresses clients could still be holding from recent DNS answers.
/// Generous on purpose: CDN rotation makes a household churn thousands of
/// distinct IPs per hour, and eviction of a hot name's address (observed
/// a hot domestic name at cap 4096) silently drops it back onto the
/// geoip path — which is exactly the path this table exists to bypass.
const DOMESTIC_MAX_ENTRIES: usize = 16384;

/// Limit background writes on JFFS to four checkpoints an hour under
/// continuous churn. The daemon still flushes on a normal shutdown.
const PERSIST_MIN_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// Test whether an address belongs to the fake range. Cheap and pure, so
/// hot paths (every TUN stream) can call it without touching the pool.
pub fn is_fake_ip(ip: Ipv4Addr) -> bool {
    u32::from(ip) & FAKE_IP_MASK == FAKE_IP_BASE
}

/// RFC 5180 benchmark space; shares the persisted IPv4 allocation identity.
pub fn fake_ipv4(ip: IpAddr) -> Option<Ipv4Addr> {
    match ip {
        IpAddr::V4(ip) if is_fake_ip(ip) => Some(ip),
        IpAddr::V6(ip) if ip.segments()[..6] == [0x2001, 2, 0, 0x4765, 0, 0] => {
            let octets = ip.octets();
            let ip = Ipv4Addr::new(octets[12], octets[13], octets[14], octets[15]);
            is_fake_ip(ip).then_some(ip)
        }
        _ => None,
    }
}

/// DNS, TUN and SOCKS share a pool through Arc. Only handing out an
/// address renews the lease. Reverse lookups must not reorder it.
pub struct FakeIpPool {
    inner: Arc<Mutex<Inner>>,
    writer: Option<CoalescingWriter>,
    // If the worker cannot start, only explicit flushes write to disk.
    fallback_path: Option<Mutex<PathBuf>>,
    active_marker: Option<PathBuf>,
}

struct Lease {
    ip: Ipv4Addr,
    valid_until: Instant,
}

struct Inner {
    next: u32,
    by_domain: LruCache<String, Lease>,
    by_ip: HashMap<Ipv4Addr, String>,
    recover_after: Option<Instant>,
    closing: bool,
    /// Real addresses (v4 and v6) recently answered for domestic-group
    /// (China) names, mapped to the name that produced them.
    domestic: LruCache<IpAddr, DomesticHint>,
}

/// Keep the longest-lived direct name and the latest expiry of competing
/// observations. Shared CDN addresses cannot identify a connection's name.
struct DomesticHint {
    domain: Option<String>,
    valid_until: Instant,
    conflict_until: Instant,
}

impl Inner {
    fn allocate_at(&mut self, domain: String, now: Instant) -> Result<(Ipv4Addr, bool)> {
        ensure!(
            !self.closing && self.recover_after.is_none_or(|at| now >= at),
            "fake-IP pool unavailable"
        );
        let valid_until = now + LEASE;
        if let Some(lease) = self.by_domain.get_mut(&domain) {
            lease.valid_until = valid_until;
            return Ok((lease.ip, false));
        }

        // All leases have the same duration, and get_mut moves a renewal
        // to the front. If the LRU is live, every other lease is live too.
        if self.by_domain.len() == MAX_ENTRIES {
            ensure!(
                self.by_domain.peek_lru().unwrap().1.valid_until <= now,
                "no expired fake-IP leases"
            );
            let (_, expired) = self.by_domain.pop_lru().unwrap();
            self.by_ip.remove(&expired.ip);
        }

        // Use the whole /16 before wrapping. The next cursor can refer to
        // a live token from an earlier cycle or an older on-disk snapshot.
        let ip = loop {
            let ip = Ipv4Addr::from(FAKE_IP_BASE | self.next);
            self.next = if self.next == LAST_HOST_OFFSET {
                FIRST_HOST_OFFSET
            } else {
                self.next + 1
            };
            if !self.by_ip.contains_key(&ip) {
                break ip;
            }
        };
        self.by_domain
            .put(domain.clone(), Lease { ip, valid_until });
        self.by_ip.insert(ip, domain);
        Ok((ip, true))
    }
}

impl FakeIpPool {
    pub fn allocate_v6(&self, domain: &str) -> Result<Ipv6Addr> {
        let ip = u32::from(self.allocate(domain)?);
        Ok(Ipv6Addr::new(
            0x2001,
            2,
            0,
            0x4765,
            0,
            0,
            (ip >> 16) as u16,
            ip as u16,
        ))
    }

    fn empty() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                next: FIRST_HOST_OFFSET,
                by_domain: LruCache::new(NonZeroUsize::new(MAX_ENTRIES).unwrap()),
                by_ip: HashMap::new(),
                recover_after: None,
                closing: false,
                domestic: LruCache::new(NonZeroUsize::new(DOMESTIC_MAX_ENTRIES).unwrap()),
            })),
            writer: None,
            fallback_path: None,
            active_marker: None,
        }
    }

    pub fn new() -> Arc<Self> {
        Arc::new(Self::empty())
    }

    /// The daemon owns its store exclusively. A crash can leave its last
    /// checkpoint behind the answers still cached on the LAN. Quarantine
    /// both allocation and reverse lookup for one TTL in that case.
    pub fn open_daemon(path: &Path) -> Result<Arc<Self>> {
        let marker = path.with_added_extension("active");
        let interrupted = marker.try_exists()?;
        if !interrupted {
            crate::config::storage::atomic_write_private(&marker, "", false)?;
        }
        let mut pool = Self::load_or_new(path);
        Arc::get_mut(&mut pool).unwrap().active_marker = Some(marker);
        if interrupted {
            pool.inner.lock().unwrap().recover_after = Some(Instant::now() + LEASE);
        }
        Ok(pool)
    }

    /// Stop issuing leases before the durable barrier. Keep the marker on
    /// failure or a second quick restart during the recovery window.
    pub fn close_daemon(&self) -> std::io::Result<()> {
        let recovered = {
            let mut inner = self.inner.lock().unwrap();
            inner.closing = true;
            inner.recover_after.is_none_or(|at| Instant::now() >= at)
        };
        self.persist()?;
        if recovered && let Some(marker) = &self.active_marker {
            fs::remove_file(marker)?;
        }
        Ok(())
    }

    /// Load a previously persisted store, or start empty when absent.
    pub fn load_or_new(path: impl Into<PathBuf>) -> Arc<Self> {
        let path = path.into();
        let mut pool = Self::empty();
        if let Err(e) = pool.load_from(&path) {
            tracing::warn!(
                "fake-IP store load from {}: {e:#} — starting empty",
                path.display()
            );
        } else {
            let n = pool.inner.lock().map(|g| g.by_domain.len()).unwrap_or(0);
            if n > 0 {
                tracing::info!(
                    "fake-IP store loaded {} mapping(s) from {}",
                    n,
                    path.display()
                );
            }
        }
        let inner = pool.inner.clone();
        let store_path = path.clone();
        match CoalescingWriter::new(PERSIST_MIN_INTERVAL, move || {
            persist_snapshot(&inner, &store_path)
        }) {
            Ok(writer) => pool.writer = Some(writer),
            Err(error) => {
                pool.fallback_path = Some(Mutex::new(path));
                tracing::warn!(
                    "fake-IP background writer unavailable; flushing only on shutdown: {error}"
                );
            }
        }
        Arc::new(pool)
    }

    fn load_from(&self, path: &Path) -> std::io::Result<()> {
        let text = match fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        let mut inner = self.inner.lock().expect("fake-ip pool poisoned");
        // Monotonic deadlines cannot be serialized. Renew the stored
        // mappings for one full TTL, preserving their relative age.
        let valid_until = Instant::now() + LEASE;
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(rest) = line.strip_prefix("next=") {
                if let Ok(n) = rest.parse::<u32>() {
                    inner.next = n.clamp(FIRST_HOST_OFFSET, LAST_HOST_OFFSET);
                }
                continue;
            }
            let mut parts = line.split_whitespace();
            let (Some(ip_s), Some(domain)) = (parts.next(), parts.next()) else {
                continue;
            };
            let Ok(ip) = ip_s.parse::<Ipv4Addr>() else {
                continue;
            };
            if !(FAKE_IP_BASE + FIRST_HOST_OFFSET..=FAKE_IP_BASE + LAST_HOST_OFFSET)
                .contains(&u32::from(ip))
            {
                continue;
            }
            let domain = domain.to_ascii_lowercase();
            if inner.by_domain.len() >= MAX_ENTRIES {
                break;
            }
            if inner.by_domain.contains(&domain) || inner.by_ip.contains_key(&ip) {
                continue;
            }
            inner
                .by_domain
                .put(domain.clone(), Lease { ip, valid_until });
            inner.by_ip.insert(ip, domain);
        }
        Ok(())
    }

    /// Flush the domain↔IP map to disk. No-op when persistence is disabled.
    pub fn persist(&self) -> std::io::Result<()> {
        if let Some(writer) = &self.writer {
            return writer.flush();
        }
        if let Some(path) = &self.fallback_path {
            let path = path.lock().unwrap_or_else(|e| e.into_inner());
            persist_snapshot(&self.inner, &path)?;
        }
        Ok(())
    }

    /// Renew an existing lease or allocate a new token. Exhaustion is a
    /// temporary DNS failure and must never yield another domain's address.
    pub fn allocate(&self, domain: &str) -> Result<Ipv4Addr> {
        let domain = domain.to_ascii_lowercase();
        let (ip, added) = {
            let mut inner = self.inner.lock().expect("fake-ip pool poisoned");
            inner.allocate_at(domain, Instant::now())?
        };
        if added && let Some(writer) = &self.writer {
            writer.schedule();
        }
        Ok(ip)
    }

    /// Expired mappings remain useful until evicted. An interrupted
    /// checkpoint must not be trusted until clients have aged out old tokens.
    pub fn lookup(&self, ip: Ipv4Addr) -> Option<String> {
        let inner = self.inner.lock().expect("fake-ip pool poisoned");
        if inner.recover_after.is_some_and(|at| Instant::now() < at) {
            return None;
        }
        inner.by_ip.get(&ip).cloned()
    }

    /// Register a short-lived direct hint for callers without a DNS TTL.
    pub fn record_domestic(&self, ip: IpAddr, domain: &str) {
        self.record_real_answer(ip, Some(domain), Duration::from_secs(30));
    }

    /// A real address returned without a direct policy also conflicts with a
    /// prior direct observation. Fake addresses never enter this table.
    pub(super) fn record_real_answer(&self, ip: IpAddr, domain: Option<&str>, ttl: Duration) {
        let mut inner = self.inner.lock().expect("fake-ip pool poisoned");
        if ttl.is_zero() {
            // A client may immediately dial an uncachable answer. Never
            // attribute that flow to a different name already cached here.
            if let Some(hint) = inner.domestic.get_mut(&ip)
                && !domain
                    .zip(hint.domain.as_deref())
                    .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
            {
                hint.conflict_until = hint.conflict_until.max(hint.valid_until);
            }
            return;
        }
        let now = Instant::now();
        let until = now + ttl.min(Duration::from_secs(30));
        let hint = inner.domestic.get_or_insert_mut(ip, || DomesticHint {
            domain: None,
            valid_until: now,
            conflict_until: now,
        });
        match domain {
            Some(name)
                if hint
                    .domain
                    .as_ref()
                    .is_some_and(|d| d.eq_ignore_ascii_case(name)) =>
            {
                hint.valid_until = hint.valid_until.max(until);
            }
            Some(name) if until >= hint.valid_until => {
                hint.conflict_until = hint.conflict_until.max(hint.valid_until);
                hint.domain = Some(name.to_ascii_lowercase());
                hint.valid_until = until;
            }
            _ => hint.conflict_until = hint.conflict_until.max(until),
        }
    }

    /// Return a direct name only for an unambiguous, unexpired observation.
    pub fn lookup_domestic(&self, ip: IpAddr) -> Option<String> {
        self.lookup_domestic_at(ip, Instant::now())
    }

    fn lookup_domestic_at(&self, ip: IpAddr, now: Instant) -> Option<String> {
        let inner = self.inner.lock().expect("fake-ip pool poisoned");
        let hint = inner.domestic.peek(&ip)?;
        if now < hint.valid_until && now >= hint.conflict_until {
            hint.domain.clone()
        } else {
            None
        }
    }

    /// Number of live mappings (diagnostics/tests).
    #[cfg(test)]
    fn len(&self) -> usize {
        self.inner
            .lock()
            .expect("fake-ip pool poisoned")
            .by_domain
            .len()
    }
}

// Called only by the single background writer, or by the serialized fallback
// if the OS could not create that worker. The pool lock covers snapshotting,
// never formatting or disk I/O.
fn persist_snapshot(inner: &Mutex<Inner>, path: &Path) -> std::io::Result<()> {
    let (next, rows) = {
        let inner = inner.lock().expect("fake-ip pool poisoned");
        let rows: Vec<(Ipv4Addr, String)> = inner
            .by_domain
            .iter()
            .rev()
            .map(|(domain, lease)| (lease.ip, domain.clone()))
            .collect();
        (inner.next, rows)
    };
    let mut out = String::from("# sockrocket fake-ip store v1\n");
    out.push_str(&format!("next={next}\n"));
    for (ip, domain) in rows {
        out.push_str(&format!("{ip} {domain}\n"));
    }
    // The writer serializes snapshot and commit, including shutdown barriers.
    // The shared atomic writer uses a private unique temporary file.
    crate::config::storage::atomic_write_private(path, &out, false)
        .map_err(std::io::Error::other)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocate_is_stable_per_domain() {
        let pool = FakeIpPool::new();
        let a1 = pool.allocate("Example.COM").unwrap();
        let a2 = pool.allocate("example.com").unwrap();
        assert_eq!(a1, a2, "same domain (any case) must reuse one fake IP");
        assert!(is_fake_ip(a1));
    }

    #[test]
    fn distinct_domains_get_distinct_ips() {
        let pool = FakeIpPool::new();
        let a = pool.allocate("a.example.com").unwrap();
        let b = pool.allocate("b.example.com").unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn lookup_roundtrips() {
        let pool = FakeIpPool::new();
        let ip = pool.allocate("www.youtube.com").unwrap();
        assert_eq!(pool.lookup(ip).as_deref(), Some("www.youtube.com"));
    }

    #[test]
    fn lookup_rejects_non_fake_ips() {
        let pool = FakeIpPool::new();
        assert_eq!(pool.lookup(Ipv4Addr::new(8, 8, 8, 8)), None);
        assert_eq!(pool.lookup(Ipv4Addr::new(192, 168, 1, 1)), None);
    }

    #[test]
    fn range_check_boundaries() {
        assert!(is_fake_ip(Ipv4Addr::new(198, 18, 0, 2)));
        assert!(is_fake_ip(Ipv4Addr::new(198, 18, 255, 254)));
        assert!(!is_fake_ip(Ipv4Addr::new(198, 19, 0, 1)));
        assert!(!is_fake_ip(Ipv4Addr::new(198, 17, 255, 255)));
    }

    #[test]
    fn live_leases_survive_full_pool_wrap_and_dual_stack_renewal() {
        let pool = FakeIpPool::new();
        let first = pool.allocate("first.example.com").unwrap();
        let second = pool.allocate("second.example.com").unwrap();
        for i in 2..MAX_ENTRIES {
            pool.allocate(&format!("d{i}.example.com")).unwrap();
        }
        assert!(pool.allocate("overflow.example.com").is_err());
        assert!(pool.allocate_v6("overflow.example.com").is_err());
        assert_eq!(pool.len(), MAX_ENTRIES);
        assert_eq!(pool.lookup(first).as_deref(), Some("first.example.com"));

        // Expire the old generation without sleeping. A successful AAAA
        // answer must renew the shared A token and move it past old leases.
        {
            let mut inner = pool.inner.lock().unwrap();
            for (_, lease) in inner.by_domain.iter_mut() {
                lease.valid_until = Instant::now();
            }
            inner.next = LAST_HOST_OFFSET;
        }
        let v6 = pool.allocate_v6("FIRST.example.com").unwrap();
        assert_eq!(fake_ipv4(v6.into()), Some(first));
        let last = pool.allocate("last.example.com").unwrap();
        assert_eq!(u32::from(last), FAKE_IP_BASE + LAST_HOST_OFFSET);
        assert_eq!(pool.lookup(second), None);
        let wrapped = pool.allocate("wrapped.example.com").unwrap();
        assert_eq!(wrapped, second);
        assert_eq!(pool.lookup(first).as_deref(), Some("first.example.com"));
        assert_eq!(pool.lookup(wrapped).as_deref(), Some("wrapped.example.com"));
        assert_eq!(pool.len(), MAX_ENTRIES);
    }

    #[tokio::test]
    async fn exhausted_pool_returns_servfail_until_lease_expiry() {
        use crate::dns::{
            DnsConfig, DnsDomainRoute, DnsResolver, answer_raw_dns_query, build_dns_query,
        };
        use crate::router::MatchRule;
        let domain = "over.capacity.example.org";
        let mut config = DnsConfig {
            dual_stack_fakeip: true,
            domain_routes: vec![DnsDomainRoute {
                selector: MatchRule::Domain(domain.into()),
                preserve_identity: true,
            }]
            .into(),
            ..Default::default()
        };
        config.hosts.insert(
            domain.into(),
            vec!["192.0.2.1".parse().unwrap(), "2001:db8::1".parse().unwrap()],
        );
        let mut resolver = DnsResolver::with_config(config);
        let pool = FakeIpPool::new();
        resolver.set_fakeip(pool.clone());
        for i in 0..MAX_ENTRIES {
            pool.allocate(&format!("entry-{i}.test")).unwrap();
        }
        for qtype in [1, 28] {
            let query = build_dns_query(domain, qtype);
            let response = answer_raw_dns_query(&resolver, &query).await;
            assert_eq!(response[3] & 15, 2);
        }
        let mut inner = pool.inner.lock().unwrap();
        let expiry = inner.by_domain.peek_lru().unwrap().1.valid_until;
        assert!(
            inner
                .allocate_at(domain.into(), expiry - Duration::from_nanos(1))
                .is_err()
        );
        assert!(inner.allocate_at(domain.into(), expiry).is_ok());
    }

    #[test]
    fn daemon_crash_quarantines_stale_disk_mappings_but_clean_stop_does_not() {
        let dir = std::env::temp_dir().join(format!("fakeip-restart-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("fakeip.store");
        let pool = FakeIpPool::open_daemon(&path).unwrap();
        let ip = pool.allocate("client.example").unwrap();
        pool.close_daemon().unwrap();
        assert!(pool.allocate("late.example").is_err());
        drop(pool);
        let pool = FakeIpPool::open_daemon(&path).unwrap();
        assert_eq!(pool.lookup(ip).as_deref(), Some("client.example"));
        drop(pool); // no shutdown barrier: simulate a crashed process
        let pool = FakeIpPool::open_daemon(&path).unwrap();
        assert!(pool.lookup(ip).is_none());
        assert!(pool.allocate("client.example").is_err());
        pool.close_daemon().unwrap();
        drop(pool);
        let pool = FakeIpPool::open_daemon(&path).unwrap();
        assert!(
            pool.lookup(ip).is_none(),
            "restarting early must keep the guard"
        );
        pool.inner.lock().unwrap().recover_after = Some(Instant::now());
        assert_eq!(pool.allocate("client.example").unwrap(), ip);
        pool.close_daemon().unwrap();
        drop(pool);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn restored_tokens_renew_and_cursor_skips_existing_addresses() {
        let dir = std::env::temp_dir().join(format!("fakeip-load-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("fakeip.store");
        fs::write(
            &path,
            "next=2\n198.18.0.2 cached.example\n198.18.255.255 invalid.example\n",
        )
        .unwrap();
        let pool = FakeIpPool::load_or_new(&path);
        let cached = Ipv4Addr::new(198, 18, 0, 2);
        assert_eq!(pool.len(), 1);
        assert!(
            pool.inner
                .lock()
                .unwrap()
                .by_domain
                .peek_lru()
                .unwrap()
                .1
                .valid_until
                > Instant::now()
        );
        assert_ne!(pool.allocate("new.example").unwrap(), cached);
        assert_eq!(pool.lookup(cached).as_deref(), Some("cached.example"));
        drop(pool);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn domestic_record_roundtrips() {
        let pool = FakeIpPool::new();
        let ip = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 10));
        assert_eq!(pool.lookup_domestic(ip), None);
        pool.record_domestic(ip, "example.cn");
        assert_eq!(pool.lookup_domestic(ip).as_deref(), Some("example.cn"));
        assert_eq!(
            pool.lookup_domestic(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 11))),
            None
        );
        let v6 = IpAddr::V6("2001:db8::1".parse().unwrap());
        pool.record_domestic(v6, "example.cn");
        assert_eq!(pool.lookup_domestic(v6).as_deref(), Some("example.cn"));
    }

    #[test]
    fn domestic_hints_expire_and_a_shared_ip_has_no_domain() {
        let pool = FakeIpPool::new();
        let ip = "240e::10".parse().unwrap();
        pool.record_real_answer(ip, Some("zero.test"), Duration::ZERO);
        assert_eq!(pool.lookup_domestic(ip), None);
        pool.record_real_answer(ip, Some("a.test"), Duration::from_secs(30));
        pool.record_real_answer(ip, Some("b.test"), Duration::from_secs(1));
        assert_eq!(pool.lookup_domestic(ip), None);
        let now = Instant::now();
        assert_eq!(
            pool.lookup_domestic_at(ip, now + Duration::from_secs(2))
                .as_deref(),
            Some("a.test")
        );
        assert_eq!(
            pool.lookup_domestic_at(ip, now + Duration::from_secs(31)),
            None
        );
    }

    #[test]
    fn allocation_and_reverse_lookup_continue_while_disk_is_blocked() {
        let mut pool = FakeIpPool::new();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let blocked = std::sync::atomic::AtomicBool::new(false);
        Arc::get_mut(&mut pool).unwrap().writer = Some(
            CoalescingWriter::new(PERSIST_MIN_INTERVAL, move || {
                if !blocked.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    entered_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(3)).unwrap();
                }
                Ok(())
            })
            .unwrap(),
        );
        pool.allocate("first.example").unwrap();
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        for i in 0..1000 {
            let host = format!("d{i}.example");
            let ip = pool.allocate(&host).unwrap();
            assert_eq!(pool.lookup(ip).as_deref(), Some(host.as_str()));
        }
        release_tx.send(()).unwrap();
        pool.persist().unwrap();
    }

    #[test]
    fn last_pool_drop_flushes_mapping_and_allocation_cursor() {
        let dir = std::env::temp_dir().join(format!("sockrocket-fakeip-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("fakeip.store");
        let pool = FakeIpPool::load_or_new(&path);
        pool.allocate("first.example").unwrap();
        pool.persist().unwrap();
        let last = pool.allocate("last.example").unwrap();
        drop(pool);
        let restored = FakeIpPool::load_or_new(&path);
        assert_eq!(restored.lookup(last).as_deref(), Some("last.example"));
        assert_eq!(
            u32::from(restored.allocate("new.example").unwrap()),
            u32::from(last) + 1
        );
        drop(restored);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn persist_roundtrip_reuses_same_ip() {
        let dir = std::env::temp_dir().join(format!("sockrocket-fakeip-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("fakeip.store");
        let _ = fs::remove_file(&path);

        let pool = FakeIpPool::load_or_new(&path);
        let ip = pool.allocate("www.google.com").unwrap();
        pool.persist().unwrap();

        let pool2 = FakeIpPool::load_or_new(&path);
        assert_eq!(pool2.lookup(ip).as_deref(), Some("www.google.com"));
        assert_eq!(pool2.allocate("www.google.com").unwrap(), ip);

        let _ = fs::remove_file(&path);
        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn concurrent_saves_keep_a_complete_mapping() {
        let dir = std::env::temp_dir().join(format!("sockrocket-fakeip-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("fakeip.store");
        let pool = FakeIpPool::load_or_new(&path);
        let mappings: Vec<_> = (0..128)
            .map(|i| {
                let name = format!("d{i}.example.invalid");
                let ip = pool.allocate(&name).unwrap();
                (name, ip)
            })
            .collect();
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let saves: Vec<_> = (0..8)
            .map(|_| {
                let pool = pool.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    for _ in 0..4 {
                        pool.persist().unwrap();
                    }
                })
            })
            .collect();
        for save in saves {
            save.join().unwrap();
        }
        let restored = FakeIpPool::load_or_new(&path);
        for (name, ip) in mappings {
            assert_eq!(restored.lookup(ip).as_deref(), Some(name.as_str()));
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
