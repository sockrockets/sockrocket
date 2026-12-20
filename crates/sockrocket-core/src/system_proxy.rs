#[cfg(all(target_os = "linux", feature = "desktop-system-proxy"))]
use crate::managed_proxy::linux as backend;
#[cfg(target_os = "windows")]
use crate::managed_proxy::windows as backend;
#[cfg(any(
    target_os = "macos",
    all(target_os = "linux", not(feature = "desktop-system-proxy"))
))]
use anyhow::Context;
use anyhow::{Result, bail};

pub const DEFAULT_BYPASS: &str = "localhost,127.0.0.1,::1";

/// Platform-appropriate bypass list for system proxy settings.
/// Windows uses semicolons and `<local>` keyword.
#[cfg(target_os = "windows")]
pub const PLATFORM_BYPASS: &str = "localhost;127.0.0.1;::1;<local>";
#[cfg(not(target_os = "windows"))]
pub const PLATFORM_BYPASS: &str = "localhost,127.0.0.1,::1";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SystemProxyConfig {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
    pub bypass: String,
}

impl SystemProxyConfig {
    pub(crate) fn disabled() -> Self {
        Self {
            enabled: false,
            host: String::new(),
            port: 0,
            bypass: String::new(),
        }
    }
}

impl From<sysproxy::Sysproxy> for SystemProxyConfig {
    fn from(value: sysproxy::Sysproxy) -> Self {
        Self {
            enabled: value.enable,
            host: value.host,
            port: value.port,
            bypass: value.bypass,
        }
    }
}

pub fn system_proxy_supported() -> bool {
    sysproxy::Sysproxy::is_support()
}

pub fn get_system_proxy() -> Result<SystemProxyConfig> {
    ensure_supported()?;
    #[cfg(target_os = "windows")]
    {
        windows::get_system_proxy_tolerant()
    }
    #[cfg(target_os = "macos")]
    {
        crate::managed_proxy::macos::current()
    }
    #[cfg(all(target_os = "linux", feature = "desktop-system-proxy"))]
    {
        backend::get_system_proxy()
    }
    #[cfg(all(target_os = "linux", not(feature = "desktop-system-proxy")))]
    {
        // Keep the non-desktop build's historical behavior on headless hosts.
        match sysproxy::Sysproxy::get_system_proxy() {
            Ok(proxy) => Ok(proxy.into()),
            Err(sysproxy::Error::ParseStr) => Ok(SystemProxyConfig::disabled()),
            Err(sysproxy::Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                Ok(SystemProxyConfig::disabled())
            }
            Err(e) => Err(e.into()),
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        Ok(SystemProxyConfig::disabled())
    }
}

/// Use a connectable loopback address in the listener's own address family.
/// Only WinINet combines host and port and thus needs brackets on output.
pub(crate) fn proxy_host(host: &str, port: u16) -> Result<String> {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    let host = host.trim();
    anyhow::ensure!(port != 0 && !host.is_empty(), "Invalid proxy endpoint");
    if let Some(inner) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        anyhow::ensure!(inner.parse::<Ipv6Addr>().is_ok(), "Invalid bracketed host");
        return proxy_host(inner, port);
    }
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) if ip.is_unspecified() => Ok(Ipv4Addr::LOCALHOST.to_string()),
        Ok(IpAddr::V6(ip)) if ip.is_unspecified() => Ok(Ipv6Addr::LOCALHOST.to_string()),
        Ok(ip) => Ok(ip.to_string()),
        Err(_)
            if host
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_')) =>
        {
            Ok(host.into())
        }
        Err(_) => bail!("Invalid system proxy host"),
    }
}

pub fn set_system_proxy(host: &str, port: u16) -> Result<()> {
    set_system_proxy_with_bypass(host, port, PLATFORM_BYPASS)
}

pub fn set_system_proxy_with_bypass(host: &str, port: u16, bypass: &str) -> Result<()> {
    ensure_supported()?;
    let host = proxy_host(host, port)?;
    #[cfg(any(
        target_os = "windows",
        all(target_os = "linux", feature = "desktop-system-proxy")
    ))]
    {
        let desired = backend::desired(&SystemProxyConfig {
            enabled: true,
            host,
            port,
            bypass: bypass.into(),
        });
        crate::managed_proxy::write_verified(&backend::capture()?, &desired)
    }
    #[cfg(any(
        target_os = "macos",
        all(target_os = "linux", not(feature = "desktop-system-proxy"))
    ))]
    {
        sysproxy::Sysproxy {
            enable: true,
            host,
            port,
            bypass: bypass.into(),
        }
        .set_system_proxy()
        .context("failed to set system proxy")
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = (host, bypass);
        bail!("system proxy is not supported on this platform")
    }
}

