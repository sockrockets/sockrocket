//! Keep exact per-user WinINet values, including absent values, PAC URLs and
//! per-protocol proxy lists. The single endpoint shown by the UI is lossy.
use super::Fields;
use crate::system_proxy::{SystemProxyConfig, windows::bracket_ipv6_host};
use anyhow::{Context, Result, ensure};
use winreg::{
    RegKey, RegValue,
    enums::{HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD, REG_EXPAND_SZ, REG_SZ},
    types::ToRegValue,
};

const SUB_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Internet Settings";
// Stage the endpoint before enabling it. Never take a registry name from the journal.
const KEYS: [&str; 4] = [
    "ProxyServer",
    "ProxyOverride",
    "AutoConfigURL",
    "ProxyEnable",
];

fn encode(value: RegValue) -> String {
    format!("{}:{}", value.vtype as u32, hex::encode(value.bytes))
}

fn decode(name: &str, value: &str) -> Result<RegValue> {
    let (tag, data) = value.split_once(':').context("Invalid WinINet snapshot")?;
    let bytes = hex::decode(data).context("Invalid WinINet value")?;
    let vtype = match (name, tag) {
        ("ProxyEnable", "4") if bytes.len() == 4 => REG_DWORD,
        ("ProxyServer" | "ProxyOverride" | "AutoConfigURL", "1") => REG_SZ,
        ("ProxyServer" | "ProxyOverride" | "AutoConfigURL", "2") => REG_EXPAND_SZ,
        _ => anyhow::bail!("Unsupported WinINet value type for {name}"),
    };
    Ok(RegValue { vtype, bytes })
}

fn read(key: &RegKey, name: &str) -> Result<Option<String>> {
    match key.get_raw_value(name) {
        Ok(raw) => {
            let value = encode(raw);
            // Reject an unfamiliar type before overwriting anything we can't restore.
            decode(name, &value)?;
            Ok(Some(value))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("Cannot read {name}")),
    }
}

pub(crate) fn capture() -> Result<Fields> {
    let key = RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(SUB_KEY, KEY_QUERY_VALUE)?;
    KEYS.into_iter()
        .map(|name| Ok((name.into(), read(&key, name)?)))
        .collect()
}

pub(crate) fn desired(config: &SystemProxyConfig) -> Fields {
    let server = format!("{}:{}", bracket_ipv6_host(&config.host), config.port);
    Fields::from([
        ("ProxyServer".into(), Some(encode(server.to_reg_value()))),
        (
            "ProxyOverride".into(),
            Some(encode(config.bypass.to_reg_value())),
        ),
        ("AutoConfigURL".into(), None),
        (
            "ProxyEnable".into(),
            Some(encode(u32::from(config.enabled).to_reg_value())),
        ),
    ])
}

pub(crate) fn write(current: &Fields, desired: &Fields) -> Result<()> {
    let key = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(SUB_KEY, KEY_QUERY_VALUE | KEY_SET_VALUE)?;
    for name in KEYS {
        let before = current.get(name).context("Incomplete WinINet state")?;
        let after = desired.get(name).context("Incomplete WinINet snapshot")?;
        if before == after {
            continue;
        }
        ensure!(
            read(&key, name)? == *before,
            "WinINet settings changed during update"
        );
        match after {
            Some(value) => key.set_raw_value(name, &decode(name, value)?)?,
            None => key.delete_value(name)?,
        }
    }
    // Also notify on a retry after a failed refresh with already committed keys.
    notify_wininet()
}

fn notify_wininet() -> Result<()> {
    use std::{ffi::c_void, ptr::null_mut};
    const INTERNET_OPTION_SETTINGS_CHANGED: u32 = 39;
    const INTERNET_OPTION_REFRESH: u32 = 37;
    #[link(name = "wininet")]
    unsafe extern "system" {
        fn InternetSetOptionW(
            handle: *mut c_void,
            option: u32,
            data: *mut c_void,
            size: u32,
        ) -> i32;
    }
    for option in [INTERNET_OPTION_SETTINGS_CHANGED, INTERNET_OPTION_REFRESH] {
        // SAFETY: Both options operate on global settings and take no buffer.
        if unsafe { InternetSetOptionW(null_mut(), option, null_mut(), 0) } == 0 {
            return Err(std::io::Error::last_os_error()).context("Cannot refresh WinINet settings");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshots_preserve_type_and_exact_bytes() {
        for (name, original) in [
            (
                "ProxyServer",
                "http=proxy:80;https=secure:8080".to_reg_value(),
            ),
            (
                "AutoConfigURL",
                RegValue {
                    vtype: REG_EXPAND_SZ,
                    bytes: "%USERPROFILE%\\代理.pac".to_reg_value().bytes,
                },
            ),
        ] {
            let encoded = encode(original);
            assert_eq!(encode(decode(name, &encoded).unwrap()), encoded);
        }
        assert!(decode("ProxyEnable", "4:01").is_err());
        assert!(decode("OtherSetting", "1:0000").is_err());
    }

    #[test]
    fn ipv6_manual_proxy_displaces_pac() {
        let values = desired(&SystemProxyConfig {
            enabled: true,
            host: "::1".into(),
            port: 1087,
            bypass: "localhost;<local>".into(),
        });
        assert_eq!(values["ProxyEnable"].as_deref(), Some("4:01000000"));
        assert_eq!(
            values["ProxyServer"],
            Some(encode("[::1]:1087".to_reg_value()))
        );
        assert_eq!(values["AutoConfigURL"], None);
    }
}
