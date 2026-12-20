//! Durable ownership record for desktop system-proxy changes.
use std::path::Path;
use std::sync::Mutex;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::system_proxy::{self, SystemProxyConfig};

#[cfg(any(test, all(feature = "desktop-system-proxy", target_os = "linux")))]
pub(crate) mod linux;
pub(crate) mod macos;
#[cfg(target_os = "windows")]
pub(crate) mod windows;
#[cfg(all(feature = "desktop-system-proxy", target_os = "linux"))]
use linux as backend;
#[cfg(target_os = "windows")]
use windows as backend;

#[cfg(any(
    test,
    target_os = "windows",
    all(feature = "desktop-system-proxy", target_os = "linux")
))]
pub(crate) type Fields = std::collections::BTreeMap<String, Option<String>>;

/// The portable UI summary loses per-protocol hosts, disabled settings and PAC.
/// Keep the exact settings we touch in the same private, atomic ownership record.
#[cfg(any(
    test,
    target_os = "windows",
    all(feature = "desktop-system-proxy", target_os = "linux")
))]
#[derive(Serialize, Deserialize)]
struct DesktopSnapshot {
    platform: String,
    before: Fields,
    applied: Fields,
}

#[cfg(any(
    test,
    target_os = "windows",
    all(feature = "desktop-system-proxy", target_os = "linux")
))]
impl DesktopSnapshot {
    fn restoration(&self, current: &Fields) -> Result<Fields> {
        anyhow::ensure!(
            self.platform == std::env::consts::OS
                && self.before.keys().eq(current.keys())
                && self.applied.keys().eq(current.keys()),
            "Incompatible system proxy recovery record"
        );
        // A failed write can leave a mix of original and applied values.
        // Restore only fields still owned. Keep host/port pairs together if
        // another app edited one component, and leave its mode switch alone.
        let mut restored = current.clone();
        let external = |key: &str| {
            current.get(key) != self.applied.get(key) && current.get(key) != self.before.get(key)
        };
        let external_endpoint = current
            .keys()
            .any(|key| !matches!(key.as_str(), "ignore-hosts" | "ProxyOverride") && external(key));
        for (key, value) in &self.before {
            let changed = match key.as_str() {
                "http.host" | "http.port" | "http.use-authentication" => {
                    external("http.host")
                        || external("http.port")
                        || external("http.use-authentication")
                }
                "https.host" | "https.port" => external("https.host") || external("https.port"),
                "mode" | "ProxyEnable" => external_endpoint,
                "AutoConfigURL" => external("ProxyServer") || external("AutoConfigURL"),
                _ => external(key),
            };
            if !changed && current[key] == self.applied[key] {
                restored.insert(key.clone(), value.clone());
            }
        }
        Ok(restored)
    }
}

static TRANSACTION: Mutex<()> = Mutex::new(());

#[derive(Serialize, Deserialize)]
struct Journal {
    owner_pid: u32,
    previous: SystemProxyConfig,
    applied: SystemProxyConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    macos: Option<macos::Snapshot>,
    #[cfg(any(
        test,
        target_os = "windows",
        all(feature = "desktop-system-proxy", target_os = "linux")
    ))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    desktop: Option<DesktopSnapshot>,
}

