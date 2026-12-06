//! Read-side queries for the monitor's Analysis page, round-trip journal, CSV exports, risk
//! events and the Fee Tier panel. Every function takes its own read connection (the monitor
//! opens one per request on a blocking thread), so the writer is never held up.

use rusqlite::{Connection, params};
use serde_json::{Value, json};

const NS_PER_DAY: i64 = 86_400_000_000_000;

/// Period filter: `[from_ns, to_ns)`, a source (`paper`, `live`, `backtest`) and an optional
/// instrument.
#[derive(Clone, Debug)]
pub struct Filter {
    pub source: String,
    pub from_ns: i64,
    pub to_ns: i64,
    pub inst: Option<String>,
}

impl Filter {
    fn inst_like(&self) -> String {
        self.inst.clone().unwrap_or_else(|| "%".into())
    }
}

/// Fee rates used for the "fees at next tier (what-if)" row.
#[derive(Clone, Copy, Debug)]
pub struct NextTierFees {
    pub maker_bps: f64,
    pub taker_bps: f64,
}

/// Daily net P&L: per run, the change of cumulative net across each UTC day; runs summed.
pub fn daily_pnl(c: &Connection, f: &Filter) -> rusqlite::Result<Vec<(i64, f64)>> {
    let mut st = c.prepare(
        "SELECT run_id, ts_ns, net FROM pnl_points WHERE source = ?1 AND ts_ns >= ?2 AND ts_ns < ?3 ORDER BY run_id, ts_ns",
    )?;
    let rows = st.query_map(params![f.source, f.from_ns, f.to_ns], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, f64>(2)?,
        ))
    })?;
    let mut by_day: std::collections::BTreeMap<i64, f64> = Default::default();
    let mut cur_run = -1;
    let mut last_net = 0.0;
    for row in rows {
        let (run, ts, net) = row?;
        if run != cur_run {
            cur_run = run;
            last_net = 0.0;
        }
        *by_day.entry(ts.div_euclid(NS_PER_DAY)).or_insert(0.0) += net - last_net;
        last_net = net;
    }
    Ok(by_day.into_iter().collect())
}

fn sharpe(d: &[f64]) -> Option<f64> {
    if d.len() < 2 {
        return None;
    }
    let n = d.len() as f64;
    let m = d.iter().sum::<f64>() / n;
    let v = d.iter().map(|x| (x - m).powi(2)).sum::<f64>() / (n - 1.0);
    (v > 0.0).then(|| m / v.sqrt() * 365f64.sqrt())
}

