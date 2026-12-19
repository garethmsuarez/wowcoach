use anyhow::Context;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
#[cfg(feature = "wcl")]
use wowcoach_core::analysis::Analyzer;
use wowcoach_core::analysis::{self, FightKind, Severity};
use wowcoach_core::config::{self, Config, PackChoice};
use wowcoach_core::report::{self, Report};
use wowcoach_core::season::SeasonPack;
#[cfg(feature = "wcl")]
use wowcoach_core::wcl;

mod logs;
#[cfg(feature = "ui")]
mod ui;

#[derive(Parser)]
#[command(
    name = "wowcoach",
    version,
    about = "Turn WoW combat logs into improvement suggestions for Mythic+ and raid"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Args)]
struct OutOpts {
    /// HTML report path
    #[arg(short, long, default_value = "wowcoach-report.html")]
    out: PathBuf,
    /// Also write machine-readable JSON here
    #[arg(long)]
    json: Option<PathBuf>,
    /// Config with thresholds and overrides of the season pack
    #[arg(short, long)]
    config: Option<PathBuf>,
    /// Use this season pack instead of the built-in one (e.g. while editing it)
    #[arg(long, value_name = "PATH", conflicts_with = "no_season_pack")]
    season_pack: Option<PathBuf>,
    /// Don't use any season pack: only the spells in --config
    #[arg(long)]
    no_season_pack: bool,
    /// Debugging: write every enemy cast bar and how it ended (JSON)
    #[arg(long, hide = true, value_name = "PATH")]
    dump_casts: Option<PathBuf>,
    /// Debugging: write defensive uses, damage spikes, tank-buster hits and
    /// enemy summons (JSON)
    #[arg(long, hide = true, value_name = "PATH")]
    dump_defensives: Option<PathBuf>,
    /// Debugging: write every hostile debuff on the group and how it ended (JSON)
    #[arg(long, hide = true, value_name = "PATH")]
    dump_dispels: Option<PathBuf>,
    /// M+: compare each key with the top N public runs of its dungeon and
    /// level on Warcraft Logs (~5 points per run, cached; needs WCL_CLIENT_ID
    /// and WCL_CLIENT_SECRET)
    #[cfg(feature = "wcl")]
    #[arg(long, default_value_t = 0, value_name = "N")]
    compare_top: usize,
    /// Most Warcraft Logs points --compare-top may spend in this run
    #[cfg(feature = "wcl")]
    #[arg(long, default_value_t = 1000.0, value_name = "POINTS")]
    compare_max_points: f64,
    /// M+ from raw logs: find each key on Warcraft Logs (if someone uploaded
    /// it) and show each player's percentile (DPS; HPS for healers). Sends
    /// the group's names and realms to Warcraft Logs; ~5 points per key
    #[cfg(feature = "wcl")]
    #[arg(long)]
    rankings: bool,
}

/// The Warcraft Logs extras of an analysis, from flags or the UI's settings.
#[cfg(feature = "wcl")]
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct WclOpts {
    /// `--compare-top N` (0 = off)
    pub compare_top: usize,
    pub compare_max_points: f64,
    /// `--rankings`
    pub rankings: bool,
}

impl OutOpts {
    #[cfg(feature = "wcl")]
    fn wcl(&self) -> WclOpts {
        WclOpts {
            compare_top: self.compare_top,
            compare_max_points: self.compare_max_points,
            rankings: self.rankings,
        }
    }

    fn load_config(&self) -> anyhow::Result<Config> {
        let pack = match (&self.season_pack, self.no_season_pack) {
            (Some(p), _) => PackChoice::File(p.clone()),
            (None, true) => PackChoice::None,
            (None, false) => PackChoice::Embedded,
        };
        Config::load_with(self.config.as_deref(), pack)
    }
}

#[derive(Subcommand)]
enum SeasonCmd {
    /// Validate a season pack and summarise it (default: the built-in pack)
    Check {
        /// Pack file, e.g. data/seasons/midnight-s2.toml
        path: Option<PathBuf>,
    },
    /// Update a pack from the Blizzard API: current dungeon pool, timers,
    /// bosses and journal spells. Tags, notes and logged IDs are kept.
    #[cfg(feature = "blizzard")]
    Sync {
        /// Pack file to update in place
        #[arg(long, default_value = "data/seasons/midnight-s2.toml")]
        pack: PathBuf,
        /// Raid journal instance IDs to include (default: the raids already in the pack)
        #[arg(long = "raid", value_name = "JOURNAL_ID")]
        raids: Vec<u32>,
        /// API region: us, eu, kr or tw
        #[arg(long, default_value = "us")]
        region: String,
        /// Show what would change without writing the pack
        #[arg(long)]
        dry_run: bool,
        /// Battle.net client ID (or BLIZZARD_CLIENT_ID, also read from ./.env)
        #[arg(long, env = "BLIZZARD_CLIENT_ID", hide_env_values = true)]
        client_id: String,
        /// Battle.net client secret (or BLIZZARD_CLIENT_SECRET, also read from ./.env)
        #[arg(long, env = "BLIZZARD_CLIENT_SECRET", hide_env_values = true)]
        client_secret: String,
    },
    /// Learn spell and boss encounter IDs from logs and propose tags for review.
    /// Proposals go to `suggested`; tags are never set.
    Suggest(SuggestArgs),
    /// Enemy forces per NPC: import them from a Mythic Dungeon Tools checkout
    /// (--mdt), and/or check them against completed keys in your logs
    Forces {
        /// Raw combat logs to check the table against
        logs: Vec<PathBuf>,
        /// Mythic Dungeon Tools checkout (or its Midnight folder) to import from
        #[arg(long, value_name = "DIR")]
        mdt: Option<PathBuf>,
        /// Pack file to update
        #[arg(long, default_value = "data/seasons/midnight-s2.toml")]
        pack: PathBuf,
        /// Write the pack: the import, and the check's proposed aliases
        /// (default: only print what would change)
        #[arg(long)]
        write: bool,
    },
}

