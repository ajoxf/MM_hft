//! Trading monitor: axum server for the Dashboard, Analysis, Settings and Order Tests pages, REST +
//! WebSocket, AI analyzer, AI health monitor and Telegram (§7). Never bound to a public interface.
//!
//! Status: server, WebSocket and REST API are live; AI, Telegram and the order-test runner are
//! wired in later steps (they report themselves disabled until then).

pub mod ai_analyzer;
pub mod ai_health;
pub mod connectivity;
pub mod live_ws;
pub mod order_tests;
pub mod server;
pub mod telegram;
