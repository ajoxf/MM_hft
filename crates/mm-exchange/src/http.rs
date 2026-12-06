//! Shared HTTP client for REST calls. Every request has a timeout (guardrail §8.7).

use crate::error::ExchangeError;
use std::time::Duration;

pub const REST_TIMEOUT: Duration = Duration::from_secs(10);

pub fn client() -> Result<reqwest::Client, ExchangeError> {
    reqwest::Client::builder()
        .timeout(REST_TIMEOUT)
        .connect_timeout(Duration::from_secs(5))
        .tcp_nodelay(true)
        .user_agent("mm-hft/0.1")
        .build()
        .map_err(|source| ExchangeError::Http {
            url: "<client builder>".into(),
            source,
        })
}

/// GET `url` and return the body as text, mapping non-2xx to [`ExchangeError::Status`].
pub async fn get_text(
    http: &reqwest::Client,
    url: &str,
    query: &[(&str, &str)],
) -> Result<String, ExchangeError> {
    let resp = http
        .get(url)
        .query(query)
        .send()
        .await
        .map_err(|source| ExchangeError::Http {
            url: url.to_owned(),
            source,
        })?;
    let status = resp.status();
    let body = resp.text().await.map_err(|source| ExchangeError::Http {
        url: url.to_owned(),
        source,
    })?;
    if !status.is_success() {
        let mut body = body;
        body.truncate(500);
        return Err(ExchangeError::Status {
            url: url.to_owned(),
            status: status.as_u16(),
            body,
        });
    }
    Ok(body)
}
