//! `wowcoach list` and `analyze --pick`: the log index (`logindex`), cached
//! under `~/.cache/wowcoach/index/` so a growing log is only scanned from its
//! last open entry.

use anyhow::Context;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use wowcoach_core::analysis::{difficulty_name, upgrades};
use wowcoach_core::logindex::{Entry, EntryKind, Index, Outcome};
use wowcoach_core::season::SeasonPack;
use wowcoach_core::specs::spec_info;

/// Bump when `Entry` or the scan changes, so old caches are ignored.
const CACHE_VERSION: u64 = 1;

/// FNV-1a, for a cache file name per log path.
fn fnv(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ b as u64).wrapping_mul(0x0100_0000_01b3)
    })
}

/// The first line of the file: a cached index only applies to the same log.
fn head(path: &Path) -> std::io::Result<String> {
    let mut line = String::new();
    BufReader::new(std::fs::File::open(path)?)
        .take(512)
        .read_line(&mut line)?;
    Ok(line)
}

/// The index of a log, from the cache when the log hasn't changed, resumed
/// when it only grew, else scanned.
pub fn index(path: &Path) -> anyhow::Result<Index> {
    let canon =
        std::fs::canonicalize(path).with_context(|| format!("opening {}", path.display()))?;
    let meta = std::fs::metadata(&canon)?;
    let size = meta.len();
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as u64);
    let head = head(&canon)?;
    let key = canon.display().to_string();
    let cache = crate::cache_root()
        .join("index")
        .join(format!("{:016x}.json", fnv(&key)));

    let cached: Option<(serde_json::Value, Index)> = std::fs::read(&cache)
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .filter(|v| {
            v["version"] == CACHE_VERSION && v["path"] == key.as_str() && v["head"] == head.as_str()
        })
        .and_then(|mut v| {
            let ix = serde_json::from_value(v["index"].take()).ok()?;
            Some((v, ix))
        });
    let ix = match cached {
        Some((v, ix)) if v["size"] == size && v["mtime"] == mtime => return Ok(ix),
        // The log grew: rescan from the open entry (or the end).
        Some((_, ix)) if size >= ix.len => {
            let mut f = std::fs::File::open(&canon)?;
            f.seek(SeekFrom::Start(ix.resume))?;
            ix.resume(BufReader::with_capacity(1 << 20, f))?
        }
        _ => Index::scan(BufReader::with_capacity(
            1 << 20,
            std::fs::File::open(&canon)?,
        ))?,
    };
    let doc = serde_json::json!({
        "version": CACHE_VERSION,
        "path": key,
        "head": head,
        "size": size,
        "mtime": mtime,
        "index": ix,
    });
    let write = || -> std::io::Result<()> {
        std::fs::create_dir_all(cache.parent().unwrap())?;
        let tmp = cache.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec(&doc)?)?;
        std::fs::rename(&tmp, &cache)
    };
    if let Err(e) = write() {
        eprintln!(
            "warning: could not cache the index of {}: {e}",
            path.display()
        );
    }
    Ok(ix)
}

/// "1:02:03" or "32:15".
pub fn clock(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// "+12 Den of Nalorakk" or "Boss (Mythic)".
pub fn label(e: &Entry) -> String {
    match e.kind {
        EntryKind::Key => format!("+{} {}", e.level, e.name),
        EntryKind::Boss => format!("{} ({})", e.name, difficulty_name(e.difficulty)),
    }
}

/// The key's official time (death penalties included) when completed, else
/// the time from start to end in the log.
pub fn duration_ms(e: &Entry) -> i64 {
    match e.outcome {
        Outcome::Completed { time_ms } if time_ms > 0 => time_ms as i64,
        _ => e.duration_ms(),
    }
}

/// "timed +2" / "depleted" from the pack's timers ("completed" without one),
/// "abandoned", "kill", "wipe" or "in progress".
pub fn outcome(e: &Entry, pack: Option<&SeasonPack>) -> String {
    match e.outcome {
        Outcome::Completed { time_ms } => {
            let timers = pack
                .and_then(|p| p.dungeon_by_map(e.id))
                .map(|d| d.timer_s.as_slice())
                .filter(|t| !t.is_empty());
            match timers.map(|t| upgrades(time_ms as f64 / 1000.0, t)) {
                Some(0) => "depleted".into(),
                Some(n) => format!("timed +{n}"),
                None => "completed".into(),
            }
        }
        Outcome::Abandoned => "abandoned".into(),
        Outcome::Kill => "kill".into(),
        Outcome::Wipe => "wipe".into(),
        Outcome::Open => "in progress".into(),
    }
}

/// Short names with specs for a key's group, a head count for a raid.
pub fn group(e: &Entry) -> String {
    if e.group.len() > 5 {
        return format!("{} players", e.group.len());
    }
    e.group
        .iter()
        .map(|m| {
            let name = if m.name.is_empty() {
                "?"
            } else {
                m.short_name()
            };
            match spec_info(m.spec_id) {
                Some((class, spec, _)) => format!("{name} ({spec} {class})"),
                None => name.to_string(),
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Index every log; entries are numbered from 1 across the logs, in order.
pub fn index_all(logs: &[PathBuf]) -> anyhow::Result<Vec<(PathBuf, Index)>> {
    logs.iter().map(|l| Ok((l.clone(), index(l)?))).collect()
}

pub fn print_list(indexed: &[(PathBuf, Index)]) {
    let pack = SeasonPack::embedded();
    let mut n = 0;
    for (log, ix) in indexed {
        println!("{}", log.display());
        if ix.entries.is_empty() {
            println!("     (no keys or boss pulls)");
        }
        for e in &ix.entries {
            n += 1;
            println!(
                "{n:>4}  {:<16}  {:<34}  {:>8}  {:<11}  {}",
                e.started,
                label(e),
                clock(duration_ms(e)),
                outcome(e, Some(&pack)),
                group(e)
            );
        }
    }
    if n > 0 {
        println!("\nAnalyze some of them with: wowcoach analyze LOG... --pick 1,3");
    }
}

/// The picked entries (numbers as `print_list` shows them), grouped by log.
pub fn pick<'a>(
    indexed: &'a [(PathBuf, Index)],
    picks: &[usize],
) -> anyhow::Result<Vec<(&'a Path, Vec<&'a Entry>)>> {
    let total: usize = indexed.iter().map(|(_, ix)| ix.entries.len()).sum();
    if let Some(bad) = picks.iter().find(|&&p| p == 0 || p > total) {
        anyhow::bail!("--pick {bad}: there are {total} entries (see `wowcoach list`)");
    }
    let mut out = vec![];
    let mut n = 0;
    for (log, ix) in indexed {
        let chosen: Vec<&Entry> = ix
            .entries
            .iter()
            .enumerate()
            .filter(|(i, _)| picks.contains(&(n + i + 1)))
            .map(|(_, e)| e)
            .collect();
        n += ix.entries.len();
        if !chosen.is_empty() {
            out.push((log.as_path(), chosen));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clocks() {
        assert_eq!(clock(574_000), "9:34");
        assert_eq!(clock(3_723_000), "1:02:03");
    }
}
