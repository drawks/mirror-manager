use anyhow::Error;

use proxmox_http::client::sync::Client;
use proxmox_http::{HttpOptions, ProxyConfig};

/// An environment-proxy-aware synchronous HTTP client with a POM-version specific user-agent.
pub fn client() -> Result<Client, Error> {
    let options = HttpOptions {
        user_agent: Some(
            concat!("proxmox-offline-mirror-helper/", env!("CARGO_PKG_VERSION")).to_string(),
        ),
        proxy_config: ProxyConfig::from_proxy_env()?,
        ..Default::default()
    };
    Ok(Client::new(options))
}