fn season_forces(
    logs: &[PathBuf],
    mdt: Option<&std::path::Path>,
    path: &std::path::Path,
    write: bool,
) -> anyhow::Result<()> {
    use wowcoach_core::forces;
    if logs.is_empty() && mdt.is_none() {
        anyhow::bail!("nothing to do: pass --mdt DIR to import, and/or logs to check");
    }
    let previous =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let mut pack = SeasonPack::parse(&previous)
        .with_context(|| format!("{} is not a valid pack", path.display()))?;
    if let Some(dir) = mdt {
        let data = forces::load_mdt(dir)?;
        let r = forces::import(&mut pack, &data);
        for (name, total, n) in &r.dungeons {
            println!("{name}: {total} forces, {n} NPCs worth forces");
        }
        for name in &r.missing {
            println!("{name}: no MDT data");
        }
        println!(
            "MDT: {} NPC(s) added, {} updated, {} removed.",
            r.added, r.updated, r.removed
        );
    }
    if !logs.is_empty() {
        let mut audit = forces::Audit::default();
        for log in logs {
            let file =
                std::fs::File::open(log).with_context(|| format!("opening {}", log.display()))?;
            wowcoach_core::combatlog::stream(
                std::io::BufReader::with_capacity(1 << 20, file),
                |e| audit.feed(&e),
            )?;
        }
        let check = audit.report(&pack);
        print!("\n{}", check.render());
        if write {
            let n = check.apply(&mut pack);
            println!("Aliases added: {n}.");
        }
    }
    let problems = pack.problems();
    if !problems.is_empty() {
        anyhow::bail!(
            "the updated pack is invalid, nothing written:\n  - {}",
            problems.join("\n  - ")
        );
    }
    let text = wowcoach_core::season::render(&pack, &previous)?;
    if text == previous {
        println!("{} is already up to date.", path.display());
    } else if write {
        std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))?;
        println!("Wrote {}.", path.display());
    } else {
        println!("Review only: pass --write to update {}.", path.display());
    }
    Ok(())
}

#[derive(Subcommand)]
enum ClassesCmd {
    /// Validate the class table; with logs, check it against what players did
    Check {
        /// Raw combat logs to audit against
        logs: Vec<PathBuf>,
        /// Table file (default: the built-in data/classes.toml)
        #[arg(long)]
        table: Option<PathBuf>,
        /// Also check every spell ID and name against the Blizzard spell API
        #[cfg(feature = "blizzard")]
        #[arg(long)]
        live: bool,
        /// API region for --live
        #[cfg(feature = "blizzard")]
        #[arg(long, default_value = "us")]
        region: String,
        /// Also audit against Warcraft Logs reports, as CODE or CODE:FIGHT
        /// (e.g. public keys with classes your own logs lack)
        #[cfg(feature = "wcl")]
        #[arg(long = "wcl", value_name = "CODE[:FIGHT]")]
        wcl: Vec<String>,
    },
}

fn classes_check(
    table: Option<PathBuf>,
    logs: &[PathBuf],
    wcl_reports: &[String],
    live: Option<&str>,
) -> anyhow::Result<()> {
    use wowcoach_core::classes::{Audit, ClassData};
    let data = match &table {
        Some(p) => ClassData::load(p)?,
        None => ClassData::embedded(),
    };
    println!("{}", data.summary());
    let mut failed = false;

    #[cfg(feature = "blizzard")]
    if let Some(region) = live {
        let (Ok(id), Ok(secret)) = (
            std::env::var("BLIZZARD_CLIENT_ID"),
            std::env::var("BLIZZARD_CLIENT_SECRET"),
        ) else {
            anyhow::bail!(
                "--live needs BLIZZARD_CLIENT_ID and BLIZZARD_CLIENT_SECRET (env or ./.env)"
            );
        };
        let client = wowcoach_core::blizzard::net::Client::connect(&id, &secret, region)?;
        let spells: Vec<(u32, String)> = data
            .abilities
            .iter()
            .flat_map(|a| a.ids.iter().map(|id| (*id, a.name.clone())))
            .collect();
        eprintln!(
            "Checking {} spell IDs against the Blizzard API...",
            spells.len()
        );
        let (unknown, renamed) = wowcoach_core::blizzard::check_spells(&client, &spells)?;
        if !unknown.is_empty() {
            println!(
                "Not in the spell API ({}): effect-only IDs can be absent, anything else is a wrong ID:",
                unknown.len()
            );
            for u in &unknown {
                println!("  {u}");
            }
        }
        if !renamed.is_empty() {
            println!("Name differs from the API ({}):", renamed.len());
            for r in &renamed {
                println!("  {r}");
            }
        }
        if unknown.is_empty() && renamed.is_empty() {
            println!("All {} spell IDs exist with matching names.", spells.len());
        }
    }
    #[cfg(not(feature = "blizzard"))]
    let _ = live;

    if !logs.is_empty() || !wcl_reports.is_empty() {
        let mut audit = Audit::default();
        for log in logs {
            let file =
                std::fs::File::open(log).with_context(|| format!("opening {}", log.display()))?;
            wowcoach_core::combatlog::stream(
                std::io::BufReader::with_capacity(1 << 20, file),
                |e| audit.feed(&e),
            )?;
        }
        #[cfg(feature = "wcl")]
        if !wcl_reports.is_empty() {
            let (Ok(id), Ok(secret)) = (
                std::env::var("WCL_CLIENT_ID"),
                std::env::var("WCL_CLIENT_SECRET"),
            ) else {
                anyhow::bail!("--wcl needs WCL_CLIENT_ID and WCL_CLIENT_SECRET (env or ./.env)");
            };
            let client = wcl::net::Client::connect(&id, &secret)?;
            for spec in wcl_reports {
                let (code, fights) = match spec.split_once(':') {
                    Some((c, f)) => (
                        c,
                        vec![
                            f.parse::<i64>()
                                .with_context(|| format!("bad fight ID in {spec:?}"))?,
                        ],
                    ),
                    None => (spec.as_str(), vec![]),
                };
                for e in wcl::net::fetch(&client, code, &fights, false)?.events {
                    audit.feed(&e);
                }
            }
        }
        #[cfg(not(feature = "wcl"))]
        let _ = wcl_reports;
        let r = audit.report(&data);
        print!("{r}");
        failed |= !r.missing_interrupts.is_empty();
    }
    if failed {
        anyhow::bail!("the class table is missing interrupts that players used");
    }
    Ok(())
}

