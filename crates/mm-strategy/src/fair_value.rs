//! Fair value = blend of local microprice and the lead venue's mid plus an EWMA of the local-minus-
//! lead basis (§1.3). Falls back to local microprice with spreads ×2 when the reference is stale
//! (§4.3).