pub fn clear_system_proxy() -> Result<()> {
    ensure_supported()?;
    #[cfg(any(
        target_os = "windows",
        all(target_os = "linux", feature = "desktop-system-proxy")
    ))]
    {
        // Disable manual mode without erasing the user's saved server, PAC
        // or exclusions, even if no managed journal exists.
        let current = backend::capture()?;
        let mut desired = current.clone();
        #[cfg(target_os = "windows")]
        desired.insert(
            "ProxyEnable".into(),
            backend::desired(&SystemProxyConfig::disabled())["ProxyEnable"].clone(),
        );
        #[cfg(target_os = "linux")]
        if current["mode"].as_deref() == Some("'manual'") {
            desired.insert("mode".into(), Some("'none'".into()));
        }
        crate::managed_proxy::write_verified(&current, &desired)?;
    }
    #[cfg(any(
        target_os = "macos",
        all(target_os = "linux", not(feature = "desktop-system-proxy"))
    ))]
    sysproxy::Sysproxy::default()
        .set_system_proxy()
        .context("failed to clear system proxy")?;
    if let Err(error) = flush_system_dns_cache() {
        tracing::warn!("DNS cache invalidation after clearing system proxy failed: {error}");
    }
    Ok(())
}

/// Invalidate OS answers after restoring physical routing. Commands are bounded
/// so an unresponsive resolver service cannot hang application shutdown.
pub fn flush_system_dns_cache() -> Result<()> {
    #[cfg(target_os = "macos")]
    let commands: &[(&str, &[&str])] = &[
        ("/usr/bin/dscacheutil", &["-flushcache"]),
        ("/usr/bin/killall", &["-HUP", "mDNSResponder"]),
    ];
    #[cfg(target_os = "windows")]
    let commands: &[(&str, &[&str])] = &[("ipconfig", &["/flushdns"])];
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let commands: &[(&str, &[&str])] = &[];
    let mut failures = Vec::new();
    for (program, args) in commands {
        let result = (|| -> Result<()> {
            let mut child = std::process::Command::new(program)
                .args(*args)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()?;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                if let Some(status) = child.try_wait()? {
                    anyhow::ensure!(status.success(), "resolver cache command failed: {program}");
                    return Ok(());
                }
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    bail!("resolver cache command timed out: {program}");
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        })();
        if let Err(error) = result {
            failures.push(error.to_string());
        }
    }
    anyhow::ensure!(failures.is_empty(), "{}", failures.join("; "));
    Ok(())
}

fn ensure_supported() -> Result<()> {
    if system_proxy_supported() {
        Ok(())
    } else {
        bail!("system proxy is not supported on this platform")
    }
}