#[derive(clap::Args)]
struct SuggestArgs {
    /// Your raw combat logs
    logs: Vec<PathBuf>,
    /// Pack file to update
    #[arg(long, default_value = "data/seasons/midnight-s2.toml")]
    pack: PathBuf,
    /// Write the pack (default: only print the review)
    #[arg(long)]
    write: bool,
    /// Your Warcraft Logs reports, as CODE or CODE:FIGHT
    #[cfg(feature = "wcl")]
    #[arg(long = "wcl", value_name = "CODE[:FIGHT]")]
    wcl: Vec<String>,
    /// Also analyse the top N public runs of each pack dungeon on Warcraft Logs
    #[cfg(feature = "wcl")]
    #[arg(long, default_value_t = 0, value_name = "N")]
    wcl_top: usize,
    /// Key levels for --wcl-top: MIN..MAX, a single level, or "top" (the
    /// overall best runs). Repeatable; ":N" takes N runs from that range
    /// instead of --wcl-top, e.g. --level 12..16 --level top:3
    #[cfg(feature = "wcl")]
    #[arg(long = "level", value_name = "RANGE[:N]")]
    levels: Vec<String>,
    /// Most Warcraft Logs API points to spend in this run (the hourly limit is 9000)
    #[cfg(feature = "wcl")]
    #[arg(long, default_value_t = 3000.0)]
    max_points: f64,
    /// Where analysed public runs are cached (default: ~/.cache/wowcoach/suggest)
    #[cfg(feature = "wcl")]
    #[arg(long)]
    cache_dir: Option<PathBuf>,
}

/// One --level: Some((min, max)) or None for "top", and how many runs to take.
#[cfg(feature = "wcl")]
#[derive(Debug, PartialEq)]
struct LevelSpec {
    range: Option<(u32, u32)>,
    count: usize,
}

/// "12..16" -> 12..=16, "20" -> 20..=20, "top" -> overall top runs; ":N"
/// overrides the default count.
#[cfg(feature = "wcl")]
fn level_spec(s: &str, default_count: usize) -> anyhow::Result<LevelSpec> {
    let (range, count) = match s.rsplit_once(':') {
        Some((r, n)) => (
            r,
            n.trim()
                .parse::<usize>()
                .with_context(|| format!("bad run count in --level {s:?}"))?,
        ),
        None => (s, default_count),
    };
    let parse = |x: &str| {
        x.trim()
            .parse::<u32>()
            .with_context(|| format!("bad key level {x:?} in --level {s:?}"))
    };
    let range = match range.trim() {
        "top" => None,
        r => Some(match r.split_once("..") {
            Some((a, b)) => (parse(a)?, parse(b)?),
            None => (parse(r)?, parse(r)?),
        }),
    };
    Ok(LevelSpec { range, count })
}

#[cfg(all(test, feature = "wcl"))]
mod tests {
    use super::*;

    #[test]
    fn level_specs() {
        let s = |x| level_spec(x, 5).unwrap();
        assert_eq!(
            s("12..16"),
            LevelSpec {
                range: Some((12, 16)),
                count: 5
            }
        );
        assert_eq!(
            s("20"),
            LevelSpec {
                range: Some((20, 20)),
                count: 5
            }
        );
        assert_eq!(
            s("top:3"),
            LevelSpec {
                range: None,
                count: 3
            }
        );
        assert_eq!(
            s("12..16:2"),
            LevelSpec {
                range: Some((12, 16)),
                count: 2
            }
        );
        assert!(level_spec("x..y", 5).is_err());
        assert!(level_spec("top:many", 5).is_err());
    }
}

fn season_suggest(a: SuggestArgs) -> anyhow::Result<()> {
    use wowcoach_core::suggest::{self, Collected, Origin};
    let previous = std::fs::read_to_string(&a.pack)
        .with_context(|| format!("reading {}", a.pack.display()))?;
    let mut pack = SeasonPack::parse(&previous)
        .with_context(|| format!("{} is not a valid pack", a.pack.display()))?;
    let mut c = Collected::default();

    for log in &a.logs {
        let file =
            std::fs::File::open(log).with_context(|| format!("opening {}", log.display()))?;
        let cfg = Config::load_with(None, PackChoice::None)?;
        let (_, fights, _) =
            wowcoach_core::analyze_log(std::io::BufReader::with_capacity(1 << 20, file), cfg)?;
        eprintln!("{}: {} fight(s)", log.display(), fights.len());
        for f in &fights {
            c.add(&pack, f, Origin::Own);
        }
    }

    #[cfg(feature = "wcl")]
    suggest_from_wcl(&a, &pack, &mut c)?;

    if c.fights_used.is_empty() && c.fights_skipped.is_empty() {
        anyhow::bail!("nothing to learn from: pass logs, --wcl reports or --wcl-top N");
    }
    let applied = suggest::apply(&mut pack, &c);
    let problems = pack.problems();
    if !problems.is_empty() {
        anyhow::bail!(
            "the updated pack is invalid, nothing written:\n  - {}",
            problems.join("\n  - ")
        );
    }
    print!("{}", suggest::review(&c, &applied));
    println!("{}", pack.summary());
    let text = wowcoach_core::season::render(&pack, &previous)?;
    if !a.write {
        println!("Review only: pass --write to update {}.", a.pack.display());
    } else if text == previous {
        println!("{} is already up to date.", a.pack.display());
    } else {
        std::fs::write(&a.pack, text).with_context(|| format!("writing {}", a.pack.display()))?;
        println!(
            "Wrote {}. Promote suggestions to `tags` (or move them to `dismissed`) in review.",
            a.pack.display()
        );
    }
    Ok(())
}

