use a2a::A2AError;
use std::net::{IpAddr, SocketAddr};

fn denied() -> A2AError {
    A2AError::invalid_params(
        "push URL must be HTTP(S) without credentials and resolve only to destinations allowed by the official SSRF policy (public ranges or Tailnet 100.64.0.0/10)",
    )
}

/// Mirrors the official `is_blocked_ip` so registration rejects what delivery
/// would: loopback, RFC 1918/ULA private, link-local, unspecified, and
/// multicast. Shared address space 100.64.0.0/10 (Tailnet) stays allowed.
fn blocked(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
        }
        IpAddr::V6(v6) => {
            let is_ula = (v6.segments()[0] & 0xfe00) == 0xfc00;
            v6.is_loopback()
                || is_ula
                || v6.to_ipv4_mapped().is_some_and(|v4| blocked(v4.into()))
                || v6.is_unicast_link_local()
                || v6.is_unspecified()
                || v6.is_multicast()
        }
    }
}

fn checked_url(raw: &str) -> Result<url::Url, A2AError> {
    let url = url::Url::parse(raw).map_err(|_| denied())?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(denied());
    }
    match url.host() {
        Some(url::Host::Ipv4(ip)) if !blocked(ip.into()) => (),
        Some(url::Host::Ipv6(ip)) if !blocked(ip.into()) => (),
        Some(url::Host::Domain(_)) => (),
        _ => return Err(denied()),
    }
    Ok(url)
}

fn checked_addresses(
    addresses: impl Iterator<Item = SocketAddr>,
) -> Result<Vec<SocketAddr>, A2AError> {
    let addresses: Vec<_> = addresses.collect();
    if addresses.is_empty() || addresses.iter().any(|addr| blocked(addr.ip())) {
        return Err(denied());
    }
    Ok(addresses)
}

async fn resolve(name: &str) -> Result<Vec<SocketAddr>, A2AError> {
    checked_addresses(
        tokio::net::lookup_host((name, 0))
            .await
            .map_err(|_| denied())?,
    )
}

pub(super) async fn validate_url(raw: &str) -> Result<(), A2AError> {
    let url = checked_url(raw)?;
    if let Some(url::Host::Domain(name)) = url.host() {
        resolve(name).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn validation_allows_public_and_tailnet_destinations() {
        for url in [
            "https://192.0.2.1/hook",
            "http://100.64.0.0/cb",
            "https://100.127.255.255:8443/cb",
            "http://100.63.255.255/cb",
        ] {
            validate_url(url)
                .await
                .unwrap_or_else(|e| panic!("{url}: {e}"));
        }
    }

    #[tokio::test]
    async fn validation_rejects_loopback_private_credential_and_malformed_urls() {
        for url in [
            "http://127.0.0.1/cb",
            "https://[::1]:9000/cb",
            "http://localhost/cb",
            "http://10.0.0.1/cb",
            "https://192.168.1.1/cb",
            "http://169.254.169.254/latest/meta-data",
            "https://user:pass@192.0.2.1/",
            "ftp://192.0.2.1",
            "not a url",
        ] {
            assert_eq!(
                validate_url(url).await.unwrap_err().code,
                a2a::error_code::INVALID_PARAMS,
                "{url}"
            );
        }
    }

    #[test]
    fn resolver_rejects_mixed_answers() {
        assert!(checked_addresses(
            [
                "192.0.2.1:0".parse().unwrap(),
                "127.0.0.1:0".parse().unwrap()
            ]
            .into_iter()
        )
        .is_err());
    }

    #[tokio::test]
    async fn official_default_sender_blocks_loopback_before_any_network() {
        let sender = a2a_server::HttpPushSender::new(None);
        let config =
            serde_json::from_value(serde_json::json!({"taskId":"t","url":"http://127.0.0.1:9/cb"}))
                .unwrap();
        let event = a2a::StreamResponse::Message(a2a::Message::new(a2a::Role::Agent, vec![]));
        let error = sender.send_push(&config, event).await.unwrap_err();
        assert_eq!(error.code, a2a::error_code::INVALID_PARAMS);
    }

    #[tokio::test]
    async fn official_default_sender_passes_tailnet_url_screening() {
        let sender = a2a_server::HttpPushSender::new(Some(a2a_server::HttpPushSenderConfig {
            timeout: std::time::Duration::from_secs(1),
            fail_on_error: true,
            validate_urls: true,
        }));
        let config = serde_json::from_value(
            serde_json::json!({"taskId":"t","url":"http://100.64.0.1:1/cb"}),
        )
        .unwrap();
        let event = a2a::StreamResponse::Message(a2a::Message::new(a2a::Role::Agent, vec![]));
        // URL screening passes; only the unreachable destination fails.
        let error = sender.send_push(&config, event).await.unwrap_err();
        assert_ne!(error.code, a2a::error_code::INVALID_PARAMS, "{error}");
    }
}
