//! Phase-4 acceptance tests: CLI/admin endpoints (AC-32), log replay (AC-33), persistent-log
//! export and debug-ring handling (AC-28/29), and end-to-end anomaly recovery (AC-27, R16/V14).

use bt_debugd::pipeline::ServerEvent;
use bt_debugd::server::{self, AppState, LinkSpec};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

fn table() -> pdef::ModelTable {
    pdef::ModelTable {
        model: "test".into(),
        business_type: "test".into(),
        params: vec![pdef::ParamMeta {
            id: "TEST_KP".into(),
            display_name: "测试 KP".into(),
            group: "PID".into(),
            dtype: pdef::DType::Float32,
            unit: "".into(),
            min: 0.0,
            max: 10.0,
            step: 0.1,
            default: 1.0,
            persistence: pdef::Persistence::Ram,
            out_of_range: pdef::OutOfRange::Block,
            access: pdef::Access::Rw,
            param_set_version: 1,
            description: "phase-4 test parameter".into(),
            condition: String::new(),
            migrate: None,
        }],
    }
}

struct Server {
    port: u16,
    token: String,
    shutdown: tokio::sync::mpsc::Sender<()>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
    app: Arc<AppState>,
    path: PathBuf,
    /// Kept alive for `start()`; shared-directory tests pass an external path instead.
    dir: Option<tempfile::TempDir>,
}

async fn start() -> Server {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_path_buf();
    let mut srv = start_at(path, bt_debugd::host::SimOptions::default()).await;
    srv.dir = Some(dir);
    srv
}

async fn start_at(config_dir: PathBuf, sim: bt_debugd::host::SimOptions) -> Server {
    let token = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string();
    let listener = server::bind_loopback(0).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (shutdown_tx, shutdown_rx) = tokio::sync::mpsc::channel(1);
    let (app, pipeline_rx) = AppState::new(
        token.clone(),
        port,
        config_dir.clone(),
        config_dir.join("dist"),
        true,
        Arc::new(gate::Gate::from_rules(vec![])),
        table(),
        vec!["test".into()],
        bt_debugd::settings::Performance::default(),
        shutdown_tx.clone(),
        logging::DebugBuffer::new(16),
        sim,
    );
    app.spawn_pipeline(pipeline_rx);
    let router = server::router(app.clone());
    let task = tokio::spawn(server::run_server(listener, router, shutdown_rx));
    tokio::time::sleep(Duration::from_millis(50)).await;
    Server { port, token, shutdown: shutdown_tx, task, app, path: config_dir, dir: None }
}

impl Server {
    async fn stop(self) -> std::io::Result<()> {
        let _ = self.shutdown.send(()).await;
        let _ = tokio::time::timeout(Duration::from_secs(3), self.task).await;
        Ok(())
    }

    fn request(&self, method: &str, path: &str, body: Option<&str>) -> (u16, serde_json::Value) {
        let sep = if path.contains('?') { '&' } else { '?' };
        let path = format!("{path}{sep}token={}", self.token);
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let body = body.unwrap_or("");
        let ctype = if body.is_empty() { "" } else { "Content-Type: application/json\r\n" };
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n{ctype}Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(req.as_bytes()).unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).unwrap();
        let text = String::from_utf8_lossy(&raw);
        let (head, payload) = text.split_once("\r\n\r\n").unwrap();
        let status = head.lines().next().unwrap().split_whitespace().nth(1).unwrap().parse().unwrap();
        let payload = if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
            decode_chunked(payload)
        } else {
            payload.to_string()
        };
        (status, serde_json::from_str(&payload).unwrap_or(serde_json::Value::Null))
    }
}

fn decode_chunked(mut s: &str) -> String {
    let mut out = String::new();
    loop {
        let Some((size, rest)) = s.split_once("\r\n") else { break };
        let Ok(n) = usize::from_str_radix(size.trim(), 16) else { break };
        if n == 0 {
            break;
        }
        if rest.len() < n {
            out.push_str(rest);
            break;
        }
        out.push_str(&rest[..n]);
        s = rest[n..].trim_start_matches("\r\n");
    }
    out
}