/// `~/.cache/wowcoach` (or `$XDG_CACHE_HOME/wowcoach`).
fn cache_root() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir)
        .join("wowcoach")
}

/// `--rankings`: for M+ keys with no percentiles yet (raw logs), find the run
/// on Warcraft Logs through the players' dungeon rankings and copy each
/// player's percentile from its report. Raw-log times are UTC, as WCL's.
#[cfg(feature = "wcl")]
pub(crate) fn attach_rankings(
    fights: &mut [analysis::FightReport],
    o: &WclOpts,
) -> anyhow::Result<()> {
    if !o.rankings {
        return Ok(());
    }
    let (Ok(id), Ok(secret)) = (
        std::env::var("WCL_CLIENT_ID"),
        std::env::var("WCL_CLIENT_SECRET"),
    ) else {
        anyhow::bail!("--rankings needs WCL_CLIENT_ID and WCL_CLIENT_SECRET (env or ./.env)");
    };
    eprintln!("Looking up Warcraft Logs percentiles...");
    let client = wcl::net::Client::connect(&id, &secret)?;
    let (spent0, _, _) = client.rate_limit()?;
    let encounters = client.zone_encounters()?;
    for f in fights.iter_mut() {
        let FightKind::MythicPlus {
            zone,
            map_id,
            level,
            ..
        } = &f.kind
        else {
            continue;
        };
        if f.players.iter().any(|p| p.wcl_rank_percent.is_some()) {
            continue;
        }
        let Some((_, enc)) = encounters
            .iter()
            .find(|(n, id)| n.eq_ignore_ascii_case(zone) && *id % 10_000 == *map_id)
        else {
            eprintln!("  {}: dungeon not found on Warcraft Logs", f.title);
            continue;
        };
        let names: Vec<String> = f.players.iter().map(|p| p.name.clone()).collect();
        match client.find_run(*enc, &names, f.start_ts, *level)? {
            Some(run) => {
                let r = client.fight_rankings(&run.code, run.fight_id)?;
                for p in f.players.iter_mut() {
                    let bare = wcl::split_player(&p.name).map_or(p.name.as_str(), |s| s.0);
                    let rank = r.get(bare);
                    p.wcl_rank_percent = rank.map(|x| x.overall);
                    p.wcl_bracket_percent = rank.and_then(|x| x.bracket);
                }
                eprintln!(
                    "  {}: percentiles from {}:{}",
                    f.title, run.code, run.fight_id
                );
            }
            None => eprintln!("  {}: not ranked on Warcraft Logs (not uploaded?)", f.title),
        }
    }
    let (spent, _, _) = client.rate_limit()?;
    eprintln!("Warcraft Logs points used: {:.0}", spent - spent0);
    Ok(())
}

