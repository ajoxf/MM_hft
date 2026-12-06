//! Reconnecting WebSocket loop shared by every feed (public market data and, with
//! `E = ExecEvent`, the OKX private and order-entry sessions).
//!
//! The loop owns the socket; a venue-specific [`WsProtocol`] turns text frames into events and
//! decides what to send (subscriptions, resubscriptions, pings). Guarantees:
//! * every await has a timeout (connect, idle read, channel send);
//! * reconnect uses capped exponential backoff with jitter, reset after a stable minute;
//! * on any disconnect the protocol emits `Disconnected` statuses so consumers drop books;
//! * the optional raw tap sees every text frame with its receive time (the recorder).

use futures_util::{SinkExt, StreamExt};
use mm_core::clock::now;
use mm_core::{MarketEvent, Nanos, Venue};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, error, info, warn};

/// Backoff schedule before jitter; the last value repeats.
const BACKOFF_MS: [u64; 7] = [250, 500, 1_000, 2_000, 4_000, 8_000, 15_000];
/// A connection that lived this long resets the backoff.
const STABLE_AFTER: Duration = Duration::from_secs(60);
/// Longest we wait for a consumer before dropping a message (and counting it).
const SEND_TIMEOUT: Duration = Duration::from_secs(2);

/// Connection settings.
#[derive(Clone, Debug)]
pub struct WsSpec {
    /// Label in logs and statuses, e.g. "okx-public-0".
    pub name: String,
    pub venue: Venue,
    pub conn_id: u16,
    pub url: String,
    /// Application-level ping interval (OKX, Bybit). `None` when the venue pings us.
    pub ping_every: Option<Duration>,
    /// Reconnect if no frame at all arrives for this long.
    pub idle_timeout: Duration,
    pub connect_timeout: Duration,
}

/// A raw text frame for the recorder's tap.
#[derive(Clone, Debug)]
pub struct RawFrame {
    pub venue: Venue,
    pub conn_id: u16,
    pub recv: Nanos,
    pub text: String,
    /// True for synthetic markers (connect/disconnect) rather than venue data.
    pub marker: bool,
}

/// Per-connection counters, readable from any thread.
#[derive(Debug, Default)]
pub struct FeedCounters {
    pub frames: AtomicU64,
    pub bytes: AtomicU64,
    pub events: AtomicU64,
    pub parse_errors: AtomicU64,
    pub venue_errors: AtomicU64,
    pub connects: AtomicU64,
    pub disconnects: AtomicU64,
    pub resyncs: AtomicU64,
    pub dropped_events: AtomicU64,
    pub dropped_raw: AtomicU64,
}

impl FeedCounters {
    pub fn get(c: &AtomicU64) -> u64 {
        c.load(Ordering::Relaxed)
    }
    pub fn inc(c: &AtomicU64, by: u64) {
        c.fetch_add(by, Ordering::Relaxed);
    }
}

/// What the loop should do after a frame.
#[derive(Debug, PartialEq, Eq)]
pub enum Flow {
    Continue,
    /// Drop the socket and reconnect (e.g. venue maintenance notice).
    Reconnect(String),
}

/// Venue-specific behaviour plugged into [`run`]. `E` is the event type the protocol emits:
/// [`MarketEvent`] for market data (the default), `ExecEvent` for trading sessions.
pub trait WsProtocol<E = MarketEvent>: Send + 'static {
    type Cmd: Send + 'static;

    /// Frames to send right after connecting (subscriptions).
    fn on_connect(&mut self, send: &mut Vec<String>);

    /// Application-level ping text, if any.
    fn ping_text(&self) -> Option<String>;

    /// Handle one text frame.
    fn on_text(
        &mut self,
        text: &str,
        recv: Nanos,
        out: &mut Vec<E>,
        send: &mut Vec<String>,
    ) -> Flow;

    /// Handle a command from the consumer (e.g. resync one instrument).
    fn on_command(&mut self, cmd: Self::Cmd, out: &mut Vec<E>, send: &mut Vec<String>) -> Flow;

    /// The socket is gone: emit statuses so consumers invalidate what this socket fed.
    fn on_disconnect(&mut self, reason: &str, out: &mut Vec<E>);
}

