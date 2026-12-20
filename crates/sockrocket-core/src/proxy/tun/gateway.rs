//! Default-route lookup parsers. Keep these independent of OS commands so
//! multi-adapter and localized routing tables are tested on every builder.
#[cfg(any(target_os = "linux", target_os = "windows", test))]
use std::net::Ipv4Addr;

#[cfg(any(target_os = "windows", test))]
pub(super) fn windows_v4(output: &str) -> Option<(Ipv4Addr, String)> {
    // Active routes have a local interface IP *and* a metric. Persistent
    // routes have four columns and their fourth field cannot identify an
    // adapter for IP_UNICAST_IF. Headers and "On-link" are localized.
    output
        .lines()
        .filter_map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            let ["0.0.0.0", "0.0.0.0", gateway, interface, metric] = fields.as_slice() else {
                return None;
            };
            let gateway = gateway.parse::<Ipv4Addr>().ok()?;
            let interface = interface.parse::<Ipv4Addr>().ok()?;
            if gateway.is_unspecified() || interface.is_unspecified() || interface.is_loopback() {
                return None;
            }
            Some((metric.parse::<u32>().ok()?, gateway, interface))
        })
        .min_by_key(|row| row.0)
        .map(|(_, gateway, interface)| (gateway, interface.to_string()))
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn linux_proc(output: &str) -> Option<(Ipv4Addr, String)> {
    // The gateway in /proc/net/route is a native-endian hex dump.
    output
        .lines()
        .filter_map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            let [
                interface,
                "00000000",
                gateway,
                flags,
                _,
                _,
                metric,
                "00000000",
                ..,
            ] = fields.as_slice()
            else {
                return None;
            };
            let flags = u32::from_str_radix(flags, 16).ok()?;
            // Require RTF_UP | RTF_GATEWAY and exclude RTF_REJECT.
            if flags & 0x0203 != 0x0003 {
                return None;
            }
            let gateway = Ipv4Addr::from(u32::from_str_radix(gateway, 16).ok()?.to_ne_bytes());
            (!gateway.is_unspecified()).then_some((
                metric.parse::<u32>().ok()?,
                gateway,
                *interface,
            ))
        })
        .min_by_key(|row| row.0)
        .map(|(_, gateway, interface)| (gateway, interface.to_owned()))
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn linux_ip<A>(output: &str) -> Option<(A, String)>
where
    A: std::str::FromStr + Copy + Into<std::net::IpAddr>,
{
    output
        .lines()
        .filter_map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            let ["default", "via", address, "dev", interface, rest @ ..] = fields.as_slice() else {
                return None;
            };
            let gateway = address.parse::<A>().ok()?;
            if gateway.into().is_unspecified() || rest.contains(&"linkdown") {
                return None;
            }
            let metric = match rest.iter().position(|field| *field == "metric") {
                Some(i) => rest.get(i + 1)?.parse::<u32>().ok()?,
                None => 0,
            };
            Some((metric, gateway, *interface))
        })
        .min_by_key(|row| row.0)
        .map(|(_, gateway, interface)| (gateway, interface.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_uses_active_lowest_metric_and_never_persistent_metric_as_ip() {
        let routes = "活动路由:\r\n\
            0.0.0.0 0.0.0.0 在链路上 192.0.2.5 1\r\n\
            0.0.0.0 0.0.0.0 192.0.2.1 192.0.2.5 45\r\n\
            0.0.0.0 0.0.0.0 198.51.100.1 198.51.100.2 15\r\n\
            永久路由:\r\n\
            0.0.0.0 0.0.0.0 203.0.113.1 1";
        assert_eq!(
            windows_v4(routes),
            Some(("198.51.100.1".parse().unwrap(), "198.51.100.2".into()))
        );
        assert!(windows_v4("0.0.0.0 0.0.0.0 203.0.113.1 1").is_none());
        assert!(windows_v4("0.0.0.0 0.0.0.0 203.0.113.1 0.0.0.0 1").is_none());
    }

    #[test]
    fn linux_selects_live_default_with_lowest_metric_in_both_sources() {
        let gateway = u32::from_ne_bytes([192, 0, 2, 1]);
        let routes = format!(
            "Iface Destination Gateway Flags RefCnt Use Metric Mask\n\
             wlan0 00000000 {gateway:08X} 0003 0 0 600 00000000\n\
             down0 00000000 {gateway:08X} 0002 0 0 1 00000000\n\
             deny0 00000000 {gateway:08X} 0203 0 0 2 00000000\n\
             eth1 00000000 {gateway:08X} 0003 0 0 100 00000000"
        );
        let expected = Some((Ipv4Addr::new(192, 0, 2, 1), "eth1".into()));
        assert_eq!(linux_proc(&routes), expected);
        assert_eq!(
            linux_ip(
                "default via 203.0.113.1 dev wlan0 metric 600\n\
                      default via 203.0.113.1 dev bad0 metric 1 linkdown\n\
                      default via 192.0.2.1 dev eth1 metric 100"
            ),
            expected
        );
        assert_eq!(
            linux_ip::<std::net::Ipv6Addr>(
                "default via fe80::1 dev wlan0 metric 600\ndefault via fe80::2 dev eth0 metric 100"
            ),
            Some(("fe80::2".parse().unwrap(), "eth0".into()))
        );
    }
}