/// `--compare-top N`: line each completed M+ key up with the top N public
/// runs of its dungeon and level. Runs are cached as game data only
/// (`compare/v2-{code}-{fight}.json`), so a re-run costs a couple of points.
#[cfg(feature = "wcl")]
pub(crate) fn attach_top_runs(
    fights: &mut [analysis::FightReport],
    cfg: &Config,
    o: &WclOpts,
) -> anyhow::Result<()> {
    use wowcoach_core::reference::{self, RefRun};
    if o.compare_top == 0 {
        return Ok(());
    }
    let Some(pack) = cfg.knowledge.pack.as_ref() else {
        eprintln!("--compare-top needs a season pack (dungeons and forces); skipped.");
        return Ok(());
    };
    let (Ok(id), Ok(secret)) = (
        std::env::var("WCL_CLIENT_ID"),
        std::env::var("WCL_CLIENT_SECRET"),
    ) else {
        anyhow::bail!("--compare-top needs WCL_CLIENT_ID and WCL_CLIENT_SECRET (env or ./.env)");
    };
    let cache = cache_root().join("compare");
    eprintln!(
        "Comparing with top public runs on Warcraft Logs (cache: {})...",
        cache.display()
    );
    let client = wcl::net::Client::connect(&id, &secret)?;
    let (spent0, limit, _) = client.rate_limit()?;
    let ceiling = (spent0 + o.compare_max_points).min(limit * 0.9);
    let encounters = client.zone_encounters()?;
    let mut memo: std::collections::HashMap<(u32, u32), Vec<RefRun>> = Default::default();
    let mut out_of_points = false;
    for f in fights.iter_mut() {
        let FightKind::MythicPlus {
            map_id,
            level,
            success: true,
            bosses,
            ..
        } = &f.kind
        else {
            continue;
        };
        let (map_id, level) = (*map_id, *level);
        let Some(d) = pack.dungeon_by_map(map_id) else {
            continue;
        };
        let Some((_, enc)) = encounters
            .iter()
            .find(|(n, id)| n.eq_ignore_ascii_case(&d.name) && *id % 10_000 == d.map_id)
        else {
            eprintln!("  {}: not found on Warcraft Logs, skipped", d.name);
            continue;
        };
        if !memo.contains_key(&(*enc, level)) && !out_of_points {
            let mut keys: Vec<wcl::RankedKey> = vec![];
            for page in 1..=3 {
                let (ranked, more) = client.top_keys(*enc, Some(level), page)?;
                keys.extend(ranked.into_iter().filter(|k| k.level == level));
                if keys.len() >= o.compare_top || !more {
                    break;
                }
            }
            keys.truncate(o.compare_top);
            let mut runs = vec![];
            for k in &keys {
                let path = cache.join(format!("v2-{}-{}.json", k.code, k.fight_id));
                if let Some(r) = std::fs::read_to_string(&path)
                    .ok()
                    .and_then(|t| serde_json::from_str::<RefRun>(&t).ok())
                {
                    runs.push(r);
                    continue;
                }
                let (spent, _, reset) = client.rate_limit()?;
                if spent + 15.0 > ceiling {
                    eprintln!(
                        "  Stopping: {spent:.0} of {limit:.0} Warcraft Logs points used this hour (budget {ceiling:.0}); resets in {} min. Re-run later: fetched runs are cached.",
                        reset / 60
                    );
                    out_of_points = true;
                    break;
                }
                match wcl::net::ref_run(&client, &k.code, k.fight_id) {
                    Ok(r) => {
                        std::fs::create_dir_all(&cache)?;
                        std::fs::write(&path, serde_json::to_string(&r)?)?;
                        runs.push(r);
                    }
                    Err(e) => eprintln!("    skipped {}:{}: {e:#}", k.code, k.fight_id),
                }
            }
            memo.insert((*enc, level), runs);
        }
        let runs = memo.get(&(*enc, level)).map(Vec::as_slice).unwrap_or(&[]);
        let table = pack.forces(map_id);
        let forces = (d.forces_total > 0).then_some((d.forces_total, &table));
        let spells: std::collections::HashMap<u32, String> = f
            .enemy_damage
            .iter()
            .map(|s| (s.spell_id, s.name.clone()))
            .collect();
        f.reference = reference::summarize(runs, level, bosses, &f.segments, forces, &spells);
        eprintln!(
            "  {}: compared with {} top +{level} run(s)",
            f.title,
            runs.len()
        );
    }
    let (spent, _, _) = client.rate_limit()?;
    eprintln!("Warcraft Logs points used: {:.0}", spent - spent0);
    Ok(())
}

#[cfg(feature = "wcl")]
fn suggest_from_wcl(
    a: &SuggestArgs,
    pack: &SeasonPack,
    c: &mut wowcoach_core::suggest::Collected,
) -> anyhow::Result<()> {
    use wowcoach_core::suggest::{self, Origin};
    if a.wcl.is_empty() && a.wcl_top == 0 && a.levels.iter().all(|l| !l.contains(':')) {
        return Ok(());
    }
    let (Ok(id), Ok(secret)) = (
        std::env::var("WCL_CLIENT_ID"),
        std::env::var("WCL_CLIENT_SECRET"),
    ) else {
        anyhow::bail!("--wcl / --wcl-top need WCL_CLIENT_ID and WCL_CLIENT_SECRET (env or ./.env)");
    };
    let cache = a
        .cache_dir
        .clone()
        .unwrap_or_else(|| cache_root().join("suggest"));
    eprintln!(
        "Connecting to Warcraft Logs (evidence cache: {})...",
        cache.display()
    );
    let client = wcl::net::Client::connect(&id, &secret)?;
    let (spent0, limit, _) = client.rate_limit()?;
    // Stop at the run budget, and always leave 10% of the hourly limit.
    let ceiling = (spent0 + a.max_points).min(limit * 0.9);

    let analyse = |code: &str, fights: &[i64]| -> anyhow::Result<Vec<analysis::FightReport>> {
        let fetched = wcl::net::fetch(&client, code, fights, false)?;
        let mut an = Analyzer::new(Config::load_with(None, PackChoice::None)?);
        for e in fetched.events {
            an.feed(e);
        }
        Ok(an.finish().0)
    };

    for spec in &a.wcl {
        let (code, fights) = match spec.split_once(':') {
            Some((code, f)) => (
                code,
                vec![
                    f.parse::<i64>()
                        .with_context(|| format!("bad fight ID in {spec:?}"))?,
                ],
            ),
            None => (spec.as_str(), vec![]),
        };
        for f in analyse(code, &fights)? {
            c.add(pack, &f, Origin::Own);
        }
    }

    let specs: Vec<LevelSpec> = if a.levels.is_empty() {
        vec![LevelSpec {
            range: None,
            count: a.wcl_top,
        }]
    } else {
        a.levels
            .iter()
            .map(|l| level_spec(l, a.wcl_top))
            .collect::<anyhow::Result<_>>()?
    };
    if specs.iter().any(|s| s.count > 0) {
        let encounters = client.zone_encounters()?;
        'dungeons: for d in &pack.dungeons {
            let Some((_, enc)) = encounters
                .iter()
                .find(|(n, id)| n.eq_ignore_ascii_case(&d.name) && *id % 10_000 == d.map_id)
            else {
                eprintln!("  {}: not found on Warcraft Logs, skipped", d.name);
                continue;
            };
            let mut keys: Vec<wcl::RankedKey> = vec![];
            for spec in &specs {
                // Highest level first; "top" = the overall best runs.
                let (lo, hi) = spec.range.unwrap_or((0, u32::MAX));
                let levels: Vec<Option<u32>> = match spec.range {
                    None => vec![None],
                    Some(_) => (lo.max(2)..=hi.min(40)).rev().map(Some).collect(),
                };
                let mut got = 0;
                'levels: for level in levels {
                    for page in 1..=3 {
                        let (ranked, more) = client.top_keys(*enc, level, page)?;
                        for k in ranked {
                            if got < spec.count
                                && (lo..=hi).contains(&k.level)
                                && !keys
                                    .iter()
                                    .any(|x| x.code == k.code && x.fight_id == k.fight_id)
                            {
                                keys.push(k);
                                got += 1;
                            }
                        }
                        if got >= spec.count {
                            break 'levels;
                        }
                        if !more {
                            break;
                        }
                    }
                }
            }
            eprintln!(
                "  {}: {} public run(s) at levels {}",
                d.name,
                keys.len(),
                keys.iter()
                    .map(|k| format!("+{}", k.level))
                    .collect::<Vec<_>>()
                    .join(" ")
            );
            for k in &keys {
                // Public runs don't change: reuse their analysed evidence.
                let cached = cache.join(format!(
                    "v{}-{}-{}.json",
                    suggest::EVIDENCE_VERSION,
                    k.code,
                    k.fight_id
                ));
                if let Some(fights) = std::fs::read_to_string(&cached)
                    .ok()
                    .and_then(|t| serde_json::from_str::<Vec<suggest::FightEvidence>>(&t).ok())
                {
                    for f in &fights {
                        c.add_evidence(pack, f, Origin::Top);
                    }
                    continue;
                }
                let (spent, _, reset) = client.rate_limit()?;
                if spent + 60.0 > ceiling {
                    eprintln!(
                        "  Stopping: {spent:.0} of {limit:.0} Warcraft Logs points used this hour (budget {:.0}); resets in {} min. Re-run later: analysed runs are cached.",
                        ceiling,
                        reset / 60
                    );
                    break 'dungeons;
                }
                match analyse(&k.code, &[k.fight_id]) {
                    Ok(fights) => {
                        let ev: Vec<suggest::FightEvidence> =
                            fights.iter().map(Into::into).collect();
                        for f in &ev {
                            c.add_evidence(pack, f, Origin::Top);
                        }
                        std::fs::create_dir_all(&cache)?;
                        std::fs::write(&cached, serde_json::to_string(&ev)?)?;
                    }
                    Err(e) => eprintln!("    skipped {}:{}: {e:#}", k.code, k.fight_id),
                }
            }
        }
        let (spent, _, _) = client.rate_limit()?;
        eprintln!("Warcraft Logs points used: {:.0}", spent - spent0);
    }
    Ok(())
}

