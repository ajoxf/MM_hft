//! OKX error codes mapped to operator-readable messages (brief §4.2).
//!
//! Codes come from OKX's v5 error-code table. Phase 2 re-verifies the trading codes against
//! the live docs and the demo environment. Unknown codes are kept verbatim; callers log them
//! with the full raw payload.

use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OkxCode {
    Ok,
    /// Batch request where some items failed; inspect each item's sCode.
    PartialFailure(String),
    ServiceUnavailable,
    RequestTimeout,
    RateLimited,
    /// 50013: bounded backoff [2, 4, 8, 16] s, then surface (§4.2).
    SystemsBusy,
    SystemError,
    SubAccountRateLimited,
    /// 50101: demo key used live or live key used on demo.
    KeyEnvironmentMismatch,
    /// 50102: our clock is off; the clock-sync gate should have caught this.
    TimestampExpired,
    BadPassphrase,
    /// 50110: the server's IP is not on the key's whitelist.
    IpNotWhitelisted,
    InvalidApiKey,
    InvalidSignature,
    ParameterError,
    InstrumentNotFound,
    InsufficientMargin,
    BelowMinSize,
    OrderNotFound,
    OrderAlreadyDone,
    WsLoginFailed,
    WsNotLoggedIn,
    WsInvalidRequest,
    WsTooFrequent,
    /// 60018: channel or instId does not exist (bad subscription).
    WsNoSuchChannel,
    /// 64008: OKX will close this connection soon for an upgrade; reconnect now.
    WsServiceUpgradeNotice,
    Unknown(String),
}

impl OkxCode {
    pub fn from_code(code: &str) -> OkxCode {
        match code {
            "0" => OkxCode::Ok,
            "1" | "2" => OkxCode::PartialFailure(code.to_owned()),
            "50001" => OkxCode::ServiceUnavailable,
            "50004" => OkxCode::RequestTimeout,
            "50011" => OkxCode::RateLimited,
            "50013" => OkxCode::SystemsBusy,
            "50026" => OkxCode::SystemError,
            "50061" => OkxCode::SubAccountRateLimited,
            "50101" => OkxCode::KeyEnvironmentMismatch,
            "50102" => OkxCode::TimestampExpired,
            "50105" => OkxCode::BadPassphrase,
            "50110" => OkxCode::IpNotWhitelisted,
            "50111" => OkxCode::InvalidApiKey,
            "50113" => OkxCode::InvalidSignature,
            "51000" => OkxCode::ParameterError,
            "51001" => OkxCode::InstrumentNotFound,
            "51008" => OkxCode::InsufficientMargin,
            "51020" => OkxCode::BelowMinSize,
            "51603" | "51400" | "51503" => OkxCode::OrderNotFound,
            "51401" | "51402" => OkxCode::OrderAlreadyDone,
            "60009" => OkxCode::WsLoginFailed,
            "60011" => OkxCode::WsNotLoggedIn,
            "60012" => OkxCode::WsInvalidRequest,
            "60014" => OkxCode::WsTooFrequent,
            "60018" => OkxCode::WsNoSuchChannel,
            "64008" => OkxCode::WsServiceUpgradeNotice,
            other => OkxCode::Unknown(other.to_owned()),
        }
    }

    /// Transient errors worth a bounded retry.
    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            OkxCode::ServiceUnavailable
                | OkxCode::RequestTimeout
                | OkxCode::SystemsBusy
                | OkxCode::SystemError
                | OkxCode::RateLimited
        )
    }

    /// Plain-English message for the event log and Telegram.
    pub fn explain(&self) -> String {
        match self {
            OkxCode::Ok => "OK".into(),
            OkxCode::PartialFailure(c) => format!("batch partly failed (code {c}); see each item"),
            OkxCode::ServiceUnavailable => "OKX service temporarily unavailable".into(),
            OkxCode::RequestTimeout => "OKX did not answer in time".into(),
            OkxCode::RateLimited => {
                "OKX rate limit hit: our local buckets let too much through".into()
            }
            OkxCode::SystemsBusy => "OKX systems busy: backing off 2/4/8/16 s".into(),
            OkxCode::SystemError => "OKX internal system error".into(),
            OkxCode::SubAccountRateLimited => "sub-account order rate limit hit".into(),
            OkxCode::KeyEnvironmentMismatch => {
                "API key does not match the environment (demo key on live or live key on demo)"
                    .into()
            }
            OkxCode::TimestampExpired => {
                "request timestamp expired: server clock has drifted".into()
            }
            OkxCode::BadPassphrase => "API passphrase is wrong".into(),
            OkxCode::IpNotWhitelisted => "server IP not whitelisted on this API key".into(),
            OkxCode::InvalidApiKey => "API key is invalid or deleted".into(),
            OkxCode::InvalidSignature => "request signature invalid: check secret key".into(),
            OkxCode::ParameterError => "OKX rejected a request parameter".into(),
            OkxCode::InstrumentNotFound => "instrument does not exist on OKX".into(),
            OkxCode::InsufficientMargin => "insufficient balance or margin".into(),
            OkxCode::BelowMinSize => "order size below the instrument minimum".into(),
            OkxCode::OrderNotFound => "order not found (already gone or never placed)".into(),
            OkxCode::OrderAlreadyDone => "order already filled or cancelled".into(),
            OkxCode::WsLoginFailed => "WebSocket login failed".into(),
            OkxCode::WsNotLoggedIn => "WebSocket channel needs login".into(),
            OkxCode::WsInvalidRequest => "WebSocket request malformed".into(),
            OkxCode::WsTooFrequent => "WebSocket requests too frequent".into(),
            OkxCode::WsNoSuchChannel => {
                "subscription refused: channel or instrument does not exist".into()
            }
            OkxCode::WsServiceUpgradeNotice => {
                "OKX will close this connection for an upgrade; reconnecting".into()
            }
            OkxCode::Unknown(c) => format!("unknown OKX code {c}"),
        }
    }
}

impl fmt::Display for OkxCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.explain())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapping() {
        assert_eq!(
            OkxCode::from_code("50110").explain(),
            "server IP not whitelisted on this API key"
        );
        assert!(OkxCode::from_code("50013").is_transient());
        assert!(!OkxCode::from_code("50101").is_transient());
        assert_eq!(
            OkxCode::from_code("99999"),
            OkxCode::Unknown("99999".into())
        );
    }
}
