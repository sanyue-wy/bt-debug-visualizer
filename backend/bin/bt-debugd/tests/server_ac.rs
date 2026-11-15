//! Integration tests for R34 / AC-39 (loopback, token, Origin) and AC-36 (frontend death leaves
//! the backend and the transport alive).

use bt_debugd::server::{self, AppState};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

struct Server {
    port: u16,
    token: String,
    shutdown: tokio::sync::mpsc::Sender<()>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
    app: Arc<AppState>,
    dir: tempfile::TempDir,
}

async fn start() -> Server {
    let dir = tempfile::tempdir().unwrap();
    let token = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string();
    let listener = server::bind_loopback(0).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    assert!(listener.local_addr().unwrap().ip().is_loopback(), "must bind loopback only");
    let (shutdown_tx, shutdown_rx) = tokio::sync::mpsc::channel(1);
    let (app, pipeline_rx) = AppState::new(
        token.clone(),
        port,
        dir.path().to_path_buf(),
        dir.path().join("dist"),
        false,
        Arc::new(gate::Gate::from_rules(vec![])),
        pdef::ModelTable { model: "test".into(), business_type: "test".into(), params: Vec::new() },
        vec!["test".into()],
        bt_debugd::settings::Performance::default(),
        shutdown_tx.clone(),
        logging::DebugBuffer::new(16),
        bt_debugd::host::SimOptions::default(),
    );
    app.spawn_pipeline(pipeline_rx);
    let router = server::router(app.clone());
    let task = tokio::spawn(server::run_server(listener, router, shutdown_rx));
    tokio::time::sleep(Duration::from_millis(50)).await;
    Server { port, token, shutdown: shutdown_tx, task, app, dir }
}

impl Server {
    async fn stop(self) -> std::io::Result<()> {
        let _ = self.shutdown.send(()).await;
        let _ = tokio::time::timeout(Duration::from_secs(3), self.task).await;
        Ok(())
    }
}

#[derive(Debug)]
struct RawResponse {
    status: u16,
    headers: String,
    body: String,
}