#[cfg(feature = "blizzard")]
fn season_sync(
    pack_path: &std::path::Path,
    raids: Vec<u32>,
    region: &str,
    dry_run: bool,
    client_id: &str,
    client_secret: &str,
) -> anyhow::Result<()> {
    use wowcoach_core::blizzard;
    let previous = std::fs::read_to_string(pack_path)
        .with_context(|| format!("reading {}", pack_path.display()))?;
    let mut pack = SeasonPack::parse(&previous)
        .with_context(|| format!("{} is not a valid pack", pack_path.display()))?;
    let raids = if raids.is_empty() {
        pack.raids
            .iter()
            .map(|r| r.journal_id)
            .filter(|id| *id != 0)
            .collect()
    } else {
        raids
    };

    eprintln!("Connecting to Battle.net ({region})...");
    let client = blizzard::net::Client::connect(client_id, client_secret, region)?;
    eprintln!("Scanning keystone dungeons for the current pool...");
    let affixes: Vec<u32> = pack.affixes.iter().map(|a| a.id).collect();
    let synced = blizzard::fetch(&client, &raids, &affixes, |line| eprintln!("  {line}"))?;
    let wcl = wcl_encounters();

    let summary = blizzard::merge(&mut pack, &synced, &wcl);
    let problems = pack.problems();
    if !problems.is_empty() {
        anyhow::bail!(
            "the merged pack is invalid, nothing written:\n  - {}",
            problems.join("\n  - ")
        );
    }
    let text = blizzard::render(&pack, &previous)?;
    print!("{summary}");
    println!("{}", pack.summary());
    if dry_run {
        println!("Dry run: {} not written.", pack_path.display());
    } else if text == previous {
        println!("{} is already up to date.", pack_path.display());
    } else {
        std::fs::write(pack_path, text)
            .with_context(|| format!("writing {}", pack_path.display()))?;
        println!(
            "Wrote {}. Review the diff before committing.",
            pack_path.display()
        );
    }
    Ok(())
}

/// Raid boss name -> logged encounter ID from Warcraft Logs, when its
/// credentials are available. Optional: sync works without it.
#[cfg(feature = "blizzard")]
fn wcl_encounters() -> Vec<(String, u32)> {
    #[cfg(feature = "wcl")]
    if let (Ok(id), Ok(secret)) = (
        std::env::var("WCL_CLIENT_ID"),
        std::env::var("WCL_CLIENT_SECRET"),
    ) {
        eprintln!("Looking up encounter IDs on Warcraft Logs...");
        match wcl::net::Client::connect(&id, &secret).and_then(|c| c.zone_encounters()) {
            Ok(v) => return v,
            Err(e) => eprintln!("  skipped: {e:#}"),
        }
        return vec![];
    }
    eprintln!(
        "No WCL_CLIENT_ID/WCL_CLIENT_SECRET: raid encounter IDs are left for `season suggest`."
    );
    vec![]
}

/// Read API credentials from ./.env without overriding the environment.
fn load_dotenv() {
    for (k, v) in wowcoach_core::dotenv::missing_from_env(std::path::Path::new(".env")) {
        // SAFETY: runs first thing in main, before any other thread exists.
        unsafe { std::env::set_var(k, v) };
    }
}