/// Where a connection delivers its output.
#[derive(Clone)]
pub struct WsLink<E = MarketEvent> {
    pub events: mpsc::Sender<E>,
    pub raw: Option<mpsc::Sender<RawFrame>>,
    pub shutdown: watch::Receiver<bool>,
    pub counters: Arc<FeedCounters>,
}

fn jittered(ms: u64) -> Duration {
    // Cheap jitter in [0.5, 1.5) from the clock's low bits; no RNG dependency needed.
    let n = (now().0 as u64 ^ 0x9E37_79B9_7F4A_7C15).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    let f = 0.5 + (n >> 11) as f64 / (1u64 << 53) as f64;
    Duration::from_millis((ms as f64 * f) as u64)
}

async fn deliver_events<E>(spec: &WsSpec, link: &WsLink<E>, out: &mut Vec<E>) -> bool {
    for ev in out.drain(..) {
        match timeout(SEND_TIMEOUT, link.events.send(ev)).await {
            Ok(Ok(())) => FeedCounters::inc(&link.counters.events, 1),
            Ok(Err(_)) => return false, // consumer gone: shut down
            Err(_) => {
                FeedCounters::inc(&link.counters.dropped_events, 1);
                // A dropped book delta shows up downstream as a sequence gap and is resynced.
                warn!(conn = %spec.name, "event consumer slow for 2 s; event dropped");
            }
        }
    }
    true
}

async fn deliver_raw<E>(
    spec: &WsSpec,
    link: &WsLink<E>,
    recv: Nanos,
    text: &str,
    marker: bool,
) -> bool {
    let Some(raw) = &link.raw else {
        return true;
    };
    let frame = RawFrame {
        venue: spec.venue,
        conn_id: spec.conn_id,
        recv,
        text: text.to_owned(),
        marker,
    };
    match timeout(SEND_TIMEOUT, raw.send(frame)).await {
        Ok(Ok(())) => true,
        Ok(Err(_)) => false,
        Err(_) => {
            FeedCounters::inc(&link.counters.dropped_raw, 1);
            error!(conn = %spec.name, "raw tap (recorder disk writer) slow for 2 s; frame lost");
            true
        }
    }
}

/// Run one connection until shutdown or until the consumer goes away.
pub async fn run<E, P: WsProtocol<E>>(
    spec: WsSpec,
    mut proto: P,
    mut cmds: mpsc::Receiver<P::Cmd>,
    mut link: WsLink<E>,
) {
    let mut attempt: usize = 0;
    let mut out: Vec<E> = Vec::with_capacity(64);
    let mut send: Vec<String> = Vec::with_capacity(8);
    loop {
        if *link.shutdown.borrow() {
            return;
        }
        let started = Instant::now();
        let reason = match timeout(spec.connect_timeout, connect(&spec.url)).await {
            Err(_) => format!("connect timed out after {:?}", spec.connect_timeout),
            Ok(Err(e)) => format!("connect failed: {e}"),
            Ok(Ok((ws, _resp))) => {
                FeedCounters::inc(&link.counters.connects, 1);
                info!(conn = %spec.name, url = %spec.url, "connected");
                if !deliver_raw(&spec, &link, now(), "{\"mm\":\"connected\"}", true).await {
                    return;
                }
                match session(
                    &spec, &mut proto, &mut cmds, &mut link, ws, &mut out, &mut send,
                )
                .await
                {
                    SessionEnd::Shutdown => return,
                    SessionEnd::Lost(r) => r,
                }
            }
        };
        FeedCounters::inc(&link.counters.disconnects, 1);
        warn!(conn = %spec.name, %reason, "feed down; consumers told to drop its books");
        proto.on_disconnect(&reason, &mut out);
        if !deliver_events(&spec, &link, &mut out).await {
            return;
        }
        let marker = format!(
            "{{\"mm\":\"disconnected\",\"reason\":{}}}",
            serde_json::Value::String(reason)
        );
        if !deliver_raw(&spec, &link, now(), &marker, true).await {
            return;
        }
        if started.elapsed() >= STABLE_AFTER {
            attempt = 0;
        }
        let delay = jittered(BACKOFF_MS[attempt.min(BACKOFF_MS.len() - 1)]);
        attempt += 1;
        debug!(conn = %spec.name, ?delay, attempt, "reconnecting after backoff");
        tokio::select! {
            _ = sleep(delay) => {}
            _ = link.shutdown.changed() => return,
        }
    }
}

