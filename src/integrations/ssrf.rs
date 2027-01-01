//! SSRF checks for custom onboarded `base_url` values.
//!
//! Catalog and `HUSK_MANIFESTS_DIR` manifests are host-controlled. Onboarded
//! uploads are not, so private, loopback, link-local, and metadata targets are
//! rejected unless the host allowlists them.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;
use url::Url;

const DNS_TIMEOUT: Duration = Duration::from_secs(5);

/// Hosts and CIDRs from `HUSK_ONBOARD_ALLOW_HOSTS`. Empty means no exceptions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Allowlist {
    hosts: Vec<String>,
    cidrs: Vec<Cidr>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Cidr {
    network: IpAddr,
    prefix: u8,
}

impl Allowlist {
    pub fn parse(raw: Option<&str>) -> Self {
        let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
            return Self::default();
        };
        let mut hosts = Vec::new();
        let mut cidrs = Vec::new();
        for part in raw.split(',') {
            let item = part.trim();
            if item.is_empty() {
                continue;
            }
            if let Some(cidr) = parse_cidr(item) {
                cidrs.push(cidr);
            } else {
                hosts.push(normalize_host(item));
            }
        }
        Self { hosts, cidrs }
    }

    pub fn from_env() -> Self {
        Self::parse(std::env::var("HUSK_ONBOARD_ALLOW_HOSTS").ok().as_deref())
    }

    fn allows_host(&self, host: &str) -> bool {
        let host = normalize_host(host);
        if self.hosts.iter().any(|allowed| allowed == &host) {
            return true;
        }
        if let Ok(ip) = host.parse::<IpAddr>() {
            return self.allows_ip(ip);
        }
        false
    }

    fn allows_ip(&self, ip: IpAddr) -> bool {
        let canon = canonical_ip(ip);
        if self.hosts.iter().any(|allowed| {
            allowed
                .parse::<IpAddr>()
                .ok()
                .is_some_and(|item| canonical_ip(item) == canon)
        }) {
            return true;
        }
        self.cidrs.iter().any(|cidr| cidr.contains(canon))
    }
}

impl Cidr {
    fn contains(&self, ip: IpAddr) -> bool {
        match (self.network, ip) {
            (IpAddr::V4(network), IpAddr::V4(ip)) => {
                let mask = prefix_mask_v4(self.prefix);
                u32::from(network) & mask == u32::from(ip) & mask
            }
            (IpAddr::V6(network), IpAddr::V6(ip)) => {
                let mask = prefix_mask_v6(self.prefix);
                u128::from(network) & mask == u128::from(ip) & mask
            }
            _ => false,
        }
    }
}

/// Reject a custom onboarded URL whose host is private, loopback, link-local,
/// or metadata, unless that host is allowlisted.
pub fn check_onboard_base_url(raw: &str, allow: &Allowlist) -> Result<(), String> {
    let url = Url::parse(raw).map_err(|err| format!("base_url: {err}"))?;
    let Some(host) = url.host_str() else {
        return Err("base_url has no host".into());
    };
    if allow.allows_host(host) {
        return Ok(());
    }
    if let Some(ip) = parse_host_ip(host) {
        if allow.allows_ip(ip) {
            return Ok(());
        }
        if let Some(reason) = blocked_ip_reason(ip) {
            return Err(format!("base_url host is not allowed ({reason})"));
        }
        return Ok(());
    }
    if let Some(reason) = blocked_hostname_reason(host) {
        return Err(format!("base_url host is not allowed ({reason})"));
    }
    Ok(())
}

/// After a hostname resolves, reject it when any address is blocked.
pub fn check_resolved_addrs(host: &str, ips: &[IpAddr], allow: &Allowlist) -> Result<(), String> {
    if allow.allows_host(host) {
        return Ok(());
    }
    if ips.is_empty() {
        return Err("base_url host did not resolve".into());
    }
    for ip in ips {
        if allow.allows_ip(*ip) {
            continue;
        }
        if let Some(reason) = blocked_ip_reason(*ip) {
            return Err(format!("base_url host is not allowed ({reason})"));
        }
    }
    Ok(())
}