#[derive(Subcommand)]
enum Cmd {
    /// Analyze raw WoWCombatLog*.txt files (several logs make one report, so
    /// e.g. the kick plan sees every key of a dungeon)
    Analyze {
        #[arg(required = true)]
        logs: Vec<PathBuf>,
        /// Only these keys and boss pulls, numbered as `wowcoach list` shows
        /// them for the same logs (e.g. --pick 1,3)
        #[arg(long, value_delimiter = ',', value_name = "N,...")]
        pick: Vec<usize>,
        #[command(flatten)]
        o: OutOpts,
    },
    /// Open the local web page: choose your WoW Logs folder, tick keys and
    /// boss pulls, and read the report in the browser
    #[cfg(feature = "ui")]
    Ui {
        /// Port on 127.0.0.1 (default 8765, or any free port if that's taken)
        #[arg(long)]
        port: Option<u16>,
        /// Don't open the browser, only print the address
        #[arg(long)]
        no_open: bool,
    },
    /// List the M+ keys and raid boss pulls in raw logs, numbered for
    /// `analyze --pick`
    List {
        #[arg(required = true)]
        logs: Vec<PathBuf>,
    },
    /// Fetch and analyze a Warcraft Logs report (public reports)
    #[cfg(feature = "wcl")]
    Wcl {
        /// Report code, e.g. the `aBcD1234` in warcraftlogs.com/reports/aBcD1234
        code: String,
        /// Only these fight IDs (default: all boss and keystone fights)
        #[arg(long = "fight")]
        fights: Vec<i64>,
        #[arg(long, env = "WCL_CLIENT_ID")]
        client_id: String,
        #[arg(long, env = "WCL_CLIENT_SECRET", hide_env_values = true)]
        client_secret: String,
        /// Skip the per-fight rankings lookup
        #[arg(long)]
        no_rankings: bool,
        #[command(flatten)]
        o: OutOpts,
    },
    /// Season data pack: dungeons, bosses and tagged enemy spells
    Season {
        #[command(subcommand)]
        cmd: SeasonCmd,
    },
    /// Class abilities: interrupts, cast-stopping CC, defensives, dispels
    Classes {
        #[command(subcommand)]
        cmd: ClassesCmd,
    },
    /// Write the default config (thresholds and season pack overrides)
    InitConfig {
        #[arg(short, long, default_value = "wowcoach.toml")]
        out: PathBuf,
    },
}

fn finish(
    source: String,
    #[allow(unused_mut)] mut fights: Vec<analysis::FightReport>,
    cfg: &Config,
    o: &OutOpts,
) -> anyhow::Result<()> {
    #[cfg(feature = "wcl")]
    attach_top_runs(&mut fights, cfg, &o.wcl())?;
    #[cfg(feature = "wcl")]
    attach_rankings(&mut fights, &o.wcl())?;
    let rep = wowcoach_core::build_report(source, fights, cfg);
    if let Some(p) = &o.dump_casts {
        let all: Vec<_> = rep
            .fights
            .iter()
            .map(|f| serde_json::json!({ "title": f.title, "casts": f.casts }))
            .collect();
        std::fs::write(p, serde_json::to_string_pretty(&all)?)?;
    }
    if let Some(p) = &o.dump_dispels {
        let all: Vec<_> = rep
            .fights
            .iter()
            .map(|f| serde_json::json!({ "title": f.title, "debuffs": f.debuffs }))
            .collect();
        std::fs::write(p, serde_json::to_string_pretty(&all)?)?;
    }
    if let Some(p) = &o.dump_defensives {
        let all: Vec<_> = rep
            .fights
            .iter()
            .map(|f| {
                serde_json::json!({
                    "title": f.title,
                    "defensive_uses": f.defensive_uses,
                    "spikes": f.spikes,
                    "tank_hits": f.tank_hits,
                    "enemy_summons": f.enemy_summons,
                })
            })
            .collect();
        std::fs::write(p, serde_json::to_string_pretty(&all)?)?;
    }
    std::fs::write(&o.out, report::html(&rep))
        .with_context(|| format!("writing {}", o.out.display()))?;
    if let Some(j) = &o.json {
        std::fs::write(j, serde_json::to_string_pretty(&rep)?)?;
    }
    print_summary(&rep);
    eprintln!("\nReport written to {}", o.out.display());
    Ok(())
}

fn print_summary(r: &Report) {
    if r.fights.is_empty() {
        println!(
            "No raid encounters or Mythic+ runs were found. Was advanced combat logging on, and did the log cover a boss pull or a key?"
        );
    }
    for f in &r.fights {
        let tag = match f.kind {
            FightKind::Raid { group_size, .. } if group_size > 5 => "RAID",
            FightKind::Raid { .. } => "BOSS",
            FightKind::MythicPlus { .. } => "M+  ",
        };
        let high: Vec<_> = f
            .suggestions
            .iter()
            .filter(|s| s.severity == Severity::High)
            .collect();
        println!(
            "[{tag}] {}  ({:.0}s, {} deaths, {} suggestions)",
            f.title,
            f.duration_s,
            f.deaths.len(),
            f.suggestions.len()
        );
        for s in high.iter().take(4) {
            println!("   ! [{}] {}: {}", s.scope, s.category, s.message);
        }
    }
    for p in &r.progression {
        println!(
            "[PROG] {} {}: {} pulls, {} kills",
            p.difficulty, p.name, p.attempts, p.kills
        );
        for s in p.suggestions.iter().take(3) {
            println!("   ! [{}] {}", s.scope, s.message);
        }
    }
}