fn read(path: &Path) -> Result<Option<Journal>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(serde_yaml::from_str(&text)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn same_proxy(a: &SystemProxyConfig, b: &SystemProxyConfig) -> bool {
    let bypass = |text: &str| {
        let mut entries: Vec<_> = text
            .split([',', ';'])
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(str::to_lowercase)
            .collect();
        entries.sort();
        entries
    };
    a.enabled == b.enabled
        && (!a.enabled
            || (a.host.eq_ignore_ascii_case(&b.host)
                && a.port == b.port
                && bypass(&a.bypass) == bypass(&b.bypass)))
}

/// Write recovery state before changing OS settings. A failed write prevents
/// taking ownership, rather than leaving an unrecorded proxy behind.
pub fn enable(path: &Path, host: &str, port: u16) -> Result<()> {
    let _lock = TRANSACTION
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let _process_lock = journal_lock(path)?;
    let host = system_proxy::proxy_host(host, port)?;
    let host = host.as_str();
    #[cfg(target_os = "macos")]
    {
        macos::enable(path, host, port)
    }
    #[cfg(any(
        target_os = "windows",
        all(feature = "desktop-system-proxy", target_os = "linux")
    ))]
    {
        let applied = SystemProxyConfig {
            enabled: true,
            host: host.into(),
            port,
            bypass: system_proxy::PLATFORM_BYPASS.into(),
        };
        let old = read(path)?;
        if let Some(old) = &old {
            anyhow::ensure!(
                old.owner_pid == std::process::id() && old.desktop.is_some(),
                "An existing system proxy must be restored before taking ownership"
            );
        }
        let current = backend::capture()?;
        let before = match old.as_ref().and_then(|record| record.desktop.as_ref()) {
            Some(snapshot) => snapshot.restoration(&current)?,
            None => current.clone(),
        };
        let desired = backend::desired(&applied);
        let journal = Journal {
            owner_pid: std::process::id(),
            previous: old
                .map(|j| j.previous)
                .unwrap_or_else(SystemProxyConfig::disabled),
            applied,
            macos: None,
            desktop: Some(DesktopSnapshot {
                platform: std::env::consts::OS.into(),
                before,
                applied: desired.clone(),
            }),
        };
        crate::config::storage::atomic_write_private(
            path,
            &serde_yaml::to_string(&journal)?,
            false,
        )?;
        write_verified(&current, &desired)
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "windows",
        all(feature = "desktop-system-proxy", target_os = "linux")
    )))]
    {
        let current = system_proxy::get_system_proxy()?;
        let previous = match read(path)? {
            Some(journal) if same_proxy(&current, &journal.applied) => {
                anyhow::ensure!(
                    journal.owner_pid == std::process::id(),
                    "System proxy is managed by another running instance"
                );
                journal.previous
            }
            _ => current,
        };
        let journal = Journal {
            macos: None,
            #[cfg(test)]
            desktop: None,
            owner_pid: std::process::id(),
            previous,
            applied: SystemProxyConfig {
                enabled: true,
                host: host.into(),
                port,
                bypass: system_proxy::PLATFORM_BYPASS.into(),
            },
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        crate::config::storage::atomic_write_private(
            path,
            &serde_yaml::to_string(&journal)?,
            false,
        )?;
        // Keep the journal even on OS failure: a platform backend may have applied
        // only part of its changes, and the next recovery must retain evidence.
        system_proxy::set_system_proxy(host, port)?;
        anyhow::ensure!(
            same_proxy(&system_proxy::get_system_proxy()?, &journal.applied),
            "System proxy change was not confirmed; recovery record retained"
        );
        Ok(())
    }
}

#[cfg(any(
    target_os = "windows",
    all(feature = "desktop-system-proxy", target_os = "linux")
))]
pub(crate) fn write_verified(current: &Fields, desired: &Fields) -> Result<()> {
    backend::write(current, desired)?;
    anyhow::ensure!(
        backend::capture()? == *desired,
        "System proxy change could not be confirmed"
    );
    Ok(())
}

/// Restore only while the observed settings still match our recorded values.
/// A user/other application change takes precedence over our old snapshot.
pub fn restore(path: &Path) -> Result<()> {
    restore_owned(path, Some(std::process::id()))
}

fn restore_owned(path: &Path, expected_owner: Option<u32>) -> Result<()> {
    let _lock = TRANSACTION
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let _process_lock = journal_lock(path)?;
    let Some(journal) = read(path)? else {
        return Ok(());
    };
    if expected_owner.is_some_and(|owner| journal.owner_pid != owner) {
        return Ok(());
    }
    if expected_owner.is_none() && listener_alive(&journal) {
        return Ok(());
    }
    if journal.macos.is_some() {
        #[cfg(target_os = "macos")]
        {
            return macos::restore(path, &journal);
        }
        #[cfg(not(target_os = "macos"))]
        {
            anyhow::bail!("Recovery journal belongs to a different platform");
        }
    }
    #[cfg(any(
        target_os = "windows",
        all(feature = "desktop-system-proxy", target_os = "linux")
    ))]
    if let Some(snapshot) = &journal.desktop {
        let current = backend::capture()?;
        write_verified(&current, &snapshot.restoration(&current)?)?;
        std::fs::remove_file(path)?;
        if let Err(error) = system_proxy::flush_system_dns_cache() {
            tracing::warn!("DNS invalidation after proxy restoration failed: {error}");
        }
        return Ok(());
    }
    // Journals from versions before per-field recovery.
    let current = system_proxy::get_system_proxy()?;
    restore_record(path, &current, journal, |previous| {
        if previous.enabled {
            system_proxy::set_system_proxy_with_bypass(
                &previous.host,
                previous.port,
                &previous.bypass,
            )?;
            if let Err(error) = system_proxy::flush_system_dns_cache() {
                tracing::warn!("DNS invalidation after proxy restoration failed: {error}");
            }
        } else {
            system_proxy::clear_system_proxy()?;
        }
        anyhow::ensure!(
            same_proxy(&system_proxy::get_system_proxy()?, previous),
            "System proxy restoration was not confirmed; recovery record retained"
        );
        Ok(())
    })
}

