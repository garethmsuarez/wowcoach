use super::*;
use std::io::{Read, Write};

/// A logs folder holding the synthetic M+ sample as a game-named log, and UI
/// files in a temp dir.
fn setup(tag: &str) -> (Arc<App>, PathBuf) {
    let root = std::env::temp_dir().join(format!("wowcoach-ui-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let logs = root.join("Logs");
    std::fs::create_dir_all(&logs).unwrap();
    let sample = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../samples/mplus.txt");
    std::fs::copy(sample, logs.join("WoWCombatLog-112026_200000.txt")).unwrap();
    std::fs::write(root.join("secret.txt"), "not a log").unwrap();
    let paths = Paths {
        settings: root.join("config").join("ui.toml"),
        reports: root.join("reports"),
    };
    (Arc::new(App::new(paths).unwrap()), root)
}

fn get(app: &Arc<App>, path: &str) -> Response {
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    app.handle(&Request {
        method: "GET".into(),
        path: path.into(),
        query: query
            .split('&')
            .filter(|p| !p.is_empty())
            .map(|p| {
                let (k, v) = p.split_once('=').unwrap();
                (k.into(), http::percent_decode(v, true))
            })
            .collect(),
        ..Request::default()
    })
}

fn post(app: &Arc<App>, path: &str, body: Value) -> Response {
    app.handle(&Request {
        method: "POST".into(),
        path: path.into(),
        body: body.to_string().into_bytes(),
        ..Request::default()
    })
}

fn body(r: &Response) -> Value {
    serde_json::from_slice(&r.body).unwrap()
}

#[test]
fn settings_logs_and_analyze() {
    let (app, root) = setup("flow");
    let logs_dir = root.join("Logs");
    assert_eq!(get(&app, "/").status, 200);
    assert_eq!(get(&app, "/api/logs").status, 400, "no folder chosen yet");

    let r = post(
        &app,
        "/api/settings",
        json!({ "logs_dir": root.join("nope") }),
    );
    assert_eq!(r.status, 400);
    let r = post(
        &app,
        "/api/settings",
        json!({ "logs_dir": logs_dir, "season_pack": "none" }),
    );
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    assert!(root.join("config/ui.toml").is_file());
    // a restarted UI remembers the folder
    let again = App::new(app.paths.clone()).unwrap();
    assert_eq!(
        again.settings.lock().unwrap().logs_dir,
        Some(std::fs::canonicalize(&logs_dir).unwrap())
    );

    let r = get(&app, "/api/dirs?path=".to_string().as_str());
    assert_eq!(r.status, 200);
    let r = get(&app, &format!("/api/dirs?path={}", logs_dir.display()));
    assert_eq!(body(&r)["logs"], 1);

    let l = body(&get(&app, "/api/logs"));
    let entries = &l["logs"][0]["entries"];
    assert_eq!(entries.as_array().unwrap().len(), 1);
    assert_eq!(entries[0]["label"], "+12 Test Spire");
    assert_eq!(entries[0]["group"].as_array().unwrap().len(), 5);
    let start = entries[0]["start"].as_u64().unwrap();

    // only logs inside the folder
    for bad in ["../secret.txt", "..", "", "/etc/passwd"] {
        let r = post(
            &app,
            "/api/analyze",
            json!({ "picks": [{ "file": bad, "start": 0 }] }),
        );
        assert_eq!(r.status, 403, "{bad}");
    }
    assert_eq!(
        post(&app, "/api/analyze", json!({ "picks": [] })).status,
        400
    );

    let r = post(
        &app,
        "/api/analyze",
        json!({ "picks": [{ "file": "WoWCombatLog-112026_200000.txt", "start": start }] }),
    );
    let job = body(&r)["job"].as_u64().unwrap();
    let report = loop {
        let j = body(&get(&app, &format!("/api/jobs/{job}")));
        match j["state"].as_str().unwrap() {
            "done" => break j["report"].as_u64().unwrap(),
            "failed" => panic!("{}", j["error"]),
            _ => std::thread::sleep(std::time::Duration::from_millis(20)),
        }
    };
    let r = get(&app, &format!("/report/{report}"));
    let html = String::from_utf8(r.body).unwrap();
    assert!(html.contains("Test Spire"));
    assert!(html.contains("Back to logs"));
    // saved with its fight titles, and listed under Reports
    let list = body(&get(&app, "/api/reports"));
    let reports = list["reports"].as_array().unwrap();
    assert_eq!(reports.len(), 1);
    assert!(
        reports[0]["fights"][0]
            .as_str()
            .unwrap()
            .starts_with("+12 Test Spire")
    );
    let name = reports[0]["name"].as_str().unwrap();
    let r = get(&app, &format!("/saved/{name}"));
    assert_eq!(r.status, 200);
    assert!(String::from_utf8(r.body).unwrap().contains("Back to logs"));
    for bad in ["../config/ui.toml", "..%2Fsecret.txt", "x.html"] {
        assert_eq!(get(&app, &format!("/saved/{bad}")).status, 404, "{bad}");
    }
    assert_eq!(get(&app, "/report/999").status, 404);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn server_refuses_foreign_hosts_and_forms() {
    let (app, root) = setup("guard");
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || http::serve(listener, move |req| app.handle(req)));
    let send = |raw: String| {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(raw.as_bytes()).unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    };
    let ok = send(format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"));
    assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
    assert!(ok.contains("<title>wowcoach</title>"));
    let rebound = send("GET /api/settings HTTP/1.1\r\nHost: evil.example\r\n\r\n".into());
    assert!(rebound.starts_with("HTTP/1.1 403"), "{rebound}");
    let form = send(format!(
        "POST /api/settings HTTP/1.1\r\nHost: localhost:{port}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: 2\r\n\r\na="
    ));
    assert!(form.starts_with("HTTP/1.1 415"), "{form}");
    std::fs::remove_dir_all(root).unwrap();
}