fn find_file(dir: &std::path::Path, name: &str) -> Option<PathBuf> {
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(found) = find_file(&path, name) {
                return Some(found);
            }
        } else if path.file_name().and_then(|n| n.to_str()) == Some(name) {
            return Some(path);
        }
    }
    None
}

// AC-32: CLI read/write go through the same host actor as the UI.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_read_write_roundtrip_ac32() {
    let srv = start().await;
    srv.app.connect_link(LinkSpec::Sim).await.unwrap();

    let (status, body) = srv.request("GET", "/api/param/read?id=TEST_KP", None);
    assert_eq!(status, 200, "{body}");
    let value = body["data"]["value"].as_f64().unwrap();
    assert!((value - 1.0).abs() < 1e-6, "default value expected, got {value}");

    let (status, body) = srv.request(
        "POST",
        "/api/param/write",
        Some(r#"{"id":"TEST_KP","value":3.5}"#),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["result"], "applied", "{body}");
    assert_eq!(body["data"]["readbackOk"], true, "{body}");

    let (_, body) = srv.request("GET", "/api/param/read?id=TEST_KP", None);
    assert!((body["data"]["value"].as_f64().unwrap() - 3.5).abs() < 1e-6);

    // Downstream out-of-range is rejected with 2002 and the value is unchanged.
    let (status, body) = srv.request(
        "POST",
        "/api/param/write",
        Some(r#"{"id":"TEST_KP","value":99}"#),
    );
    assert_ne!(status, 200);
    assert_eq!(body["error"]["code"], 2002, "{body}");
    let (_, body) = srv.request("GET", "/api/param/read?id=TEST_KP", None);
    assert!((body["data"]["value"].as_f64().unwrap() - 3.5).abs() < 1e-6);

    // Missing token is refused by the same middleware as the UI (5001).
    let mut stream = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
    stream
        .write_all(b"GET /api/param/read?id=TEST_KP HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8_lossy(&raw);
    assert!(text.contains("5001"), "missing token must be 5001: {text}");

    srv.stop().await.unwrap();
}

// AC-33: replay accepts raw bytes and structured L2, and reports per-line errors without aborting.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replay_accepts_bytes_and_structured_frames_ac33() {
    let srv = start().await;
    srv.app.connect_link(LinkSpec::Sim).await.unwrap();

    let (status, body) = srv.request(
        "POST",
        "/api/replay",
        Some(
            r#"{"frames":[
                {"hex":"zz"},
                {"cmd":2,"seq":9,"payloadHex":""},
                {"cmd":17,"seq":1,"payloadHex":"544553545f4b50"}
            ]}"#,
        ),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["bytes"], 0);
    assert_eq!(body["data"]["structured"], 2);
    assert_eq!(body["data"]["errors"].as_array().unwrap().len(), 1);
    assert_eq!(body["data"]["errors"][0]["index"], 0);

    // Oversized batches are refused before any injection.
    let frames: Vec<String> = (0..2001).map(|_| r#"{"hex":"00"}"#.to_string()).collect();
    let payload = format!(r#"{{"frames":[{}]}}"#, frames.join(","));
    let (status, body) = srv.request("POST", "/api/replay", Some(&payload));
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["error"]["code"], 6004);

    srv.stop().await.unwrap();
}

// AC-28/29: export only persistent logs; debug snapshots are named nonpersistent and excluded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn log_export_excludes_debug_snapshots_ac28_29() {
    let srv = start().await;
    let logs = srv.path.join("logs");
    std::fs::create_dir_all(&logs).unwrap();
    std::fs::write(logs.join("bt-debugd.2026-11-15.log"), b"persistent line\n").unwrap();
    std::fs::write(logs.join("debug_1.nonpersistent.log"), b"debug line\n").unwrap();

    let (status, body) = srv.request("GET", "/api/logs/files", None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["files"].as_array().unwrap().len(), 2);

    let (status, body) = srv.request("POST", "/api/logs/export", Some("{}"));
    assert_eq!(status, 200, "{body}");
    let path = PathBuf::from(body["data"]["path"].as_str().unwrap());
    assert!(path.is_file(), "archive missing at {}", path.display());
    let bytes = std::fs::read(&path).unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("bt-debugd.2026-11-15.log"));
    assert!(!text.contains("nonpersistent"), "debug log leaked into export");

    let (status, body) = srv.request("POST", "/api/logs/debug/save", Some("{}"));
    assert_eq!(status, 200, "{body}");
    let saved = body["data"]["path"].as_str().unwrap();
    assert!(saved.contains("nonpersistent"), "debug save must be marked: {saved}");
    assert!(PathBuf::from(saved).is_file());

    let (status, body) = srv.request("GET", "/api/logs/debug?limit=10", None);
    assert_eq!(status, 200, "{body}");
    assert!(body["data"]["capacity"].as_u64().unwrap() >= 16);

    srv.stop().await.unwrap();
}

