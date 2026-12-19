//! `wowcoach ui`: a local web page to choose the WoW `Logs` folder (saved),
//! tick M+ keys and boss pulls across logs, and open the report. The server
//! listens on 127.0.0.1 only; see `http` for what it refuses.

mod http;
pub mod settings;

use crate::logs;
use http::{Request, Response};
use serde_json::{Value, json};
use settings::{Paths, Settings};
use std::collections::HashMap;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use wowcoach_core::config::Config;
use wowcoach_core::logindex::{Entry, EntryKind, Outcome};
use wowcoach_core::season::SeasonPack;
use wowcoach_core::specs::{Role, spec_info};

const PAGE: &str = include_str!("page.html");

enum Job {
    Running(String),
    Done(u64),
    Failed(String),
}

/// A finished report: its HTML and notes for the bar above it (e.g. a
/// Warcraft Logs lookup that failed).
struct Done {
    html: String,
    notes: Vec<String>,
}

#[derive(Default)]
struct Jobs {
    next: u64,
    jobs: HashMap<u64, Job>,
    /// Reports by ID, for this session.
    reports: HashMap<u64, Arc<Done>>,
}

impl Jobs {
    fn id(&mut self) -> u64 {
        self.next += 1;
        self.next
    }
}

pub struct App {
    paths: Paths,
    settings: Mutex<Settings>,
    jobs: Mutex<Jobs>,
    pack: SeasonPack,
}

impl App {
    pub fn new(paths: Paths) -> anyhow::Result<App> {
        let settings = Settings::load(&paths.settings)?;
        Ok(App {
            paths,
            settings: Mutex::new(settings),
            jobs: Mutex::new(Jobs::default()),
            pack: SeasonPack::embedded(),
        })
    }

