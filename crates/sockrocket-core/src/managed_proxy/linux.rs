//! GNOME desktop session proxy. Keep GVariant values as returned by gsettings
//! so even disabled endpoints, PAC mode and bypass lists survive disconnect.
use super::Fields;
use crate::system_proxy::SystemProxyConfig;
use anyhow::{Context, Result};

const KEYS: &[&str] = &[
    "http.use-authentication",
    "http.host",
    "http.port",
    "https.host",
    "https.port",
    "socks.host",
    "ftp.host",
    "ignore-hosts",
    "mode",
];

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

pub(crate) fn desired(config: &SystemProxyConfig) -> Fields {
    let bypass = config
        .bypass
        .split([',', ';'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(quote)
        .collect::<Vec<_>>()
        .join(", ");
    // A manual HTTP listener cannot accept SOCKS or FTP. Do not use saved
    // proxy credentials with the local endpoint, or change the credentials.
    [
        ("http.use-authentication", "false".into()),
        ("http.host", quote(&config.host)),
        ("http.port", config.port.to_string()),
        ("https.host", quote(&config.host)),
        ("https.port", config.port.to_string()),
        ("socks.host", "''".into()),
        ("ftp.host", "''".into()),
        (
            "ignore-hosts",
            if bypass.is_empty() {
                "@as []".into()
            } else {
                format!("[{bypass}]")
            },
        ),
        ("mode", "'manual'".into()),
    ]
    .into_iter()
    .map(|(key, value)| (key.into(), Some(value)))
    .collect()
}

pub(crate) fn summary(fields: &Fields) -> Result<SystemProxyConfig> {
    let get = |key: &str| {
        fields
            .get(key)
            .and_then(Option::as_deref)
            .context("Incomplete desktop proxy settings")
    };
    match get("mode")? {
        "'manual'" => {}
        "'auto'" | "'none'" => return Ok(SystemProxyConfig::disabled()),
        _ => anyhow::bail!("Unknown GSettings proxy mode"),
    }
    let bypass = get("ignore-hosts")?
        .trim_start_matches("@as ")
        .trim_matches(['[', ']'])
        .split(',')
        .map(|part| part.trim().trim_matches(['\'', '"']))
        .collect::<Vec<_>>()
        .join(",");
    for proto in ["https", "http", "socks", "ftp"] {
        let host = get(&format!("{proto}.host"))?.trim_matches(['\'', '"']);
        if host.is_empty() {
            continue;
        }
        let port = get(&format!("{proto}.port"))?
            .parse()
            .context("Invalid GSettings proxy port")?;
        return Ok(SystemProxyConfig {
            enabled: true,
            host: host.into(),
            port,
            bypass,
        });
    }
    Ok(SystemProxyConfig::disabled())
}

#[cfg(all(feature = "desktop-system-proxy", target_os = "linux"))]
fn gsettings(key: &str, value: Option<&str>) -> Result<String> {
    use std::{
        process::{Command, Stdio},
        time::{Duration, Instant},
    };
    let (schema, key) = match key.split_once('.') {
        Some((proto, key)) => (format!("org.gnome.system.proxy.{proto}"), key),
        None => ("org.gnome.system.proxy".to_owned(), key),
    };
    // Avoid leaking values in error messages. gsettings can also report
    // success after a session bus failure, so callers verify by reading back.
    let mut child = Command::new("gsettings")
        .args([if value.is_some() { "set" } else { "get" }, &schema, key])
        .args(value)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("GNOME system proxy requires gsettings in a desktop session")?;
    let deadline = Instant::now() + Duration::from_secs(2);
    while child.try_wait()?.is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("Timed out accessing GNOME system proxy");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let output = child.wait_with_output()?;
    anyhow::ensure!(
        output.status.success(),
        "Cannot access {schema}.{key} in this desktop session"
    );
    let text = String::from_utf8(output.stdout)?;
    anyhow::ensure!(
        value.is_some() || !text.trim().is_empty(),
        "Missing {schema}.{key} value"
    );
    Ok(text.trim().to_owned())
}

#[cfg(all(feature = "desktop-system-proxy", target_os = "linux"))]
pub(crate) fn capture() -> Result<Fields> {
    KEYS.iter()
        .map(|key| Ok(((*key).into(), Some(gsettings(key, None)?))))
        .collect()
}

#[cfg(all(feature = "desktop-system-proxy", target_os = "linux"))]
pub(crate) fn get_system_proxy() -> Result<SystemProxyConfig> {
    let mut fields = capture()?;
    for proto in ["socks", "ftp"] {
        let key = format!("{proto}.port");
        fields.insert(key.clone(), Some(gsettings(&key, None)?));
    }
    summary(&fields)
}

#[cfg(all(feature = "desktop-system-proxy", target_os = "linux"))]
pub(crate) fn write(current: &Fields, target: &Fields) -> Result<()> {
    // Switch modes last when enabling the proxy, first when leaving manual
    // mode, before restoring any dormant credentials or endpoints.
    let mut keys = KEYS.to_vec();
    // Never send the previous user's credentials to a temporary endpoint.
    keys.sort_by_key(|key| match *key {
        "mode" if target["mode"].as_deref() != Some("'manual'") => 0,
        "http.use-authentication" if target[*key].as_deref() == Some("false") => 1,
        "http.use-authentication" => 3,
        "mode" => 4,
        _ => 2,
    });
    for key in keys {
        if current[key] == target[key] {
            continue;
        }
        let value = target[key]
            .as_deref()
            .context("Missing GSettings recovery value")?;
        let observed = gsettings(key, None)?;
        anyhow::ensure!(
            current[key].as_deref() == Some(observed.as_str()),
            "GNOME proxy changed during update"
        );
        gsettings(key, Some(value))?;
        // A read-only key or missing session bus can produce exit status 0.
        // Confirm before changing the endpoint, auth switch or proxy mode.
        anyhow::ensure!(
            gsettings(key, None)? == value,
            "GNOME proxy change was not applied to {key}"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn http_listener_never_becomes_a_socks_endpoint() {
        let config = SystemProxyConfig {
            enabled: true,
            host: "::1".into(),
            port: 1087,
            bypass: "localhost,127.0.0.1,::1".into(),
        };
        let fields = desired(&config);
        assert_eq!(fields.len(), KEYS.len());
        assert!(KEYS.iter().all(|key| fields.contains_key(*key)));
        assert_eq!(fields["http.host"], fields["https.host"]);
        assert_eq!(fields["socks.host"].as_deref(), Some("''"));
        assert_eq!(fields["http.use-authentication"].as_deref(), Some("false"));
        assert_eq!(summary(&fields).unwrap(), config);
    }

    #[test]
    fn pac_is_not_misreported_as_a_manual_endpoint() {
        let mut values = desired(&SystemProxyConfig::disabled());
        values.insert("mode".into(), Some("'auto'".into()));
        assert!(!summary(&values).unwrap().enabled);
        values.remove("mode");
        assert!(summary(&values).is_err());
    }
}