/// Tolerant WinINet registry reading for the desktop status display.
///
/// The sysproxy crate (0.3.0) parses `ProxyServer` with
/// `SocketAddr::from_str`, which rejects every format except a bare
/// `IP:port` literal and reports "failed to parse string". Windows itself
/// and other proxy clients routinely store per-protocol or hostname values,
/// so we read and parse the registry directly instead.
#[cfg(target_os = "windows")]
pub(crate) mod windows {
    use super::SystemProxyConfig;
    use anyhow::{Context, Result};
    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ};

    const SUB_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Internet Settings";

    pub fn get_system_proxy_tolerant() -> Result<SystemProxyConfig> {
        let key = RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags(SUB_KEY, KEY_READ)
            .context("failed to open Internet Settings registry key")?;

        fn read<T: winreg::types::FromRegValue + Default>(key: &RegKey, name: &str) -> Result<T> {
            match key.get_value(name) {
                Ok(value) => Ok(value),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
                Err(e) => Err(e).with_context(|| format!("Cannot read {name}")),
            }
        }
        let enabled = read::<u32>(&key, "ProxyEnable")? == 1;
        let server: String = read(&key, "ProxyServer")?;
        let bypass: String = read(&key, "ProxyOverride")?;

        let (host, port) = parse_proxy_server(&server).unwrap_or_default();
        if enabled && host.is_empty() {
            anyhow::bail!("The Windows manual proxy is enabled but has no readable endpoint");
        }
        Ok(SystemProxyConfig {
            enabled,
            host,
            port,
            bypass,
        })
    }

    /// Parse a Windows `ProxyServer` value into (host, port).
    ///
    /// Accepted forms:
    /// - `"host:port"` (IP literal or hostname, IPv6 in brackets)
    /// - per-protocol `"http=host:port;https=host:port;..."` — the https
    ///   entry is preferred, then http, then the first entry
    fn parse_proxy_server(server: &str) -> Option<(String, u16)> {
        let server = server.trim();
        if server.is_empty() {
            return None;
        }

        if server.contains('=') {
            let entry = |scheme: &str| {
                server.split(';').find_map(|part| {
                    let (key, value) = part.split_once('=')?;
                    key.trim()
                        .eq_ignore_ascii_case(scheme)
                        .then(|| value.trim())
                })
            };
            let value = entry("https").or_else(|| entry("http")).or_else(|| {
                server
                    .split(';')
                    .find_map(|part| part.split_once('=').map(|(_, value)| value.trim()))
            })?;
            return parse_host_port(value);
        }

        parse_host_port(server)
    }

    fn parse_host_port(value: &str) -> Option<(String, u16)> {
        let (host, port) = value.rsplit_once(':')?;
        let host = host.trim().trim_matches(|c| c == '[' || c == ']');
        let port: u16 = port.trim().parse().ok()?;
        if host.is_empty() {
            return None;
        }
        Some((host.to_string(), port))
    }

    /// Bracket an IPv6 proxy host so the `host:port` ProxyServer value stays
    /// parsable; IPv4 literals and hostnames pass through unchanged.
    pub fn bracket_ipv6_host(host: &str) -> std::borrow::Cow<'_, str> {
        if host.parse::<std::net::Ipv6Addr>().is_ok() {
            std::borrow::Cow::from(format!("[{}]", host))
        } else {
            std::borrow::Cow::from(host)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn parses_plain_ip_host_port() {
            assert_eq!(
                parse_proxy_server("127.0.0.1:7890"),
                Some(("127.0.0.1".to_string(), 7890))
            );
        }

        #[test]
        fn parses_hostname_host_port() {
            assert_eq!(
                parse_proxy_server("localhost:8080"),
                Some(("localhost".to_string(), 8080))
            );
        }

        #[test]
        fn parses_bracketed_ipv6() {
            assert_eq!(
                parse_proxy_server("[::1]:8080"),
                Some(("::1".to_string(), 8080))
            );
        }

        #[test]
        fn parses_per_protocol_and_prefers_https() {
            assert_eq!(
                parse_proxy_server("http=127.0.0.1:8888;https=127.0.0.1:8889;socks=127.0.0.1:1080"),
                Some(("127.0.0.1".to_string(), 8889))
            );
        }

        #[test]
        fn brackets_ipv6_host_only() {
            assert_eq!(bracket_ipv6_host("::1"), "[::1]");
            assert_eq!(bracket_ipv6_host("2001:db8::1"), "[2001:db8::1]");
            assert_eq!(bracket_ipv6_host("127.0.0.1"), "127.0.0.1");
            assert_eq!(bracket_ipv6_host("localhost"), "localhost");
        }

        #[test]
        fn rejects_empty_and_garbage() {
            assert_eq!(parse_proxy_server(""), None);
            assert_eq!(parse_proxy_server(":0"), None);
            assert_eq!(parse_proxy_server("no-port"), None);
            assert_eq!(parse_proxy_server("host:abc"), None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_hosts_respect_address_families_and_reject_server_lists() {
        assert_eq!(proxy_host(" 0.0.0.0 ", 1087).unwrap(), "127.0.0.1");
        assert_eq!(proxy_host("::", 1087).unwrap(), "::1");
        assert_eq!(proxy_host("[::1]", 1087).unwrap(), "::1");
        assert_eq!(proxy_host("[2001:db8::9]", 1087).unwrap(), "2001:db8::9");
        assert_eq!(proxy_host("localhost", 1087).unwrap(), "localhost");
        assert!(proxy_host("http=example;https=example", 1087).is_err());
        assert!(proxy_host("127.0.0.1", 0).is_err());
    }

    #[test]
    fn default_bypass_has_local_targets() {
        assert!(DEFAULT_BYPASS.contains("localhost"));
        assert!(DEFAULT_BYPASS.contains("127.0.0.1"));
        assert!(DEFAULT_BYPASS.contains("::1"));
    }

    #[test]
    fn sysproxy_conversion_preserves_fields() {
        let raw = sysproxy::Sysproxy {
            enable: true,
            host: "127.0.0.1".into(),
            port: 1080,
            bypass: "localhost".into(),
        };

        let proxy: SystemProxyConfig = raw.into();
        assert!(proxy.enabled);
        assert_eq!(proxy.host, "127.0.0.1");
        assert_eq!(proxy.port, 1080);
        assert_eq!(proxy.bypass, "localhost");
    }
}
