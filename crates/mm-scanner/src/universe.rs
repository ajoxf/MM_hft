//! Universe filters: which instruments are even candidates (brief §0.1, §5.2).
//!
//! Rules, in order: USDT-settled linear swap, live, base not on the majors denylist, not in
//! the live top-N by 24 h volume (the big firms' books), and 24 h volume inside the band.

use mm_core::config::Config;
use mm_core::{Instrument, InstrumentKind, InstrumentState};

/// Why an instrument was left out; counted so the operator can see the funnel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Exclusion {
    NotUsdtSwap,
    NotLive,
    MajorDenylist,
    TopNByVolume,
    VolumeTooLow,
    VolumeTooHigh,
    OverCount,
}

#[derive(Clone, Debug, Default)]
pub struct Selection {
    /// Chosen instruments with their 24 h USD volume, highest first.
    pub chosen: Vec<(Instrument, f64)>,
    pub excluded: Vec<(String, Exclusion)>,
}

/// Pick up to `count` candidates from `(instrument, 24h USD volume)` pairs.
pub fn select_candidates(cfg: &Config, all: &[(Instrument, f64)], count: usize) -> Selection {
    let u = &cfg.universe;
    let mut sel = Selection::default();
    let usdt_swap = |i: &Instrument| {
        i.kind == InstrumentKind::Swap && i.settle.map(|s| s.as_str() == "USDT").unwrap_or(false)
    };
    // Top-N is ranked over every USDT swap so a delisted or suspended major still counts.
    let mut ranked: Vec<&(Instrument, f64)> = all.iter().filter(|(i, _)| usdt_swap(i)).collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
    let top_n: Vec<&str> = ranked
        .iter()
        .take(u.majors_denylist_top_n)
        .map(|(i, _)| i.base.as_str())
        .collect();

    let mut ok: Vec<(Instrument, f64)> = Vec::new();
    for (i, vol) in all {
        let reason = if !usdt_swap(i) {
            Some(Exclusion::NotUsdtSwap)
        } else if i.state != InstrumentState::Live {
            Some(Exclusion::NotLive)
        } else if cfg.is_major(i.base.as_str()) {
            Some(Exclusion::MajorDenylist)
        } else if top_n.contains(&i.base.as_str()) {
            Some(Exclusion::TopNByVolume)
        } else if *vol < u.min_volume_24h_usd {
            Some(Exclusion::VolumeTooLow)
        } else if *vol > u.max_volume_24h_usd {
            Some(Exclusion::VolumeTooHigh)
        } else {
            None
        };
        match reason {
            Some(r) => sel.excluded.push((i.id.symbol.as_str().to_owned(), r)),
            None => ok.push((i.clone(), *vol)),
        }
    }
    ok.sort_by(|a, b| b.1.total_cmp(&a.1));
    for (n, item) in ok.into_iter().enumerate() {
        if n < count {
            sel.chosen.push(item);
        } else {
            sel.excluded
                .push((item.0.id.symbol.as_str().to_owned(), Exclusion::OverCount));
        }
    }
    sel
}

#[cfg(test)]
mod tests {
    use super::*;
    use mm_core::{Dec, Grid, InstrumentId, Qty, Symbol, Venue};
    use std::path::Path;

    fn swap(base: &str, state: InstrumentState) -> Instrument {
        Instrument {
            id: InstrumentId::new(
                Venue::Okx,
                Symbol::new(&format!("{base}-USDT-SWAP")).unwrap(),
            ),
            kind: InstrumentKind::Swap,
            base: Symbol::new(base).unwrap(),
            quote: Symbol::new("USDT").unwrap(),
            settle: Some(Symbol::new("USDT").unwrap()),
            tick: Grid::parse("0.0001").unwrap(),
            lot: Grid::parse("1").unwrap(),
            min_size: Qty(1),
            contract_base: Dec::ONE,
            state,
            list_time_ms: 0,
            fee_group: None,
        }
    }

    #[test]
    fn funnel() {
        let mut cfg = Config::load(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config"),
            Vec::new(),
        )
        .unwrap();
        cfg.universe.majors_denylist_top_n = 1;
        let all = vec![
            (swap("BTC", InstrumentState::Live), 9e9), // denylist (and top-1)
            (swap("BIGALT", InstrumentState::Live), 8e9), // #2 by volume: outside top-1, but above the band
            (swap("ARB", InstrumentState::Live), 50e6),
            (swap("OP", InstrumentState::Live), 20e6),
            (swap("TINY", InstrumentState::Live), 1e6),
            (swap("SUSP", InstrumentState::Suspended), 30e6),
        ];
        let sel = select_candidates(&cfg, &all, 1);
        let chosen: Vec<&str> = sel.chosen.iter().map(|(i, _)| i.base.as_str()).collect();
        assert_eq!(chosen, vec!["ARB"]);
        let why = |s: &str| {
            sel.excluded
                .iter()
                .find(|(n, _)| n.starts_with(s))
                .map(|e| e.1)
        };
        assert_eq!(why("BTC"), Some(Exclusion::MajorDenylist));
        assert_eq!(why("BIGALT"), Some(Exclusion::VolumeTooHigh));
        assert_eq!(why("OP"), Some(Exclusion::OverCount));
        assert_eq!(why("TINY"), Some(Exclusion::VolumeTooLow));
        assert_eq!(why("SUSP"), Some(Exclusion::NotLive));
    }
}
