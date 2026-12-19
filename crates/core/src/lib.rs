//! wowcoach core: combat log and Warcraft Logs adapters, fight analysis,
//! coaching rules and report rendering. Front ends (the CLI, later a server)
//! only handle I/O around [`build_report`].

pub mod analysis;
#[cfg(feature = "blizzard")]
pub mod blizzard;
pub mod classes;
pub mod combatlog;
pub mod config;
pub mod dotenv;
pub mod forces;
pub mod logindex;
pub mod model;
#[cfg(any(feature = "wcl", feature = "blizzard"))]
pub mod net;
pub mod reference;
pub mod report;
pub mod rules;
pub mod season;
pub mod specs;
pub mod suggest;
#[cfg(test)]
mod testutil;
#[cfg(feature = "wcl")]
pub mod wcl;

use analysis::{Analyzer, FightReport};
use config::Config;
use report::Report;

/// Apply the rules to analysed fights and assemble the report, including the
/// cross-pull progression summary.
pub fn build_report(source: String, mut fights: Vec<FightReport>, cfg: &Config) -> Report {
    for f in fights.iter_mut() {
        rules::apply(f, cfg);
    }
    let mut progression = analysis::progression(&fights);
    for p in progression.iter_mut() {
        rules::apply_progression(p);
    }
    let kick_plans = rules::kickplan::kick_plans(&fights);
    Report {
        source,
        season_pack: cfg.knowledge.pack_key.clone(),
        fights,
        progression,
        kick_plans,
    }
}

/// Parse a raw combat log and analyse it. Returns the parser (for log
/// version/field-count diagnostics), the fights and the config back.
pub fn analyze_log<R: std::io::BufRead>(
    reader: R,
    cfg: Config,
) -> std::io::Result<(combatlog::Parser, Vec<FightReport>, Config)> {
    let mut an = Analyzer::new(cfg);
    let p = combatlog::stream(reader, |e| an.feed(e))?;
    let (fights, cfg) = an.finish();
    Ok((p, fights, cfg))
}

/// Analyse only some entries of a raw log (from [`logindex::Index`]): each
/// entry's byte range, after its header line, into one analyzer. The lines
/// before each range only teach the analyzer specs and pet owners
/// ([`Analyzer::learn`]), so every entry of a log gives the same fights as
/// [`analyze_log`] on the whole file.
pub fn analyze_entries<R: std::io::Read + std::io::Seek>(
    mut file: R,
    entries: &[&logindex::Entry],
    cfg: Config,
) -> std::io::Result<(combatlog::Parser, Vec<FightReport>, Config)> {
    use std::io::{BufReader, Read, SeekFrom};
    let mut sorted = entries.to_vec();
    sorted.sort_by_key(|e| e.start);
    let mut an = Analyzer::new(cfg);
    let mut p = combatlog::Parser::default();
    let mut pos = 0;
    for e in sorted {
        if e.start > pos {
            file.seek(SeekFrom::Start(pos))?;
            let lead = BufReader::with_capacity(1 << 20, (&mut file).take(e.start - pos));
            combatlog::stream_with(&mut p, lead, |ev| an.learn(&ev))?;
        }
        if let Some(h) = &e.header
            && let Some(ev) = p.parse_line(h)
        {
            an.feed(ev);
        }
        file.seek(SeekFrom::Start(e.start))?;
        let range = BufReader::with_capacity(1 << 20, (&mut file).take(e.end - e.start));
        combatlog::stream_with(&mut p, range, |ev| an.feed(ev))?;
        an.cut(e.close_ts);
        pos = pos.max(e.end);
    }
    let (fights, cfg) = an.finish();
    Ok((p, fights, cfg))
}
