//! Order-intent write-ahead log (guardrail §8.6: every write intent is persisted before it is
//! sent). The engine appends each action as one JSON line and flushes the batch to the OS
//! before handing it to the connector, so a crash can never leave an order on the venue that no
//! local record mentions. Start-up reconciliation reads the venue, not this file; the file is
//! the audit trail that explains any orphan.

use mm_core::{Nanos, OrderAction};
use serde::Serialize;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

#[derive(Serialize)]
struct Line<'a> {
    ts_ns: i64,
    action: &'a OrderAction,
}

pub struct IntentLog {
    dir: PathBuf,
    day: i64,
    w: Option<BufWriter<File>>,
    pub written: u64,
}

impl IntentLog {
    pub fn new(dir: &Path) -> std::io::Result<IntentLog> {
        std::fs::create_dir_all(dir)?;
        Ok(IntentLog {
            dir: dir.to_owned(),
            day: -1,
            w: None,
            written: 0,
        })
    }

    fn writer(&mut self, now: Nanos) -> std::io::Result<&mut BufWriter<File>> {
        let day = now.0.div_euclid(86_400_000_000_000);
        if day != self.day || self.w.is_none() {
            if let Some(w) = self.w.as_mut() {
                w.flush()?;
            }
            let path = self.dir.join(format!("intents-{}.jsonl", now.fmt_date()));
            let f = OpenOptions::new().create(true).append(true).open(path)?;
            self.w = Some(BufWriter::with_capacity(1 << 16, f));
            self.day = day;
        }
        self.w
            .as_mut()
            .ok_or_else(|| std::io::Error::other("intent log not open"))
    }

    /// Append a batch and flush it to the OS. Call before sending the batch.
    pub fn append(&mut self, actions: &[OrderAction], now: Nanos) -> std::io::Result<()> {
        if actions.is_empty() {
            return Ok(());
        }
        let w = self.writer(now)?;
        for a in actions {
            serde_json::to_writer(
                &mut *w,
                &Line {
                    ts_ns: now.0,
                    action: a,
                },
            )
            .map_err(std::io::Error::other)?;
            w.write_all(b"\n")?;
        }
        w.flush()?;
        self.written += actions.len() as u64;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appends_lines() {
        let dir = std::env::temp_dir().join(format!("mmi-{}", std::process::id()));
        let mut l = IntentLog::new(&dir).unwrap();
        let now = Nanos::from_secs(1_800_000_000);
        l.append(&[OrderAction::CancelAll { inst: None }], now)
            .unwrap();
        l.append(&[OrderAction::CancelAll { inst: None }], now)
            .unwrap();
        let f = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap();
        let text = std::fs::read_to_string(f.path()).unwrap();
        assert_eq!(text.lines().count(), 2);
        assert!(text.contains("CancelAll"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
