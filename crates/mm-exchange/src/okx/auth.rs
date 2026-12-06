//! Request signing (HMAC-SHA256, base64) for REST and the WebSocket login, plus the demo
//! header `x-simulated-trading: 1`. Keys come only from the environment (`.env`, guardrail
//! §8.1); the connector refuses to start if the demo/live mode is ambiguous (§4.2).
//!
//! OKX v5 (verified against https://www.okx.com/docs-v5/en/, 2026-12-06):
//! * REST: `OK-ACCESS-SIGN = base64(HMAC-SHA256(secret, timestamp + METHOD + requestPath + body))`,
//!   where `requestPath` includes the query string for GET and `timestamp` is ISO-8601 UTC
//!   with milliseconds (`2020-12-08T09:08:57.715Z`), identical to `OK-ACCESS-TIMESTAMP`.
//! * WS login: the same HMAC over `timestamp + "GET" + "/users/self/verify"` with the timestamp
//!   in Unix **seconds**.
//!
//! Nothing in this module ever prints a key, secret, passphrase or signature: [`Credentials`]
//! has a redacting `Debug` and no `Display`, and errors name only the variable at fault.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use std::fmt;

pub const ENV_API_KEY: &str = "OKX_API_KEY";
pub const ENV_SECRET_KEY: &str = "OKX_SECRET_KEY";
pub const ENV_PASSPHRASE: &str = "OKX_PASSPHRASE";
pub const ENV_DEMO_MODE: &str = "OKX_DEMO_MODE";

/// Path signed for the WebSocket login.
pub const WS_LOGIN_PATH: &str = "/users/self/verify";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuthError {
    #[error("environment variable {0} is missing or empty")]
    Missing(&'static str),
    #[error(
        "environment variable {ENV_DEMO_MODE} must be exactly true/false or 1/0 (got a value of {len} chars); refusing to guess demo vs live"
    )]
    AmbiguousMode { len: usize },
    #[error("HMAC key rejected by the hmac crate")]
    BadKey,
}

/// OKX API credentials. Construct with [`Credentials::from_env`] (or [`Credentials::new`] in
/// tests). The fields are private so they cannot be logged by accident.
#[derive(Clone)]
pub struct Credentials {
    api_key: String,
    secret: String,
    passphrase: String,
    demo: bool,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Everything redacted, including the mode: Debug output ends up in logs.
        f.write_str("Credentials { api_key: <redacted>, secret: <redacted>, passphrase: <redacted>, demo: <redacted> }")
    }
}

/// Parse `OKX_DEMO_MODE`. Only `true`/`false`/`1`/`0` are accepted (no trimming, no case
/// folding): a typo must stop the process rather than silently pick live trading.
pub fn parse_demo_flag(v: &str) -> Result<bool, AuthError> {
    match v {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        other => Err(AuthError::AmbiguousMode { len: other.len() }),
    }
}

impl Credentials {
    pub fn new(api_key: String, secret: String, passphrase: String, demo: bool) -> Credentials {
        Credentials {
            api_key,
            secret,
            passphrase,
            demo,
        }
    }

    /// Load from `OKX_API_KEY`, `OKX_SECRET_KEY`, `OKX_PASSPHRASE`, `OKX_DEMO_MODE`.
    pub fn from_env() -> Result<Credentials, AuthError> {
        Credentials::from_lookup(|k| std::env::var(k).ok())
    }

