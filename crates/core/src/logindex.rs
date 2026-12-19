//! A fast index of a raw combat log: the M+ keys and raid boss pulls in it,
//! each with the byte range that `analyze_entries` (in `lib.rs`) feeds to the
//! analyzer, so a front end can list a 300 MB log and analyse only what's picked.
//!
//! The index mirrors how `Analyzer::feed` opens and closes fights, on the few
//! events that matter: `CHALLENGE_MODE_START/END`, `ENCOUNTER_START/END`
//! (nested inside a key they are its bosses), `ZONE_CHANGE` (leaving the
//! instance ends an abandoned key or pull), `COMBAT_LOG_VERSION` (written again
//! at every zone change; a range is analysed after the last one before it) and
//! `COMBATANT_INFO` (the group). Every other line is skipped after a peek at its
//! event name, except while a group member still has no name: then the source
//! GUID of each line is checked.
//!
//! The game writes a spurious all-zero `CHALLENGE_MODE_END` just before each
//! `CHALLENGE_MODE_START`; an END with no key open is ignored, as the analyzer
//! does.

use crate::combatlog::{parse_timestamp, split_fields};
use serde::{Deserialize, Serialize};
use std::io::BufRead;

/// Fights shorter than this are dropped by the analyzer, so the index skips them too.
const MIN_DURATION_MS: i64 = 5_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    Key,
    Boss,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "result")]
pub enum Outcome {
    /// Key completed (in time or not: the pack's timer decides), with the run time.
    Completed {
        time_ms: u64,
    },
    /// Key left, reset or ended without completion.
    Abandoned,
    Kill,
    Wipe,
    /// Still running at the end of the log (the log is being written).
    Open,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub guid: String,
    /// As logged ("Name-Realm-Region"); empty until seen as an event source.
    pub name: String,
    pub spec_id: u32,
}

impl Member {
    /// The character name without realm.
    pub fn short_name(&self) -> &str {
        self.name.split('-').next().unwrap_or(&self.name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub kind: EntryKind,
    /// Byte range in the file: from the start line to the end of the closing
    /// line (or the start of the line that closes it, or EOF).
    pub start: u64,
    pub end: u64,
    /// The last `COMBAT_LOG_VERSION` line before `start`: the parser learns
    /// advanced logging from it.
    pub header: Option<String>,
    /// When the next fight's start closed this one: the analyzer closes it at
    /// that time, so `analyze_entries` does too.
    pub close_ts: Option<i64>,
    /// Dungeon or encounter name.
    pub name: String,
    /// Keystone map ID or encounter ID.
    pub id: u32,
    /// Keystone level (keys).
    pub level: u32,
    pub affixes: Vec<u32>,
    /// Difficulty ID and group size (boss pulls).
    pub difficulty: u32,
    pub group_size: u32,
    /// The start line's own date and time ("11/23/2026 18:42"), in the
    /// log's local time, for display.
    pub started: String,
    /// Unix ms (UTC) of the start line, and of the last line in the entry.
    pub start_ts: i64,
    pub end_ts: i64,
    pub outcome: Outcome,
    /// Bosses engaged during a key, in order.
    pub bosses: Vec<String>,
    pub group: Vec<Member>,
}

impl Entry {
    pub fn duration_ms(&self) -> i64 {
        self.end_ts - self.start_ts
    }
}

/// The index of one log, resumable when the log grows.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Index {
    /// Closed entries, then at most one `Open` entry.
    pub entries: Vec<Entry>,
    /// Bytes scanned.
    pub len: u64,
    /// Where to resume when the log grows: the start of the open entry (it's
    /// scanned again), else `len`.
    pub resume: u64,
    /// The last header before `resume`.
    pub resume_header: Option<String>,
}

impl Index {
    /// Index a log from the start.
    pub fn scan<R: BufRead>(r: R) -> std::io::Result<Index> {
        Scanner::new(0, None).run(r)
    }