    fn handle(self: &Arc<Self>, req: &Request) -> Response {
        let r = match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/") => Ok(Response::html(PAGE)),
            ("GET", "/api/settings") => Ok(self.get_settings()),
            ("POST", "/api/settings") => self.post_settings(req),
            ("GET", "/api/dirs") => self.dirs(req.query("path").unwrap_or("")),
            ("GET", "/api/logs") => self.logs(),
            ("POST", "/api/analyze") => self.analyze(req),
            ("GET", p) if p.starts_with("/api/jobs/") => Ok(self.job(&p[10..])),
            ("GET", p) if p.starts_with("/report/") => Ok(self.report(&p[8..])),
            ("GET", "/api/reports") => Ok(self.saved_list()),
            ("GET", p) if p.starts_with("/saved/") => self.saved(&p[7..]),
            (
                _,
                "/" | "/api/settings" | "/api/dirs" | "/api/logs" | "/api/analyze" | "/api/reports",
            ) => Err((405, "method not allowed".to_string())),
            _ => Err((404, "not found".to_string())),
        };
        r.unwrap_or_else(|(status, msg)| Response::error(status, msg))
    }

    fn get_settings(&self) -> Response {
        let s = self.settings.lock().unwrap().clone();
        let candidates: Vec<Value> = settings::candidates()
            .into_iter()
            .map(|p| json!({ "path": p, "logs": settings::log_files(&p).len() }))
            .collect();
        Response::json(&json!({
            "settings": s,
            "wcl": wcl_available(),
            "file": self.paths.settings,
            "reports": self.paths.reports,
            "candidates": candidates,
        }))
    }

    fn post_settings(&self, req: &Request) -> Result<Response, (u16, String)> {
        let mut s: Settings =
            serde_json::from_slice(&req.body).map_err(|e| (400, format!("bad settings: {e}")))?;
        let blank = |p: &Option<PathBuf>| p.as_ref().is_none_or(|p| p.as_os_str().is_empty());
        if blank(&s.config) {
            s.config = None;
        }
        if blank(&s.logs_dir) {
            s.logs_dir = None;
        }
        if let Some(d) = &s.logs_dir {
            if !d.is_dir() {
                return Err((400, format!("{} is not a folder", d.display())));
            }
            s.logs_dir = Some(std::fs::canonicalize(d).map_err(|e| (400, e.to_string()))?);
        }
        if let Some(c) = &s.config
            && !c.is_file()
        {
            return Err((400, format!("config {} not found", c.display())));
        }
        // Check the config and pack load before saving them.
        Config::load_with(s.config.as_deref(), s.pack_choice())
            .map_err(|e| (400, format!("{e:#}")))?;
        s.save(&self.paths.settings).map_err(|e| {
            (
                500,
                format!("saving {}: {e:#}", self.paths.settings.display()),
            )
        })?;
        *self.settings.lock().unwrap() = s;
        Ok(self.get_settings())
    }

    /// Subfolders of `path` (home when empty), for the folder picker.
    fn dirs(&self, path: &str) -> Result<Response, (u16, String)> {
        let dir = if path.trim().is_empty() {
            settings::home().unwrap_or_else(|| PathBuf::from("/"))
        } else {
            PathBuf::from(path.trim())
        };
        let dir = std::fs::canonicalize(&dir).map_err(|e| (400, format!("{path}: {e}")))?;
        if !dir.is_dir() {
            return Err((400, format!("{} is not a folder", dir.display())));
        }
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .map_err(|e| (400, format!("{}: {e}", dir.display())))?
            .flatten()
            .filter(|e| e.path().is_dir())
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        names.sort_by_key(|n| (n.starts_with('.'), n.to_lowercase()));
        Ok(Response::json(&json!({
            "path": dir,
            "parent": dir.parent(),
            "dirs": names,
            "logs": settings::log_files(&dir).len(),
        })))
    }

    fn logs_dir(&self) -> Result<PathBuf, (u16, String)> {
        self.settings
            .lock()
            .unwrap()
            .logs_dir
            .clone()
            .ok_or((400, "choose the logs folder in Settings first".to_string()))
    }

    fn logs(&self) -> Result<Response, (u16, String)> {
        let dir = self.logs_dir()?;
        let mut files: Vec<(PathBuf, std::time::SystemTime, u64)> = settings::log_files(&dir)
            .into_iter()
            .filter_map(|p| {
                let m = std::fs::metadata(&p).ok()?;
                Some((p, m.modified().ok()?, m.len()))
            })
            .collect();
        files.sort_by(|a, b| b.1.cmp(&a.1).then(b.0.cmp(&a.0)));
        let logs: Vec<Value> = files
            .iter()
            .map(|(p, mtime, size)| {
                let file = p.file_name().unwrap_or_default().to_string_lossy();
                let modified = mtime
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                match logs::index(p) {
                    Ok(ix) => json!({
                        "file": file,
                        "size": size,
                        "modified": modified,
                        "entries": ix.entries.iter().map(|e| self.entry_json(e)).collect::<Vec<_>>(),
                    }),
                    Err(e) => json!({ "file": file, "size": size, "modified": modified,
                        "entries": [], "error": format!("{e:#}") }),
                }
            })
            .collect();
        Ok(Response::json(&json!({ "dir": dir, "logs": logs })))
    }

    fn entry_json(&self, e: &Entry) -> Value {
        let group: Vec<Value> = e
            .group
            .iter()
            .map(|m| {
                let (class, spec, role) = spec_info(m.spec_id).unwrap_or(("", "", Role::Dps));
                let role = match role {
                    Role::Tank => "tank",
                    Role::Healer => "healer",
                    Role::Dps => "dps",
                };
                json!({ "name": m.short_name(), "class": class, "spec": spec, "role": role })
            })
            .collect();
        let good = match e.outcome {
            Outcome::Kill => Some(true),
            Outcome::Wipe | Outcome::Abandoned => Some(false),
            Outcome::Completed { .. } => {
                let text = logs::outcome(e, Some(&self.pack));
                Some(text != "depleted")
            }
            Outcome::Open => None,
        };
        json!({
            "start": e.start,
            "kind": match e.kind { EntryKind::Key => "key", EntryKind::Boss => "boss" },
            "name": e.name,
            "label": logs::label(e),
            "level": e.level,
            "started": e.started,
            "duration": logs::clock(logs::duration_ms(e)),
            "outcome": logs::outcome(e, Some(&self.pack)),
            "good": good,
            "bosses": e.bosses,
            "group": group,
        })
    }

    /// The log file `name` inside the logs folder, refusing anything else.
    fn log_path(dir: &Path, name: &str) -> Result<PathBuf, (u16, String)> {
        let plain = !name.is_empty() && !name.contains(['/', '\\']) && name != ".." && name != ".";
        let p = dir.join(name);
        let canon = std::fs::canonicalize(&p).ok().filter(|_| plain);
        match canon {
            Some(c) if c.parent() == Some(dir) && c.is_file() => Ok(c),
            _ => Err((403, format!("{name} is not a log in the logs folder"))),
        }
    }

    fn analyze(self: &Arc<Self>, req: &Request) -> Result<Response, (u16, String)> {
        let body: Value =
            serde_json::from_slice(&req.body).map_err(|e| (400, format!("bad request: {e}")))?;
        let dir = std::fs::canonicalize(self.logs_dir()?).map_err(|e| (400, e.to_string()))?;
        // picks: [{file, start}], grouped by log in the order given
        let mut picks: Vec<(PathBuf, Vec<u64>)> = vec![];
        for p in body["picks"].as_array().into_iter().flatten() {
            let file = p["file"].as_str().unwrap_or("");
            let start = p["start"]
                .as_u64()
                .ok_or((400, "each pick needs a start".to_string()))?;
            let path = Self::log_path(&dir, file)?;
            match picks.iter_mut().find(|(p, _)| *p == path) {
                Some((_, v)) => v.push(start),
                None => picks.push((path, vec![start])),
            }
        }
        if picks.is_empty() {
            return Err((400, "pick at least one key or boss pull".into()));
        }
        let settings = self.settings.lock().unwrap().clone();
        let id = {
            let mut j = self.jobs.lock().unwrap();
            let id = j.id();
            j.jobs.insert(id, Job::Running("Starting".into()));
            id
        };
        let app = Arc::clone(self);
        std::thread::spawn(move || {
            let res = app.run_job(id, &settings, &picks);
            let mut j = app.jobs.lock().unwrap();
            let job = match res {
                Ok(done) => {
                    let rid = j.id();
                    j.reports.insert(rid, Arc::new(done));
                    Job::Done(rid)
                }
                Err(e) => Job::Failed(format!("{e:#}")),
            };
            j.jobs.insert(id, job);
        });
        Ok(Response::json(&json!({ "job": id })))
    }

    fn progress(&self, id: u64, msg: String) {
        self.jobs.lock().unwrap().jobs.insert(id, Job::Running(msg));
    }

    fn run_job(
        &self,
        id: u64,
        settings: &Settings,
        picks: &[(PathBuf, Vec<u64>)],
    ) -> anyhow::Result<Done> {
        let mut cfg = Config::load_with(settings.config.as_deref(), settings.pack_choice())?;
        let mut fights = vec![];
        for (i, (path, starts)) in picks.iter().enumerate() {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            self.progress(
                id,
                format!("Analysing {name} ({} of {})", i + 1, picks.len()),
            );
            let ix = logs::index(path)?;
            let entries: Vec<&Entry> = starts
                .iter()
                .map(|s| {
                    ix.entries.iter().find(|e| e.start == *s).ok_or_else(|| {
                        anyhow::anyhow!("{name} changed since it was listed: reload the page")
                    })
                })
                .collect::<anyhow::Result<_>>()?;
            let file = std::fs::File::open(path)?;
            let (_, f, c) = wowcoach_core::analyze_entries(file, &entries, cfg)?;
            cfg = c;
            fights.extend(f);
        }
        // In time order, whatever order the boxes were ticked in.
        fights.sort_by_key(|f| f.start_ts);
        let source = match picks {
            [(one, _)] => one
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            many => format!("{} logs", many.len()),
        };
        #[cfg_attr(not(feature = "wcl"), allow(unused_mut))]
        let mut notes = vec![];
        #[cfg(feature = "wcl")]
        if wcl_available() && (settings.compare_top > 0 || settings.rankings) {
            let o = crate::WclOpts {
                compare_top: settings.compare_top,
                compare_max_points: WCL_MAX_POINTS,
                rankings: settings.rankings,
            };
            // A Warcraft Logs failure leaves the report without the extras.
            if o.compare_top > 0 {
                self.progress(id, "Comparing with top runs on Warcraft Logs".into());
                if let Err(e) = crate::attach_top_runs(&mut fights, &cfg, &o) {
                    notes.push(format!("Top runs from Warcraft Logs: {e:#}"));
                }
            }
            if o.rankings {
                self.progress(id, "Looking up Warcraft Logs percentiles".into());
                if let Err(e) = crate::attach_rankings(&mut fights, &o) {
                    notes.push(format!("Warcraft Logs percentiles: {e:#}"));
                }
            }
        }
        self.progress(id, "Writing the report".into());
        let rep = wowcoach_core::build_report(source, fights, &cfg);
        let html = wowcoach_core::report::html(&rep);
        // Keep a copy, so the report can be opened again without the UI.
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let slug: String = rep
            .fights
            .first()
            .map(|f| f.title.as_str())
            .unwrap_or("report")
            .chars()
            .map(|c| {
                if c.is_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        let slug = slug
            .split('-')
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("-");
        let saved = self.paths.reports.join(format!("{stamp}-{slug}.html"));
        let meta = json!({
            "source": rep.source,
            "fights": rep.fights.iter().map(|f| &f.title).collect::<Vec<_>>(),
        });
        if let Err(e) = std::fs::create_dir_all(&self.paths.reports)
            .and_then(|_| std::fs::write(&saved, &html))
            .and_then(|_| std::fs::write(saved.with_extension("json"), meta.to_string()))
        {
            eprintln!("warning: could not save {}: {e}", saved.display());
        }
        Ok(Done { html, notes })
    }

    fn job(&self, id: &str) -> Response {
        let j = self.jobs.lock().unwrap();
        match id.parse().ok().and_then(|id: u64| j.jobs.get(&id)) {
            Some(Job::Running(msg)) => {
                Response::json(&json!({ "state": "running", "message": msg }))
            }
            Some(Job::Done(r)) => Response::json(&json!({ "state": "done", "report": r })),
            Some(Job::Failed(e)) => Response::json(&json!({ "state": "failed", "error": e })),
            None => Response::error(404, "no such job"),
        }
    }

    /// The report, with a bar back to the log list.
    fn report(&self, id: &str) -> Response {
        let j = self.jobs.lock().unwrap();
        match id.parse().ok().and_then(|id: u64| j.reports.get(&id)) {
            Some(d) => Response::html(with_bar(&d.html, &d.notes)),
            None => Response {
                status: 404,
                ..Response::html(
                    "<p>This report is gone (the UI was restarted): find it under Reports. <a href='/'>Back to logs</a></p>",
                )
            },
        }
    }

    /// Saved reports, newest first, with the fight titles written next to them.
    fn saved_list(&self) -> Response {
        let mut list: Vec<(u64, String, Value)> = std::fs::read_dir(&self.paths.reports)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let path = e.path();
                let name = path.file_name()?.to_str()?.to_string();
                if !name.ends_with(".html") {
                    return None;
                }
                let saved = e
                    .metadata()
                    .ok()?
                    .modified()
                    .ok()?
                    .duration_since(std::time::UNIX_EPOCH)
                    .ok()?
                    .as_secs();
                let meta: Value = std::fs::read(path.with_extension("json"))
                    .ok()
                    .and_then(|b| serde_json::from_slice(&b).ok())
                    .unwrap_or(Value::Null);
                let v = json!({ "name": name, "saved": saved,
                    "fights": meta["fights"], "source": meta["source"] });
                Some((saved, name, v))
            })
            .collect();
        list.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        Response::json(&json!({
            "dir": self.paths.reports,
            "reports": list.into_iter().map(|(_, _, v)| v).collect::<Vec<_>>(),
        }))
    }

    /// A saved report, by its plain file name in the reports folder.
    fn saved(&self, name: &str) -> Result<Response, (u16, String)> {
        let plain =
            name.ends_with(".html") && !name.contains(['/', '\\']) && !name.starts_with('.');
        let html = plain
            .then(|| std::fs::read_to_string(self.paths.reports.join(name)).ok())
            .flatten()
            .ok_or((404, format!("no saved report {name}")))?;
        Ok(Response::html(with_bar(&html, &[])))
    }
}

