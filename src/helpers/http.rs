use anyhow::Error;

use std::time::Duration;

use proxmox_http::client::sync::Client;
use proxmox_http::{HttpOptions, ProxyConfig};

/// Cap on a request for a file of unknown size, and the base of the cap for one of known size.
/// Without a cap a stalled connection blocks the snapshot creation forever.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Transfer rate a download of known size always gets enough time for, in bytes per second.
///
/// The client can only cap a whole request, reading the body included, not the time a transfer
/// makes no progress. A fixed cap would therefore fail a large file on a slow but working link on
/// every run, so the cap grows with the size of the file instead.
const MIN_TRANSFER_RATE: u64 = 64 * 1024;

fn options(proxy_config: Option<ProxyConfig>) -> HttpOptions {
    HttpOptions {
        user_agent: Some(
            concat!("proxmox-offline-mirror-helper/", env!("CARGO_PKG_VERSION")).to_string(),
        ),
        proxy_config,
        ..Default::default()
    }
}

/// An environment-proxy-aware synchronous HTTP client with a POM-version specific user-agent.
pub fn client() -> Result<Client, Error> {
    let options = options(ProxyConfig::from_proxy_env()?);
    Ok(Client::new_with_timeout(options, REQUEST_TIMEOUT))
}

/// A client like [`client`], for fetching a single repository file of `size` bytes, if known,
/// through `proxy_config`. See [`request_timeout`] for how long its request may take.
pub fn repository_client(
    proxy_config: Option<ProxyConfig>,
    size: Option<usize>,
    timeout: Option<u64>,
) -> Client {
    let options = options(proxy_config);
    match request_timeout(size, timeout) {
        Some(timeout) => Client::new_with_timeout(options, timeout),
        None => Client::new(options),
    }
}

/// The cap on a repository request for a file of `size` bytes, `None` for no cap.
///
/// By default [`REQUEST_TIMEOUT`] plus the time `size` bytes need at [`MIN_TRANSFER_RATE`].
/// `timeout`, the mirror's `request-timeout` in seconds, replaces that with a fixed cap, and 0
/// lifts it altogether.
fn request_timeout(size: Option<usize>, timeout: Option<u64>) -> Option<Duration> {
    match timeout {
        Some(0) => None,
        Some(seconds) => Some(Duration::from_secs(seconds)),
        None => {
            let transfer = size.unwrap_or(0) as u64 / MIN_TRANSFER_RATE;
            Some(REQUEST_TIMEOUT + Duration::from_secs(transfer))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_request_timeout() {
        assert_eq!(request_timeout(None, None), Some(REQUEST_TIMEOUT));
        assert_eq!(
            request_timeout(Some(100), None),
            Some(REQUEST_TIMEOUT),
            "a small file gets the base cap"
        );
        assert_eq!(
            request_timeout(Some(64 * 1024 * 600), None),
            Some(REQUEST_TIMEOUT + Duration::from_secs(600)),
            "a large file gets the time it needs at the minimum rate on top"
        );
        assert_eq!(
            request_timeout(Some(64 * 1024 * 600), Some(30)),
            Some(Duration::from_secs(30)),
            "a configured cap replaces the default, whatever the size"
        );
        assert_eq!(request_timeout(Some(1), Some(0)), None, "0 lifts the cap");
    }
}