    /// Continue after the log grew: `r` must be positioned at `self.resume`.
    pub fn resume<R: BufRead>(self, r: R) -> std::io::Result<Index> {
        let mut s = Scanner::new(self.resume, self.resume_header.clone());
        s.done = self.entries;
        s.done.retain(|e| e.outcome != Outcome::Open);
        s.run(r)
    }
}

struct Scanner {
    pos: u64,
    header: Option<String>,
    open: Option<Entry>,
    /// The header that was current when `open` started.
    open_header: Option<String>,
    done: Vec<Entry>,
    /// Last timestamp of any line inside the open entry.
    last_ts: i64,
}

/// The event name of a raw line: the bytes after the double space up to the first comma.
fn event_name(line: &[u8]) -> Option<&[u8]> {
    let i = line.windows(2).position(|w| w == b"  ")?;
    let rest = &line[i + 2..];
    let j = rest.iter().position(|&b| b == b',').unwrap_or(rest.len());
    Some(&rest[..j])
}

fn timestamp(line: &[u8]) -> Option<i64> {
    let i = line.windows(2).position(|w| w == b"  ")?;
    parse_timestamp(std::str::from_utf8(&line[..i]).ok()?)
}

/// "11/23/2026 18:42:42.406-6" → "11/23/2026 18:42".
fn started(ts: &str) -> String {
    match ts.rfind(':') {
        Some(i) => ts[..i].to_string(),
        None => ts.to_string(),
    }
}

fn unquote(s: &str) -> &str {
    s.strip_prefix('"')
        .and_then(|x| x.strip_suffix('"'))
        .unwrap_or(s)
}

fn num(s: Option<&&str>) -> u32 {
    s.and_then(|v| v.trim().parse().ok()).unwrap_or(0)
}

fn trim_eol(line: &[u8]) -> &[u8] {
    let mut n = line.len();
    while n > 0 && matches!(line[n - 1], b'\n' | b'\r') {
        n -= 1;
    }
    &line[..n]
}

impl Scanner {
    fn new(pos: u64, header: Option<String>) -> Scanner {
        Scanner {
            pos,
            header,
            open: None,
            open_header: None,
            done: vec![],
            last_ts: 0,
        }
    }

    fn run<R: BufRead>(mut self, mut r: R) -> std::io::Result<Index> {
        let mut buf = Vec::with_capacity(1024);
        loop {
            buf.clear();
            let n = r.read_until(b'\n', &mut buf)? as u64;
            if n == 0 {
                break;
            }
            // A partial last line (no newline yet) is left for the next resume.
            if buf.last() != Some(&b'\n') {
                break;
            }
            let start = self.pos;
            self.pos += n;
            self.line(trim_eol(&buf), start, self.pos);
        }
        let len = self.pos;
        let mut resume = len;
        let mut resume_header = self.header.clone();
        if let Some(mut e) = self.open.take() {
            resume = e.start;
            resume_header = self.open_header.take();
            e.end = len;
            e.end_ts = self.last_ts.max(e.start_ts);
            e.outcome = Outcome::Open;
            self.done.push(e);
        }
        self.done.retain(|e| e.duration_ms() >= MIN_DURATION_MS);
        Ok(Index {
            entries: self.done,
            len,
            resume,
            resume_header,
        })
    }

    fn close(&mut self, end: u64, close_ts: Option<i64>, outcome: Outcome) {
        if let Some(mut e) = self.open.take() {
            e.end = end;
            e.close_ts = close_ts;
            e.end_ts = close_ts.unwrap_or(self.last_ts).max(e.start_ts);
            e.outcome = outcome;
            self.done.push(e);
        }
    }

    fn begin(&mut self, e: Entry) {
        self.open_header = self.header.clone();
        self.last_ts = e.start_ts;
        self.open = Some(e);
    }

