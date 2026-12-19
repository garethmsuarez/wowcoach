//! The UI's saved settings (`ui.toml` in the user's config folder) and where
//! things live: settings, saved reports, and candidate WoW `Logs` folders.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// The folder with `WoWCombatLog*.txt` files.
    pub logs_dir: Option<PathBuf>,
    /// Thresholds and spell overrides (`wowcoach init-config`), optional.
    pub config: Option<PathBuf>,
    /// "built-in" (or unset), "none", or a path to a season pack TOML.
    pub season_pack: Option<String>,
    /// Compare each key with the top N public runs on Warcraft Logs (0 = off).
    pub compare_top: usize,
    /// Look up each player's Warcraft Logs percentile.
    pub rankings: bool,
}

impl Settings {
    pub fn load(path: &Path) -> anyhow::Result<Settings> {
        match std::fs::read_to_string(path) {
            Ok(s) => Ok(toml::from_str(&s)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Settings::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = format!(
            "# wowcoach ui settings (written by `wowcoach ui`)\n{}",
            toml::to_string(self)?
        );
        std::fs::write(path, text)?;
        Ok(())
    }

    pub fn pack_choice(&self) -> wowcoach_core::config::PackChoice {
        use wowcoach_core::config::PackChoice;
        match self.season_pack.as_deref().map(str::trim) {
            None | Some("") | Some("built-in") => PackChoice::Embedded,
            Some("none") => PackChoice::None,
            Some(p) => PackChoice::File(PathBuf::from(p)),
        }
    }
}

/// Where the UI keeps its files.
#[derive(Debug, Clone)]
pub struct Paths {
    pub settings: PathBuf,
    pub reports: PathBuf,
}

fn env_dir(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub fn home() -> Option<PathBuf> {
    env_dir("HOME").or_else(|| env_dir("USERPROFILE"))
}

impl Paths {
    /// `$XDG_CONFIG_HOME/wowcoach/ui.toml` (else `%APPDATA%`, else
    /// `~/.config`) and `$XDG_DATA_HOME/wowcoach/reports` (else
    /// `%LOCALAPPDATA%`, else `~/.local/share`).
    pub fn default() -> Paths {
        let base = |xdg: &str, win: &str, fallback: &[&str]| {
            env_dir(xdg)
                .or_else(|| env_dir(win))
                .or_else(|| home().map(|h| fallback.iter().fold(h, |p, c| p.join(c))))
                .unwrap_or_else(std::env::temp_dir)
                .join("wowcoach")
        };
        Paths {
            settings: base("XDG_CONFIG_HOME", "APPDATA", &[".config"]).join("ui.toml"),
            reports: base("XDG_DATA_HOME", "LOCALAPPDATA", &[".local", "share"]).join("reports"),
        }
    }
}

const WOW_LOGS: &[&str] = &["World of Warcraft", "_retail_", "Logs"];

fn join(base: &Path, parts: &[&str]) -> PathBuf {
    parts.iter().fold(base.to_path_buf(), |p, c| p.join(c))
}

/// Subfolders of `dir`, if it can be read.
fn subdirs(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    v.sort();
    v
}

/// WoW `Logs` folders that exist on this machine: Windows and macOS installs,
/// Wine / Lutris / Steam (Proton) / Bottles prefixes, and `./test logs`.
pub fn candidates() -> Vec<PathBuf> {
    let mut drives: Vec<PathBuf> = vec![];
    if let Some(h) = home() {
        drives.push(h.join(".wine").join("drive_c"));
        for games in [h.join("Games"), h.join("games")] {
            for prefix in subdirs(&games) {
                drives.push(prefix.join("drive_c"));
                drives.push(prefix.join("prefix").join("drive_c"));
            }
        }
        for steam in [
            join(&h, &[".steam", "steam"]),
            join(&h, &[".local", "share", "Steam"]),
        ] {
            for app in subdirs(&join(&steam, &["steamapps", "compatdata"])) {
                drives.push(join(&app, &["pfx", "drive_c"]));
            }
        }
        let bottles = join(
            &h,
            &[
                ".var",
                "app",
                "com.usebottles.bottles",
                "data",
                "bottles",
                "bottles",
            ],
        );
        for b in subdirs(&bottles) {
            drives.push(b.join("drive_c"));
        }
    }
    drives.push(PathBuf::from("C:\\"));
    let mut out: Vec<PathBuf> = vec![];
    for d in drives {
        for pf in ["Program Files (x86)", "Program Files"] {
            out.push(join(&d.join(pf), WOW_LOGS));
        }
    }
    out.push(join(Path::new("/Applications"), WOW_LOGS));
    out.push(PathBuf::from("test logs"));
    let mut seen = vec![];
    out.into_iter()
        .filter(|p| p.is_dir())
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .filter(|p| {
            let new = !seen.contains(p);
            seen.push(p.clone());
            new
        })
        .collect()
}

/// `WoWCombatLog*.txt` files directly in `dir`.
pub fn log_files(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                    n.starts_with("WoWCombatLog") && n.to_ascii_lowercase().ends_with(".txt")
                })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wowcoach_core::config::PackChoice;

    #[test]
    fn round_trip() {
        let dir = std::env::temp_dir().join(format!("wowcoach-ui-test-{}", std::process::id()));
        let path = dir.join("ui.toml");
        assert_eq!(Settings::load(&path).unwrap(), Settings::default());
        let s = Settings {
            logs_dir: Some("/games/World of Warcraft/_retail_/Logs".into()),
            config: None,
            season_pack: Some("none".into()),
            compare_top: 5,
            rankings: true,
        };
        s.save(&path).unwrap();
        assert_eq!(Settings::load(&path).unwrap(), s);
        assert!(matches!(s.pack_choice(), PackChoice::None));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn older_files_load() {
        // written before the Warcraft Logs options existed
        let s: Settings = toml::from_str("logs_dir = \"/x\"\n").unwrap();
        assert_eq!((s.compare_top, s.rankings), (0, false));
    }

    #[test]
    fn pack_choices() {
        let with = |p: Option<&str>| Settings {
            season_pack: p.map(String::from),
            ..Settings::default()
        };
        assert!(matches!(with(None).pack_choice(), PackChoice::Embedded));
        assert!(matches!(
            with(Some("built-in")).pack_choice(),
            PackChoice::Embedded
        ));
        assert!(matches!(
            with(Some("x.toml")).pack_choice(),
            PackChoice::File(_)
        ));
    }
}