/// Explicit HTTPS proxy for WebSockets, only when `MM_WS_PROXY` is set (e.g. a sandbox with an
/// egress proxy). Production connects directly: a proxy adds latency and a failure point.
fn ws_proxy() -> Option<String> {
    std::env::var("MM_WS_PROXY").ok().filter(|s| !s.is_empty())
}

/// Connectivity check: open a WebSocket (honouring `MM_WS_PROXY`), close it, return the time
/// the handshake took. Sends nothing else.
pub async fn probe(url: &str, within: Duration) -> Result<Duration, String> {
    let t0 = std::time::Instant::now();
    match timeout(within, connect(url)).await {
        Ok(Ok((mut ws, ()))) => {
            let took = t0.elapsed();
            if let Err(e) = ws.close(None).await {
                debug!("probe close: {e}");
            }
            Ok(took)
        }
        Ok(Err(e)) => Err(e),
        Err(_) => Err(format!("no answer within {} s", within.as_secs())),
    }
}

async fn connect(url: &str) -> Result<(Ws, ()), String> {
    let Some(proxy) = ws_proxy() else {
        return tokio_tungstenite::connect_async_with_config(url, None, true)
            .await
            .map(|(ws, _)| (ws, ()))
            .map_err(|e| e.to_string());
    };
    let target = reqwest::Url::parse(url).map_err(|e| format!("bad url {url}: {e}"))?;
    let host = target.host_str().ok_or("url without host")?;
    let port = target.port_or_known_default().unwrap_or(443);
    let proxy_addr = proxy
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_owned();
    warn!(%proxy_addr, %host, "connecting through MM_WS_PROXY (not for production)");
    let mut tcp = tokio::net::TcpStream::connect(&proxy_addr)
        .await
        .map_err(|e| format!("proxy connect: {e}"))?;
    if let Err(e) = tcp.set_nodelay(true) {
        debug!("set_nodelay on proxy socket: {e}");
    }
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let req = format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n\r\n");
    tcp.write_all(req.as_bytes())
        .await
        .map_err(|e| format!("proxy write: {e}"))?;
    let mut buf = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        if buf.len() > 8192 {
            return Err("proxy response header too long".into());
        }
        let n = tcp
            .read(&mut byte)
            .await
            .map_err(|e| format!("proxy read: {e}"))?;
        if n == 0 {
            return Err("proxy closed during CONNECT".into());
        }
        buf.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&buf);
    if !head.starts_with("HTTP/1.1 200") && !head.starts_with("HTTP/1.0 200") {
        return Err(format!(
            "proxy refused: {}",
            head.lines().next().unwrap_or("")
        ));
    }
    tokio_tungstenite::client_async_tls_with_config(url, tcp, None, None)
        .await
        .map(|(ws, _)| (ws, ()))
        .map_err(|e| e.to_string())
}

