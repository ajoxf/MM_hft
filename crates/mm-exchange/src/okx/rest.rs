//! OKX public REST: server time, instruments, tickers.

use super::errors::OkxCode;
use super::instruments::{RawInstrument, RawTicker, Skipped, Ticker, convert_all};
use crate::error::ExchangeError;
use crate::http::get_text;
use mm_core::clock::now;
use mm_core::{Instrument, InstrumentKind, Nanos};
use serde::Deserialize;
use serde::de::DeserializeOwned;

#[derive(Deserialize)]
struct Resp<T> {
    code: String,
    #[serde(default)]
    msg: String,
    #[serde(default = "Vec::new")]
    data: Vec<T>,
}

/// Measured offset between OKX's clock and ours.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClockSample {
    /// OKX time minus our time at the midpoint of the request (positive = we are behind).
    pub offset_ms: f64,
    pub rtt_ms: f64,
    pub server: Nanos,
}

/// Raw body plus the parsed result, so callers can archive exactly what OKX sent.
pub struct WithRaw<T> {
    pub value: T,
    pub raw: String,
}

#[derive(Clone)]
pub struct OkxRest {
    http: reqwest::Client,
    base: String,
}

fn inst_type(kind: InstrumentKind) -> &'static str {
    match kind {
        InstrumentKind::Spot => "SPOT",
        InstrumentKind::Swap => "SWAP",
    }
}

impl OkxRest {
    pub fn new(http: reqwest::Client, base_url: &str) -> OkxRest {
        OkxRest {
            http,
            base: base_url.trim_end_matches('/').to_owned(),
        }
    }

    async fn get<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<WithRaw<Vec<T>>, ExchangeError> {
        let url = format!("{}{}", self.base, path);
        let raw = get_text(&self.http, &url, query).await?;
        let resp: Resp<T> =
            serde_json::from_str(&raw).map_err(|e| ExchangeError::parse(path, e))?;
        if resp.code != "0" {
            return Err(ExchangeError::Api {
                venue: "okx",
                msg: format!("{} ({})", resp.msg, OkxCode::from_code(&resp.code)),
                code: resp.code,
            });
        }
        Ok(WithRaw {
            value: resp.data,
            raw,
        })
    }

    /// `GET /api/v5/public/time`, with round-trip and offset.
    pub async fn server_time(&self) -> Result<ClockSample, ExchangeError> {
        #[derive(Deserialize)]
        struct T {
            ts: String,
        }
        let t0 = now();
        let r = self.get::<T>("/api/v5/public/time", &[]).await?;
        let t1 = now();
        let ts = r
            .value
            .first()
            .ok_or_else(|| ExchangeError::parse("public/time", "empty data"))?
            .ts
            .parse::<i64>()
            .map_err(|e| ExchangeError::parse("public/time ts", e))?;
        let server = Nanos::from_millis(ts);
        let mid = (t0.0 as f64 + t1.0 as f64) / 2.0;
        Ok(ClockSample {
            offset_ms: (server.0 as f64 - mid) / 1e6,
            rtt_ms: (t1.0 - t0.0) as f64 / 1e6,
            server,
        })
    }

    /// `GET /api/v5/public/instruments`. Unconvertible instruments are returned as skips.
    pub async fn instruments(
        &self,
        kind: InstrumentKind,
    ) -> Result<WithRaw<(Vec<Instrument>, Vec<Skipped>)>, ExchangeError> {
        let r = self
            .get::<RawInstrument>(
                "/api/v5/public/instruments",
                &[("instType", inst_type(kind))],
            )
            .await?;
        Ok(WithRaw {
            value: convert_all(&r.value),
            raw: r.raw,
        })
    }

    /// `GET /api/v5/market/tickers`.
    pub async fn tickers(
        &self,
        kind: InstrumentKind,
    ) -> Result<WithRaw<Vec<Ticker>>, ExchangeError> {
        let r = self
            .get::<RawTicker>("/api/v5/market/tickers", &[("instType", inst_type(kind))])
            .await?;
        let mut out = Vec::with_capacity(r.value.len());
        for t in &r.value {
            out.push(t.to_ticker()?);
        }
        Ok(WithRaw {
            value: out,
            raw: r.raw,
        })
    }
}

/// Parse a saved instruments body (from `data/meta`) for offline tools.
pub fn parse_instruments_body(raw: &str) -> Result<(Vec<Instrument>, Vec<Skipped>), ExchangeError> {
    let resp: Resp<RawInstrument> =
        serde_json::from_str(raw).map_err(|e| ExchangeError::parse("instruments body", e))?;
    if resp.code != "0" {
        return Err(ExchangeError::Api {
            venue: "okx",
            code: resp.code,
            msg: resp.msg,
        });
    }
    Ok(convert_all(&resp.data))
}