fn restore_record(
    path: &Path,
    current: &SystemProxyConfig,
    journal: Journal,
    apply: impl FnOnce(&SystemProxyConfig) -> Result<()>,
) -> Result<()> {
    if same_proxy(current, &journal.applied) {
        apply(&journal.previous)?;
    }
    std::fs::remove_file(path)?;
    Ok(())
}

/// Startup recovery must not interfere with a proxy that is still listening
/// (for example another running instance).
pub fn recover_if_stale(path: &Path) -> Result<()> {
    restore_owned(path, None)
}

/// Called only after the independent guardian observes its owner's pipe close.
pub(crate) fn restore_after_exit(path: &Path, owner: u32) -> Result<()> {
    restore_owned(path, Some(owner))
}

fn listener_alive(journal: &Journal) -> bool {
    let host = journal.applied.host.as_str();
    let ip = if host.eq_ignore_ascii_case("localhost") {
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
    } else if let Ok(ip) = host.parse::<std::net::IpAddr>()
        && ip.is_loopback()
    {
        ip
    } else {
        // Never probe arbitrary network destinations from a recovery file.
        return true;
    };
    std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::new(ip, journal.applied.port),
        std::time::Duration::from_millis(150),
    )
    .is_ok()
}

pub(crate) fn journal_lock(path: &Path) -> Result<std::fs::File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path.with_extension("lock"))?;
    anyhow::ensure!(
        file.metadata()?.is_file(),
        "Recovery lock is not a regular file"
    );
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let metadata = file.metadata()?;
        anyhow::ensure!(
            metadata.nlink() == 1,
            "Recovery lock has unexpected hard links"
        );
        if let Some(parent) = path.parent() {
            let owner = std::fs::metadata(parent)?;
            if metadata.uid() != owner.uid() && unsafe { libc::geteuid() } == 0 {
                // Use the open descriptor, not a pathname an unprivileged
                // process could replace between validation and ownership repair.
                let result = unsafe { libc::fchown(file.as_raw_fd(), owner.uid(), owner.gid()) };
                if result != 0 {
                    return Err(std::io::Error::last_os_error().into());
                }
            }
        }
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(25))
            }
            Err(error) => return Err(anyhow::anyhow!("Proxy recovery lock unavailable: {error}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn proxy(port: u16) -> SystemProxyConfig {
        SystemProxyConfig {
            enabled: true,
            host: "127.0.0.1".into(),
            port,
            bypass: "localhost,127.0.0.1".into(),
        }
    }
    fn fixture() -> (std::path::PathBuf, Journal) {
        let dir = std::env::temp_dir().join(format!("sockrocket-owner-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("owner.yaml");
        let journal = Journal {
            macos: None,
            desktop: None,
            owner_pid: std::process::id(),
            previous: proxy(8080),
            applied: proxy(1088),
        };
        crate::config::storage::atomic_write_private(
            &path,
            &serde_yaml::to_string(&journal).unwrap(),
            false,
        )
        .unwrap();
        (path, journal)
    }
    #[test]
    fn partial_writes_restore_pac_missing_values_and_protocol_lists() {
        let before = Fields::from([
            ("ProxyServer".into(), Some("http=a:80;https=b:81".into())),
            ("ProxyOverride".into(), None),
            ("ProxyEnable".into(), Some("0".into())),
            ("AutoConfigURL".into(), Some("file:///config.pac".into())),
        ]);
        let applied = Fields::from([
            ("ProxyServer".into(), Some("[::1]:1087".into())),
            ("ProxyOverride".into(), Some("<local>".into())),
            ("ProxyEnable".into(), Some("1".into())),
            ("AutoConfigURL".into(), None),
        ]);
        let snapshot = DesktopSnapshot {
            platform: std::env::consts::OS.into(),
            before: before.clone(),
            applied: applied.clone(),
        };
        let encoded = serde_yaml::to_string(&snapshot).unwrap();
        let snapshot: DesktopSnapshot = serde_yaml::from_str(&encoded).unwrap();
        for mask in 0..16 {
            let mut current = before.clone();
            for (index, (key, value)) in applied.iter().enumerate() {
                if mask & (1 << index) != 0 {
                    current.insert(key.clone(), value.clone());
                }
            }
            assert_eq!(snapshot.restoration(&current).unwrap(), before);
        }
        let mut external = applied;
        external.insert("ProxyServer".into(), Some("external:8080".into()));
        let restored = snapshot.restoration(&external).unwrap();
        assert_eq!(restored["ProxyEnable"], external["ProxyEnable"]);
        assert_eq!(restored["ProxyServer"], external["ProxyServer"]);
        assert_eq!(restored["AutoConfigURL"], None);
        assert!(snapshot.restoration(&Fields::new()).is_err());
    }

    #[test]
    fn linux_manual_endpoints_restore_independently_and_keep_external_changes() {
        let applied = linux::desired(&proxy(1087));
        let mut before = linux::desired(&proxy(8888));
        before.insert("mode".into(), Some("'auto'".into()));
        before.insert("socks.host".into(), Some("'internal'".into()));
        before.insert("http.use-authentication".into(), Some("true".into()));
        let snapshot = DesktopSnapshot {
            platform: std::env::consts::OS.into(),
            before: before.clone(),
            applied: applied.clone(),
        };
        assert_eq!(snapshot.restoration(&applied).unwrap(), before);
        let mut current = applied;
        current.insert("http.host".into(), Some("'custom'".into()));
        current.insert("ignore-hosts".into(), Some("['corp.invalid']".into()));
        let restored = snapshot.restoration(&current).unwrap();
        for key in [
            "http.host",
            "http.port",
            "http.use-authentication",
            "ignore-hosts",
            "mode",
        ] {
            assert_eq!(restored[key], current[key]);
        }
        for key in ["https.host", "https.port", "socks.host"] {
            assert_eq!(restored[key], before[key]);
        }
    }

    #[test]
    fn restores_prior_proxy_and_removes_record_only_after_success() {
        let (path, journal) = fixture();
        restore_record(&path, &proxy(1088), journal, |prior| {
            assert_eq!(prior.port, 8080);
            Ok(())
        })
        .unwrap();
        assert!(!path.exists());
        std::fs::remove_dir(path.parent().unwrap()).unwrap();
    }
    #[test]
    fn external_proxy_change_is_preserved() {
        let (path, journal) = fixture();
        restore_record(&path, &proxy(9090), journal, |_| {
            panic!("must not overwrite external settings")
        })
        .unwrap();
        std::fs::remove_dir(path.parent().unwrap()).unwrap();
    }
    #[test]
    fn exiting_instance_preserves_another_instances_record() {
        let (path, mut journal) = fixture();
        journal.owner_pid = u32::MAX;
        crate::config::storage::atomic_write_private(
            &path,
            &serde_yaml::to_string(&journal).unwrap(),
            false,
        )
        .unwrap();
        // Must return before touching OS proxy settings.
        restore(&path).unwrap();
        assert!(path.exists());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn failed_restore_keeps_private_record_for_retry() {
        let (path, journal) = fixture();
        assert!(
            restore_record(&path, &proxy(1088), journal, |_| anyhow::bail!(
                "OS rejected change"
            ))
            .is_err()
        );
        assert_eq!(read(&path).unwrap().unwrap().previous.port, 8080);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o077,
                0
            );
        }
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn recovery_lock_refuses_symbolic_and_hard_links() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = std::env::temp_dir().join(format!("sockrocket-lock-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("unrelated");
        std::fs::write(&target, b"unchanged").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
        let journal = dir.join("proxy.yaml");
        let lock = journal.with_extension("lock");
        symlink(&target, &lock).unwrap();
        assert!(journal_lock(&journal).is_err());
        std::fs::remove_file(&lock).unwrap();
        std::fs::hard_link(&target, &lock).unwrap();
        assert!(journal_lock(&journal).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"unchanged");
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o640
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn recovery_lock_is_private_and_owned_by_config_directory_user() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = std::env::temp_dir().join(format!("sockrocket-lock-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let lock = journal_lock(&dir.join("proxy.yaml")).unwrap();
        let meta = lock.metadata().unwrap();
        assert_eq!(meta.uid(), std::fs::metadata(&dir).unwrap().uid());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        drop(lock);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
