# Local web UI: pick a log, then the keys and boss pulls to analyze

Goal: make wowcoach easy to use day to day. Today it means typing `analyze` with paths to raw logs of 60–330 MB,
and every key and pull in each file is analysed. Instead, `wowcoach ui` serves a page on 127.0.0.1 and opens
the browser. You pick the WoW `Logs` folder once (it's saved), tick the keys and boss pulls you want across
logs, and the existing HTML report opens in the same tab.

## Decisions (2026-12-18)
- **Kind:** a local web UI served by the binary. The report (`report::html`, self-contained with inline CSS) is
  shown as is. Not a TUI or desktop app. The UI leads into M8's hosted server.
- **Logs:** read from the game's `Logs` folder. The user picks the path in the UI, and it's saved in a config
  file.
- **Granularity:** whole M+ keys and raid boss pulls, across logs. No trash-pull or time-range picking.
- **Dependencies:** a small hand-rolled HTTP/1.1 server on `std::net`, as with the base64 helper in `wcl::net`.
  `tiny_http` is the fallback if that turns out messy, and the PR would say so.

## What the logs support (probed 2026-12-18, 16 logs in `test logs/`, 2.1 GB)

| Question | Finding |
|---|---|
| How many entries per log? | 0–5 keys and 0–22 encounters per log. A raid night (`112126_185759`) has 12 boss pulls; `112326_184055` has 5 keys. |
| Is indexing cheap? | A grep for the start events over the 331 MB log takes 0.3 s, so one pass with a byte-level event peek is fast. Caching still matters for the browser's repeated refreshes. |
| `CHALLENGE_MODE_END` | Logged twice per key: a spurious all-zero END (`2813,0,0,0,0.000000,0.000000`) just before each `CHALLENGE_MODE_START`, then the real one. The index ignores an END when no key is open. |
| Abandoned keys | `112326_003739` has a START and only the spurious END. The key runs to the next START, header or EOF, and is marked abandoned (or `open` at EOF). |
| `COMBAT_LOG_VERSION` | 2–13 per log: written again at every zone change, often twice. All 115 in the set are identical (`22`, advanced on, `12.1.5`). Analysing a range feeds the **last header before it**. |
| Boss encounters in a key | Nested `ENCOUNTER_START/END` inside a key; they stay part of the key, as in `segments()` in `tools/anonymise_log.py`. |
| Group | `COMBATANT_INFO` follows each START (22–224 per log). |

## Design

### Index (`crates/core/src/logindex.rs`)
- One pass over the raw bytes. A line is parsed only when its event name, peeked after the double space, is
  `COMBAT_LOG_VERSION`, `CHALLENGE_MODE_START/END`, `ENCOUNTER_START/END` or `COMBATANT_INFO`. Names come from
  the first event with a group GUID as source.
- `Entry` holds:
  - `id`, kind (Key or Boss), and the byte range `start..end`;
  - the offset of the header to feed first;
  - the name (dungeon or encounter), and the level and affixes, or the difficulty;
  - the start time (UTC ms, `parse_timestamp`) and duration;
  - the result: completed (with the run time) or abandoned for keys, kill or wipe for bosses;
  - the group (name and spec);
  - an `open` flag for an entry still running at EOF.
- Cache in `~/.cache/wowcoach/index/`, keyed by path, size and mtime. A log that only grew resumes from the
  last complete offset.

### Analysing a part
`analyze_ranges(file, ranges, cfg)` in `lib.rs` feeds each range's header line, seeks to the range, and streams
it into one `Analyzer`, the same path as `analyze_log`. Picking every entry gives the same report as the whole
file.

### UI server (`crates/cli/src/ui/`, feature `ui`, default on)
- **Security:**
  - binds to `127.0.0.1` only;
  - rejects a `Host` other than `127.0.0.1:PORT` / `localhost:PORT` (blocks DNS rebinding);
  - POSTs need `Content-Type: application/json` (blocks cross-site form posts);
  - reads only files inside the configured logs folder (canonicalised).
- **Settings:** `$XDG_CONFIG_HOME/wowcoach/ui.toml` (default `~/.config/wowcoach/ui.toml`). It holds
  `logs_dir`, an optional `config` TOML path, the season pack choice, `compare_top` and `rankings`.
- **Folder picker:** served by the backend, because browsers don't expose full paths.
  - `GET /api/dirs?path=` lists subfolders and whether a folder holds `WoWCombatLog*.txt`.
  - It offers detected candidates: Wine/Lutris/Proton/Steam prefixes ending in
    `World of Warcraft/_retail_/Logs`, the Windows and macOS default installs, and `./test logs`.
  - A pasted path also works.
- **Endpoints:**
  - `GET /`: the app page (inline HTML/CSS/JS);
  - `GET/POST /api/settings`;
  - `GET /api/logs`: logs in the folder, newest first, with their entries;
  - `POST /api/analyze` → a job id, with the analysis on a thread;
  - `GET /api/jobs/{id}`;
  - `GET /report/{id}`: the HTML, also saved under `~/.local/share/wowcoach/reports/`.
- **Page:**
  - With no `logs_dir`, it opens on Settings.
  - Otherwise it lists logs, each expanding into its keys and pulls. A row shows the dungeon or boss, the
    `+level` or difficulty, date and time, duration, result, and the group.
  - Checkboxes work across logs, plus "all keys of this dungeon", because the kick plan wants every key.
  - Analyze, then the report in the same tab with "Back to logs".
- **Start-up:** `wowcoach ui [--port N] [--no-open]` prints the URL and opens the browser (`xdg-open` /
  `open` / `cmd /c start`).

## PRs
1. **Index and partial analysis** (branch `ui-index`): `logindex.rs`, `analyze_ranges`, the index cache, and
   the CLI's `wowcoach list LOG...` and `analyze LOG --pick 1,3`. No UI.
2. **`wowcoach ui`** (branch `ui-server`): server, settings, folder picker, log list, analyze jobs, report view.
   Factor the report building out of `finish()` in `main.rs` so the CLI and the UI share it.
3. **Polish from use** (branch `ui-polish`):
   - new logs appear while the page is open (it polls `/api/logs`);
   - WCL options (`compare_top`, `rankings`) when the WCL credentials are set, with point cost and progress;
   - a list of earlier reports;
   - fixes from manual testing.

## PR 1 findings
- **Speed:** indexing all 16 logs (2.1 GB) takes 1.0 s cold and 2 ms from the cache.
  - The whole analyze is itself fast: 0.9 s for the 331 MB log.
  - Picking only the last entry still takes 0.7 s, because of the lead-in below.
- **Same report:** picking every entry gives exactly the whole-file report (fights, progression, kick plans) on all
  16 logs, with and without the season pack: 78 entries, 78 fights.
- **Pets need the lead-in:** at first, keys matched but 11 delve and raid pulls didn't. A pet or guardian summoned
  before `ENCOUNTER_START` had no owner, so its damage was lost (0.4% of a delve fight's damage). The lines before
  each range now go through `Analyzer::learn`: specs and owners, no fights. Keys never showed it, because owners
  are learned again within a 20+ minute run.
- **Times:** a completed key's official time includes death penalties, so it's longer than the log's start-to-end
  time (27:23 vs 26:16 for the +12 Den). `list` shows the official time and "timed +N" / "depleted" from the
  pack's timers, as the report titles do. Hand-checked: Murder Row's END says 1,364,061 ms (22:44) and Voidscar's
  1,511,212 ms (25:11).
- **Across logs:** `--pick 5,8` across two logs (+13 and +12 Den of Nalorakk) gives one kick plan covering both keys.
- **What `list` shows:** delve bosses are listed too ("Den'Zara (Delve)"), as the analyzer reports them.

## PR 2 findings
- **No new crates:** the hand-rolled HTTP server is ~250 lines with tests. The CLI's `ui` feature only adds the
  workspace's own `serde` and `toml`.
- **Live run on `test logs/`:**
  - `/api/logs` answers in 8 ms from the index cache: 16 logs, 78 entries.
  - Picking the +13 and +12 Den of Nalorakk from two logs gives a report with both keys, saved under
    `reports/`.
  - A foreign `Host` gets 403, a form POST 415, and `../README.md` as a log 403.
- **Folder detection:** this machine has a Steam (Proton) prefix with a WoW `Logs` folder under
  `~/.local/share/Steam/steamapps/compatdata/<id>/pfx/drive_c/Program Files (x86)/World of Warcraft/_retail_/Logs`.
  The Settings page offers it as a one-click choice.
- **Picks:** a pick is a log file name and the entry's byte offset, not a list number. The offset stays the same
  while a log grows. If an entry is gone, the analysis asks you to reload.
- **Fight order:** fights are sorted by start time, whatever order the boxes were ticked in.
- **"Select all finished keys of …":** leaves out abandoned and running keys. Kings' Rest has 6 keys in the set,
  2 of them abandoned after about 2 minutes.
- **Left for PR 3:** WCL options, a list of earlier reports, and the list refreshing on its own. Use the **Logs**
  link to reload it for now.

## PR 3 findings
- **Warcraft Logs in the UI:** `attach_top_runs` and `attach_rankings` now take a `WclOpts` (`compare_top`,
  `compare_max_points`, `rankings`). The CLI fills it from its flags, the UI from its settings.
  - Settings shows the options only when the WCL credentials are set; otherwise it says how to set them.
  - A live +13 Den of Nalorakk with `compare_top = 5` got the "Damage taken vs top runs" table for 38 points.
  - With bad credentials the report still arrives, and the bar says "Top runs from Warcraft Logs: Warcraft Logs
    rejected the client ID/secret (HTTP 401)".
- **Earlier reports:** a Reports view lists the saved reports, newest first, with their fight titles from the
  `.json` written beside each. Reports saved before this PR have no `.json` and show their file name.
- **Live list:** a log cut halfway through a key lists it as "in progress"; once the rest is appended it lists
  "completed", through the cache's resume path. The page fetches the list every 10 s while it's showing (not
  while an analysis runs or the tab is hidden). It re-renders only on a change, and keeps the cards open or
  closed as they were.

## Verification
- All five CI commands, including `--no-default-features` (with `ui` off, nothing changes). The golden test
  stays unchanged.
- PR 1:
  - unit tests on `samples/mplus.txt` and a generated raid sample: boundaries, nested bosses, the spurious
    END, a key with no END;
  - picking every entry gives the same JSON as the whole file;
  - `wowcoach list` on all of `test logs/`, with first and cached index times;
  - hand-check 2 entries against the raw lines.
- PR 2, by hand:
  - set the folder through the picker and restart (it's remembered);
  - pick 2 keys of one dungeon from 2 logs, and check the kick plan covers both;
  - a foreign `Host` header gets 403;
  - a path outside the folder is refused.