fn request(port: u16, method: &str, path: &str, extra_headers: &[(&str, &str)]) -> RawResponse {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Length: 0\r\n");
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8_lossy(&raw).to_string();
    let (headers, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = headers
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    RawResponse { status, headers: headers.to_string(), body: body.to_string() }
}

fn ws_probe(port: u16, path: &str, origin: Option<&str>) -> RawResponse {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut req = format!(
        "GET {path} HTTP/1.1
Host: 127.0.0.1:{port}
Upgrade: websocket
Connection: Upgrade
Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==
Sec-WebSocket-Version: 13
"
    );
    if let Some(o) = origin {
        req.push_str(&format!("Origin: {o}
"));
    }
    req.push_str("
");
    stream.write_all(req.as_bytes()).unwrap();
    let mut raw = Vec::new();
    // A 101 keeps the connection open; for rejections read headers and Content-Length body.
    loop {
        let mut buf = [0u8; 512];
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&raw);
                if text.starts_with("HTTP/1.1 101") {
                    break;
                }
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let cl = head
                        .lines()
                        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                        .unwrap_or(0);
                    if body.len() >= cl {
                        break;
                    }
                }
            }
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&raw).to_string();
    let (headers, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = headers
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    RawResponse { status, headers: headers.to_string(), body: body.to_string() }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn health_needs_no_token_but_is_loopback_only() {
    let srv = start().await;
    let r = request(srv.port, "GET", "/health", &[]);
    assert_eq!(r.status, 200, "{}", r.headers);
    let body: serde_json::Value = serde_json::from_str(&r.body).unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["port"], srv.port);
    srv.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn token_is_required_for_http_and_wrong_token_is_403() {
    let srv = start().await;
    let no_token = request(srv.port, "GET", "/", &[]);
    assert_eq!(no_token.status, 403);
    assert!(no_token.body.contains("5001"));

    let bad = request(srv.port, "GET", "/?token=deadbeef", &[]);
    assert_eq!(bad.status, 403);
    assert!(bad.body.contains("5001"));

    let ok = request(srv.port, "GET", &format!("/?token={}", srv.token), &[]);
    assert_eq!(ok.status, 200);
    assert!(ok.headers.to_ascii_lowercase().contains("set-cookie"), "index must set the token cookie for assets");
    assert!(ok.body.contains("后端已启动"));

    let asset = request(srv.port, "GET", "/assets/app.js", &[("Cookie", &format!("btdv_token={}", srv.token))]);
    assert_eq!(asset.status, 404, "asset path may be absent, but it must pass auth");

    let metrics_without_token = request(srv.port, "GET", "/metrics", &[]);
    assert_eq!(metrics_without_token.status, 200, "/metrics is loopback-only, token-free");
    srv.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn websocket_handshake_checks_token_and_origin_ac_39() {
    let srv = start().await;
    let good_origin = format!("http://127.0.0.1:{}", srv.port);

    let ok = ws_probe(srv.port, &format!("/ws?token={}", srv.token), Some(&good_origin));
    assert_eq!(ok.status, 101, "{}", ok.headers);

    let bad_token = ws_probe(srv.port, "/ws?token=wrong", Some(&good_origin));
    assert_eq!(bad_token.status, 403);
    assert!(bad_token.body.contains("5001"), "resp={bad_token:?}");

    let bad_origin = ws_probe(srv.port, &format!("/ws?token={}", srv.token), Some("http://evil.example"));
    assert_eq!(bad_origin.status, 403);
    assert!(bad_origin.body.contains("5002"), "resp={bad_origin:?}");

    let missing_origin = ws_probe(srv.port, &format!("/ws?token={}", srv.token), None);
    assert_eq!(missing_origin.status, 403, "Origin is mandatory (R34)");

    srv.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frontend_disconnect_leaves_backend_and_link_alive_ac_36() {
    let srv = start().await;
    let stream = srv.dir.path().join("stream.bin");
    std::fs::write(&stream, framing::encode(b"tick").unwrap()).unwrap();
    let t: Box<dyn transport::BluetoothTransport> =
        Box::new(transport::MockTransport::new(transport::MockConfig::new(&stream)));
    server::open_link(srv.app.clone(), t).await.expect("mock link");
    tokio::time::sleep(Duration::from_millis(100)).await;

    let before: serde_json::Value = serde_json::from_str(&request(srv.port, "GET", "/health", &[]).body).unwrap();
    assert_eq!(before["device"]["link"], "connected", "the backend owns the link");

    // Open a frontend-like WS handshake, then kill the TCP connection.
    let mut ws = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
    ws.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let req = format!(
        "GET /ws?token={} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nOrigin: http://127.0.0.1:{}\r\n\r\n",
        srv.token, srv.port, srv.port
    );
    ws.write_all(req.as_bytes()).unwrap();
    let mut buf = [0u8; 128];
    let n = ws.read(&mut buf).unwrap();
    assert!(String::from_utf8_lossy(&buf[..n]).contains("101"));
    drop(ws); // frontend process "dies"

    std::thread::sleep(Duration::from_millis(100));
    let after = request(srv.port, "GET", "/health", &[]);
    assert_eq!(after.status, 200, "backend must survive frontend disconnect");
    let body: serde_json::Value = serde_json::from_str(&after.body).unwrap();
    assert_eq!(body["device"]["link"], "connected", "transport must stay open");
    let metrics = request(srv.port, "GET", "/metrics", &[]);
    assert_eq!(metrics.status, 200);

    // Reopening a frontend works without restarting anything.
    let reopen: serde_json::Value = serde_json::from_str(&request(srv.port, "GET", "/health", &[]).body).unwrap();
    assert_eq!(reopen["ok"], true);
    let ws_again = ws_probe(srv.port, &format!("/ws?token={}", srv.token), Some(&format!("http://localhost:{}", srv.port)));
    assert_eq!(ws_again.status, 101);

    srv.app.device.lock().unwrap().disconnect();
    srv.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_endpoint_is_token_guarded() {
    let srv = start().await;
    let denied = request(srv.port, "POST", "/api/shutdown", &[]);
    assert_eq!(denied.status, 403);
    let ok = request(srv.port, "POST", &format!("/api/shutdown?token={}", srv.token), &[]);
    assert_eq!(ok.status, 200);
    let _ = tokio::time::timeout(Duration::from_secs(3), srv.task).await;
}