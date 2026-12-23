//! What the drivers over HTTP share (BigQuery, Snowflake, ClickHouse, Trino):
//! the client, statement polling and errors that name their cause.

use std::error::Error as _;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use omni_core::{CancellationToken, ConnectionConfig};
use reqwest::{Client, RequestBuilder, Response};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a cancel may take; under the engine's own grace period.
pub const CANCEL_TIMEOUT: Duration = Duration::from_secs(2);
/// An error page longer than this is cut.
const MAX_ERROR_CHARS: usize = 4000;

/// A client for one connection. Statements have no total limit: a client that
/// gives up on an INSERT cannot tell whether it was applied.
///
/// Redirects are not followed: requests carry credentials and SQL. `trust`
/// accepts any certificate.
pub fn client(trust: bool) -> Result<Client> {
    Ok(Client::builder()
        .user_agent("omni-sql")
        .connect_timeout(CONNECT_TIMEOUT)
        .tcp_keepalive(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .danger_accept_invalid_certs(trust)
        .danger_accept_invalid_hostnames(trust)
        .build()?)
}

/// `http(s)://host:port` for a `host[:port]` address: `tls` is the option of
/// that name; an address with its own scheme keeps it.
pub fn base_url(config: &ConnectionConfig, default_port: u16) -> String {
    let endpoint = config.endpoint.trim();
    if let Some((scheme, rest)) = endpoint.split_once("://") {
        let host = rest.split(['/', '?']).next().unwrap_or_default();
        return format!("{scheme}://{host}");
    }
    let e = crate::endpoint::parse_host_endpoint(endpoint);
    let host = if e.host.contains(':') { format!("[{}]", e.host) } else { e.host };
    let scheme = if config.option_bool("tls").unwrap_or(false) { "https" } else { "http" };
    format!("{scheme}://{host}:{}", e.port.unwrap_or(default_port))
}

/// A transport error with the causes its own text leaves out, and without
/// the URL (which may hold SQL or a token).
pub fn transport_error(e: reqwest::Error) -> anyhow::Error {
    let e = e.without_url();
    let mut text = e.to_string();
    let mut source = e.source();
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if !text.contains(&cause_text) {
            text = format!("{text}: {cause_text}");
        }
        source = cause.source();
    }
    anyhow!(text)
}

pub async fn send(request: RequestBuilder) -> Result<Response> {
    request.send().await.map_err(transport_error)
}

/// The response when it is a success; otherwise an error with `message`'s
/// reading of the body, or the body itself.
pub async fn check(response: Response, message: impl Fn(&str) -> Option<String>) -> Result<Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let body = response.text().await.unwrap_or_default();
    let text = message(&body).unwrap_or_else(|| body.trim().chars().take(MAX_ERROR_CHARS).collect());
    let text = if text.is_empty() { format!("the server answered {status}") } else { text };
    match status.as_u16() {
        401 => bail!("authentication failed: {text}"),
        _ => bail!("{text}"),
    }
}

/// Runs `work`; when `cancel` fires first, `stop` asks the server to stop the
/// statement (at most [`CANCEL_TIMEOUT`]) and the run fails.
pub async fn or_cancel<T>(cancel: &CancellationToken, work: impl Future<Output = Result<T>>, stop: impl AsyncFnOnce()) -> Result<T> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            let _ = tokio::time::timeout(CANCEL_TIMEOUT, stop()).await;
            bail!("query cancelled")
        }
        r = work => r,
    }
}

/// Waits between status checks, longer each time: 50 ms up to 2 s.
#[derive(Default)]
pub struct Backoff(u32);

impl Backoff {
    pub async fn wait(&mut self) {
        let ms = (50u64 << self.0.min(6)).min(2000);
        self.0 += 1;
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omni_core::{Dialect, OptionValue};

    #[test]
    fn addresses_become_urls() {
        let mut c = ConnectionConfig::new(Dialect::ClickHouse);
        c.endpoint = "db.local/app".into();
        assert_eq!(base_url(&c, 8123), "http://db.local:8123");
        c.options.insert("tls".into(), OptionValue::Bool(true));
        c.endpoint = "[::1]:9999/app".into();
        assert_eq!(base_url(&c, 8123), "https://[::1]:9999");
        c.endpoint = "http://proxy:80/app?x=1".into();
        assert_eq!(base_url(&c, 8123), "http://proxy:80");
    }
}