// AC-27 / V14: a corrupt pset primary falls back to the backup and surfaces a 4002 notice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn corrupt_pset_primary_recovers_from_backup_ac27() {
    let srv = start().await;
    srv.app.connect_link(LinkSpec::Sim).await.unwrap();

    let (status, body) = srv.app.host.create_set("测试".into()).await.into_response();
    assert_eq!(status, 200, "{body}");
    let primary = find_file(&srv.path, "set_primary.json").expect("pset written");
    let backup = primary.with_file_name("set_backup.json");
    assert!(backup.is_file(), "backup slot must exist after save");

    std::fs::write(&primary, b"{ not json").unwrap();
    let mut events = srv.app.bus.subscribe();
    srv.app.host.hello().await.unwrap();

    let mut code = None;
    while let Ok(ev) = tokio::time::timeout(Duration::from_secs(2), events.recv()).await {
        match ev {
            Ok(ServerEvent::Notice { code: c, .. }) => {
                code = Some(c);
                break;
            }
            Ok(_) => continue,
            Err(_) => break,
        }
    }
    assert_eq!(code, Some(4002), "recovery must notify 4002");
    // The store rewrites the primary from the backup.
    let rewritten = std::fs::read_to_string(&primary).unwrap();
    assert!(rewritten.contains("BTDV"), "primary must be rewritten: {rewritten}");

    srv.stop().await.unwrap();
}

trait IntoResponse {
    fn into_response(self) -> (u16, serde_json::Value);
}

impl IntoResponse for Result<serde_json::Value, session::OpsError> {
    fn into_response(self) -> (u16, serde_json::Value) {
        match self {
            Ok(v) => (200, v),
            Err(e) => (400, serde_json::json!({ "code": e.code, "message": e.message })),
        }
    }
}

// V14 断电/掉电: RAM parameters reset on a power cycle, the disk-backed archive does not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn power_cycle_resets_ram_but_keeps_the_archived_set() {
    let srv = start().await;
    srv.app.connect_link(LinkSpec::Sim).await.unwrap();
    srv.app.host.create_set("测试".into()).await.unwrap();
    srv.app.host.write("TEST_KP".into(), 3.5).await.unwrap();
    let (_, body) = srv.request("GET", "/api/param/read?id=TEST_KP", None);
    assert!((body["data"]["value"].as_f64().unwrap() - 3.5).abs() < 1e-6);

    // Pull the cable and power-cycle the simulated device.
    srv.app.disconnect_link();
    tokio::time::sleep(Duration::from_millis(100)).await;
    srv.app.connect_link(LinkSpec::Sim).await.unwrap();

    let (_, body) = srv.request("GET", "/api/param/read?id=TEST_KP", None);
    assert!(
        (body["data"]["value"].as_f64().unwrap() - 1.0).abs() < 1e-6,
        "RAM parameter must reset to its default after a power cycle"
    );

    // The archive lives on disk, so the local value is still 3.5 and the diff reports it.
    let diff = srv.app.host.diff().await.unwrap();
    assert!(diff["changed"].as_u64().unwrap() >= 1, "{diff}");

    srv.stop().await.unwrap();
}