    /// Same as [`Credentials::from_env`] with an injectable lookup (tests).
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Credentials, AuthError> {
        let need = |k: &'static str| {
            get(k)
                .filter(|v| !v.is_empty())
                .ok_or(AuthError::Missing(k))
        };
        let api_key = need(ENV_API_KEY)?;
        let secret = need(ENV_SECRET_KEY)?;
        let passphrase = need(ENV_PASSPHRASE)?;
        let demo = parse_demo_flag(&get(ENV_DEMO_MODE).ok_or(AuthError::Missing(ENV_DEMO_MODE))?)?;
        Ok(Credentials::new(api_key, secret, passphrase, demo))
    }

    /// True for OKX demo trading (separate keys, `x-simulated-trading: 1`, `wspap` sockets).
    pub fn is_demo(&self) -> bool {
        self.demo
    }

    /// The API key itself is needed in the WS login frame and the REST header.
    pub(crate) fn api_key(&self) -> &str {
        &self.api_key
    }

    pub(crate) fn passphrase(&self) -> &str {
        &self.passphrase
    }

    /// `base64(HMAC-SHA256(secret, timestamp + method + request_path + body))`.
    pub fn sign(
        &self,
        timestamp: &str,
        method: &str,
        request_path: &str,
        body: &str,
    ) -> Result<String, AuthError> {
        sign_with(&self.secret, timestamp, method, request_path, body)
    }

    /// REST headers for one request (name, value). `x-simulated-trading: 1` in demo.
    pub fn rest_headers(
        &self,
        timestamp: &str,
        method: &str,
        request_path: &str,
        body: &str,
    ) -> Result<Vec<(&'static str, String)>, AuthError> {
        let sign = self.sign(timestamp, method, request_path, body)?;
        let mut h = vec![
            ("OK-ACCESS-KEY", self.api_key.clone()),
            ("OK-ACCESS-SIGN", sign),
            ("OK-ACCESS-TIMESTAMP", timestamp.to_owned()),
            ("OK-ACCESS-PASSPHRASE", self.passphrase.clone()),
        ];
        if self.demo {
            h.push(("x-simulated-trading", "1".to_owned()));
        }
        Ok(h)
    }

    /// The WebSocket `login` frame for Unix time `unix_secs`.
    pub fn ws_login_frame(&self, unix_secs: i64) -> Result<String, AuthError> {
        let ts = unix_secs.to_string();
        let sign = self.sign(&ts, "GET", WS_LOGIN_PATH, "")?;
        Ok(serde_json::json!({
            "op": "login",
            "args": [{
                "apiKey": self.api_key(),
                "passphrase": self.passphrase(),
                "timestamp": ts,
                "sign": sign,
            }]
        })
        .to_string())
    }
}

/// Raw HMAC-SHA256 digest.
pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> Result<[u8; 32], AuthError> {
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(key).map_err(|_| AuthError::BadKey)?;
    mac.update(msg);
    let out = mac.finalize().into_bytes();
    let mut b = [0u8; 32];
    b.copy_from_slice(&out);
    Ok(b)
}

fn sign_with(
    secret: &str,
    timestamp: &str,
    method: &str,
    request_path: &str,
    body: &str,
) -> Result<String, AuthError> {
    let mut prehash =
        String::with_capacity(timestamp.len() + method.len() + request_path.len() + body.len());
    prehash.push_str(timestamp);
    prehash.push_str(method);
    prehash.push_str(request_path);
    prehash.push_str(body);
    Ok(B64.encode(hmac_sha256(secret.as_bytes(), prehash.as_bytes())?))
}

/// ISO-8601 UTC with milliseconds, e.g. `2020-12-08T09:08:57.715Z`, for `ms` since the epoch.
pub fn iso_timestamp_ms(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let milli = ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{milli:03}Z",
        sod / 3600,
        (sod % 3600) / 60,
        sod % 60
    )
}

/// Current wall-clock time as an OKX REST timestamp.
pub fn rest_timestamp_now() -> String {
    iso_timestamp_ms(mm_core::clock::now().as_millis())
}

/// Current wall-clock time in Unix seconds (WS login).
pub fn ws_timestamp_now() -> i64 {
    mm_core::clock::now().as_millis().div_euclid(1000)
}

