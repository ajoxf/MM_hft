//! One WebSocket pushing the desk snapshot: a full copy first, then RFC 7386 JSON merge patches
//! at the snapshot rate (4 Hz). Arrays are replaced whole; a `null` deletes a key.

use crate::server::AppState;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use serde_json::{Map, Value, json};
use std::sync::Arc;
use std::time::Duration;

/// Merge patch turning `old` into `new`, or `None` when they are equal.
pub fn diff(old: &Value, new: &Value) -> Option<Value> {
    match (old, new) {
        (Value::Object(a), Value::Object(b)) => {
            let mut out = Map::new();
            for (k, nv) in b {
                match a.get(k) {
                    Some(ov) => {
                        if let Some(d) = diff(ov, nv) {
                            // A null *value* cannot be expressed as a patch member (it would mean
                            // "delete"); sending the delete is what the client renders as "—".
                            out.insert(k.clone(), d);
                        }
                    }
                    None => {
                        out.insert(k.clone(), nv.clone());
                    }
                }
            }
            for k in a.keys() {
                if !b.contains_key(k) {
                    out.insert(k.clone(), Value::Null);
                }
            }
            (!out.is_empty()).then_some(Value::Object(out))
        }
        _ if old == new => None,
        _ => Some(new.clone()),
    }
}

/// Apply a merge patch (RFC 7386) in place.
pub fn apply(target: &mut Value, patch: &Value) {
    match patch {
        Value::Object(p) => {
            if !target.is_object() {
                *target = Value::Object(Map::new());
            }
            if let Value::Object(t) = target {
                for (k, v) in p {
                    if v.is_null() {
                        t.remove(k);
                    } else {
                        apply(t.entry(k.clone()).or_insert(Value::Null), v);
                    }
                }
            }
        }
        _ => *target = patch.clone(),
    }
}

pub async fn ws_handler(ws: WebSocketUpgrade, State(st): State<Arc<AppState>>) -> Response {
    ws.on_upgrade(move |socket| client(socket, st))
}

async fn send(socket: &mut WebSocket, kind: &str, data: &Value) -> bool {
    let text = json!({"type": kind, "data": data}).to_string();
    matches!(
        tokio::time::timeout(
            Duration::from_secs(2),
            socket.send(Message::Text(text.into()))
        )
        .await,
        Ok(Ok(()))
    )
}

async fn client(mut socket: WebSocket, st: Arc<AppState>) {
    let mut rx = st.link.snapshot.clone();
    let mut last: Value = (**rx.borrow_and_update()).clone();
    if !send(&mut socket, "full", &last).await {
        return;
    }
    let period = Duration::from_millis(1000 / u64::from(st.snapshot_hz.max(1)));
    let mut tick = tokio::time::interval(period);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = tick.tick() => {
                if !rx.has_changed().unwrap_or(false) {
                    continue;
                }
                let cur: Value = (**rx.borrow_and_update()).clone();
                if let Some(p) = diff(&last, &cur) {
                    if !send(&mut socket, "patch", &p).await {
                        return;
                    }
                    last = cur;
                }
            }
            msg = socket.recv() => match msg {
                // Clients only listen; anything but a close/error is ignored.
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return,
                Some(Ok(_)) => {}
            },
            _ = st.shutdown_rx() => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_then_apply_roundtrips() {
        let a = json!({"x": 1, "o": {"k": [1, 2], "s": "a", "gone": 3}, "n": null});
        let b = json!({"x": 2, "o": {"k": [1, 2, 3], "s": "a", "new": true}, "n": null});
        let p = diff(&a, &b).unwrap();
        assert_eq!(
            p,
            json!({"x": 2, "o": {"k": [1, 2, 3], "gone": null, "new": true}})
        );
        let mut c = a.clone();
        apply(&mut c, &p);
        // `n: null` stays (the patch never mentions it); otherwise equal.
        assert_eq!(c, b);
        assert!(diff(&b, &b).is_none());
    }
}