fn pset_dirs(config: &std::path::Path) -> Vec<String> {
    let root = config.join("params").join("test").join("test");
    let mut out: Vec<String> = std::fs::read_dir(root)
        .map(|it| {
            it.flatten()
                .filter(|e| e.path().is_dir())
                .filter_map(|e| e.file_name().to_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

// AC-17 / OI-08: identity = name + UID. Same name on a different UID gets its own archive and a
// rename prompt; the same UID after a module swap (MAC change) reuses the existing archive.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn identity_is_name_plus_uid_ac17() {
    use bt_debugd::host::SimOptions;
    let base = tempfile::tempdir().unwrap();
    let uid_a = [0x11u8; 12];
    let uid_b = [0x22u8; 12];

    let mut sim_a = SimOptions::default();
    sim_a.uid = Some(uid_a);
    sim_a.name = Some("CAR".into());
    let a = start_at(base.path().to_path_buf(), sim_a).await;
    a.app.connect_link(LinkSpec::Sim).await.unwrap();
    let status = a.app.host.status().await.unwrap();
    assert_eq!(status["hello"]["uid"], "111111111111111111111111");
    a.app.host.create_set("CAR".into()).await.unwrap();
    assert_eq!(pset_dirs(base.path()), vec!["CAR_111111111111111111111111".to_string()]);
    a.stop().await.unwrap();

    // Same name, different UID: a second archive + a conflict prompt.
    let mut sim_b = SimOptions::default();
    sim_b.uid = Some(uid_b);
    sim_b.name = Some("CAR".into());
    let b = start_at(base.path().to_path_buf(), sim_b).await;
    b.app.connect_link(LinkSpec::Sim).await.unwrap();
    let hello = b.app.host.hello().await.unwrap();
    assert!(
        hello["nameConflicts"].as_array().unwrap().iter().any(|v| v == "CAR"),
        "same name on a different UID must prompt a rename: {hello}"
    );
    b.app.host.create_set("CAR".into()).await.unwrap();
    assert_eq!(
        pset_dirs(base.path()),
        vec![
            "CAR_111111111111111111111111".to_string(),
            "CAR_222222222222222222222222".to_string()
        ]
    );
    b.stop().await.unwrap();

    // Same UID after a Bluetooth-module swap: reuse the archive, no third directory.
    let mut sim_c = SimOptions::default();
    sim_c.uid = Some(uid_a);
    sim_c.name = Some("CAR".into());
    let c = start_at(base.path().to_path_buf(), sim_c).await;
    c.app.connect_link(LinkSpec::Sim).await.unwrap();
    let status = c.app.host.status().await.unwrap();
    assert_eq!(status["pset"]["name"], "CAR");
    assert_eq!(status["pset"]["uid"], "111111111111111111111111");
    assert_eq!(pset_dirs(base.path()).len(), 2, "MAC change must not create a new archive");
    c.stop().await.unwrap();

    // Invalid UID (all zero): debugging is allowed but archiving is refused.
    let mut sim_d = SimOptions::default();
    sim_d.uid = Some([0u8; 12]);
    sim_d.name = Some("CAR".into());
    let d = start_at(base.path().to_path_buf(), sim_d).await;
    d.app.connect_link(LinkSpec::Sim).await.unwrap();
    let err = d.app.host.create_set("BAD".into()).await.unwrap_err();
    assert_eq!(err.code, errors::UNSUPPORTED_PARAM, "{}", err.message);
    assert_eq!(pset_dirs(base.path()).len(), 2, "invalid UID must not create a directory");
    d.stop().await.unwrap();
}