    /// One line, without its line ending, spanning `start..end` in the file.
    fn line(&mut self, line: &[u8], start: u64, end: u64) {
        let Some(ev) = event_name(line) else { return };
        let interesting = matches!(
            ev,
            b"COMBAT_LOG_VERSION"
                | b"CHALLENGE_MODE_START"
                | b"CHALLENGE_MODE_END"
                | b"ENCOUNTER_START"
                | b"ENCOUNTER_END"
                | b"ZONE_CHANGE"
                | b"COMBATANT_INFO"
        );
        if !interesting {
            if let Some(o) = &mut self.open {
                if o.group.iter().any(|m| m.name.is_empty()) {
                    name_member(o, line);
                }
                if let Some(ts) = timestamp(line) {
                    self.last_ts = ts;
                }
            }
            return;
        }
        let text = String::from_utf8_lossy(line);
        let Some((ts_str, payload)) = text.split_once("  ") else {
            return;
        };
        let Some(ts) = parse_timestamp(ts_str) else {
            return;
        };
        let f = split_fields(payload);
        let header = self.header.clone();
        let blank = |kind| Entry {
            kind,
            start,
            end,
            header: header.clone(),
            close_ts: None,
            name: String::new(),
            id: 0,
            level: 0,
            affixes: vec![],
            difficulty: 0,
            group_size: 0,
            started: started(ts_str),
            start_ts: ts,
            end_ts: ts,
            outcome: Outcome::Open,
            bosses: vec![],
            group: vec![],
        };
        match ev {
            b"COMBAT_LOG_VERSION" => self.header = Some(text.to_string()),
            b"CHALLENGE_MODE_START" => {
                self.close(start, Some(ts), Outcome::Abandoned);
                let mut e = blank(EntryKind::Key);
                e.name = unquote(f.get(1).unwrap_or(&"")).to_string();
                e.id = num(f.get(2));
                e.level = num(f.get(4));
                e.affixes = f
                    .get(5)
                    .map(|s| {
                        s.trim_matches(['[', ']'])
                            .split(',')
                            .filter_map(|a| a.trim().parse().ok())
                            .collect()
                    })
                    .unwrap_or_default();
                self.begin(e);
            }
            b"CHALLENGE_MODE_END" => {
                if self.open.as_ref().map(|o| o.kind) == Some(EntryKind::Key) {
                    self.last_ts = ts;
                    let outcome = if f.get(2) == Some(&"1") {
                        Outcome::Completed {
                            time_ms: f.get(4).and_then(|v| v.parse().ok()).unwrap_or(0),
                        }
                    } else {
                        Outcome::Abandoned
                    };
                    self.close(end, None, outcome);
                }
            }
            b"ENCOUNTER_START" => {
                if let Some(o) = &mut self.open
                    && o.kind == EntryKind::Key
                {
                    o.bosses.push(unquote(f.get(2).unwrap_or(&"")).to_string());
                    self.last_ts = ts;
                    return;
                }
                self.close(start, Some(ts), Outcome::Wipe);
                let mut e = blank(EntryKind::Boss);
                e.id = num(f.get(1));
                e.name = unquote(f.get(2).unwrap_or(&"")).to_string();
                e.difficulty = num(f.get(3));
                e.group_size = num(f.get(4));
                self.begin(e);
            }
            b"ENCOUNTER_END" => match self.open.as_ref().map(|o| o.kind) {
                Some(EntryKind::Key) => self.last_ts = ts,
                Some(EntryKind::Boss) => {
                    self.last_ts = ts;
                    let outcome = if f.get(5) == Some(&"1") {
                        Outcome::Kill
                    } else {
                        Outcome::Wipe
                    };
                    self.close(end, None, outcome);
                }
                None => {}
            },
            b"ZONE_CHANGE" => {
                let instance = num(f.get(1));
                let leave = match &self.open {
                    Some(o) if o.kind == EntryKind::Key => o.id != instance,
                    Some(_) => true,
                    None => false,
                };
                if leave {
                    // The analyzer closes at the fight's last event, and the
                    // zone change line itself is harmless to feed.
                    let outcome = match self.open.as_ref().map(|o| o.kind) {
                        Some(EntryKind::Boss) => Outcome::Wipe,
                        _ => Outcome::Abandoned,
                    };
                    self.close(end, None, outcome);
                } else if self.open.is_some() {
                    self.last_ts = ts;
                }
            }
            b"COMBATANT_INFO" => {
                if let Some(o) = &mut self.open {
                    self.last_ts = ts;
                    let Some(guid) = f.get(1) else { return };
                    let spec_id = f
                        .iter()
                        .position(|x| x.starts_with('['))
                        .and_then(|i| i.checked_sub(1))
                        .map_or(0, |i| num(f.get(i)));
                    if !o.group.iter().any(|m| m.guid == *guid) {
                        o.group.push(Member {
                            guid: guid.to_string(),
                            name: String::new(),
                            spec_id,
                        });
                    }
                }
            }
            _ => {}
        }
    }
}

/// Name an unnamed member from a line's source unit (`EVENT,guid,"name",...`).
fn name_member(o: &mut Entry, line: &[u8]) {
    let Some(i) = line.windows(2).position(|w| w == b"  ") else {
        return;
    };
    let mut parts = line[i + 2..].splitn(4, |&b| b == b',');
    let (Some(_), Some(guid), Some(name)) = (parts.next(), parts.next(), parts.next()) else {
        return;
    };
    if !guid.starts_with(b"Player-") {
        return;
    }
    if let Some(m) = o
        .group
        .iter_mut()
        .find(|m| m.name.is_empty() && m.guid.as_bytes() == guid)
    {
        m.name = unquote(&String::from_utf8_lossy(name)).to_string();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HDR: &str = "11/20/2026 20:00:00.000-6  COMBAT_LOG_VERSION,22,ADVANCED_LOG_ENABLED,1,BUILD_VERSION,12.0.5,PROJECT_ID,1";

    fn ln(t: &str, rest: &str) -> String {
        format!("11/20/2026 {t}-6  {rest}\n")
    }

    fn scan(s: &str) -> Index {
        Index::scan(s.as_bytes()).unwrap()
    }

    fn cast(t: &str, guid: &str, name: &str) -> String {
        ln(
            t,
            &format!(
                "SPELL_CAST_SUCCESS,{guid},\"{name}\",0x511,0x0,0000000000000000,nil,0x80000000,0x80000000,1,\"x\",0x1"
            ),
        )
    }

    fn key_log() -> String {
        [
            format!("{HDR}\n"),
            ln(
                "20:00:00.500",
                "CHALLENGE_MODE_END,2649,0,0,0,0.000000,0.000000",
            ),
            ln(
                "20:00:01.000",
                "CHALLENGE_MODE_START,\"Test Spire\",2649,525,12,[10,9,147]",
            ),
            ln(
                "20:00:01.000",
                "COMBATANT_INFO,Player-1-A,0,1,2,3,4,5,6,7,250,[(1,2,3)],(0,0,0,0),[],[]",
            ),
            cast("20:00:02.000", "Player-1-A", "Tanky-Realm-US"),
            ln(
                "20:02:50.000",
                "ENCOUNTER_START,3003,\"Spire Boss 3\",8,5,2649",
            ),
            ln(
                "20:04:05.000",
                "ENCOUNTER_END,3003,\"Spire Boss 3\",8,5,1,75000",
            ),
            ln(
                "20:09:35.000",
                "CHALLENGE_MODE_END,2649,1,12,574000,300.0,2900.0",
            ),
        ]
        .concat()
    }

    #[test]
    fn key_with_nested_boss_and_spurious_end() {
        let log = key_log();
        let ix = scan(&log);
        assert_eq!(ix.entries.len(), 1);
        let e = &ix.entries[0];
        assert_eq!(e.kind, EntryKind::Key);
        assert_eq!((e.name.as_str(), e.id, e.level), ("Test Spire", 2649, 12));
        assert_eq!(e.affixes, vec![10, 9, 147]);
        assert_eq!(e.bosses, vec!["Spire Boss 3"]);
        assert_eq!(e.outcome, Outcome::Completed { time_ms: 574000 });
        assert!(
            log[e.start as usize..].starts_with("11/20/2026 20:00:01.000-6  CHALLENGE_MODE_START")
        );
        assert_eq!(e.end as usize, log.len());
        assert_eq!(e.duration_ms(), 574_000);
        assert_eq!(e.started, "11/20/2026 20:00");
        assert_eq!(e.header.as_deref(), Some(HDR));
        assert_eq!(e.group.len(), 1);
        assert_eq!(
            (e.group[0].short_name(), e.group[0].spec_id),
            ("Tanky", 250)
        );
        assert_eq!(ix.resume, ix.len);
    }

    #[test]
    fn boss_pulls_and_zone_change() {
        let log = [
            format!("{HDR}\n"),
            ln("20:00:01.000", "ENCOUNTER_START,3001,\"Boss\",16,20,2900"),
            ln("20:01:00.000", "ENCOUNTER_END,3001,\"Boss\",16,20,0,59000"),
            ln("20:02:00.000", "ENCOUNTER_START,3001,\"Boss\",16,20,2900"),
            ln("20:04:00.000", "ENCOUNTER_END,3001,\"Boss\",16,20,1,120000"),
            // a short pull is dropped, as the analyzer drops it
            ln("20:05:00.000", "ENCOUNTER_START,3002,\"Other\",16,20,2900"),
            ln("20:05:02.000", "ENCOUNTER_END,3002,\"Other\",16,20,0,2000"),
            // left mid-pull
            ln("20:06:00.000", "ENCOUNTER_START,3002,\"Other\",16,20,2900"),
            cast("20:06:30.000", "Player-1-B", "Healy-Realm-US"),
            ln("20:06:40.000", "ZONE_CHANGE,0,\"Silvermoon City\",0"),
        ]
        .concat();
        let ix = scan(&log);
        let o: Vec<_> = ix
            .entries
            .iter()
            .map(|e| (e.name.as_str(), e.outcome))
            .collect();
        assert_eq!(
            o,
            vec![
                ("Boss", Outcome::Wipe),
                ("Boss", Outcome::Kill),
                ("Other", Outcome::Wipe)
            ]
        );
        let left = &ix.entries[2];
        assert_eq!(
            left.end as usize,
            log.len(),
            "includes the zone change line"
        );
        assert_eq!(left.duration_ms(), 30_000, "ends at its last event");
        assert_eq!((left.difficulty, left.group_size), (16, 20));
    }

    #[test]
    fn next_start_closes_an_abandoned_key() {
        let log = [
            format!("{HDR}\n"),
            ln(
                "20:00:01.000",
                "CHALLENGE_MODE_START,\"Test Spire\",2649,525,12,[10]",
            ),
            cast("20:00:30.000", "Player-1-A", "Tanky-Realm-US"),
            ln(
                "20:01:00.000",
                "CHALLENGE_MODE_START,\"Test Spire\",2649,525,12,[10]",
            ),
            cast("20:01:30.000", "Player-1-A", "Tanky-Realm-US"),
        ]
        .concat();
        let ix = scan(&log);
        assert_eq!(ix.entries.len(), 2);
        let (a, b) = (&ix.entries[0], &ix.entries[1]);
        assert_eq!(a.outcome, Outcome::Abandoned);
        assert_eq!(a.end, b.start);
        assert_eq!(a.close_ts, Some(b.start_ts));
        assert_eq!(b.outcome, Outcome::Open);
        assert_eq!(ix.resume, b.start);
    }

    #[test]
    fn resume_matches_a_full_scan() {
        let log = key_log();
        // cut mid-key, and mid-line
        let cut = log.find("ENCOUNTER_END").unwrap() + 10;
        let part = scan(&log[..cut]);
        assert_eq!(part.entries.len(), 1);
        assert_eq!(part.entries[0].outcome, Outcome::Open);
        let r = part.resume as usize;
        let full = part.resume(&log.as_bytes()[r..]).unwrap();
        assert_eq!(full, scan(&log));
    }
}
