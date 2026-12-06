//! Append-only tick files: raw venue messages with our receive timestamp, zstd-compressed.
//!
//! We record the venue's **raw** text rather than parsed events so that replay and the
//! backtester run recorded data through exactly the same connector parsers as live (brief
//! anti-pattern #7), and a parser bug fixed later can be re-run over old data.
//!
//! Layout: `{root}/ticks/{venue}/{YYYY-MM-DD}/{venue}-{YYYYMMDD}T{HH}.mmt.zst`, one file per
//! venue per UTC hour (by receive time).
//!
//! Each file is a sequence of independent zstd frames; each frame holds whole records. A frame
//! is written every `flush_every` or `flush_bytes`, so a crash loses at most that much and the
//! file stays readable up to the last complete frame.
//!
//! Record (little-endian): `len u32 | recv_ns i64 | venue u8 | kind u8 | conn u16 | payload`.
//! `len` counts payload bytes only. Every writer session starts its file with a
//! [`RecordKind::Marker`] record whose payload begins with [`MAGIC`].

use mm_core::{Nanos, Venue};
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const MAGIC: &[u8; 8] = b"MMTICK01";
pub const HEADER_LEN: usize = 16;
/// Refuse absurd records on read (corruption guard). Largest OKX book snapshot is ~40 KB.
pub const MAX_PAYLOAD: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RecordKind {
    /// A text frame received on a WebSocket.
    WsText = 0,
    /// A REST response body.
    RestBody = 1,
    /// Recorder bookkeeping: file open, connect/disconnect, dropped frames.
    Marker = 2,
}