/// Days since 1970-01-01 → (year, month, day). Howard Hinnant's `civil_from_days`.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    /// RFC 4231 test case 2 proves the HMAC-SHA256 wiring.
    #[test]
    fn hmac_rfc4231_case2() {
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?").unwrap();
        assert_eq!(
            hex(&mac),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    /// RFC 4231 test case 1 (20-byte 0x0b key).
    #[test]
    fn hmac_rfc4231_case1() {
        let mac = hmac_sha256(&[0x0b; 20], b"Hi There").unwrap();
        assert_eq!(
            hex(&mac),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }

    #[test]
    fn base64_fixed_input() {
        // RFC 4648 §10 vectors.
        assert_eq!(B64.encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(B64.encode(b"fo"), "Zm8=");
        // Signature = base64 of the 32-byte digest (44 chars, one '=').
        let c = Credentials::new("k".into(), "Jefe".into(), "p".into(), false);
        let s = c.sign("what do ya ", "want", " for nothing", "?").unwrap();
        assert_eq!(s, "W9zBRr9gdU5qBCQmCJV1x1oAPwidJzmDnexYuWTsOEM=");
    }

    #[test]
    fn prehash_is_concatenation() {
        let c = Credentials::new(
            "key".into(),
            "22582BD0CFF14C41EDBF1AB98506286D".into(),
            "pp".into(),
            true,
        );
        let ts = "2020-12-08T09:08:57.715Z";
        let path = "/api/v5/account/balance?ccy=BTC";
        let a = c.sign(ts, "GET", path, "").unwrap();
        let b = B64.encode(
            hmac_sha256(
                b"22582BD0CFF14C41EDBF1AB98506286D",
                format!("{ts}GET{path}").as_bytes(),
            )
            .unwrap(),
        );
        assert_eq!(a, b);
        let h = c.rest_headers(ts, "GET", path, "").unwrap();
        let names: Vec<&str> = h.iter().map(|(n, _)| *n).collect();
        assert_eq!(
            names,
            [
                "OK-ACCESS-KEY",
                "OK-ACCESS-SIGN",
                "OK-ACCESS-TIMESTAMP",
                "OK-ACCESS-PASSPHRASE",
                "x-simulated-trading"
            ]
        );
        assert_eq!(h[4].1, "1");
        let live = Credentials::new("key".into(), "s".into(), "pp".into(), false);
        assert_eq!(live.rest_headers(ts, "GET", path, "").unwrap().len(), 4);
    }

    #[test]
    fn ws_login_frame_shape() {
        let c = Credentials::new("ak".into(), "sk".into(), "pp".into(), false);
        let f: serde_json::Value =
            serde_json::from_str(&c.ws_login_frame(1_704_876_947).unwrap()).unwrap();
        assert_eq!(f["op"], "login");
        assert_eq!(f["args"][0]["apiKey"], "ak");
        assert_eq!(f["args"][0]["passphrase"], "pp");
        assert_eq!(f["args"][0]["timestamp"], "1704876947");
        assert_eq!(
            f["args"][0]["sign"],
            c.sign("1704876947", "GET", "/users/self/verify", "")
                .unwrap()
                .as_str()
        );
    }

    #[test]
    fn iso_timestamps() {
        // 2020-12-08T09:08:57.715Z = 1607418537715 ms.
        assert_eq!(
            iso_timestamp_ms(1_607_418_537_715),
            "2020-12-08T09:08:57.715Z"
        );
        assert_eq!(iso_timestamp_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            iso_timestamp_ms(951_782_400_000),
            "2000-02-29T00:00:00.000Z"
        );
        assert_eq!(
            iso_timestamp_ms(1_798_761_599_999),
            "2026-12-31T23:59:59.999Z"
        );
        let now = rest_timestamp_now();
        assert_eq!(now.len(), 24);
        assert!(now.ends_with('Z'));
    }

    #[test]
    fn env_loading_is_strict() {
        let mut env: HashMap<&str, &str> = HashMap::from([
            (ENV_API_KEY, "ak"),
            (ENV_SECRET_KEY, "sk"),
            (ENV_PASSPHRASE, "pp"),
            (ENV_DEMO_MODE, "true"),
        ]);
        let load = |e: &HashMap<&str, &str>| {
            Credentials::from_lookup(|k| e.get(k).map(|v| (*v).to_owned()))
        };
        assert!(load(&env).unwrap().is_demo());
        env.insert(ENV_DEMO_MODE, "0");
        assert!(!load(&env).unwrap().is_demo());
        for bad in ["TRUE", "yes", " true", "", "2"] {
            env.insert(ENV_DEMO_MODE, bad);
            assert!(
                matches!(load(&env), Err(AuthError::AmbiguousMode { .. })),
                "{bad:?}"
            );
        }
        env.remove(ENV_DEMO_MODE);
        assert_eq!(load(&env).unwrap_err(), AuthError::Missing(ENV_DEMO_MODE));
        env.insert(ENV_DEMO_MODE, "1");
        env.insert(ENV_SECRET_KEY, "");
        assert_eq!(load(&env).unwrap_err(), AuthError::Missing(ENV_SECRET_KEY));
    }

    #[test]
    fn debug_redacts_everything() {
        let c = Credentials::new(
            "APIKEY123".into(),
            "SECRET456".into(),
            "PASS789".into(),
            true,
        );
        let d = format!("{c:?}");
        for s in ["APIKEY123", "SECRET456", "PASS789", "true"] {
            assert!(!d.contains(s), "{d}");
        }
        // Errors never contain values either.
        let e = parse_demo_flag("SECRET456").unwrap_err().to_string();
        assert!(!e.contains("SECRET456"), "{e}");
    }
}
