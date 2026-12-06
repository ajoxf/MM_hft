use super::*;
use mm_core::{
    BookUpdate, BookUpdateKind, Dec, Grid, InstrumentKind, InstrumentState, OrderReason, Symbol,
    TradePrint, Venue,
};

fn inst() -> Instrument {
    Instrument {
        id: InstrumentId::new(Venue::Okx, Symbol::new("ARB-USDT-SWAP").unwrap()),
        kind: InstrumentKind::Swap,
        base: Symbol::new("ARB").unwrap(),
        quote: Symbol::new("USDT").unwrap(),
        settle: None,
        tick: Grid::parse("0.0001").unwrap(),
        lot: Grid::parse("1").unwrap(),
        min_size: Qty(1),
        contract_base: Dec::new(1, 0),
        state: InstrumentState::Live,
        list_time_ms: 0,
        fee_group: Some(1),
    }
}

fn book(bid: i64, bq: i64, ask: i64, aq: i64, t: i64) -> MarketEvent {
    MarketEvent::Book(BookUpdate {
        inst: inst().id,
        kind: BookUpdateKind::Snapshot,
        prev_seq: None,
        seq: t,
        bids: vec![(Px(bid), Qty(bq)), (Px(bid - 1), Qty(100))],
        asks: vec![(Px(ask), Qty(aq)), (Px(ask + 1), Qty(100))],
        exch_ts: Nanos(t),
        recv_ts: Nanos(t),
    })
}

fn trade(px: i64, q: i64, taker: Side, t: i64) -> MarketEvent {
    MarketEvent::Trade(TradePrint {
        inst: inst().id,
        px: Px(px),
        qty: Qty(q),
        taker_side: taker,
        trade_id: 1,
        exch_ts: Nanos(t),
        recv_ts: Nanos(t),
    })
}

fn req(id: &str, side: Side, px: i64, q: i64, ty: OrdType) -> OrderRequest {
    OrderRequest {
        cl_ord_id: ClOrdId::parse(id).unwrap(),
        inst: inst().id,
        side,
        ord_type: ty,
        px: Some(Px(px)),
        qty: Qty(q),
        reduce_only: false,
        reason: if ty == OrdType::PostOnly {
            OrderReason::Quote
        } else {
            OrderReason::AggressiveHedge
        },
    }
}

fn run(s: &mut SimExchange, t: i64) -> Vec<ExecEvent> {
    s.advance(Nanos(t));
    let mut v = Vec::new();
    s.poll(Nanos(t), &mut v);
    v
}

fn sim() -> SimExchange {
    let mut s = SimExchange::new(1.0, 0.8, 2.7); // 1 ms each way
    s.add_instrument(inst());
    s.on_market(&book(9999, 50, 10001, 50, 0));
    s
}

#[test]
fn queue_position_then_fill() {
    let mut s = sim();
    s.submit(
        OrderAction::Place(req("b1", Side::Buy, 9999, 10, OrdType::PostOnly)),
        Nanos(0),
    );
    let ev = run(&mut s, 2_000_000);
    assert!(matches!(ev[0], ExecEvent::Accepted { .. }));
    let id = ClOrdId::parse("b1").unwrap();
    assert_eq!(s.queue_ahead(id), Some(50.0));
    // 30 traded at our price: queue 20 ahead.
    s.on_market(&trade(9999, 30, Side::Sell, 3_000_000));
    assert_eq!(s.queue_ahead(id), Some(20.0));
    // Book shows level 50 → 10: 30 traded + 10 cancelled; cancels pro rata (20/50 of 10 = 4).
    s.on_market(&book(9999, 10, 10001, 50, 4_000_000));
    assert_eq!(s.queue_ahead(id), Some(10.0)); // clamped to level size
    // 15 more at our price: 10 ahead consumed, 5 fill us.
    s.on_market(&trade(9999, 15, Side::Sell, 5_000_000));
    let ev = run(&mut s, 7_000_000);
    match ev[0] {
        ExecEvent::Filled { fill, leaves } => {
            assert_eq!((fill.qty, leaves), (Qty(5), Qty(5)));
            assert_eq!(fill.liquidity, Liquidity::Maker);
            assert!((fill.fee - 0.9999 * 5.0 * 0.8e-4).abs() < 1e-12);
        }
        e => panic!("{e:?}"),
    }
    // A trade through our price fills the rest.
    s.on_market(&trade(9998, 1, Side::Sell, 8_000_000));
    let ev = run(&mut s, 10_000_000);
    assert!(matches!(ev[0], ExecEvent::Filled { leaves: Qty(0), .. }));
    assert_eq!(s.resting_count(), 0);
}

#[test]
fn post_only_cross_and_taker() {
    let mut s = sim();
    s.submit(
        OrderAction::Place(req("x1", Side::Buy, 10001, 5, OrdType::PostOnly)),
        Nanos(0),
    );
    let ev = run(&mut s, 2_000_000);
    assert!(matches!(
        ev[0],
        ExecEvent::Rejected {
            reason: RejectReason::PostOnlyCross,
            ..
        }
    ));
    s.submit(
        OrderAction::Place(req("x2", Side::Buy, 10002, 80, OrdType::Ioc)),
        Nanos(2_000_000),
    );
    let ev = run(&mut s, 4_000_000);
    // Accepted, 50 @10001, 30 @10002 (taker).
    assert_eq!(ev.len(), 3);
    match ev[2] {
        ExecEvent::Filled { fill, leaves } => {
            assert_eq!((fill.px, fill.qty, leaves), (Px(10002), Qty(30), Qty(0)));
            assert_eq!(fill.liquidity, Liquidity::Taker);
        }
        e => panic!("{e:?}"),
    }
    assert_eq!(s.account_state().positions[0].1, Qty(80));
}

#[test]
fn cancel_amend_and_book_cross() {
    let mut s = sim();
    s.submit(
        OrderAction::Place(req("a1", Side::Sell, 10003, 10, OrdType::PostOnly)),
        Nanos(0),
    );
    run(&mut s, 2_000_000);
    let id = ClOrdId::parse("a1").unwrap();
    s.submit(
        OrderAction::Amend {
            inst: inst().id,
            cl_ord_id: id,
            new_px: None,
            new_qty: Some(Qty(6)),
        },
        Nanos(2_000_000),
    );
    let ev = run(&mut s, 4_000_000);
    assert!(matches!(ev[0], ExecEvent::Amended { qty: Qty(6), .. }));
    // Bid moves up onto our ask: we are filled as maker.
    s.on_market(&book(10003, 20, 10004, 20, 5_000_000));
    let ev = run(&mut s, 7_000_000);
    assert!(matches!(ev[0], ExecEvent::Filled { leaves: Qty(0), .. }));
    s.submit(
        OrderAction::Cancel {
            inst: inst().id,
            cl_ord_id: id,
        },
        Nanos(7_000_000),
    );
    let ev = run(&mut s, 9_000_000);
    assert!(matches!(ev[0], ExecEvent::CancelRejected { .. }));
    // Cancel-all.
    s.submit(
        OrderAction::Place(req("c1", Side::Buy, 10000, 1, OrdType::PostOnly)),
        Nanos(9_000_000),
    );
    s.submit(
        OrderAction::Place(req("c2", Side::Buy, 9999, 1, OrdType::PostOnly)),
        Nanos(9_000_000),
    );
    run(&mut s, 11_000_000);
    s.cancel_all_now(Nanos(11_000_000));
    let ev = run(&mut s, 13_000_000);
    assert_eq!(
        ev.iter()
            .filter(|e| matches!(e, ExecEvent::Cancelled { .. }))
            .count(),
        2
    );
}
