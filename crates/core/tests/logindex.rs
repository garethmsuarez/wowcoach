//! Analysing every indexed entry of a log gives the same report as analysing
//! the whole file, and a single entry gives just that fight.

use std::path::Path;
use wowcoach_core::config::{Config, PackChoice};
use wowcoach_core::logindex::{EntryKind, Index};

const SAMPLE: &str = "samples/mplus.txt";

fn path() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(SAMPLE)
}

fn cfg() -> Config {
    Config::load_with(None, PackChoice::None).unwrap()
}

fn json(fights: Vec<wowcoach_core::analysis::FightReport>, cfg: &Config) -> String {
    let r = wowcoach_core::build_report(SAMPLE.into(), fights, cfg);
    serde_json::to_string_pretty(&r).unwrap()
}

#[test]
fn all_entries_match_the_whole_log() {
    let file = std::fs::File::open(path()).unwrap();
    let (_, whole, c) = wowcoach_core::analyze_log(std::io::BufReader::new(file), cfg()).unwrap();
    let expected = json(whole, &c);

    let file = std::fs::File::open(path()).unwrap();
    let ix = Index::scan(std::io::BufReader::new(file)).unwrap();
    assert_eq!(ix.entries.len(), 1);
    assert_eq!(ix.entries[0].kind, EntryKind::Key);
    assert_eq!(ix.entries[0].group.len(), 5);
    assert!(ix.entries[0].group.iter().all(|m| !m.name.is_empty()));

    let all: Vec<_> = ix.entries.iter().collect();
    let file = std::fs::File::open(path()).unwrap();
    let (p, fights, c) = wowcoach_core::analyze_entries(file, &all, cfg()).unwrap();
    assert!(p.advanced, "the header line was fed");
    assert_eq!(json(fights, &c), expected);
}

#[test]
fn no_entries_no_fights() {
    let file = std::fs::File::open(path()).unwrap();
    let (_, fights, _) = wowcoach_core::analyze_entries(file, &[], cfg()).unwrap();
    assert!(fights.is_empty());
}
