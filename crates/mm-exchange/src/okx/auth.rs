//! Request signing (HMAC-SHA256, base64) for REST and the WebSocket login, plus the demo
//! header `x-simulated-trading: 1`. Phase 2. Keys come only from `.env` (guardrail §8.1); the
//! connector refuses to start if the demo/live mode is ambiguous (§4.2).