fn day_str(day: i64) -> String {
    chrono::DateTime::from_timestamp(day * 86_400, 0)
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

/// Performance summary for one source over the filter (the Analysis page's Performance
/// Summary column).
pub fn summary(
    c: &Connection,
    f: &Filter,
    capital: f64,
    next: Option<NextTierFees>,
) -> rusqlite::Result<Value> {
    let daily = daily_pnl(c, f)?;
    let nets: Vec<f64> = daily.iter().map(|d| d.1).collect();
    let net: f64 = nets.iter().sum();
    let mut peak = 0.0f64;
    let mut cum = 0.0;
    let mut dd = 0.0f64;
    for x in &nets {
        cum += x;
        peak = peak.max(cum);
        dd = dd.max(peak - cum);
    }
    let (fills, vol, maker_vol, taker_vol, spread, m5usd, fees): (
        i64,
        f64,
        f64,
        f64,
        f64,
        f64,
        f64,
    ) = c.query_row(
        "SELECT COUNT(*), COALESCE(SUM(notional),0),
                COALESCE(SUM(CASE WHEN liquidity='maker' THEN notional END),0),
                COALESCE(SUM(CASE WHEN liquidity='taker' THEN notional END),0),
                COALESCE(SUM(CASE WHEN liquidity='maker' THEN edge_bps*notional/1e4 END),0),
                COALESCE(SUM(m2*notional/1e4),0), COALESCE(SUM(fee),0)
             FROM fills WHERE source=?1 AND ts_ns>=?2 AND ts_ns<?3 AND inst LIKE ?4",
        params![f.source, f.from_ns, f.to_ns, f.inst_like()],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        },
    )?;
    let orders: i64 = c.query_row(
        "SELECT COUNT(*) FROM orders WHERE source=?1 AND ts_ns>=?2 AND ts_ns<?3 AND inst LIKE ?4",
        params![f.source, f.from_ns, f.to_ns, f.inst_like()],
        |r| r.get(0),
    )?;
    let avg_hold: Option<f64> = c.query_row(
        "SELECT AVG(hold_ms) FROM round_trips WHERE source=?1 AND closed_ns>=?2 AND closed_ns<?3 AND inst LIKE ?4",
        params![f.source, f.from_ns, f.to_ns, f.inst_like()],
        |r| r.get(0),
    )?;
    let markout_ratio = if spread > 0.0 {
        Some((-m5usd).max(0.0) / spread)
    } else {
        None
    };
    Ok(json!({
        "net_pnl": net,
        "return_frac": if capital > 0.0 { Some(net / capital) } else { None },
        "sharpe": sharpe(&nets),
        "max_drawdown": dd,
        "winning_days": nets.iter().filter(|x| **x > 0.0).count(),
        "days": nets.len(),
        "worst_day": nets.iter().copied().fold(None, |a: Option<f64>, x| Some(a.map_or(x, |a| a.min(x)))),
        "fills": fills,
        "maker_share": if vol > 0.0 { Some(maker_vol / vol) } else { None },
        "fill_ratio": if orders > 0 { Some(fills as f64 / orders as f64) } else { None },
        "spread_captured": spread,
        "markout_ratio": markout_ratio,
        "avg_hold_ms": avg_hold,
        "fees_paid": fees,
        "fees_next_tier_whatif": next.map(|n| (maker_vol * n.maker_bps + taker_vol * n.taker_bps) / 1e4),
    }))
}