fn main() -> anyhow::Result<()> {
    load_dotenv();
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::InitConfig { out } => {
            std::fs::write(&out, config::DEFAULT_CONFIG)?;
            println!("Wrote {}", out.display());
        }
        Cmd::Season {
            cmd: SeasonCmd::Check { path },
        } => {
            let pack = match &path {
                Some(p) => SeasonPack::load(p)?,
                None => SeasonPack::embedded(),
            };
            println!("{}", pack.summary());
        }
        #[cfg(feature = "blizzard")]
        Cmd::Season {
            cmd:
                SeasonCmd::Sync {
                    pack,
                    raids,
                    region,
                    dry_run,
                    client_id,
                    client_secret,
                },
        } => season_sync(&pack, raids, &region, dry_run, &client_id, &client_secret)?,
        Cmd::Season {
            cmd: SeasonCmd::Suggest(args),
        } => season_suggest(args)?,
        Cmd::Season {
            cmd:
                SeasonCmd::Forces {
                    logs,
                    mdt,
                    pack,
                    write,
                },
        } => season_forces(&logs, mdt.as_deref(), &pack, write)?,
        Cmd::Classes {
            cmd:
                ClassesCmd::Check {
                    logs,
                    table,
                    #[cfg(feature = "wcl")]
                    wcl,
                    #[cfg(feature = "blizzard")]
                    live,
                    #[cfg(feature = "blizzard")]
                    region,
                },
        } => {
            #[cfg(feature = "blizzard")]
            let live = live.then_some(region.as_str());
            #[cfg(not(feature = "blizzard"))]
            let live = None;
            #[cfg(feature = "wcl")]
            let wcl_reports = wcl;
            #[cfg(not(feature = "wcl"))]
            let wcl_reports: Vec<String> = vec![];
            classes_check(table, &logs, &wcl_reports, live)?
        }
        #[cfg(feature = "ui")]
        Cmd::Ui { port, no_open } => ui::run(port, !no_open)?,
        Cmd::List { logs } => logs::print_list(&logs::index_all(&logs)?),
        Cmd::Analyze { logs, pick, o } if !pick.is_empty() => {
            let mut cfg = o.load_config()?;
            let indexed = logs::index_all(&logs)?;
            let picked = logs::pick(&indexed, &pick)?;
            let mut all = vec![];
            for (log, entries) in &picked {
                let file = std::fs::File::open(log)
                    .with_context(|| format!("opening {}", log.display()))?;
                let t0 = std::time::Instant::now();
                let (_, fights, c) = wowcoach_core::analyze_entries(file, entries, cfg)?;
                cfg = c;
                eprintln!(
                    "{}: {} in {:.1}s",
                    log.display(),
                    entries
                        .iter()
                        .map(|e| logs::label(e))
                        .collect::<Vec<_>>()
                        .join(", "),
                    t0.elapsed().as_secs_f64()
                );
                all.extend(fights);
            }
            let source = match picked.as_slice() {
                [(one, _)] => one.display().to_string(),
                many => format!("{} logs ({} …)", many.len(), many[0].0.display()),
            };
            finish(source, all, &cfg, &o)?;
        }
        Cmd::Analyze { logs, o, .. } => {
            let mut cfg = o.load_config()?;
            let mut all = vec![];
            for log in &logs {
                let file = std::fs::File::open(log)
                    .with_context(|| format!("opening {}", log.display()))?;
                let t0 = std::time::Instant::now();
                let (p, fights, c) = wowcoach_core::analyze_log(
                    std::io::BufReader::with_capacity(1 << 20, file),
                    cfg,
                )?;
                cfg = c;
                eprintln!(
                    "{}: {} lines in {:.1}s (log version {}, advanced logging {}, {} advanced fields)",
                    log.display(),
                    p.lines,
                    t0.elapsed().as_secs_f64(),
                    p.log_version.map(|v| v.to_string()).unwrap_or("?".into()),
                    if p.advanced {
                        "on"
                    } else {
                        "OFF: enable it in System > Network for HP data"
                    },
                    p.adv_fields
                );
                all.extend(fights);
            }
            let source = match logs.as_slice() {
                [one] => one.display().to_string(),
                many => format!("{} logs ({} …)", many.len(), many[0].display()),
            };
            finish(source, all, &cfg, &o)?;
        }
        #[cfg(feature = "wcl")]
        Cmd::Wcl {
            code,
            fights,
            client_id,
            client_secret,
            no_rankings,
            o,
        } => {
            let cfg = o.load_config()?;
            eprintln!("Connecting to Warcraft Logs...");
            let client = wcl::net::Client::connect(&client_id, &client_secret)?;
            let fetched = wcl::net::fetch(&client, &code, &fights, !no_rankings)?;
            let mut an = Analyzer::new(cfg);
            for e in fetched.events {
                an.feed(e);
            }
            let (mut reports, cfg) = an.finish();
            for f in reports.iter_mut() {
                if let Some(r) = fetched.rankings.get(&f.start_ts) {
                    for p in f.players.iter_mut() {
                        let rank = r.get(&p.name);
                        p.wcl_rank_percent = rank.map(|x| x.overall);
                        p.wcl_bracket_percent = rank.and_then(|x| x.bracket);
                    }
                }
                if let (
                    Some(pct),
                    FightKind::Raid {
                        boss_hp_pct,
                        success,
                        name,
                        difficulty,
                        ..
                    },
                ) = (fetched.boss_pct.get(&f.start_ts), &mut f.kind)
                {
                    *boss_hp_pct = Some(*pct);
                    if !*success {
                        f.title = format!("{difficulty} {name} — Wipe ({pct:.1}%)");
                    }
                }
            }
            finish(
                format!("Warcraft Logs: {} ({code})", fetched.title),
                reports,
                &cfg,
                &o,
            )?;
        }
    }
    Ok(())
}
