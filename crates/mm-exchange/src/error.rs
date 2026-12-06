//! Connector errors.

#[derive(Debug, thiserror::Error)]
pub enum ExchangeError {
    #[error("HTTP request to {url} failed: {source}")]
    Http {
        url: String,
        #[source]
        source: reqwest::Error,
    },
    #[error("HTTP {status} from {url}: {body}")]
    Status {
        url: String,
        status: u16,
        body: String,
    },
    #[error("{venue} API error {code}: {msg}")]
    Api {
        venue: &'static str,
        code: String,
        msg: String,
    },
    #[error("cannot parse {what}: {detail}")]
    Parse { what: String, detail: String },
    #[error("timed out after {0:?}")]
    Timeout(std::time::Duration),
    /// Bad local configuration or credentials (never contains secret values).
    #[error("configuration: {0}")]
    Config(String),
    /// A safety check refused to continue (e.g. withdraw-enabled API key).
    #[error("refused: {0}")]
    Refused(String),
}

impl ExchangeError {
    pub fn parse(what: impl Into<String>, detail: impl std::fmt::Display) -> ExchangeError {
        ExchangeError::Parse {
            what: what.into(),
            detail: detail.to_string(),
        }
    }
}

impl From<crate::okx::auth::AuthError> for ExchangeError {
    fn from(e: crate::okx::auth::AuthError) -> ExchangeError {
        ExchangeError::Config(e.to_string())
    }
}
