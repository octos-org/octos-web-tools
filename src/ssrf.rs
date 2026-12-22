#[cfg(test)]
use std::net::IpAddr;

use eyre::{Result, bail};
use url::Url;

/// Fail-closed SSRF validation for HTTP(S) URLs, backed by `octos_research::net`.
///
/// Non-http(s) schemes are ALWAYS blocked, even when `allow_private` is true.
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
    octos_research::net::check_url(raw)
        .await
        .map_err(|e| eyre::eyre!("{e}"))?;
    Ok(url)
}

pub fn is_private_host(host: &str) -> bool {
    let h = host.trim().trim_end_matches('.').to_ascii_lowercase();
    octos_research::net::is_private_host(&h)
        || matches!(
            h.as_str(),
            "metadata.google.internal" | "metadata.goog" | "169.254.169.254"
        )
        || h.ends_with(".local")
        || h.ends_with(".internal")
}

#[cfg(test)]
pub fn is_private_ip(ip: IpAddr) -> bool {
    octos_research::net::is_private_ip(&ip)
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