enum SessionEnd {
    Shutdown,
    Lost(String),
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn send_all(ws: &mut Ws, send: &mut Vec<String>) -> Result<(), String> {
    for s in send.drain(..) {
        timeout(SEND_TIMEOUT, ws.send(Message::text(s)))
            .await
            .map_err(|_| "send timed out".to_owned())?
            .map_err(|e| format!("send failed: {e}"))?;
    }
    Ok(())
}

async fn session<E, P: WsProtocol<E>>(
    spec: &WsSpec,
    proto: &mut P,
    cmds: &mut mpsc::Receiver<P::Cmd>,
    link: &mut WsLink<E>,
    mut ws: Ws,
    out: &mut Vec<E>,
    send: &mut Vec<String>,
) -> SessionEnd {
    proto.on_connect(send);
    if let Err(e) = send_all(&mut ws, send).await {
        return SessionEnd::Lost(e);
    }
    let ping_every = spec.ping_every.unwrap_or(Duration::from_secs(3600));
    let mut next_ping = Instant::now() + ping_every;
    let mut deadline = Instant::now() + spec.idle_timeout;
    // Once the command sender is dropped, recv() returns None immediately; stop polling it so
    // the select does not spin.
    let mut cmds_open = true;
    loop {
        let flow = tokio::select! {
            biased;
            _ = link.shutdown.changed() => {
                // Best effort: the process is stopping anyway.
                if let Err(e) = timeout(Duration::from_secs(1), ws.close(None)).await {
                    debug!(conn = %spec.name, "close on shutdown timed out: {e}");
                }
                return SessionEnd::Shutdown;
            }
            _ = sleep_until(deadline) => {
                return SessionEnd::Lost(format!("no data for {:?}", spec.idle_timeout));
            }
            msg = ws.next() => {
                deadline = Instant::now() + spec.idle_timeout;
                match msg {
                    None => return SessionEnd::Lost("closed by venue".into()),
                    Some(Err(e)) => return SessionEnd::Lost(format!("read error: {e}")),
                    Some(Ok(Message::Text(t))) => {
                        let recv = now();
                        FeedCounters::inc(&link.counters.frames, 1);
                        FeedCounters::inc(&link.counters.bytes, t.len() as u64);
                        if !deliver_raw(spec, link, recv, t.as_str(), false).await {
                            return SessionEnd::Shutdown;
                        }
                        proto.on_text(t.as_str(), recv, out, send)
                    }
                    Some(Ok(Message::Binary(b))) => {
                        // None of our venues send binary on these channels; log once per frame.
                        warn!(conn = %spec.name, len = b.len(), "unexpected binary frame ignored");
                        Flow::Continue
                    }
                    Some(Ok(Message::Ping(_))) => {
                        // tungstenite queued the pong; flush pushes it out now.
                        if let Err(e) = ws.flush().await {
                            return SessionEnd::Lost(format!("pong flush failed: {e}"));
                        }
                        Flow::Continue
                    }
                    Some(Ok(Message::Close(c))) => {
                        return SessionEnd::Lost(format!("venue closed: {c:?}"));
                    }
                    Some(Ok(Message::Pong(_) | Message::Frame(_))) => Flow::Continue,
                }
            }
            cmd = cmds.recv(), if cmds_open => match cmd {
                Some(cmd) => proto.on_command(cmd, out, send),
                None => {
                    cmds_open = false;
                    warn!(conn = %spec.name, "command channel closed; resync requests no longer possible");
                    Flow::Continue
                }
            },
            _ = sleep_until(next_ping), if spec.ping_every.is_some() => {
                next_ping = Instant::now() + ping_every;
                if let Some(p) = proto.ping_text() {
                    send.push(p);
                }
                Flow::Continue
            }
        };
        if !deliver_events(spec, link, out).await {
            return SessionEnd::Shutdown;
        }
        if let Err(e) = send_all(&mut ws, send).await {
            return SessionEnd::Lost(e);
        }
        if let Flow::Reconnect(why) = flow {
            if let Err(e) = timeout(Duration::from_secs(1), ws.close(None)).await {
                debug!(conn = %spec.name, "close before reconnect timed out: {e}");
            }
            return SessionEnd::Lost(why);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jitter_in_range() {
        for _ in 0..100 {
            let d = jittered(1000).as_millis();
            assert!((500..1500).contains(&d), "{d}");
        }
    }
}