impl RecordKind {
    pub fn from_u8(v: u8) -> Option<RecordKind> {
        match v {
            0 => Some(RecordKind::WsText),
            1 => Some(RecordKind::RestBody),
            2 => Some(RecordKind::Marker),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TickRecord {
    pub recv: Nanos,
    pub venue: Venue,
    pub kind: RecordKind,
    /// Connection id within the venue, so per-socket ordering can be reconstructed.
    pub conn: u16,
    pub payload: Vec<u8>,
}

#[derive(Debug, thiserror::Error)]
pub enum TickError {
    #[error("io: {0}")]
    Io(#[from] io::Error),
    #[error("file does not start with an MMTICK01 marker")]
    BadMagic,
    #[error("corrupt record header (venue {venue}, kind {kind}, len {len})")]
    Corrupt { venue: u8, kind: u8, len: usize },
    #[error("file ends mid-record (crash or still being written); records before this are intact")]
    Truncated,
}

/// Path of the file holding records received at `recv`.
pub fn file_path(root: &Path, venue: Venue, recv: Nanos) -> PathBuf {
    let dt = chrono_utc(recv);
    root.join("ticks")
        .join(venue.as_str())
        .join(format!("{:04}-{:02}-{:02}", dt.0, dt.1, dt.2))
        .join(format!(
            "{}-{:04}{:02}{:02}T{:02}.mmt.zst",
            venue.as_str(),
            dt.0,
            dt.1,
            dt.2,
            dt.3
        ))
}

/// (year, month, day, hour) in UTC without pulling chrono into this crate's API.
fn chrono_utc(t: Nanos) -> (i64, u32, u32, u32) {
    let secs = t.0.div_euclid(1_000_000_000);
    let days = secs.div_euclid(86_400);
    let hour = (secs.rem_euclid(86_400) / 3600) as u32;
    // Civil-from-days (Howard Hinnant), valid for all i64 day counts we will meet.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d, hour)
}

/// Hour bucket used for rotation.
fn hour_key(t: Nanos) -> i64 {
    t.0.div_euclid(3_600_000_000_000)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WriterStats {
    pub records: u64,
    pub raw_bytes: u64,
    pub compressed_bytes: u64,
    pub frames: u64,
    pub files_opened: u64,
}

/// Single-venue tick writer. Not `async`: run it on a dedicated thread.
pub struct TickWriter {
    root: PathBuf,
    venue: Venue,
    level: i32,
    flush_bytes: usize,
    flush_every: Duration,
    buf: Vec<u8>,
    file: Option<(i64, File)>,
    last_flush: Instant,
    stats: WriterStats,
}

impl TickWriter {
    pub fn new(
        root: &Path,
        venue: Venue,
        level: i32,
        flush_bytes: usize,
        flush_every: Duration,
    ) -> TickWriter {
        TickWriter {
            root: root.to_owned(),
            venue,
            level,
            flush_bytes: flush_bytes.max(1),
            flush_every,
            buf: Vec::with_capacity(flush_bytes.max(1) + 64 * 1024),
            file: None,
            last_flush: Instant::now(),
            stats: WriterStats::default(),
        }
    }

    pub fn stats(&self) -> WriterStats {
        self.stats
    }

    pub fn venue(&self) -> Venue {
        self.venue
    }

    /// Append one record, rotating to a new hourly file when `recv` crosses the hour.
    pub fn append(
        &mut self,
        recv: Nanos,
        kind: RecordKind,
        conn: u16,
        payload: &[u8],
    ) -> Result<(), TickError> {
        let key = hour_key(recv);
        if self.file.as_ref().map(|(k, _)| *k) != Some(key) {
            self.flush()?;
            self.open(key, recv)?;
        }
        self.encode(recv, kind, conn, payload);
        if self.buf.len() >= self.flush_bytes {
            self.flush()?;
        }
        Ok(())
    }

    fn encode(&mut self, recv: Nanos, kind: RecordKind, conn: u16, payload: &[u8]) {
        let len = u32::try_from(payload.len()).unwrap_or(u32::MAX);
        self.buf.extend_from_slice(&len.to_le_bytes());
        self.buf.extend_from_slice(&recv.0.to_le_bytes());
        self.buf.push(self.venue.as_u8());
        self.buf.push(kind as u8);
        self.buf.extend_from_slice(&conn.to_le_bytes());
        self.buf.extend_from_slice(&payload[..len as usize]);
        self.stats.records += 1;
        self.stats.raw_bytes += (HEADER_LEN + len as usize) as u64;
    }

    fn open(&mut self, key: i64, recv: Nanos) -> Result<(), TickError> {
        let path = file_path(&self.root, self.venue, recv);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        self.file = Some((key, file));
        self.stats.files_opened += 1;
        let mut marker = MAGIC.to_vec();
        marker.extend_from_slice(b" open");
        self.encode(recv, RecordKind::Marker, 0, &marker);
        Ok(())
    }

    /// Write buffered records as one zstd frame if the time or size threshold has passed.
    pub fn maybe_flush(&mut self) -> Result<(), TickError> {
        if !self.buf.is_empty() && self.last_flush.elapsed() >= self.flush_every {
            self.flush()?;
        }
        Ok(())
    }

    /// Write buffered records as one zstd frame and hand them to the OS.
    pub fn flush(&mut self) -> Result<(), TickError> {
        self.last_flush = Instant::now();
        if self.buf.is_empty() {
            return Ok(());
        }
        let Some((_, file)) = self.file.as_mut() else {
            // Records are only encoded after open(), so an empty file slot means empty buf.
            self.buf.clear();
            return Ok(());
        };
        let frame = zstd::bulk::compress(&self.buf, self.level)?;
        file.write_all(&frame)?;
        file.flush()?;
        self.stats.compressed_bytes += frame.len() as u64;
        self.stats.frames += 1;
        self.buf.clear();
        Ok(())
    }

    /// Flush and fsync. Call on shutdown.
    pub fn close(mut self) -> Result<WriterStats, TickError> {
        self.flush()?;
        if let Some((_, f)) = self.file.take() {
            f.sync_all()?;
        }
        Ok(self.stats)
    }
}

/// Reader over one tick file. Frames are split explicitly so a partial final frame (crash
/// mid-write) is reported as [`TickError::Truncated`] instead of looking like a clean end.
/// Hourly files are tens of MB compressed, so the file is read into memory once.
pub struct TickReader {
    data: Vec<u8>,
    pos: usize,
    frame: Vec<u8>,
    frame_pos: usize,
    first: bool,
    done: bool,
}

impl TickReader {
    pub fn open(path: &Path) -> Result<TickReader, TickError> {
        let mut data = Vec::new();
        BufReader::new(File::open(path)?).read_to_end(&mut data)?;
        Ok(TickReader {
            data,
            pos: 0,
            frame: Vec::new(),
            frame_pos: 0,
            first: true,
            done: false,
        })
    }

    /// Decompress the next frame into `self.frame`. `Ok(false)` at a clean end of file.
    fn next_frame(&mut self) -> Result<bool, TickError> {
        let rest = &self.data[self.pos..];
        if rest.is_empty() {
            return Ok(false);
        }
        let size =
            zstd::zstd_safe::find_frame_compressed_size(rest).map_err(|_| TickError::Truncated)?;
        let frame = &rest[..size];
        let cap = match zstd::zstd_safe::get_frame_content_size(frame) {
            Ok(Some(n)) if (n as usize) <= MAX_PAYLOAD * 4 => n as usize,
            _ => return Err(TickError::Truncated),
        };
        self.frame = zstd::bulk::decompress(frame, cap).map_err(|_| TickError::Truncated)?;
        self.frame_pos = 0;
        self.pos += size;
        Ok(true)
    }

    fn read_record(&mut self) -> Result<Option<TickRecord>, TickError> {
        while self.frame_pos >= self.frame.len() {
            if !self.next_frame()? {
                return Ok(None);
            }
        }
        let buf = &self.frame[self.frame_pos..];
        if buf.len() < HEADER_LEN {
            return Err(TickError::Truncated);
        }
        let hdr = &buf[..HEADER_LEN];
        let len = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
        let recv = i64::from_le_bytes([
            hdr[4], hdr[5], hdr[6], hdr[7], hdr[8], hdr[9], hdr[10], hdr[11],
        ]);
        let (venue, kind) = (Venue::from_u8(hdr[12]), RecordKind::from_u8(hdr[13]));
        let conn = u16::from_le_bytes([hdr[14], hdr[15]]);
        let (Some(venue), Some(kind)) = (venue, kind) else {
            return Err(TickError::Corrupt {
                venue: hdr[12],
                kind: hdr[13],
                len,
            });
        };
        if len > MAX_PAYLOAD || buf.len() < HEADER_LEN + len {
            return Err(TickError::Corrupt {
                venue: hdr[12],
                kind: hdr[13],
                len,
            });
        }
        let payload = buf[HEADER_LEN..HEADER_LEN + len].to_vec();
        self.frame_pos += HEADER_LEN + len;
        Ok(Some(TickRecord {
            recv: Nanos(recv),
            venue,
            kind,
            conn,
            payload,
        }))
    }
}

impl Iterator for TickReader {
    type Item = Result<TickRecord, TickError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let r = self.read_record();
        match &r {
            Ok(Some(rec)) if self.first => {
                self.first = false;
                if rec.kind != RecordKind::Marker || !rec.payload.starts_with(MAGIC) {
                    self.done = true;
                    return Some(Err(TickError::BadMagic));
                }
            }
            Ok(None) | Err(_) => self.done = true,
            Ok(Some(_)) => {}
        }
        r.transpose()
    }
}

/// Tick files for `venue`, optionally one UTC date (`YYYY-MM-DD`), oldest first.
pub fn list_files(root: &Path, venue: Venue, date: Option<&str>) -> io::Result<Vec<PathBuf>> {
    let vdir = root.join("ticks").join(venue.as_str());
    let mut out = Vec::new();
    if !vdir.exists() {
        return Ok(out);
    }
    for day in std::fs::read_dir(&vdir)? {
        let day = day?.path();
        if !day.is_dir() {
            continue;
        }
        if let Some(d) = date
            && day.file_name().and_then(|n| n.to_str()) != Some(d)
        {
            continue;
        }
        for f in std::fs::read_dir(&day)? {
            let f = f?.path();
            if f.extension().and_then(|e| e.to_str()) == Some("zst") {
                out.push(f);
            }
        }
    }
    out.sort();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mm-storage-{name}-{}", std::process::id()));
        let _ignored = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn civil_dates() {
        assert_eq!(chrono_utc(Nanos(0)), (1970, 1, 1, 0));
        // 2026-12-06T18:30:00Z
        assert_eq!(
            chrono_utc(Nanos::from_secs(1_796_581_800)),
            (2026, 12, 6, 18)
        );
        assert_eq!(chrono_utc(Nanos::from_secs(951_782_400)), (2000, 2, 29, 0));
    }

    #[test]
    fn write_rotate_read_back() {
        let root = tmpdir("rt");
        let mut w = TickWriter::new(&root, Venue::Okx, 3, 64, Duration::from_secs(60));
        let h0 = Nanos::from_secs(1_796_576_400); // on an hour boundary
        let mut expected = Vec::new();
        for i in 0..100i64 {
            let t = Nanos(h0.0 + i * 60_000_000_000); // one per minute → spans 2 hours
            let p = format!("{{\"i\":{i}}}");
            w.append(t, RecordKind::WsText, (i % 3) as u16, p.as_bytes())
                .unwrap();
            expected.push((t, p));
        }
        let stats = w.close().unwrap();
        assert_eq!(stats.files_opened, 2);
        let files = list_files(&root, Venue::Okx, None).unwrap();
        assert_eq!(files.len(), 2);
        let mut got = Vec::new();
        for f in files {
            for r in TickReader::open(&f).unwrap() {
                let r = r.unwrap();
                if r.kind == RecordKind::WsText {
                    got.push((r.recv, String::from_utf8(r.payload).unwrap()));
                }
            }
        }
        assert_eq!(got, expected);
        let _ignored = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn truncated_tail_keeps_complete_frames() {
        let root = tmpdir("trunc");
        let mut w = TickWriter::new(&root, Venue::Bybit, 3, 1 << 20, Duration::from_secs(60));
        let t = Nanos::from_secs(1_796_576_400);
        w.append(t, RecordKind::WsText, 0, b"first").unwrap();
        w.flush().unwrap();
        w.append(t, RecordKind::WsText, 0, &[b'x'; 5000]).unwrap();
        let _stats = w.close().unwrap();
        let path = file_path(&root, Venue::Bybit, t);
        let len = std::fs::metadata(&path).unwrap().len();
        let f = OpenOptions::new().write(true).open(&path).unwrap();
        f.set_len(len - 5).unwrap();
        drop(f);
        let recs: Vec<_> = TickReader::open(&path).unwrap().collect();
        assert!(matches!(recs.last(), Some(Err(_))));
        let ok: Vec<_> = recs.into_iter().filter_map(Result::ok).collect();
        assert_eq!(ok.len(), 2); // marker + "first"
        assert_eq!(ok[1].payload, b"first");
        let _ignored = std::fs::remove_dir_all(&root);
    }
}
