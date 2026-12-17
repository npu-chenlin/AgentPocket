use a2a::A2AError;
use a2a_server::HttpPushSender;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

fn denied() -> A2AError {
    A2AError::invalid_params("push URL must be HTTP(S) without credentials and resolve only to loopback or 100.64.0.0/10")
}

fn allowed(ip: IpAddr) -> bool {
    ip.is_loopback() || matches!(ip, IpAddr::V4(ip) if matches!(ip.octets(), [100, 64..=127, _, _]))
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
        Some(url::Host::Ipv4(ip)) if allowed(ip.into()) => (),
        Some(url::Host::Ipv6(ip)) if allowed(ip.into()) => (),
        Some(url::Host::Domain(_)) => (),
        _ => return Err(denied()),
    }
    Ok(url)
}

fn checked_addresses(
    addresses: impl Iterator<Item = SocketAddr>,
) -> Result<Vec<SocketAddr>, A2AError> {
    let addresses: Vec<_> = addresses.collect();
    if addresses.is_empty() || !addresses.iter().all(|addr| allowed(addr.ip())) {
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

struct MeshResolver;
impl Resolve for MeshResolver {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move { Ok(Box::new(resolve(name.as_str()).await?.into_iter()) as Addrs) })
    }
}

pub(super) fn sender() -> HttpPushSender {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(Arc::new(MeshResolver))
        .timeout(Duration::from_secs(30))
        .build()
        .expect("build mesh push client");
    HttpPushSender::with_transport(client, |raw| checked_url(raw).map(drop))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn delivery_rejects_public_literal_even_for_stored_config() {
        let config =
            serde_json::from_value(serde_json::json!({"url":"https://192.0.2.1/"})).unwrap();
        let event = a2a::StreamResponse::Message(a2a::Message::new(a2a::Role::Agent, vec![]));
        let error = sender().send_push(&config, event).await.unwrap_err();
        assert_eq!(error.code, a2a::error_code::INVALID_PARAMS);
    }
    #[test]
    fn resolver_rejects_mixed_answers_at_connect_time() {
        assert!(checked_addresses(
            [
                "127.0.0.1:0".parse().unwrap(),
                "192.0.2.1:0".parse().unwrap()
            ]
            .into_iter()
        )
        .is_err());
    }
}
