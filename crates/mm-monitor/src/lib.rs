//! Trading monitor: axum server for the Dashboard, Analysis, Settings and Order Tests pages, REST +
//! WebSocket, AI analyzer, AI health monitor and Telegram (§7). Never bound to a public interface.
//!
//! Status: Phase 0 skeleton. Module bodies arrive in the phase that needs them (brief §6).

pub mod ai_analyzer;
pub mod ai_health;
pub mod live_ws;
pub mod order_tests;
pub mod server;
pub mod telegram;
