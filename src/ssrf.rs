use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use eyre::{Result, bail};
use url::Url;

/// Fail-closed SSRF validation for HTTP(S) URLs.
pub async fn check_url(raw: &str, allow_private: bool) -> Result<Url> {
    let url = Url::parse(raw).map_err(|e| eyre::eyre!("invalid URL: {e}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        bail!(
            "unsupported URL scheme '{}'; only http/https allowed",
            url.scheme()
        );
    }
    let host = url
        .host_str()
        .ok_or_else(|| eyre::eyre!("URL has no host"))?;
    if allow_private {
        return Ok(url);
    }
    if is_private_host(host) {
        bail!("blocked: private/internal host '{host}'");
    }
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        if is_private_ip(ip) {
            bail!("blocked: private/internal IP {ip}");
        }
        return Ok(url);
    }

    let port = url.port_or_known_default().unwrap_or(80);
    let addrs: Vec<_> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| eyre::eyre!("blocked: DNS resolution failed for '{host}' (fail closed): {e}"))?
        .collect();
    if addrs.is_empty() {
        bail!("blocked: DNS returned no addresses for '{host}' (fail closed)");
    }
    for addr in addrs {
        if is_private_ip(addr.ip()) {
            bail!(
                "blocked: host '{host}' resolved to private/internal IP {}",
                addr.ip()
            );
        }
    }
    Ok(url)
}

pub fn is_private_host(host: &str) -> bool {
    let h = host.trim().trim_end_matches('.').to_ascii_lowercase();
    matches!(
        h.as_str(),
        "localhost" | "metadata.google.internal" | "metadata.goog" | "169.254.169.254"
    ) || h.ends_with(".localhost")
        || h.ends_with(".local")
        || h.ends_with(".internal")
}

pub fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_v4(v4),
        IpAddr::V6(v6) => is_private_v6(v6),
    }
}

fn is_private_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || ip.is_unspecified()
        || (a == 100 && (64..=127).contains(&b)) // RFC 6598 CGNAT
        || (a == 198 && (b == 18 || b == 19)) // RFC 2544 benchmark
}

fn is_private_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_private_v4(v4);
    }
    let seg0 = ip.segments()[0];
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (seg0 & 0xfe00) == 0xfc00 // fc00::/7 ULA
        || (seg0 & 0xffc0) == 0xfe80 // fe80::/10 link-local
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_private_hosts_and_ips() {
        assert!(is_private_host("localhost"));
        assert!(is_private_host("foo.localhost"));
        assert!(is_private_host("metadata.google.internal"));
        assert!(!is_private_host("example.com"));

        assert!(is_private_ip("127.0.0.1".parse().unwrap()));
        assert!(is_private_ip("10.0.0.1".parse().unwrap()));
        assert!(is_private_ip("169.254.169.254".parse().unwrap()));
        assert!(is_private_ip("100.64.0.1".parse().unwrap()));
        assert!(is_private_ip("::1".parse().unwrap()));
        assert!(is_private_ip("::ffff:127.0.0.1".parse().unwrap()));
        assert!(is_private_ip("fc00::1".parse().unwrap()));
        assert!(!is_private_ip("93.184.216.34".parse().unwrap()));
    }

    #[tokio::test]
    async fn rejects_private_ips_and_non_http_schemes() {
        for blocked in [
            "file:///etc/passwd",
            "ftp://example.com/secret",
            "javascript:alert(1)",
            "http://127.0.0.1:8080/",
            "http://[::1]:8080/",
            "http://10.0.0.1/internal",
            "http://169.254.169.254/latest/meta-data/",
            "http://[fc00::1]/admin",
            "http://[::ffff:127.0.0.1]/secret",
            "http://localhost:8080/",
        ] {
            assert!(
                check_url(blocked, false).await.is_err(),
                "expected SSRF block for {blocked}"
            );
        }
        assert!(check_url("http://127.0.0.1:8080/", true).await.is_ok());
        // Non-http schemes remain blocked even when allow_private=true.
        assert!(check_url("file:///etc/passwd", true).await.is_err());
    }
}