/// Full Analysis page payload.
pub fn analysis(
    c: &Connection,
    f: &Filter,
    compare: Option<&Filter>,
    capital: f64,
    horizons_ms: &[u64],
    next: Option<NextTierFees>,
) -> rusqlite::Result<Value> {
    let summary_v = summary(c, f, capital, next)?;
    let compare_v = match compare {
        Some(cf) => Some(summary(c, cf, capital, next)?),
        None => None,
    };
    // Markout curve.
    let mut buy = Vec::new();
    let mut sell = Vec::new();
    let mut all = Vec::new();
    for h in 0..5 {
        let col = ["m0", "m1", "m2", "m3", "m4"][h];
        let q = format!(
            "SELECT AVG(CASE WHEN side='buy' THEN {col} END), AVG(CASE WHEN side='sell' THEN {col} END), AVG({col})
             FROM fills WHERE source=?1 AND ts_ns>=?2 AND ts_ns<?3 AND inst LIKE ?4"
        );
        let (b, s, a): (Option<f64>, Option<f64>, Option<f64>) = c.query_row(
            &q,
            params![f.source, f.from_ns, f.to_ns, f.inst_like()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        buy.push(b);
        sell.push(s);
        all.push(a);
    }
    let half_ref: Option<f64> = c.query_row(
        "SELECT AVG(edge_bps)/2 FROM fills WHERE source=?1 AND ts_ns>=?2 AND ts_ns<?3 AND inst LIKE ?4 AND liquidity='maker'",
        params![f.source, f.from_ns, f.to_ns, f.inst_like()],
        |r| r.get(0),
    )?;
    // 5 s markout histogram: 3 bps buckets, overflow at both ends.
    let edges: Vec<f64> = (0..22).map(|i| -30.0 + (i as f64 - 1.0) * 3.0).collect();
    let mut counts = vec![0i64; 22];
    {
        let mut st = c.prepare(
            "SELECT m2 FROM fills WHERE source=?1 AND ts_ns>=?2 AND ts_ns<?3 AND inst LIKE ?4 AND m2 IS NOT NULL",
        )?;
        let rows = st.query_map(params![f.source, f.from_ns, f.to_ns, f.inst_like()], |r| {
            r.get::<_, f64>(0)
        })?;
        for m in rows {
            let b = ((m? + 30.0) / 3.0).floor() + 1.0;
            counts[(b.max(0.0) as usize).min(21)] += 1;
        }
    }
    // Attribution.
    let (spread, maker_fees, taker_fees, hedge_edge): (f64, f64, f64, f64) = c.query_row(
        "SELECT COALESCE(SUM(CASE WHEN liquidity='maker' THEN edge_bps*notional/1e4 END),0),
                COALESCE(SUM(CASE WHEN liquidity='maker' THEN fee END),0),
                COALESCE(SUM(CASE WHEN liquidity='taker' THEN fee END),0),
                COALESCE(SUM(CASE WHEN liquidity='taker' THEN edge_bps*notional/1e4 END),0)
         FROM fills WHERE source=?1 AND ts_ns>=?2 AND ts_ns<?3 AND inst LIKE ?4",
        params![f.source, f.from_ns, f.to_ns, f.inst_like()],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    let net = summary_v["net_pnl"].as_f64().unwrap_or(0.0);
    let attribution = json!({
        "spread_capture": spread,
        "maker_fees": maker_fees,
        "taker_fees": taker_fees,
        "hedge_edge": hedge_edge,
        "inventory_mtm": net + maker_fees + taker_fees - spread - hedge_edge,
        "funding": 0.0,
        "net": net,
    });
    // Per instrument.
    let mut instruments = Vec::new();
    {
        let mut st = c.prepare(
            "SELECT f.inst, COUNT(*), SUM(f.notional),
                    COALESCE(SUM(CASE WHEN f.liquidity='maker' THEN f.edge_bps*f.notional/1e4 END),0),
                    COALESCE(SUM(f.m2*f.notional/1e4),0), SUM(f.fee),
                    MAX(ABS(f.inv_after*f.px))
             FROM fills f WHERE f.source=?1 AND f.ts_ns>=?2 AND f.ts_ns<?3 AND f.inst LIKE ?4
             GROUP BY f.inst ORDER BY SUM(f.notional) DESC",
        )?;
        let rows = st.query_map(params![f.source, f.from_ns, f.to_ns, f.inst_like()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, f64>(2)?,
                r.get::<_, f64>(3)?,
                r.get::<_, f64>(4)?,
                r.get::<_, f64>(5)?,
                r.get::<_, Option<f64>>(6)?,
            ))
        })?;
        for row in rows {
            let (inst, n, vol, sp, m5, fee, max_inv) = row?;
            let (hold, rt_net): (Option<f64>, Option<f64>) = c.query_row(
                "SELECT AVG(hold_ms), SUM(net) FROM round_trips WHERE source=?1 AND closed_ns>=?2 AND closed_ns<?3 AND inst=?4",
                params![f.source, f.from_ns, f.to_ns, inst],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let mr = if sp > 0.0 {
                Some((-m5).max(0.0) / sp)
            } else {
                None
            };
            let status = match mr {
                Some(x) if x > 0.7 => "AUTO-DROP WATCH",
                _ => "ACTIVE",
            };
            instruments.push(json!({
                "inst": inst, "fills": n, "volume": vol, "spread_captured": sp,
                "markout_ratio": mr, "avg_hold_ms": hold, "max_inv_usd": max_inv, "max_inv_pct": Value::Null,
                "fees": fee, "net_pnl": rt_net, "score": Value::Null, "status": status,
            }));
        }
    }
    // Net by hour of day (round trips closed in that UTC hour).
    let mut hourly = vec![0.0f64; 24];
    let mut hourly_n = [0u32; 24];
    {
        let mut st = c.prepare(
            "SELECT closed_ns, net FROM round_trips WHERE source=?1 AND closed_ns>=?2 AND closed_ns<?3 AND inst LIKE ?4",
        )?;
        let rows = st.query_map(params![f.source, f.from_ns, f.to_ns, f.inst_like()], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?))
        })?;
        for row in rows {
            let (ts, n) = row?;
            let h = (ts.rem_euclid(NS_PER_DAY) / 3_600_000_000_000) as usize;
            hourly[h.min(23)] += n;
            hourly_n[h.min(23)] += 1;
        }
    }
    let takeaway = {
        // Only hours that closed at least one round trip compete for best/worst.
        let active: Vec<(usize, f64)> = hourly
            .iter()
            .copied()
            .enumerate()
            .filter(|(h, _)| hourly_n[*h] > 0)
            .collect();
        let best = active.iter().copied().max_by(|a, b| a.1.total_cmp(&b.1));
        let worst = active.iter().copied().min_by(|a, b| a.1.total_cmp(&b.1));
        match (best, worst) {
            (Some((bi, bv)), Some((wi, wv))) if active.len() > 1 => format!(
                "Best hour {bi:02}:00 UTC ({bv:+.2} USD); worst {wi:02}:00 UTC ({wv:+.2} USD)."
            ),
            (Some((bi, bv)), _) => {
                format!("Only {bi:02}:00 UTC has closed round trips so far ({bv:+.2} USD).")
            }
            _ => "No closed round trips in the period.".to_owned(),
        }
    };
    let daily = daily_pnl(c, f)?
        .into_iter()
        .map(|(d, n)| json!({"date": day_str(d), "net": n}))
        .collect::<Vec<_>>();
    Ok(json!({
        "source": f.source,
        "summary": summary_v,
        "compare": compare_v,
        "markout_curve": {
            "horizons_ms": horizons_ms, "buy": buy, "sell": sell, "all": all,
            "half_spread_ref_bps": half_ref,
        },
        "markout_hist": {"edges": edges, "counts": counts},
        "attribution": attribution,
        "instruments": instruments,
        "hourly": hourly,
        "hourly_takeaway": takeaway,
        "daily": daily,
    }))
}

