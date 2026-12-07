//! Trading monitor: axum server for the Dashboard, Analysis, Settings and Order Tests pages, REST +
//! WebSocket, AI analyzer, AI health monitor and Telegram (§7). Never bound to a public interface.
//!
//! Status: server, WebSocket, REST API, Exchanges page and Telegram alerts are live; the AI
//! analyzer and health monitor report themselves disabled until they are built.

pub mod ai_analyzer;
pub mod ai_health;
pub mod connectivity;
pub mod live_ws;
pub mod order_tests;
pub mod server;
pub mod telegram;