/// Most Warcraft Logs points one UI analysis may spend on top runs (the
/// CLI's `--compare-max-points` default).
#[cfg(feature = "wcl")]
const WCL_MAX_POINTS: f64 = 1000.0;

/// Whether Warcraft Logs lookups can run: built with `wcl` and the client
/// credentials set (env or `./.env` where the UI was started).
fn wcl_available() -> bool {
    cfg!(feature = "wcl")
        && ["WCL_CLIENT_ID", "WCL_CLIENT_SECRET"]
            .iter()
            .all(|v| std::env::var(v).is_ok_and(|s| !s.is_empty()))
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// A report page with a bar back to the log list, and notes in it.
fn with_bar(html: &str, notes: &[String]) -> String {
    let mut bar = String::from(
        "<body><nav style='position:sticky;top:0;z-index:9;background:#0b0d11;border-bottom:1px solid #262b36;padding:8px 24px;font:14px system-ui,sans-serif'><a href='/' style='color:#5fb3f9;text-decoration:none'>&larr; Back to logs</a>",
    );
    for n in notes {
        bar.push_str(&format!(
            "<div style='color:#f6b73c;margin-top:4px'>{}</div>",
            escape(n)
        ));
    }
    bar.push_str("</nav>");
    html.replacen("<body>", &bar, 1)
}

/// Open `url` in the default browser; failures are only reported.
fn open_browser(url: &str) {
    let r = if cfg!(target_os = "windows") {
        std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn()
    } else if cfg!(target_os = "macos") {
        std::process::Command::new("open").arg(url).spawn()
    } else {
        std::process::Command::new("xdg-open").arg(url).spawn()
    };
    if let Err(e) = r {
        eprintln!("Could not open a browser ({e}); open {url} yourself.");
    }
}

/// Bind 127.0.0.1:`port`, or any free port when that's taken and `fixed` is false.
fn bind(port: u16, fixed: bool) -> anyhow::Result<TcpListener> {
    match TcpListener::bind(("127.0.0.1", port)) {
        Ok(l) => Ok(l),
        Err(e) if !fixed => {
            eprintln!("Port {port} is busy ({e}); using another.");
            Ok(TcpListener::bind(("127.0.0.1", 0))?)
        }
        Err(e) => Err(e.into()),
    }
}

pub fn run(port: Option<u16>, open: bool) -> anyhow::Result<()> {
    let app = Arc::new(App::new(Paths::default())?);
    let listener = bind(port.unwrap_or(DEFAULT_PORT), port.is_some())?;
    let url = format!("http://127.0.0.1:{}/", listener.local_addr()?.port());
    eprintln!("wowcoach ui at {url}  (Ctrl+C to stop)");
    eprintln!("Settings: {}", app.paths.settings.display());
    if open {
        open_browser(&url);
    }
    http::serve(listener, move |req| app.handle(req))?;
    Ok(())
}

pub const DEFAULT_PORT: u16 = 8765;

#[cfg(test)]
mod tests;