pub fn round_trips_page(
    c: &Connection,
    f: &Filter,
    page: i64,
    limit: i64,
) -> rusqlite::Result<Value> {
    let total: i64 = c.query_row(
        "SELECT COUNT(*) FROM round_trips WHERE source=?1 AND closed_ns>=?2 AND closed_ns<?3 AND inst LIKE ?4",
        params![f.source, f.from_ns, f.to_ns, f.inst_like()],
        |r| r.get(0),
    )?;
    let limit = limit.clamp(1, 500);
    let off = (page.max(1) - 1) * limit;
    let mut st = c.prepare(
        "SELECT opened_ns, closed_ns, inst, side, qty_base, entry_vwap, exit_vwap, hold_ms, gross, fees, net, net_bps, exit_reason, fills
         FROM round_trips WHERE source=?1 AND closed_ns>=?2 AND closed_ns<?3 AND inst LIKE ?4
         ORDER BY closed_ns DESC LIMIT ?5 OFFSET ?6",
    )?;
    let rows = st
        .query_map(
            params![f.source, f.from_ns, f.to_ns, f.inst_like(), limit, off],
            |r| {
                Ok(json!({
                    "opened_ns": r.get::<_, i64>(0)?, "closed_ns": r.get::<_, i64>(1)?,
                    "inst": r.get::<_, String>(2)?, "side": r.get::<_, String>(3)?,
                    "qty_base": r.get::<_, f64>(4)?, "entry_vwap": r.get::<_, f64>(5)?,
                    "exit_vwap": r.get::<_, f64>(6)?, "hold_ms": r.get::<_, f64>(7)?,
                    "gross": r.get::<_, f64>(8)?, "fees": r.get::<_, f64>(9)?,
                    "net": r.get::<_, f64>(10)?, "net_bps": r.get::<_, f64>(11)?,
                    "exit_reason": r.get::<_, String>(12)?, "fills": r.get::<_, i64>(13)?,
                }))
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!({"total": total, "rows": rows}))
}

fn csv_escape(s: &str) -> String {
    if s.contains([',', '"', '\n']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_owned()
    }
}

/// CSV of a query whose columns are all printable.
fn query_csv(c: &Connection, sql: &str, f: &Filter) -> rusqlite::Result<String> {
    let mut st = c.prepare(sql)?;
    let names: Vec<String> = st.column_names().map(|s| s.to_string()).collect();
    let n = names.len();
    let mut out = names.join(",");
    out.push('\n');
    let mut rows = st.query(params![f.source, f.from_ns, f.to_ns, f.inst_like()])?;
    while let Some(r) = rows.next()? {
        for i in 0..n {
            if i > 0 {
                out.push(',');
            }
            let v: rusqlite::types::Value = r.get(i)?;
            let s = match v {
                rusqlite::types::Value::Null => String::new(),
                rusqlite::types::Value::Integer(x) => x.to_string(),
                rusqlite::types::Value::Real(x) => x.to_string(),
                rusqlite::types::Value::Text(t) => csv_escape(&t),
                rusqlite::types::Value::Blob(_) => String::new(),
            };
            out.push_str(&s);
        }
        out.push('\n');
    }
    Ok(out)
}

pub fn round_trips_csv(c: &Connection, f: &Filter) -> rusqlite::Result<String> {
    query_csv(
        c,
        "SELECT opened_ns, closed_ns, inst, side, qty_base, entry_vwap, exit_vwap, hold_ms, gross, fees, net, net_bps, exit_reason, fills
         FROM round_trips WHERE source=?1 AND closed_ns>=?2 AND closed_ns<?3 AND inst LIKE ?4 ORDER BY closed_ns",
        f,
    )
}

pub fn fills_csv(c: &Connection, f: &Filter) -> rusqlite::Result<String> {
    query_csv(
        c,
        "SELECT id, ts_ns, inst, side, px, qty_base, notional, liquidity, fee, reason, mid, fair_value, edge_bps,
                inv_before, inv_after, regime, quote_age_ms, ack_us, cl_ord_id, m0, m1, m2, m3, m4
         FROM fills WHERE source=?1 AND ts_ns>=?2 AND ts_ns<?3 AND inst LIKE ?4 ORDER BY ts_ns",
        f,
    )
}

pub fn risk_events(c: &Connection, limit: i64) -> rusqlite::Result<Value> {
    let mut st = c.prepare(
        "SELECT ts_ns, severity, trigger, scope, message, action FROM risk_events ORDER BY ts_ns DESC LIMIT ?1",
    )?;
    let rows = st
        .query_map(params![limit.clamp(1, 1000)], |r| {
            Ok(json!({
                "ts_ms": r.get::<_, i64>(0)? / 1_000_000, "severity": r.get::<_, String>(1)?,
                "trigger": r.get::<_, String>(2)?, "scope": r.get::<_, String>(3)?,
                "message": r.get::<_, String>(4)?, "action": r.get::<_, String>(5)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!({"rows": rows}))
}

/// (maker volume, taker volume) in USD over `[from_ns, to_ns)` for a source.
pub fn volume(
    c: &Connection,
    source: &str,
    from_ns: i64,
    to_ns: i64,
) -> rusqlite::Result<(f64, f64)> {
    c.query_row(
        "SELECT COALESCE(SUM(CASE WHEN liquidity='maker' THEN notional END),0),
                COALESCE(SUM(CASE WHEN liquidity='taker' THEN notional END),0)
         FROM fills WHERE source=?1 AND ts_ns>=?2 AND ts_ns<?3",
        params![source, from_ns, to_ns],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
}

/// Newest AI insights for the panel.
pub fn ai_insights(c: &Connection, limit: i64) -> rusqlite::Result<Value> {
    let mut st = c.prepare(
        "SELECT id, ts_ns, kind, confidence, finding, recommendation, applicable, status FROM ai_insights
         WHERE status = 'new' ORDER BY ts_ns DESC LIMIT ?1",
    )?;
    let rows = st
        .query_map(params![limit.clamp(1, 500)], |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?, "ts_ms": r.get::<_, i64>(1)? / 1_000_000,
                "type": r.get::<_, String>(2)?, "confidence": r.get::<_, Option<f64>>(3)?,
                "finding": r.get::<_, Option<String>>(4)?, "recommendation": r.get::<_, Option<String>>(5)?,
                "applicable": r.get::<_, i64>(6)? != 0, "status": r.get::<_, String>(7)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Value::Array(rows))
}

/// Record the operator's decision on an insight (short-lived write connection).
pub fn set_ai_insight_status(
    path: &std::path::Path,
    id: i64,
    status: &str,
) -> Result<bool, crate::journal::JournalError> {
    let c = crate::journal::open(path)?;
    let n = c.execute(
        "UPDATE ai_insights SET status = ?1 WHERE id = ?2",
        params![status, id],
    )?;
    Ok(n > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::{JournalMsg, JournalWriter};
    use mm_analytics::RoundTrip;
    use mm_core::Side;

    #[test]
    fn analysis_payload() {
        let dir = std::env::temp_dir().join(format!("mma-{}", std::process::id()));
        let path = dir.join("j.sqlite");
        let (w, tx) = JournalWriter::start(&path, "paper", 0, "{}", 64).unwrap();
        let day = NS_PER_DAY * 20_000;
        for (i, m5) in [(1u64, -1.0), (2, 2.0), (3, -4.0)] {
            let mut f = crate::journal::tests_support::fill(i, day + i as i64, "A", Side::Buy);
            f.markouts[2] = Some(m5);
            tx.try_send(JournalMsg::Fill(Box::new(f))).unwrap();
            tx.try_send(JournalMsg::Markout {
                fill_id: i,
                horizon: 2,
                bps: m5,
            })
            .unwrap();
        }
        tx.try_send(JournalMsg::RoundTrip(Box::new(RoundTrip {
            opened_ns: day,
            closed_ns: day + 3_600_000_000_000 * 5,
            inst: "A".into(),
            side: Side::Buy,
            qty_base: 100.0,
            entry_vwap: 1.0,
            exit_vwap: 1.01,
            hold_ms: 1000.0,
            gross: 1.0,
            fees: 0.1,
            net: 0.9,
            net_bps: 90.0,
            exit_reason: "OFFSET_FILL".into(),
            fills: 2,
        })))
        .unwrap();
        for (k, net) in [(0, 0.0), (1, 5.0), (2, 3.0)] {
            tx.try_send(JournalMsg::Pnl {
                ts_ns: day + k * NS_PER_DAY,
                net,
                spread_income: 0.0,
                equity: 0.0,
            })
            .unwrap();
        }
        drop(tx);
        w.join().unwrap();
        let c = crate::journal::open(&path).unwrap();
        let f = Filter {
            source: "paper".into(),
            from_ns: 0,
            to_ns: i64::MAX,
            inst: None,
        };
        let a = analysis(
            &c,
            &f,
            None,
            50_000.0,
            &[100, 1000, 5000, 30000, 60000],
            Some(NextTierFees {
                maker_bps: 0.5,
                taker_bps: 2.6,
            }),
        )
        .unwrap();
        assert_eq!(a["summary"]["fills"], 3);
        assert_eq!(a["summary"]["net_pnl"], 3.0);
        assert_eq!(a["summary"]["days"], 3);
        assert_eq!(a["summary"]["max_drawdown"], 2.0);
        assert_eq!(a["markout_curve"]["all"][2], -1.0);
        assert_eq!(
            a["markout_hist"]["counts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_i64().unwrap())
                .sum::<i64>(),
            3
        );
        assert_eq!(a["hourly"][5], 0.9);
        assert_eq!(a["instruments"][0]["fills"], 3);
        let p = round_trips_page(&c, &f, 1, 50).unwrap();
        assert_eq!(p["total"], 1);
        let csv = fills_csv(&c, &f).unwrap();
        assert_eq!(csv.lines().count(), 4);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