/// Literal checks, then DNS. Lookup failure is rejected unless the host is
/// allowlisted. Returns the addresses the caller may pin.
pub async fn validate_onboard_base_url(
    raw: &str,
    allow: &Allowlist,
) -> Result<Vec<IpAddr>, String> {
    check_onboard_base_url(raw, allow)?;
    let url = Url::parse(raw).map_err(|err| format!("base_url: {err}"))?;
    let Some(host) = url.host_str() else {
        return Err("base_url has no host".into());
    };
    if let Some(ip) = parse_host_ip(host) {
        return Ok(vec![canonical_ip(ip)]);
    }
    let ips = match lookup_ips(host).await {
        Ok(ips) => ips,
        Err(_) => {
            if allow.allows_host(host) {
                return Ok(Vec::new());
            }
            return Err("base_url host did not resolve".into());
        }
    };
    if ips.is_empty() {
        if allow.allows_host(host) {
            return Ok(Vec::new());
        }
        return Err("base_url host did not resolve".into());
    }
    check_resolved_addrs(host, &ips, allow)?;
    Ok(ips)
}

pub fn pin_addrs(port: u16, ips: &[IpAddr]) -> Vec<SocketAddr> {
    ips.iter()
        .copied()
        .map(|ip| SocketAddr::new(canonical_ip(ip), port))
        .collect()
}

async fn lookup_ips(host: &str) -> Result<Vec<IpAddr>, ()> {
    #[cfg(test)]
    if host == "dns-fail.husk.test" {
        return Err(());
    }
    let lookup = tokio::time::timeout(DNS_TIMEOUT, tokio::net::lookup_host((host, 0)))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())?;
    Ok(lookup.map(|addr| addr.ip()).collect())
}

fn parse_host_ip(host: &str) -> Option<IpAddr> {
    let bare = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(host);
    bare.parse().ok()
}

fn blocked_hostname_reason(host: &str) -> Option<&'static str> {
    let host = normalize_host(host);
    if host == "localhost" || host == "localhost.localdomain" || host.ends_with(".localhost") {
        return Some("loopback");
    }
    if host == "metadata.google.internal"
        || host == "metadata.google.com"
        || host == "metadata"
        || host.ends_with(".metadata.google.internal")
    {
        return Some("metadata");
    }
    None
}

fn blocked_ip_reason(ip: IpAddr) -> Option<&'static str> {
    match canonical_ip(ip) {
        IpAddr::V4(v4) => blocked_v4(v4),
        IpAddr::V6(v6) => blocked_v6(v6),
    }
}

fn blocked_v4(ip: Ipv4Addr) -> Option<&'static str> {
    let o = ip.octets();
    if o[0] == 127 {
        return Some("loopback");
    }
    if o[0] == 10 || (o[0] == 172 && (o[1] & 0xf0) == 16) || (o[0] == 192 && o[1] == 168) {
        return Some("private");
    }
    if o[0] == 169 && o[1] == 254 {
        if o[2] == 169 && o[3] == 254 {
            return Some("metadata");
        }
        return Some("link-local");
    }
    if o[0] == 100 && (o[1] & 0b1100_0000) == 64 {
        return Some("private");
    }
    if o[0] == 0 {
        return Some("unspecified");
    }
    None
}

fn blocked_v6(ip: Ipv6Addr) -> Option<&'static str> {
    if ip.is_loopback() {
        return Some("loopback");
    }
    if ip.is_unicast_link_local() {
        return Some("link-local");
    }
    let s = ip.segments();
    // Unique local addresses (fc00::/7) are private.
    if (s[0] & 0xfe00) == 0xfc00 {
        return Some("private");
    }
    // AWS IMDSv6
    if s == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254] {
        return Some("metadata");
    }
    if ip.is_unspecified() {
        return Some("unspecified");
    }
    None
}

fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        other => other,
    }
}

fn normalize_host(host: &str) -> String {
    host.trim()
        .trim_end_matches('.')
        .trim_matches(|c| c == '[' || c == ']')
        .to_ascii_lowercase()
}

fn parse_cidr(raw: &str) -> Option<Cidr> {
    let (addr, prefix) = raw.split_once('/')?;
    let network: IpAddr = addr.parse().ok()?;
    let prefix: u8 = prefix.parse().ok()?;
    let max = if network.is_ipv4() { 32 } else { 128 };
    if prefix > max {
        return None;
    }
    Some(Cidr {
        network: canonical_ip(network),
        prefix,
    })
}

fn prefix_mask_v4(prefix: u8) -> u32 {
    if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    }
}

fn prefix_mask_v6(prefix: u8) -> u128 {
    if prefix == 0 {
        0
    } else {
        u128::MAX << (128 - prefix)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deny() -> Allowlist {
        Allowlist::default()
    }

    #[test]
    fn public_https_host_is_allowed() {
        assert!(check_onboard_base_url("https://example.com/api", &deny()).is_ok());
        assert!(check_onboard_base_url("https://raid-helper.xyz/api/v4", &deny()).is_ok());
    }

    #[test]
    fn private_loopback_link_local_and_metadata_are_rejected() {
        for url in [
            "https://127.0.0.1/api",
            "https://10.0.0.8/api",
            "https://192.168.1.20/api",
            "https://172.16.0.4/api",
            "https://169.254.1.1/api",
            "https://169.254.169.254/latest",
            "https://[::1]/api",
            "https://[fe80::1]/api",
            "https://[fd00::1]/api",
            "https://localhost/api",
            "https://metadata.google.internal/",
            "http://127.0.0.1:8080",
        ] {
            let err = check_onboard_base_url(url, &deny()).expect_err(url);
            assert!(err.contains("not allowed"), "{url}: {err}");
            assert!(!err.contains("secret"), "{err}");
        }
    }

    #[test]
    fn allowlist_permits_homelab_hosts() {
        let allow = Allowlist::parse(Some("127.0.0.1, bridge.lan, 192.168.0.0/16"));
        assert!(check_onboard_base_url("http://127.0.0.1:8080", &allow).is_ok());
        assert!(check_onboard_base_url("https://bridge.lan/api", &allow).is_ok());
        assert!(check_onboard_base_url("https://192.168.1.20/api", &allow).is_ok());
        assert!(check_onboard_base_url("https://10.0.0.8/api", &allow).is_err());
    }

    #[test]
    fn resolved_private_address_is_rejected() {
        let err = check_resolved_addrs(
            "bridge.example",
            &["10.1.2.3".parse().expect("ip")],
            &deny(),
        )
        .expect_err("private resolve");
        assert!(err.contains("private"), "{err}");
    }

    #[tokio::test]
    async fn dns_lookup_failure_fails_closed_unless_allowlisted() {
        let err = validate_onboard_base_url("https://dns-fail.husk.test/api", &deny())
            .await
            .expect_err("dns");
        assert!(err.contains("did not resolve"), "{err}");
        let allow = Allowlist::parse(Some("dns-fail.husk.test"));
        assert!(
            validate_onboard_base_url("https://dns-fail.husk.test/api", &allow)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn resolved_public_or_literal_addresses_are_returned_for_pinning() {
        let ips = validate_onboard_base_url("https://1.1.1.1/api", &deny())
            .await
            .expect("literal");
        assert_eq!(ips, vec!["1.1.1.1".parse::<IpAddr>().expect("ip")]);
        let pinned = pin_addrs(443, &ips);
        assert_eq!(pinned[0].port(), 443);
    }
}
