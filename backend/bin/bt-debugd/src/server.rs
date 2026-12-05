//! HTTP + WebSocket server, loopback only (R34, AC-39).
//!
//! Routes:
//! - `GET /`            index (sets an HttpOnly token cookie so asset requests authenticate)
//! - `GET /health`      liveness + device state (loopback only)
//! - `GET /metrics`     RSS / queues / frame counters for AC-23 (loopback only)
//! - `POST /api/shutdown` graceful stop from the CLI
//! - `GET /api/param/read?id=…`, `POST /api/param/write`  CLI read/write against the running host
//! - `POST /api/replay`  replay captured frames (bytes or structured L2) into the byte entry (AC-33)
//! - `GET /api/logs/files`, `POST /api/logs/export`, `GET /api/logs/debug`,
//!   `POST /api/logs/debug/save`  persistent-log export / debug-ring snapshot (AC-28, AC-29)
//! - `GET /ws?token=…`  realtime channel (token + Origin whitelist)
//! - everything else    static files from the frontend dist directory
//!
//! The debug byte entry (V17, AC-31) is `{"type":"debug.inject","hex":"…"}` on the WS.

use crate::configmap;
use crate::host::{self, HostHandle};
use crate::paths;
use crate::metrics::{Metrics, MetricsSnapshot};
use crate::pipeline::{self, Pipeline, PipelineCmd, PipelineSender, PipelineSendError, ServerEvent};
use crate::security;
use crate::session::DeviceRuntime;
use crate::settings::Performance;
use logging::DebugBuffer;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Json, Response};
use axum::routing::{get, post};
use axum::Router;
use device::DeviceState;
use errors::{ErrorDef, DEVICE_BUSY, INJECTION_REJECTED, TOKEN_INVALID, lookup};
use futures_util::{SinkExt, StreamExt};
use pdef::ModelTable;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::io::Write;
use std::collections::BTreeMap;
use session::Client;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use tokio::sync::{mpsc, watch, OwnedSemaphorePermit, Semaphore};
use tower_http::services::{ServeDir, ServeFile};
use transport::{BluetoothTransport, TransportError};

const BROADCAST_CAPACITY: usize = 2048;
const WS_OUTBOUND_QUEUE_CAPACITY: usize = 64;
const WS_OUTBOUND_BYTE_CAPACITY: usize = 512 * 1024;
const WS_CLIENT_CAPACITY: usize = 32;
const WS_REQUEST_CAPACITY: usize = 64;
const WS_STOP_REQUEST_CAPACITY: usize = 16;
const WS_REQUEST_CAPACITY_PER_CLIENT: usize = 32;
const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const REPLAY_REQUEST_CAPACITY: usize = 2;
const MAX_REPLAY_BODY_BYTES: usize = 2 * 1024 * 1024;

/// How a link is (re)opened. Kept so the watchdog can reconnect without asking the UI again.
#[derive(Clone)]
pub enum LinkSpec {
    Sim,
    Spp(String),
    /// Transparent BLE module (DX-BT24 etc.) reached over GATT.
    Ble(transport::BleConfig),
    Mock(PathBuf),
}

impl LinkSpec {
    /// Stable identity used to tell whether the user has since selected another link.
    pub fn name(&self) -> String {
        match self {
            LinkSpec::Sim => "sim".to_string(),
            LinkSpec::Spp(port) => format!("spp:{port}"),
            LinkSpec::Ble(cfg) => cfg.describe(),
            LinkSpec::Mock(path) => format!("mock:{}", path.display()),
        }
    }

    /// v1.3 §1 `linkType`. The contract allows only `serial` / `ble` / `mock`; the simulated and
    /// replayed links both present as `mock` so the UI treats them as non-hardware.
    pub fn link_type(&self) -> &'static str {
        match self {
            LinkSpec::Sim | LinkSpec::Mock(_) => "mock",
            LinkSpec::Spp(_) => "serial",
            LinkSpec::Ble(_) => "ble",
        }
    }
}

pub struct AppState {
    pub token: String,
    pub port: u16,
    pub started: Instant,
    pub metrics: Arc<Metrics>,
    pub bus: broadcast::Sender<ServerEvent>,
    pub pipeline_tx: PipelineSender,
    /// Bound outstanding WS tasks, including tasks waiting on device I/O or BLE scans.
    ws_requests: Arc<Semaphore>,
    /// Emergency stops have independent admission even when ordinary requests are saturated.
    ws_stop_requests: Arc<Semaphore>,
    ws_client_slots: Arc<Semaphore>,
    replay_requests: Arc<Semaphore>,
    pub device: Arc<Mutex<DeviceRuntime>>,
    pub config_dir: PathBuf,
    pub dist_dir: PathBuf,
    pub mock: bool,
    /// Read-only gate rules (T7); loaded and seal-checked before the server starts.
    pub gate: Arc<gate::Gate>,
    pub shutdown_tx: mpsc::Sender<()>,
    /// Request/response associator shared with the pipeline.
    pub client: Arc<Client>,
    /// Host actor: parameter-set orchestration and the WS command API.
    pub host: HostHandle,
    /// Parameter table (R22) — the UI's single source of truth.
    pub table: Arc<ModelTable>,
    /// Runtime-adjustable performance thresholds (R15).
    pub perf: Arc<RwLock<Performance>>,
    /// Last link selection, used by the reconnect watchdog.
    pub link: Mutex<Option<LinkSpec>>,
    /// Serialises reconnect attempts.
    pub reconnect: tokio::sync::Mutex<()>,
    /// Serialises `connect_link` itself. A BLE scan takes seconds and two concurrent scans
    /// compete for the same adapter (each can then fail); repeated clicks used to start one
    /// scan each, so a duplicate request is now refused instead of queued.
    pub connect_gate: tokio::sync::Mutex<()>,
    /// In-memory debug ring (never written to persistent files automatically, AC-29).
    pub debug: DebugBuffer,
    /// Simulated-firmware options (`--sim …`, `docs/hw-validation.md`).
    pub sim: host::SimOptions,
    /// Sealed reason / telemetry display tables (`config/reason`, `config/telemetry`).
    pub maps: Arc<configmap::Maps>,
    /// Business types this backend was started with (`--business`), reused by a relaunch.
    pub business: Vec<String>,
    /// v1.3: the profile currently in force, written by the host on HELLO and read by
    /// `profile.get` / `telemetry_meta` / the handshake payload (contract §2/§3).
    pub profile: Arc<RwLock<Arc<pdef::ActiveProfile>>>,
}

impl AppState {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        token: String,
        port: u16,
        config_dir: PathBuf,
        dist_dir: PathBuf,
        mock: bool,
        gate: Arc<gate::Gate>,
        table: ModelTable,
        business: Vec<String>,
        perf: Performance,
        shutdown_tx: mpsc::Sender<()>,
        debug: DebugBuffer,
        sim: host::SimOptions,
    ) -> (Arc<Self>, mpsc::Receiver<PipelineCmd>) {
        let (bus, _) = broadcast::channel(BROADCAST_CAPACITY);
        let (pipeline_tx, pipeline_rx) = mpsc::channel(pipeline::PIPELINE_QUEUE_CAPACITY);
        let metrics = Arc::new(Metrics::default());
        let pipeline_tx = PipelineSender::new(pipeline_tx, metrics.clone());
        let perf = Arc::new(RwLock::new(perf.clone()));
        let client = Arc::new(Client::new(perf.read().unwrap().retry_policy(), false));
        let device = Arc::new(Mutex::new(DeviceRuntime::new()));
        let maps = Arc::new(configmap::Maps::load(&config_dir, &table.model));
        let business_for_relaunch = business.clone();
        // The active profile is shared: the host writes it when HELLO names a model, the server
        // reads it for `profile.get`, `telemetry_meta` and the handshake payload. It starts at the
        // conservative `generic_v1_2` so no client can ever see a motion range before HELLO.
        let profile = Arc::new(RwLock::new(Arc::new(pdef::ActiveProfile::generic_v1_2())));
        let host = host::spawn(
            client.clone(),
            device.clone(),
            bus.clone(),
            metrics.clone(),
            table.clone(),
            gate.clone(),
            config_dir.clone(),
            table.model.clone(),
            business,
            perf.clone(),
            maps.clone(),
            profile.clone(),
        );
        let state = Arc::new(Self {
            token,
            port,
            started: Instant::now(),
            metrics,
            bus,
            pipeline_tx,
            ws_requests: Arc::new(Semaphore::new(WS_REQUEST_CAPACITY)),
            ws_stop_requests: Arc::new(Semaphore::new(WS_STOP_REQUEST_CAPACITY)),
            ws_client_slots: Arc::new(Semaphore::new(WS_CLIENT_CAPACITY)),
            replay_requests: Arc::new(Semaphore::new(REPLAY_REQUEST_CAPACITY)),
            device,
            config_dir,
            dist_dir,
            mock,
            gate,
            shutdown_tx,
            client,
            host,
            table: Arc::new(table),
            perf,
            link: Mutex::new(None),
            reconnect: tokio::sync::Mutex::new(()),
            connect_gate: tokio::sync::Mutex::new(()),
            debug,
            sim,
            maps,
            business: business_for_relaunch,
            profile,
        });
        (state, pipeline_rx)
    }

    /// The profile in force right now. Written by the host on HELLO, so before the first
    /// handshake this is the conservative `generic_v1_2` — the UI can never see a motion range
    /// the device has not confirmed (contract §4 rule 1).
    pub fn profile_now(&self) -> Arc<pdef::ActiveProfile> {
        self.profile
            .read()
            .map(|p| p.clone())
            .unwrap_or_else(|_| Arc::new(pdef::ActiveProfile::generic_v1_2()))
    }

    pub fn spawn_pipeline(&self, rx: mpsc::Receiver<PipelineCmd>) -> tokio::task::JoinHandle<()> {
        let pipeline = Pipeline::new(self.bus.clone(), self.metrics.clone(), self.client.clone(), self.host.clone());
        let link_updates = self.pipeline_tx.subscribe_links();
        tokio::spawn(pipeline::run(
            rx,
            link_updates,
            pipeline,
            self.bus.clone(),
            self.device.clone(),
            self.client.clone(),
            self.host.clone(),
        ))
    }

    /// Open a link and run HELLO. Stores the selection for the watchdog.
    pub async fn connect_link(self: &Arc<Self>, spec: LinkSpec) -> Result<(), (u16, String)> {
        // One attempt at a time (see `connect_gate`): refuse a duplicate rather than queue it, so
        // a double-click cannot multiply a multi-second BLE scan into several competing ones.
        let _serial = match self.connect_gate.try_lock() {
            Ok(guard) => guard,
            Err(_) => {
                return Err((
                    DEVICE_BUSY,
                    "正在连接中，请稍候（上一次连接尚未结束）".to_string(),
                ))
            }
        };
        *self.link.lock().unwrap() = Some(spec.clone());
        let transport: Box<dyn BluetoothTransport> = match &spec {
            LinkSpec::Sim => Box::new(transport::SimTransport::new(host::sim_config(&self.table, &self.sim))),
            LinkSpec::Mock(path) => Box::new(transport::MockTransport::new(transport::MockConfig::new(path))),
            LinkSpec::Spp(port) => Box::new(transport::SppTransport::new(port, transport::SerialParams::default())),
            LinkSpec::Ble(cfg) => Box::new(transport::BleTransport::new(cfg.clone())),
        };
        let name = transport.name().to_string();
        self.device.lock().unwrap().link_type = spec.link_type();
        open_link(self.clone(), transport)
            .await
            .map_err(|e| (e.code(), e.to_string()))?;
        // The transport event is queued; HELLO may go out before the pipeline processes it.
        self.client.set_link(true);
        self.host.set_link(true).map_err(|e| (e.code, e.message))?;
        tracing::info!(target: "audit", link = %name, "link opened; starting handshake");
        match self.host.hello().await {
            Ok(_status) => {
                let _ = self.bus.send(ServerEvent::Notice {
                    code: 1006,
                    message: "L2 链路已建立（附录 A v1.2）",
                    action: "HELLO 已完成，可读取参数",
                });
            }
            Err(e) => {
                tracing::error!(target: "audit", code = e.code, link = %name, "HELLO failed: {}", e.message);
                let _ = self.bus.send(ServerEvent::Notice {
                    code: e.code,
                    message: "HELLO 失败，设备参数不可用",
                    action: "检查固件协议版本与串口参数",
                });
            }
        }
        Ok(())
    }

    pub fn disconnect_link(&self) {
        *self.link.lock().unwrap() = None;
        self.client.set_link(false);
        if let Err(e) = self.host.set_link(false) {
            tracing::warn!(target: "audit", code = e.code, "disconnect notification failed: {}", e.message);
        }
        self.device.lock().unwrap().disconnect();
        let _ = self.bus.send(ServerEvent::Link { connected: false, name: String::new(), link_type: "mock", link_name: String::new() });
    }
}

pub fn router(state: Arc<AppState>) -> Router {
    let index = state.dist_dir.join("index.html");
    let dist = state.dist_dir.clone();
    let base = Router::new()
        .route("/", get(index_handler))
        .route("/health", get(health_handler))
        .route("/metrics", get(metrics_handler))
        .route("/api/shutdown", post(shutdown_handler))
        .route("/api/param/read", get(api_read_param))
        .route("/api/param/write", post(api_write_param))
        .route("/api/replay", post(api_replay))
        .route("/api/logs/files", get(api_logs_files))
        .route("/api/logs/export", post(api_logs_export))
        .route("/api/logs/debug", get(api_logs_debug))
        .route("/api/logs/debug/save", post(api_logs_debug_save))
        .route("/ws", get(ws_handler));
    let base = if index.exists() {
        base.fallback_service(ServeDir::new(&dist).fallback(ServeFile::new(index)))
    } else {
        base.fallback(not_found)
    };
    base.layer(middleware::from_fn_with_state(state.clone(), auth_middleware))
        .with_state(state)
}

// ---------------------------------------------------------------------------
// Authentication (R34)
// ---------------------------------------------------------------------------

fn query_param(uri: &axum::http::Uri, name: &str) -> Option<String> {
    uri.query()?.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == name).then(|| v.to_string())
    })
}

fn cookie_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .filter_map(|c| c.trim().split_once('='))
        .find_map(|(k, v)| (k == "btdv_token").then(|| v.to_string()))
}

fn token_from(headers: &HeaderMap, uri: &axum::http::Uri) -> Option<String> {
    query_param(uri, "token").or_else(|| cookie_token(headers))
}

async fn auth_middleware(State(app): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    let path = req.uri().path();
    if path == "/health" || path == "/metrics" {
        return next.run(req).await;
    }
    let supplied = token_from(req.headers(), req.uri());
    if matches!(&supplied, Some(t) if security::constant_time_eq(t, &app.token)) {
        return next.run(req).await;
    }
    app.metrics.rejected_handshakes.fetch_add(1, Ordering::Relaxed);
    let info = lookup(TOKEN_INVALID).unwrap();
    tracing::error!(target: "audit", code = TOKEN_INVALID, layer = info.layer.label(), path = %path, "token invalid; connection refused");
    (StatusCode::FORBIDDEN, Json(json!({ "code": TOKEN_INVALID, "message": info.meaning, "action": info.action }))).into_response()
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

fn index_html(app: &AppState) -> String {
    if let Ok(html) = std::fs::read_to_string(app.dist_dir.join("index.html")) {
        return html;
    }
    format!(
        r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8">
<title>蓝牙调试上位机 · 后端已启动</title>
<style>body{{font-family:system-ui,"Segoe UI",sans-serif;max-width:42rem;margin:4rem auto;padding:0 1rem;color:#123;line-height:1.7}}
code{{background:#eef6f5;padding:.15rem .35rem;border-radius:.25rem}}</style>
<h1>后端已启动</h1>
<p>前端静态资源目录 <code>{dist}</code> 尚未构建。请在 <code>frontend/</code> 执行 <code>pnpm install &amp;&amp; pnpm build</code>，
或使用 <code>--dist</code> 指向构建产物。</p>
<p>后端仅监听 <code>127.0.0.1:{port}</code>，token 已写入运行时文件。</p>
<p>调试字节入口：WebSocket <code>/ws?token=…</code>，发送 <code>{{"type":"debug.inject","hex":"…"}}</code>。</p>
</html>"#,
        dist = app.dist_dir.display(),
        port = app.port
    )
}

async fn index_handler(State(app): State<Arc<AppState>>) -> Response {
    let mut resp = Html(index_html(&app)).into_response();
    let cookie = format!("btdv_token={}; Path=/; HttpOnly; SameSite=Strict", app.token);
    if let Ok(v) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, v);
    }
    resp
}

fn device_snapshot(app: &AppState) -> (String, DeviceState, String) {
    let rt = app.device.lock().unwrap();
    let link = if rt.is_connected() { "connected".to_string() } else { "disconnected".to_string() };
    (link, rt.state(), rt.link_name.clone())
}

async fn health_handler(State(app): State<Arc<AppState>>, ConnectInfo(addr): ConnectInfo<SocketAddr>) -> Response {
    if !security::peer_is_loopback(&addr) {
        return (StatusCode::FORBIDDEN, "loopback only").into_response();
    }
    let (link, state, name) = device_snapshot(&app);
    Json(json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "pid": std::process::id(),
        "port": app.port,
        "uptime_s": app.started.elapsed().as_secs(),
        "device": { "link": link, "state": state, "label": state.label(), "transport": name },
        "mock": app.mock,
    }))
    .into_response()
}

fn metrics_json(app: &AppState) -> MetricsSnapshot {
    let mut snap = app.metrics.snapshot(app.started);
    let (link, state, _) = device_snapshot(app);
    snap.device_link = link;
    snap.device_state = state.as_str().to_string();
    snap.pipeline_queue_depth = app.pipeline_tx.len();
    snap.pipeline_queue_capacity = app.pipeline_tx.capacity();
    snap.host_queue_depth = app.host.normal_queue_len();
    snap.host_urgent_queue_depth = app.host.urgent_queue_len();
    snap.host_push_dropped = app.host.push_dropped();
    snap.host_push_queue_depth = app.host.push_queue_len();
    snap.host_safety_push_coalesced = app.host.safety_push_coalesced();
    snap.host_queue_capacity = app.host.normal_queue_capacity();
    snap.host_urgent_queue_capacity = app.host.urgent_queue_capacity();
    snap.host_push_queue_capacity = app.host.push_queue_capacity();
    snap.ws_outbound_queue_capacity_per_client = WS_OUTBOUND_QUEUE_CAPACITY;
    snap.ws_outbound_queue_byte_capacity_per_client = WS_OUTBOUND_BYTE_CAPACITY;
    snap.ws_client_capacity = WS_CLIENT_CAPACITY;
    snap.ws_outbound_queue_bytes_high_water = app.metrics.ws_outbound_queue_bytes_high_water.load(Ordering::Relaxed);
    snap.ws_request_capacity = WS_REQUEST_CAPACITY + WS_STOP_REQUEST_CAPACITY;
    snap.ws_requests_in_flight = snap.ws_request_capacity
        - app.ws_requests.available_permits() - app.ws_stop_requests.available_permits();
    snap.replay_request_capacity = REPLAY_REQUEST_CAPACITY;
    snap.replay_requests_in_flight = REPLAY_REQUEST_CAPACITY - app.replay_requests.available_permits();
    snap.broadcast_ring_depth = app.bus.len();
    snap.broadcast_capacity = BROADCAST_CAPACITY;
    snap
}

async fn metrics_handler(State(app): State<Arc<AppState>>, ConnectInfo(addr): ConnectInfo<SocketAddr>) -> Response {
    if !security::peer_is_loopback(&addr) {
        return (StatusCode::FORBIDDEN, "loopback only").into_response();
    }
    Json(metrics_json(&app)).into_response()
}

async fn shutdown_handler(
    State(app): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if !security::peer_is_loopback(&addr) {
        return (StatusCode::FORBIDDEN, "loopback only").into_response();
    }
    tracing::info!(target: "audit", "shutdown requested via CLI/API");
    let _ = app.shutdown_tx.send(()).await;
    Json(json!({ "ok": true })).into_response()
}


// ---------------------------------------------------------------------------
// CLI / log admin endpoints (loopback + token already enforced by the middleware)
// ---------------------------------------------------------------------------

fn admin_error(status: StatusCode, code: u16, message: impl Into<String>) -> Response {
    let info = lookup(code);
    let (meaning, action) = info.map(|i| (i.meaning, i.action)).unwrap_or(("操作失败", "查看后端日志"));
    let mut resp = Json(json!({
        "ok": false,
        "error": { "code": code, "message": message.into(), "meaning": meaning, "action": action }
    }))
    .into_response();
    *resp.status_mut() = status;
    resp
}

async fn api_read_param(
    State(app): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !security::peer_is_loopback(&addr) {
        return admin_error(StatusCode::FORBIDDEN, TOKEN_INVALID, "仅本机可调用");
    }
    let Some(id) = q.get("id").cloned().filter(|s| !s.is_empty()) else {
        return admin_error(StatusCode::BAD_REQUEST, errors::INJECTION_REJECTED, "缺少 id");
    };
    match app.host.read_param(id).await {
        Ok(data) => Json(json!({ "ok": true, "data": data })).into_response(),
        Err(e) => admin_error(StatusCode::BAD_REQUEST, e.code, e.message),
    }
}

async fn api_write_param(
    State(app): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    if !security::peer_is_loopback(&addr) {
        return admin_error(StatusCode::FORBIDDEN, TOKEN_INVALID, "仅本机可调用");
    }
    let Some(id) = body.get("id").and_then(|v| v.as_str()).map(str::to_string) else {
        return admin_error(StatusCode::BAD_REQUEST, errors::INJECTION_REJECTED, "缺少 id");
    };
    let Some(value) = body.get("value").and_then(|v| v.as_f64()) else {
        return admin_error(StatusCode::BAD_REQUEST, errors::INJECTION_REJECTED, "缺少数值 value");
    };
    match app.host.write(id, value).await {
        Ok(data) => Json(json!({ "ok": true, "data": data })).into_response(),
        Err(e) => admin_error(StatusCode::BAD_REQUEST, e.code, e.message),
    }
}

/// Replay captured traffic: each entry is either raw COBS bytes (`{"hex": "…"}`) or a structured
/// L2 message (`{"cmd":17,"seq":1,"payloadHex":"…"}`). Bytes go through the same byte entry as
/// the UI (AC-31), so CRC/COBS/oversize errors are reproduced exactly (AC-33).
async fn api_replay(
    State(app): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    if !security::peer_is_loopback(&addr) {
        return admin_error(StatusCode::FORBIDDEN, TOKEN_INVALID, "仅本机可调用");
    }
    let _replay_permit = match app.replay_requests.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => return admin_error(StatusCode::SERVICE_UNAVAILABLE, DEVICE_BUSY, "当前有其他回放任务，请稍后重试"),
    };
    let body = match axum::body::to_bytes(request.into_body(), MAX_REPLAY_BODY_BYTES).await {
        Ok(bytes) => match serde_json::from_slice::<serde_json::Value>(&bytes) {
            Ok(value) => value,
            Err(error) => return admin_error(StatusCode::BAD_REQUEST, INJECTION_REJECTED, format!("JSON 解析失败: {error}")),
        },
        Err(error) => return admin_error(StatusCode::PAYLOAD_TOO_LARGE, INJECTION_REJECTED, format!("回放请求过大或读取失败: {error}")),
    };
    let Some(frames) = body.get("frames").and_then(|v| v.as_array()) else {
        return admin_error(StatusCode::BAD_REQUEST, errors::INJECTION_REJECTED, "缺少 frames 数组");
    };
    if frames.len() > 2000 {
        return admin_error(StatusCode::BAD_REQUEST, errors::INJECTION_REJECTED, "单次最多 2000 帧");
    }
    let mut bytes_ok = 0usize;
    let mut l2_ok = 0usize;
    let mut errors_out = Vec::new();
    for (i, frame) in frames.iter().enumerate() {
        if let Some(hex) = frame.get("hex").and_then(|v| v.as_str()) {
            match decode_hex(hex) {
                Ok(bytes) => {
                    match app.pipeline_tx.send_injection(bytes).await {
                        Ok(()) => bytes_ok += 1,
                        Err(error) => errors_out.push(json!({ "index": i, "error": pipeline_error_detail(error) })),
                    }
                }
                Err(e) => errors_out.push(json!({ "index": i, "error": e })),
            }
            continue;
        }
        let cmd = frame.get("cmd").and_then(|v| v.as_u64());
        let seq = frame.get("seq").and_then(|v| v.as_u64());
        let payload_hex = frame.get("payloadHex").and_then(|v| v.as_str()).unwrap_or("");
        match (cmd, seq) {
            (Some(cmd), Some(seq)) if cmd <= 255 && seq <= 255 => {
                let payload = if payload_hex.trim().is_empty() {
                    Vec::new()
                } else {
                    match decode_hex(payload_hex) {
                        Ok(p) => p,
                        Err(e) => {
                            errors_out.push(json!({ "index": i, "error": e }));
                            continue;
                        }
                    }
                };
                let mut l2 = Vec::with_capacity(2 + payload.len());
                l2.push(cmd as u8);
                l2.push(seq as u8);
                l2.extend_from_slice(&payload);
                match framing::encode(&l2) {
                    Ok(bytes) => {
                        match app.pipeline_tx.send_injection(bytes).await {
                            Ok(()) => l2_ok += 1,
                            Err(error) => errors_out.push(json!({ "index": i, "error": pipeline_error_detail(error) })),
                        }
                    }
                    Err(e) => errors_out.push(json!({ "index": i, "error": e.to_string() })),
                }
            }
            _ => errors_out.push(json!({ "index": i, "error": "需要 hex 或 cmd/seq/payloadHex" })),
        }
    }
    tracing::info!(target: "audit", bytes_ok, l2_ok, errors = errors_out.len(), "log replay injected");
    Json(json!({ "ok": true, "data": { "bytes": bytes_ok, "structured": l2_ok, "errors": errors_out } }))
        .into_response()
}

fn log_files(app: &AppState) -> Vec<(String, u64, u64)> {
    let dir = app.config_dir.join("logs");
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(&dir) else { return out };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("log") {
            continue;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
        let meta = entry.metadata().ok();
        let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        let modified = meta
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        out.push((name, size, modified));
    }
    out.sort_by_key(|entry| std::cmp::Reverse(entry.2));
    out
}

async fn api_logs_files(State(app): State<Arc<AppState>>, ConnectInfo(addr): ConnectInfo<SocketAddr>) -> Response {
    if !security::peer_is_loopback(&addr) {
        return admin_error(StatusCode::FORBIDDEN, TOKEN_INVALID, "仅本机可调用");
    }
    let files: Vec<_> = log_files(&app)
        .into_iter()
        .map(|(name, size, modified)| json!({ "name": name, "sizeBytes": size, "modifiedAtMs": modified }))
        .collect();
    Json(json!({ "ok": true, "data": { "dir": app.config_dir.join("logs").display().to_string(), "files": files } }))
        .into_response()
}

async fn api_logs_export(State(app): State<Arc<AppState>>, ConnectInfo(addr): ConnectInfo<SocketAddr>) -> Response {
    if !security::peer_is_loopback(&addr) {
        return admin_error(StatusCode::FORBIDDEN, TOKEN_INVALID, "仅本机可调用");
    }
    // AC-29: debug saves are marked `nonpersistent` and must never enter an export archive.
    let entries: Vec<store::ExportEntry> = log_files(&app)
        .into_iter()
        .filter(|(name, _, _)| !name.contains("nonpersistent"))
        .map(|(name, _, _)| store::ExportEntry {
            name_in_zip: format!("logs/{name}"),
            source: app.config_dir.join("logs").join(name),
        })
        .collect();
    if entries.is_empty() {
        return admin_error(StatusCode::BAD_REQUEST, errors::STORE_ARCHIVE_FAILED, "没有可导出的持久日志");
    }
    let ts = now_ms();
    let dest = app.config_dir.join("logs").join("exports").join(format!("logs_{ts}.zip"));
    let count = entries.len();
    let exported_at = format!("{ts}");
    match store::export_zip(&dest, &entries, &exported_at, env!("CARGO_PKG_VERSION"), 0) {
        Ok(manifest) => {
            tracing::info!(target: "audit", files = count, path = %dest.display(), "persistent logs exported");
            Json(json!({ "ok": true, "data": {
                "path": dest.display().to_string(),
                "files": count,
                "manifestEntries": manifest.files.len(),
            }}))
            .into_response()
        }
        Err(e) => admin_error(StatusCode::INTERNAL_SERVER_ERROR, e.code(), e.to_string()),
    }
}

async fn api_logs_debug(
    State(app): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !security::peer_is_loopback(&addr) {
        return admin_error(StatusCode::FORBIDDEN, TOKEN_INVALID, "仅本机可调用");
    }
    let limit = q.get("limit").and_then(|v| v.parse::<usize>().ok()).unwrap_or(200).min(2000);
    let all = app.debug.snapshot();
    let total = all.len();
    let tail = all.into_iter().skip(total.saturating_sub(limit)).collect::<Vec<_>>();
    Json(json!({ "ok": true, "data": {
        "total": total,
        "capacity": app.debug.capacity(),
        "records": tail.iter().map(|r| json!({
            "tsMs": r.ts_ms, "tsText": r.ts_text, "level": r.level,
            "target": r.target, "message": r.message,
        })).collect::<Vec<_>>(),
    }}))
    .into_response()
}

async fn api_logs_debug_save(State(app): State<Arc<AppState>>, ConnectInfo(addr): ConnectInfo<SocketAddr>) -> Response {
    if !security::peer_is_loopback(&addr) {
        return admin_error(StatusCode::FORBIDDEN, TOKEN_INVALID, "仅本机可调用");
    }
    let dir = app.config_dir.join("logs");
    let path = dir.join(format!("debug_{}_snapshot.log", now_ms()));
    match app.debug.save_as(&path) {
        Ok(written) => {
            tracing::info!(target: "audit", path = %written.display(), "debug log saved manually (nonpersistent)");
            Json(json!({ "ok": true, "data": { "path": written.display().to_string() } })).into_response()
        }
        Err(e) => admin_error(StatusCode::INTERNAL_SERVER_ERROR, errors::STORE_WRITE_FAILED, e.to_string()),
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

async fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "not found (frontend not built?)").into_response()
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(app): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    // Belt and braces: the middleware already checked the token; check both here as well so the
    // WS handshake carries its own decision and separate log entry (R34, V27).
    let supplied = q.get("token").cloned().or_else(|| cookie_token(&headers));
    let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
    if !security::peer_is_loopback(&addr) {
        return reject(5002, "non-loopback peer");
    }
    match security::authorize_ws(supplied.as_deref(), origin, &app.token, app.port) {
        Ok(()) => {
            let permit = match app.ws_client_slots.clone().try_acquire_owned() {
                Ok(permit) => permit,
                Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
            };
            ws.max_message_size(256 * 1024).max_frame_size(256 * 1024)
                .on_upgrade(move |socket| client_loop(socket, app, permit))
        }
        Err((code, message)) => reject(code, message),
    }
}

fn reject(code: u16, message: &str) -> Response {
    let info = lookup(code).unwrap();
    tracing::error!(target: "audit", code, layer = info.layer.label(), "{message}; connection refused");
    (StatusCode::FORBIDDEN, Json(json!({ "code": code, "message": info.meaning, "action": info.action }))).into_response()
}

struct WsGuard(Arc<Metrics>);

impl Drop for WsGuard {
    fn drop(&mut self) {
        self.0.ws_clients.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A queued response owns its gauge entry so closing a slow client also clears its backlog.
struct WsResponse {
    text: String,
    bytes: u64,
    client_bytes: Arc<std::sync::atomic::AtomicU64>,
    metrics: Arc<Metrics>,
}

impl Drop for WsResponse {
    fn drop(&mut self) {
        self.metrics.ws_outbound_queue_depth.fetch_sub(1, Ordering::Relaxed);
        self.metrics.ws_outbound_queue_bytes.fetch_sub(self.bytes, Ordering::Relaxed);
        self.client_bytes.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

#[derive(Clone)]
struct WsOutput {
    tx: mpsc::Sender<WsResponse>,
    failed: watch::Sender<bool>,
    requests: Arc<Semaphore>,
    metrics: Arc<Metrics>,
    queued_bytes: Arc<std::sync::atomic::AtomicU64>,
}

impl WsOutput {
    fn send(&self, text: String) {
        let bytes = text.len() as u64;
        if !reserve_limited_bytes(&self.queued_bytes, bytes, WS_OUTBOUND_BYTE_CAPACITY as u64) {
            self.fail_slow_client();
            return;
        }
        self.metrics.ws_outbound_queue_bytes.fetch_add(bytes, Ordering::Relaxed);
        let permit = match self.tx.try_reserve() {
            Ok(permit) => permit,
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.metrics.ws_outbound_queue_bytes.fetch_sub(bytes, Ordering::Relaxed);
                self.queued_bytes.fetch_sub(bytes, Ordering::Relaxed);
                self.fail_slow_client();
                return;
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.metrics.ws_outbound_queue_bytes.fetch_sub(bytes, Ordering::Relaxed);
                self.queued_bytes.fetch_sub(bytes, Ordering::Relaxed);
                return;
            }
        };
        let depth = self.tx.max_capacity() - self.tx.capacity();
        self.metrics.ws_outbound_queue_high_water.fetch_max(depth as u64, Ordering::Relaxed);
        let bytes_depth = self.queued_bytes.load(Ordering::Relaxed);
        self.metrics.ws_outbound_queue_bytes_high_water.fetch_max(bytes_depth, Ordering::Relaxed);
        Metrics::inc(&self.metrics.ws_outbound_queue_depth, 1);
        permit.send(WsResponse { text, bytes, client_bytes: self.queued_bytes.clone(), metrics: self.metrics.clone() });
    }

    fn fail_slow_client(&self) {
        if !self.failed.send_replace(true) {
            Metrics::inc(&self.metrics.ws_outbound_overflows, 1);
            tracing::warn!(target: "audit", "WebSocket response queue limit reached; closing slow client");
        }
    }
}

fn reserve_limited_bytes(counter: &std::sync::atomic::AtomicU64, bytes: u64, limit: u64) -> bool {
    let mut current = counter.load(Ordering::Relaxed);
    loop {
        let Some(total) = current.checked_add(bytes).filter(|total| *total <= limit) else {
            return false;
        };
        match counter.compare_exchange_weak(current, total, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(actual) => current = actual,
        }
    }
}

struct RequestPermits {
    _global: OwnedSemaphorePermit,
    _client: Option<OwnedSemaphorePermit>,
}

async fn client_loop(socket: WebSocket, app: Arc<AppState>, _client_permit: OwnedSemaphorePermit) {
    app.metrics.ws_clients.fetch_add(1, Ordering::Relaxed);
    let _guard = WsGuard(app.metrics.clone());
    let (mut sink, mut stream) = socket.split();
    let (out_tx, mut out_rx) = mpsc::channel::<WsResponse>(WS_OUTBOUND_QUEUE_CAPACITY);
    let (failed, mut failed_rx) = watch::channel(false);
    let out = WsOutput {
        tx: out_tx,
        failed,
        requests: Arc::new(Semaphore::new(WS_REQUEST_CAPACITY_PER_CLIENT)),
        metrics: app.metrics.clone(),
        queued_bytes: Arc::new(std::sync::atomic::AtomicU64::new(0)),
    };
    let mut bus = app.bus.subscribe();

    let (link, state, name) = device_snapshot(&app);
    let profile = app.profile_now();
    let hello = json!({
        "type": "hello",
        "version": env!("CARGO_PKG_VERSION"),
        "protocol": "l2-draft (TODO T3)",
        "port": app.port,
        "mock": app.mock,
        "device": { "link": link, "state": state, "label": state.label(), "transport": name.clone() },
        // Sealed display tables (R14): channel names/units and reason-code labels.
        "telemetry": app.maps.telemetry.meta(),
        "reasons": app.maps.reasons.entries(),
        // v1.3 tail of the same event (contract §1). `capsFallback` tells the UI to render in
        // v1.2 mode: the estop button stays visible but greyed out, never hidden.
        "caps": profile.caps,
        "deviceModel": profile.device_model.clone(),
        "capsFallback": profile.caps == 0,
        "capsWarning": serde_json::Value::Null,
        "profile": crate::v13::profile_view(&profile),
        "telemetryMeta": crate::v13::telemetry_meta(&profile, &app.maps),
        "linkType": app.link.lock().map(|l| l.as_ref().map(|s| s.link_type()).unwrap_or("mock")).unwrap_or("mock"),
        "linkName": name,
    });
    if !matches!(tokio::time::timeout(WS_WRITE_TIMEOUT, sink.send(Message::Text(hello.to_string()))).await, Ok(Ok(()))) {
        return;
    }

    let metrics = app.metrics.clone();
    let writer = async move {
        loop {
            let text = tokio::select! {
                biased;
                Some(mut response) = out_rx.recv() => std::mem::take(&mut response.text),
                ev = bus.recv() => match ev {
                    Ok(ev) => {
                        match serde_json::to_string(&ev) {
                            Ok(text) => text,
                            Err(_) => continue,
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        Metrics::inc(&metrics.broadcast_lagged, n);
                        tracing::warn!(target: "audit", dropped = n, "WebSocket subscriber lagged; closing client to refresh state");
                        break;
                    }
                    Err(_) => break,
                },
            };
            if !matches!(tokio::time::timeout(WS_WRITE_TIMEOUT, sink.send(Message::Text(text))).await, Ok(Ok(()))) {
                break;
            }
        }
    };
    tokio::pin!(writer);

    loop {
        let msg = tokio::select! {
            biased;
            _ = &mut writer => break,
            _ = failed_rx.changed() => break,
            msg = stream.next() => match msg {
                Some(msg) => msg,
                None => break,
            },
        };
        match msg {
            Ok(Message::Text(text)) => {
                app.metrics.ws_messages.fetch_add(1, Ordering::Relaxed);
                handle_client_text(&text, &app, &out);
            }
            // Protocol-level pings are answered by the WebSocket implementation.
            Ok(Message::Ping(_)) => {}
            Ok(Message::Close(_)) | Err(_) => break,
            Ok(_) => {}
        }
    }
}

fn handle_client_text(text: &str, app: &Arc<AppState>, out: &WsOutput) {
    let msg: serde_json::Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => {
            send_injection_error(out, &format!("JSON 解析失败: {e}"));
            return;
        }
    };
    let ty = msg.get("type").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let mut reply = Reply { out: out.clone(), rid: msg.get("rid").and_then(|v| v.as_u64()), _permits: None };
    let stop = matches!(ty.as_str(), "estop" | "link.disconnect");
    let global_slots = if stop { &app.ws_stop_requests } else { &app.ws_requests };
    let global = match global_slots.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            reply.err(&ty, DEVICE_BUSY, "待处理请求已达上限，请稍后重试");
            return;
        }
    };
    let client = if stop {
        None
    } else {
        match out.requests.clone().try_acquire_owned() {
            Ok(permit) => Some(permit),
            Err(_) => {
                reply.err(&ty, DEVICE_BUSY, "当前连接的待处理请求已达上限，请稍后重试");
                return;
            }
        }
    };
    reply._permits = Some(Arc::new(RequestPermits { _global: global, _client: client }));
    match ty.as_str() {
        "debug.inject" => {
            let hex = msg.get("hex").and_then(|v| v.as_str()).unwrap_or("");
            match decode_hex(hex) {
                Ok(bytes) => {
                    if let Err(error) = app.pipeline_tx.try_send_injection(bytes) {
                        reply.err("debug.inject", DEVICE_BUSY, error.to_string());
                    }
                }
                Err(e) => reply.bad("debug.inject", &e),
            }
        }
        "debug.inject_l2" => {
            // Structured entry (AC-31/AC-33): build `cmd|seq|payload`, then COBS+CRC like real traffic.
            let (Some(cmd), Some(seq)) = (
                msg.get("cmd").and_then(|v| v.as_u64()),
                msg.get("seq").and_then(|v| v.as_u64()),
            ) else {
                reply.bad("debug.inject_l2", "缺少 cmd/seq");
                return;
            };
            if cmd > 255 || seq > 255 {
                reply.bad("debug.inject_l2", "cmd/seq 必须在 0–255");
                return;
            }
            let payload_hex = msg.get("payloadHex").and_then(|v| v.as_str()).unwrap_or("");
            let payload = if payload_hex.trim().is_empty() {
                Vec::new()
            } else {
                match decode_hex(payload_hex) {
                    Ok(p) => p,
                    Err(e) => {
                        reply.bad("debug.inject_l2", &e);
                        return;
                    }
                }
            };
            let mut l2 = vec![cmd as u8, seq as u8];
            l2.extend_from_slice(&payload);
            match framing::encode(&l2) {
                Ok(bytes) => {
                    if let Err(error) = app.pipeline_tx.try_send_injection(bytes.clone()) {
                        reply.err("debug.inject_l2", DEVICE_BUSY, error.to_string());
                    } else {
                        reply.ok("debug.inject_l2", json!({ "bytes": bytes.len() }));
                    }
                }
                Err(e) => reply.bad("debug.inject_l2", &e.to_string()),
            }
        }
        "debug.reset" => {
            if let Err(error) = app.pipeline_tx.try_reset() {
                reply.err("debug.reset", DEVICE_BUSY, error.to_string());
            } else {
                reply.ok("debug.reset", json!({ "reset": true }));
            }
        }
        "ping" => {
            out.send(json!({ "type": "pong", "t": now_ms() }).to_string());
        }
        "config.table" => {
            let table = app.table.clone();
            let reply = reply.clone();
            // v1.3 appends the display metadata only; the v1.2 fields keep their meaning.
            let profile = app.profile_now();
            let meta = crate::v13::telemetry_meta(&profile, &app.maps);
            tokio::spawn(async move {
                let data = json!({
                    "model": table.model,
                    "businessType": table.business_type,
                    "params": table.params,
                    "telemetryMeta": meta,
                    "profile": crate::v13::profile_view(&profile),
                });
                reply.ok("config.table", data);
            });
        }
        // ---- v1.3 requests (contract §2) ---------------------------------------------
        "estop" => spawn_host(app, reply.clone(), "estop", |a| async move { a.host.estop("host").await }),
        "motor.ctrl" => {
            let Some(motor_id) = arg_u8(&msg, "motorId") else {
                reply.bad("motor.ctrl", "缺少 motorId");
                return;
            };
            let Some(mode) = arg_u8(&msg, "mode") else {
                reply.bad("motor.ctrl", "缺少 mode");
                return;
            };
            let Some(target) = arg_f32(&msg, "target") else {
                reply.bad("motor.ctrl", "缺少 target（或不是有限数值）");
                return;
            };
            let timeout_ms = arg_u16(&msg, "timeoutMs").unwrap_or(0);
            spawn_host(app, reply.clone(), "motor.ctrl", move |a| async move {
                a.host.motor_ctrl(motor_id, mode, target, timeout_ms).await
            });
        }
        "servo.ctrl" => {
            let Some(servo_id) = arg_u8(&msg, "servoId") else {
                reply.bad("servo.ctrl", "缺少 servoId");
                return;
            };
            let Some(angle_deg) = arg_f32(&msg, "angleDeg") else {
                reply.bad("servo.ctrl", "缺少 angleDeg");
                return;
            };
            let duration_ms = arg_u16(&msg, "durationMs").unwrap_or(0);
            spawn_host(app, reply.clone(), "servo.ctrl", move |a| async move {
                a.host.servo_ctrl(servo_id, angle_deg, duration_ms).await
            });
        }
        "chassis.move" => {
            let Some(mode) = arg_u8(&msg, "mode") else {
                reply.bad("chassis.move", "缺少 mode");
                return;
            };
            let (Some(value), Some(speed)) = (arg_f32(&msg, "value"), arg_f32(&msg, "speed")) else {
                reply.bad("chassis.move", "缺少 value/speed（或不是有限数值）");
                return;
            };
            let timeout_ms = arg_u16(&msg, "timeoutMs").unwrap_or(0);
            spawn_host(app, reply.clone(), "chassis.move", move |a| async move {
                a.host.chassis_move(mode, value, speed, timeout_ms).await
            });
        }
        "telemetry.subscribe" => {
            let Some(channels) = msg.get("channels").and_then(|v| v.as_array()).map(|rows| {
                rows.iter().filter_map(|v| v.as_u64()).map(|v| v as u8).collect::<Vec<u8>>()
            }) else {
                reply.bad("telemetry.subscribe", "缺少 channels 数组");
                return;
            };
            let report_hz = arg_u8(&msg, "reportHz");
            spawn_host(app, reply.clone(), "telemetry.subscribe", move |a| async move {
                a.host.subscribe_telemetry(channels, report_hz).await
            });
        }
        "profile.get" => spawn_host(app, reply.clone(), "profile.get", |a| async move { a.host.profile_get().await }),
        "autotune.start" => {
            let Some(actuator) = msg.get("actuator").and_then(|v| v.as_str()).map(str::to_string) else {
                reply.bad("autotune.start", "缺少 actuator（chassis / lift）");
                return;
            };
            let motor_id = arg_u8(&msg, "motorId");
            let confirm = msg.get("confirm").cloned().unwrap_or(serde_json::Value::Null);
            let confirm = session::TuneConfirm {
                wheels_off_ground: confirm.get("wheelsOffGround").and_then(|v| v.as_bool()).unwrap_or(false),
                homed: confirm.get("homed").and_then(|v| v.as_bool()).unwrap_or(false),
                start_mid_travel: confirm.get("startMidTravel").and_then(|v| v.as_bool()).unwrap_or(false),
            };
            spawn_host(app, reply.clone(), "autotune.start", move |a| async move {
                a.host.autotune(host::AutotuneOp::Start { actuator, motor_id, confirm }).await
            });
        }
        "autotune.status" => {
            spawn_host(app, reply.clone(), "autotune.status", |a| async move {
                a.host.autotune(host::AutotuneOp::Status).await
            })
        }
        "autotune.cancel" => {
            spawn_host(app, reply.clone(), "autotune.cancel", |a| async move {
                a.host.autotune(host::AutotuneOp::Cancel).await
            })
        }
        "autotune.commit" => {
            let save_to_flash = msg.get("saveToFlash").and_then(|v| v.as_bool()).unwrap_or(false);
            // Never a silent Flash write: the audit line records exactly what was asked for.
            tracing::info!(target: "audit", save_to_flash, "autotune.commit requested");
            spawn_host(app, reply.clone(), "autotune.commit", move |a| async move {
                a.host.autotune(host::AutotuneOp::Commit { save_to_flash }).await
            });
        }
        "status" => spawn_host(app, reply.clone(), "status", |a| async move { a.host.status().await }),
        "param.read_all" => spawn_host(app, reply.clone(), "param.read_all", |a| async move { a.host.read_all().await }),
        "param.diff" => spawn_host(app, reply.clone(), "param.diff", |a| async move { a.host.diff().await }),
        "pset.reset_local" => {
            spawn_host(app, reply.clone(), "pset.reset_local", |a| async move { a.host.reset_local().await })
        }
        "pset.reconcile" => {
            spawn_host(app, reply.clone(), "pset.reconcile", |a| async move { a.host.reconcile_version().await })
        }
        "flash.save" => spawn_host(app, reply.clone(), "flash.save", |a| async move { a.host.save_flash().await }),
        "param.read" => {
            let Some(id) = msg.get("id").and_then(|v| v.as_str()).map(str::to_string) else {
                reply.bad("param.read", "缺少 id");
                return;
            };
            spawn_host(app, reply.clone(), "param.read", move |a| async move { a.host.read_param(id).await });
        }
        "param.write" => {
            let Some(id) = msg.get("id").and_then(|v| v.as_str()).map(str::to_string) else {
                reply.bad("param.write", "缺少 id");
                return;
            };
            let Some(value) = msg.get("value").and_then(|v| v.as_f64()) else {
                reply.bad("param.write", "缺少数值 value");
                return;
            };
            spawn_host(app, reply.clone(), "param.write", move |a| async move { a.host.write(id, value).await });
        }
        "param.write_group" => {
            let group = msg.get("group").and_then(|v| v.as_str()).unwrap_or("group").to_string();
            let Some(values) = msg.get("values").and_then(parse_value_map) else {
                reply.bad("param.write_group", "values 必须是 {参数ID: 数值}");
                return;
            };
            spawn_host(app, reply.clone(), "param.write_group", move |a| async move {
                a.host.write_group(group, values).await
            });
        }
        "servo.set" => {
            let Some(list) = msg.get("servos").and_then(|v| v.as_array()) else {
                reply.bad("servo.set", "servos 必须是 [{index, angle}]");
                return;
            };
            let mut angles = Vec::with_capacity(list.len());
            for item in list {
                let (Some(index), Some(angle)) = (
                    item.get("index").and_then(|v| v.as_u64()),
                    item.get("angle").and_then(|v| v.as_f64()),
                ) else {
                    reply.bad("servo.set", "每项必须包含 index 与 angle");
                    return;
                };
                if index == 0 || index > session::MAX_SERVOS as u64 {
                    reply.bad(
                        "servo.set",
                        &format!("舵机编号必须在 1–{}", session::MAX_SERVOS),
                    );
                    return;
                }
                if !angle.is_finite() {
                    reply.bad("servo.set", "角度必须是有限数值");
                    return;
                }
                angles.push((index as u8, angle));
            }
            spawn_host(app, reply.clone(), "servo.set", move |a| async move {
                a.host.write_servos(angles).await
            });
        }
        "param.apply_diff" => {
            let Some(values) = msg.get("values").and_then(parse_value_map) else {
                reply.bad("param.apply_diff", "values 必须是 {参数ID: 数值}");
                return;
            };
            spawn_host(app, reply.clone(), "param.apply_diff", move |a| async move {
                a.host.write_group("diff".into(), values).await
            });
        }
        "param.adopt_device" => {
            let ids: Vec<String> = msg
                .get("ids")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            spawn_host(app, reply.clone(), "param.adopt_device", move |a| async move {
                a.host.adopt_device(ids).await
            });
        }
        "pset.create" => {
            let name = msg.get("name").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            if name.is_empty() {
                reply.bad("pset.create", "名称不能为空");
                return;
            }
            spawn_host(app, reply.clone(), "pset.create", move |a| async move { a.host.create_set(name).await });
        }
        "pset.rename" => {
            let name = msg.get("name").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            if name.is_empty() {
                reply.bad("pset.rename", "名称不能为空");
                return;
            }
            spawn_host(app, reply.clone(), "pset.rename", move |a| async move { a.host.rename_set(name).await });
        }
        "report_rate.set" => {
            let Some(hz) = msg.get("hz").and_then(|v| v.as_u64()) else {
                reply.bad("report_rate.set", "缺少 hz");
                return;
            };
            let hz = hz as u8;
            spawn_host(app, reply.clone(), "report_rate.set", move |a| async move { a.host.set_report_rate(hz).await });
        }
        "calib.zero" => {
            let mask = msg.get("mask").and_then(|v| v.as_u64()).unwrap_or(0x07) as u8;
            spawn_host(app, reply.clone(), "calib.zero", move |a| async move { a.host.zero_calib(mask).await });
        }
        "perf.get" => {
            let perf = app.perf.read().unwrap().clone();
            reply.ok("perf.get", json!(perf));
        }
        "perf.set" => {
            let Some(data) = msg.get("data").cloned() else {
                reply.bad("perf.set", "缺少 data");
                return;
            };
            match serde_json::from_value::<Performance>(data) {
                Ok(perf) => {
                    let (perf, notes) = perf.sanitized();
                    let config_dir = app.host.info().config_dir.clone();
                    match crate::settings::save(&config_dir, &perf) {
                        Ok(()) => {
                            *app.perf.write().unwrap() = perf.clone();
                            app.client.set_policy(perf.retry_policy());
                            reply.ok("perf.set", json!({ "perf": perf, "notes": notes }));
                        }
                        Err(e) => reply.err(
                            "perf.set",
                            errors::STORE_WRITE_FAILED,
                            format!("保存性能设置失败: {e}"),
                        ),
                    }
                }
                Err(e) => reply.bad("perf.set", &format!("字段不合法: {e}")),
            }
        }
        "link.list_ports" => {
            let reply = reply.clone();
            tokio::spawn(async move {
                match tokio::task::spawn_blocking(transport::list_ports).await {
                    Ok(Ok(ports)) => {
                        let list: Vec<_> = ports
                            .iter()
                            .map(|p| json!({ "portName": p.port_name, "kind": p.kind, "product": p.product }))
                            .collect();
                        reply.ok("link.list_ports", json!(list));
                    }
                    Ok(Err(e)) => reply.err("link.list_ports", e.code(), e.to_string()),
                    Err(e) => reply.err("link.list_ports", errors::PORT_OPEN_FAILED, e.to_string()),
                }
            });
        }
        "link.scan_ble" => {
            let reply = reply.clone();
            let timeout_ms = msg
                .get("timeoutMs")
                .and_then(|v| v.as_u64())
                .unwrap_or(4000)
                .clamp(1000, 20_000);
            tokio::spawn(async move {
                match tokio::task::spawn_blocking(move || {
                    transport::list_ble_devices(Duration::from_millis(timeout_ms))
                })
                .await
                {
                    Ok(Ok(devices)) => {
                        let list: Vec<_> = devices
                            .iter()
                            .map(|d| {
                                json!({
                                    "name": d.name,
                                    "address": d.address,
                                    "rssi": d.rssi,
                                    "advertisesService": d.advertises_service,
                                })
                            })
                            .collect();
                        reply.ok("link.scan_ble", json!(list));
                    }
                    Ok(Err(e)) => reply.err("link.scan_ble", e.code(), e.to_string()),
                    Err(e) => reply.err("link.scan_ble", errors::PORT_OPEN_FAILED, e.to_string()),
                }
            });
        }
        "link.connect" => {
            let kind = msg.get("kind").and_then(|v| v.as_str()).unwrap_or("sim").to_string();
            let port = msg.get("port").and_then(|v| v.as_str()).map(str::to_string);
            let file = msg.get("file").and_then(|v| v.as_str()).map(PathBuf::from);
            // BLE: target is a name or MAC; optional UUID overrides keep other modules usable.
            let target = msg.get("target").and_then(|v| v.as_str()).map(str::to_string);
            let app = app.clone();
            let reply = reply.clone();
            tokio::spawn(async move {
                let spec = match kind.as_str() {
                    "sim" => LinkSpec::Sim,
                    "mock" => match file {
                        Some(path) => LinkSpec::Mock(path),
                        None => {
                            reply.bad("link.connect", "mock 模式需要 file");
                            return;
                        }
                    },
                    "com" => match port {
                        Some(port) => LinkSpec::Spp(port),
                        None => {
                            reply.bad("link.connect", "com 模式需要 port");
                            return;
                        }
                    },
                    "ble" => match target {
                        Some(target) => {
                            let mut cfg = transport::BleConfig::from_target(&target);
                            if let Some(s) = msg.get("service").and_then(|v| v.as_str()) {
                                match uuid::Uuid::parse_str(s) {
                                    Ok(u) => cfg.service = u,
                                    Err(_) => {
                                        reply.bad("link.connect", &format!("service UUID 不合法: {s}"));
                                        return;
                                    }
                                }
                            }
                            if let Some(s) = msg.get("notify").and_then(|v| v.as_str()) {
                                match uuid::Uuid::parse_str(s) {
                                    Ok(u) => cfg.notify = u,
                                    Err(_) => {
                                        reply.bad("link.connect", &format!("notify UUID 不合法: {s}"));
                                        return;
                                    }
                                }
                            }
                            if let Some(s) = msg.get("write").and_then(|v| v.as_str()) {
                                match uuid::Uuid::parse_str(s) {
                                    Ok(u) => cfg.write = u,
                                    Err(_) => {
                                        reply.bad("link.connect", &format!("write UUID 不合法: {s}"));
                                        return;
                                    }
                                }
                            }
                            LinkSpec::Ble(cfg)
                        }
                        None => {
                            reply.bad("link.connect", "ble 模式需要 target（设备名或 MAC）");
                            return;
                        }
                    },
                    other => {
                        reply.bad("link.connect", &format!("未知链路类型 {other}"));
                        return;
                    }
                };
                match app.connect_link(spec).await {
                    Ok(()) => reply.ok("link.connect", json!({ "status": "connected" })),
                    Err((code, message)) => reply.err("link.connect", code, message),
                }
            });
        }
        "link.disconnect" => {
            app.disconnect_link();
            reply.ok("link.disconnect", json!({ "status": "disconnected" }));
        }
        "device.presets.get" => match load_device_presets(&app.config_dir) {
            Ok(list) => reply.ok("device.presets.get", json!(list)),
            Err(e) => reply.err("device.presets.get", errors::STORE_PRIMARY_CORRUPT, e),
        },
        "device.presets.set" => {
            let list = match msg.get("presets").cloned() {
                Some(v) => v,
                None => {
                    reply.bad("device.presets.set", "缺少 presets");
                    return;
                }
            };
            match serde_json::from_value::<Vec<DevicePreset>>(list) {
                Ok(presets) => match save_device_presets(&app.config_dir, &presets) {
                    Ok(()) => reply.ok("device.presets.set", json!({ "saved": presets.len() })),
                    Err(e) => reply.err("device.presets.set", errors::ILLEGAL_VALUE, e),
                },
                Err(e) => reply.bad("device.presets.set", &format!("字段不合法: {e}")),
            }
        }
        "device.relaunch" => {
            // Settings → 设备快捷启动: start a fresh backend for another model/link.
            // The old process answers first, then exits; the child waits for this PID and
            // binds the preselected port. The page polls the returned URL and redirects.
            let model = msg.get("model").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let kind = msg.get("kind").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let target = msg.get("target").and_then(|v| v.as_str()).map(str::to_string);
            match relaunch_backend(app, &model, &kind, target.as_deref()) {
                Ok((url, pid)) => {
                    reply.ok("device.relaunch", json!({ "url": url, "pid": pid }));
                    let tx = app.shutdown_tx.clone();
                    tokio::spawn(async move {
                        // Give the reply a moment to leave the socket before the server stops.
                        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                        let _ = tx.send(()).await;
                    });
                }
                Err((code, message)) => reply.err("device.relaunch", code, message),
            }
        }
        other => send_injection_error(out, &format!("未知消息类型: {other}")),
    }
}

fn parse_value_map(v: &serde_json::Value) -> Option<BTreeMap<String, f64>> {
    let obj = v.as_object()?;
    let mut out = BTreeMap::new();
    for (k, v) in obj {
        out.insert(k.clone(), v.as_f64()?);
    }
    Some(out)
}

/// Run one host command off the WebSocket read loop and answer with a typed `result` frame.
fn spawn_host<F, Fut>(app: &Arc<AppState>, reply: Reply, req: &'static str, f: F)
where
    F: FnOnce(Arc<AppState>) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<serde_json::Value, session::OpsError>> + Send,
{
    let app = app.clone();
    tokio::spawn(async move {
        match f(app).await {
            Ok(data) => reply.ok(req, data),
            Err(e) => reply.err(req, e.code, e.message),
        }
    });
}

/// v1.3 request arguments. The frontend sends plain JSON numbers; a missing or out-of-range one
/// is a caller bug, and the caller turns `None` into a `400`-style `bad(..)` reply rather than
/// silently substituting a default that could move a motor.
fn arg_u8(msg: &serde_json::Value, key: &str) -> Option<u8> {
    msg.get(key)?.as_u64().map(|v| v.min(u8::MAX as u64) as u8)
}

fn arg_u16(msg: &serde_json::Value, key: &str) -> Option<u16> {
    msg.get(key)?.as_u64().map(|v| v.min(u16::MAX as u64) as u16)
}

/// A **motion magnitude** (`target`, `value`, `speed`, `angleDeg`). Deliberately stricter than
/// [`arg_u8`]: `None` for a missing field or a non-finite number, so the caller answers
/// `reply.bad(..)` instead of substituting a default that would move an actuator. (`serde_json`
/// parses an overflowing literal such as `1e400` as `inf`, which is why finiteness is checked
/// before the cast.)
fn arg_f32(msg: &serde_json::Value, key: &str) -> Option<f32> {
    let value = msg.get(key)?.as_f64()?;
    if !value.is_finite() {
        return None;
    }
    let value = value as f32;
    value.is_finite().then_some(value)
}

/// One pending WS request. The reply echoes `rid` so concurrent commands cannot be mixed up.
#[derive(Clone)]
struct Reply {
    out: WsOutput,
    rid: Option<u64>,
    _permits: Option<Arc<RequestPermits>>,
}

impl Reply {
    fn send(&self, mut value: serde_json::Value) {
        if let (Some(rid), Some(obj)) = (self.rid, value.as_object_mut()) {
            obj.insert("rid".into(), json!(rid));
        }
        self.out.send(value.to_string());
    }

    fn ok(&self, req: &str, data: serde_json::Value) {
        self.send(json!({ "type": "result", "request": req, "ok": true, "data": data }));
    }

    fn err(&self, req: &str, code: u16, message: impl Into<String>) {
        let info = lookup(code);
        let (meaning, action) = match info {
            Some(i) => (i.meaning, i.action),
            None => ("操作失败", "查看后端日志"),
        };
        self.send(json!({
            "type": "result",
            "request": req,
            "ok": false,
            "error": { "code": code, "message": message.into(), "meaning": meaning, "action": action }
        }));
    }

    fn bad(&self, req: &str, detail: &str) {
        self.err(req, errors::INJECTION_REJECTED, detail);
    }
}

fn send_injection_error(out: &WsOutput, detail: &str) {
    let info: &'static ErrorDef = lookup(INJECTION_REJECTED).unwrap();
    tracing::warn!(target: "audit", code = INJECTION_REJECTED, "{detail}");
    out.send(
        json!({ "type": "error", "code": INJECTION_REJECTED, "message": info.meaning, "detail": detail })
            .to_string(),
    );
}

fn pipeline_error_detail(error: PipelineSendError) -> String {
    error.to_string()
}

fn decode_hex(s: &str) -> Result<Vec<u8>, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("hex 为空".into());
    }
    if !s.len().is_multiple_of(2) {
        return Err("hex 长度必须为偶数".into());
    }
    if s.len() > 16_384 {
        return Err("单次注入不得超过 8192 字节".into());
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    for i in (0..s.len()).step_by(2) {
        let byte = u8::from_str_radix(&s[i..i + 2], 16).map_err(|_| format!("非法 hex 字节: {}", &s[i..i + 2]))?;
        out.push(byte);
    }
    Ok(out)
}

/// Bind loopback only, refusing anything else before a socket exists (R34, AC-39).
pub async fn bind_loopback(port: u16) -> Result<tokio::net::TcpListener, String> {
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().expect("valid loopback address");
    security::validate_bind_addr(addr.ip()).map_err(|(_, e)| e)?;
    tokio::net::TcpListener::bind(addr).await.map_err(|e| format!("bind {addr}: {e}"))
}

pub async fn run_server(listener: tokio::net::TcpListener, app: Router, mut shutdown: mpsc::Receiver<()>) -> std::io::Result<()> {
    // Deliberately not `with_graceful_shutdown`: a browser tab keeps a WebSocket open, and
    // graceful shutdown would wait for it forever, making `bt-debugd stop` hang. Dropping the
    // serve future closes the listener and all connections (local single-user tool).
    let serve = axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>());
    tokio::select! {
        result = serve => result,
        _ = shutdown.recv() => Ok(()),
        _ = tokio::signal::ctrl_c() => Ok(()),
    }
}

/// Used by AC-36: the frontend disconnecting must not affect the backend or the transport.
/// Opening an SPP port can block for seconds, so it runs on a blocking thread, never a runtime
/// worker (AGENT_PROMPT §1).
pub async fn open_link(app: Arc<AppState>, transport: Box<dyn transport::BluetoothTransport>) -> Result<(), TransportError> {
    tokio::task::spawn_blocking(move || {
        let mut rt = app.device.lock().unwrap();
        rt.connect(transport, app.pipeline_tx.clone())
    })
    .await
    .map_err(|e| TransportError::OpenFailed(format!("join connect task: {e}")))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relaunch_rejects_path_like_model_names() {
        assert!(safe_name("BT24"));
        assert!(safe_name("HC-05"));
        assert!(safe_name("JDY-31"));
        assert!(!safe_name(""));
        assert!(!safe_name("."));
        assert!(!safe_name(".."));
        assert!(!safe_name("../BT24"));
        assert!(!safe_name("BT 24"));
        assert!(!safe_name("BT/24"));
    }

    #[test]
    fn preset_validation_covers_kinds_and_targets() {
        let preset = |kind: &str, target: &str| DevicePreset {
            id: "1".into(),
            name: "小车".into(),
            model: "BT24".into(),
            kind: kind.into(),
            target: target.into(),
        };
        assert!(validate_presets(&[preset("sim", "")]).is_ok());
        assert!(validate_presets(&[preset("ble", "48:87:2D:C0:BE:E0")]).is_ok());
        assert!(validate_presets(&[preset("com", "COM5")]).is_ok());
        assert!(validate_presets(&[preset("ble", "")]).is_err());
        assert!(validate_presets(&[preset("usb", "x")]).is_err());
        let mut bad_model = preset("sim", "");
        bad_model.model = "../BT24".into();
        assert!(validate_presets(&[bad_model]).is_err());
    }

    #[test]
    fn hex_decoder_rejects_bad_input() {
        assert_eq!(decode_hex("0a0b").unwrap(), vec![0x0a, 0x0b]);
        assert!(decode_hex("abc").is_err());
        assert!(decode_hex("zz").is_err());
        assert!(decode_hex("").is_err());
        assert!(decode_hex(&"00".repeat(8193)).is_err());
    }

    #[tokio::test]
    async fn websocket_queue_closes_slow_client_and_releases_queued_bytes() {
        let metrics = Arc::new(Metrics::default());
        let (tx, rx) = mpsc::channel(1);
        let (failed, mut failed_rx) = watch::channel(false);
        let output = WsOutput {
            tx,
            failed,
            requests: Arc::new(Semaphore::new(1)),
            metrics: metrics.clone(),
            queued_bytes: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };

        output.send("first".into());
        assert_eq!(metrics.ws_outbound_queue_depth.load(Ordering::Relaxed), 1);
        assert_eq!(metrics.ws_outbound_queue_bytes.load(Ordering::Relaxed), 5);
        output.send("second".into());
        assert_eq!(metrics.ws_outbound_overflows.load(Ordering::Relaxed), 1);
        failed_rx.changed().await.unwrap();
        assert!(*failed_rx.borrow_and_update());

        drop(rx);
        assert_eq!(metrics.ws_outbound_queue_depth.load(Ordering::Relaxed), 0);
        assert_eq!(metrics.ws_outbound_queue_bytes.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn index_html_is_placeholder_without_dist() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::channel(1);
        let (app, _) = AppState::new(
            "t".into(),
            1234,
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            false,
            Arc::new(gate::Gate::from_rules(vec![])),
            pdef::ModelTable { model: "test".into(), business_type: "test".into(), params: Vec::new() },
            vec!["test".into()],
            Performance::default(),
            tx,
            logging::DebugBuffer::new(16),
            host::SimOptions::default(),
        );
        let html = index_html(&app);
        assert!(html.contains("后端已启动"));
        assert!(html.contains("127.0.0.1:1234"));
    }
}
/// Link watchdog (R23, AC-22): the SPP port can stay silent after a disconnect, so a missing
/// heartbeat for `linkLossTimeoutMs` counts as a lost link. Reconnects up to
/// `reconnectAttempts` times, `reconnectIntervalMs` apart; then asks the user to reconnect.
pub fn spawn_watchdog(app: Arc<AppState>) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            if !app.client.is_link_up() {
                continue;
            }
            let loss_ms = app.perf.read().map(|p| p.link_loss_timeout_ms).unwrap_or(3000);
            if app.host.last_rx_age() < Duration::from_millis(loss_ms) {
                continue;
            }
            let _guard = app.reconnect.lock().await;
            // Re-check under the guard: a heartbeat may have arrived meanwhile.
            if !app.client.is_link_up() || app.host.last_rx_age() < Duration::from_millis(loss_ms) {
                continue;
            }
            tracing::warn!(target: "audit", code = 5006, "link loss detected by watchdog");
            let _ = app.bus.send(ServerEvent::Notice {
                code: 5006,
                message: "超过 3 s 未收到设备数据，判定断联",
                action: "等待自动重连，或检查模块供电与配对",
            });
            app.client.set_link(false);
            if let Err(e) = app.host.set_link(false) {
                tracing::warn!(target: "audit", code = e.code, "watchdog could not queue link loss: {}", e.message);
            }
            app.device.lock().unwrap().disconnect();
            let _ = app.bus.send(ServerEvent::Link { connected: false, name: String::new(), link_type: "mock", link_name: String::new() });

            let Some(spec) = app.link.lock().unwrap().clone() else { continue };
            let (attempts, interval) = app
                .perf
                .read()
                .map(|p| (p.reconnect_attempts, p.reconnect_interval_ms))
                .unwrap_or((3, 2000));
            let mut ok = false;
            for attempt in 1..=attempts {
                tokio::time::sleep(Duration::from_millis(interval)).await;
                tracing::info!(target: "audit", attempt, "reconnect attempt");
                if app.connect_link(spec.clone()).await.is_ok() {
                    ok = true;
                    break;
                }
            }
            if !ok {
                let _ = app.bus.send(ServerEvent::Notice {
                    code: 5006,
                    message: "自动重连 3 次失败",
                    action: "请检查模块后在界面手动连接",
                });
                *app.link.lock().unwrap() = None;
            }
        }
    });
}

/// One Settings → 设备快捷启动 entry, persisted in `<config>/devices.json`.
///
/// Presets cannot live in browser localStorage: every relaunch uses a new loopback port and
/// localStorage is scoped by origin (port included), so the list would vanish each time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevicePreset {
    pub id: String,
    pub name: String,
    pub model: String,
    pub kind: String,
    pub target: String,
}

fn presets_path(config_dir: &std::path::Path) -> PathBuf {
    config_dir.join("devices.json")
}

fn validate_presets(list: &[DevicePreset]) -> Result<(), String> {
    if list.len() > 50 {
        return Err("启动项最多 50 条".to_string());
    }
    for p in list {
        if p.id.is_empty() || p.id.len() > 64 || p.id.chars().any(|c| c.is_control()) {
            return Err(format!("启动项 id 不合法: {:?}", p.id));
        }
        if p.name.trim().is_empty() || p.name.len() > 64 || p.name.chars().any(|c| c.is_control()) {
            return Err(format!("启动项名称不合法: {:?}", p.name));
        }
        if !safe_name(&p.model) {
            return Err(format!("启动项型号不合法: {:?}", p.model));
        }
        match p.kind.as_str() {
            "sim" => {}
            "com" | "ble" => {
                let max = if p.kind == "ble" { 128 } else { 64 };
                if p.target.trim().is_empty()
                    || p.target.len() > max
                    || p.target.chars().any(|c| c.is_control())
                {
                    return Err(format!("启动项目标不合法: {:?}", p.target));
                }
            }
            other => return Err(format!("未知链路类型: {other}")),
        }
    }
    Ok(())
}

fn load_device_presets(config_dir: &std::path::Path) -> Result<Vec<DevicePreset>, String> {
    let path = presets_path(config_dir);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("读取 {} 失败: {e}", path.display())),
    };
    serde_json::from_str(&text).map_err(|e| format!("解析 {} 失败: {e}", path.display()))
}

fn save_device_presets(
    config_dir: &std::path::Path,
    list: &[DevicePreset],
) -> Result<(), String> {
    validate_presets(list)?;
    let path = presets_path(config_dir);
    let body = serde_json::to_vec_pretty(list).map_err(|e| format!("序列化启动项失败: {e}"))?;
    let mut tmp = tempfile::NamedTempFile::new_in(config_dir)
        .map_err(|e| format!("创建临时文件失败: {e}"))?;
    tmp.write_all(&body)
        .map_err(|e| format!("写入临时文件失败: {e}"))?;
    tmp.as_file()
        .sync_all()
        .map_err(|e| format!("同步临时文件失败: {e}"))?;
    tmp.persist(&path)
        .map_err(|e| format!("保存 {} 失败: {e}", path.display()))?;
    Ok(())
}

/// Retry the initial BLE connect in the background.
///
/// A relaunch disconnects the old GATT link; the module (or the Windows BLE stack) can then
/// stop advertising for tens of seconds. Blocking startup on that is worse than starting the
/// UI immediately, so keep trying until any link is up or the user picks another one.
pub fn spawn_startup_retry(app: Arc<AppState>, spec: LinkSpec, attempts: u32, interval: Duration) {
    tokio::spawn(async move {
        let want = spec.name();
        for _ in 0..attempts {
            tokio::time::sleep(interval).await;
            if app.client.is_link_up() {
                return;
            }
            let still_selected = app
                .link
                .lock()
                .unwrap()
                .as_ref()
                .map(|s| s.name())
                .as_deref()
                == Some(want.as_str());
            if !still_selected {
                return;
            }
            if app.connect_link(spec.clone()).await.is_ok() {
                return;
            }
        }
    });
}

// ---------------------------------------------------------------- device relaunch

/// Model / business names become directory names, so keep them boring.
fn safe_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s != "."
        && s != ".."
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Pick a loopback port for the replacement daemon. The tiny drop-then-bind race is
/// acceptable: if another process steals it the child fails to bind and the UI times out.
fn free_port() -> std::io::Result<u16> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}

/// Start a fresh `bt-debugd serve` for another model/link (Settings → 设备快捷启动).
///
/// The child receives a fresh one-time token through the environment (not argv) and is told
/// to wait for this PID, so it never races the single-instance mutex or the BLE link release.
fn relaunch_backend(
    app: &AppState,
    model: &str,
    kind: &str,
    target: Option<&str>,
) -> Result<(String, u32), (u16, String)> {
    if !safe_name(model) {
        return Err((errors::PARAM_TABLE_INVALID, format!("型号不合法: {model}")));
    }
    if !app.config_dir.join("pdef").join(model).is_dir() {
        return Err((
            errors::PARAM_TABLE_INVALID,
            format!("配置目录中没有型号 {model} 的参数表（pdef/{model}）"),
        ));
    }
    let link_arg: (&str, Option<String>) = match kind {
        "sim" => ("--sim", None),
        "com" => {
            let t = target
                .filter(|t| !t.is_empty() && t.len() <= 64 && t.chars().all(|c| !c.is_control()))
                .ok_or((errors::PARAM_TABLE_INVALID, "COM 链路需要端口".to_string()))?;
            ("--com", Some(t.to_string()))
        }
        "ble" => {
            let t = target
                .filter(|t| !t.is_empty() && t.len() <= 128 && t.chars().all(|c| !c.is_control()))
                .ok_or((errors::PARAM_TABLE_INVALID, "BLE 链路需要设备名或 MAC".to_string()))?;
            ("--ble", Some(t.to_string()))
        }
        other => {
            return Err((errors::PARAM_TABLE_INVALID, format!("未知链路类型: {other}")));
        }
    };

    let port = free_port().map_err(|e| (errors::BIND_FAILED, format!("选择端口失败: {e}")))?;
    let token = security::generate_token()
        .map_err(|e| (errors::BIND_FAILED, format!("生成 token 失败: {e}")))?;
    let exe = std::env::current_exe()
        .map_err(|e| (errors::BIND_FAILED, format!("定位 bt-debugd 可执行文件失败: {e}")))?;
    let logs = paths::app_dir().join("logs");
    std::fs::create_dir_all(&logs)
        .map_err(|e| (errors::BIND_FAILED, format!("创建日志目录失败: {e}")))?;
    let open_log = |name: &str| -> std::io::Result<std::fs::File> {
        std::fs::OpenOptions::new().create(true).append(true).open(logs.join(name))
    };

    let mut cmd = std::process::Command::new(exe);
    cmd.arg("serve")
        .arg("--model")
        .arg(model)
        .arg("--config-dir")
        .arg(&app.config_dir)
        .arg("--dist")
        .arg(&app.dist_dir)
        .arg("--port")
        .arg(port.to_string())
        .arg("--wait-pid")
        .arg(std::process::id().to_string())
        .arg("--no-open");
    cmd.arg(link_arg.0);
    if let Some(value) = link_arg.1 {
        cmd.arg(value);
    }
    for b in &app.business {
        if !b.is_empty() {
            cmd.arg("--business").arg(b);
        }
    }
    cmd.env("BTDV_RELAUNCH_TOKEN", &token);
    // Never reuse daemon.out.log / daemon.err.log: the launcher's `cmd > file` holds those
    // without share-write, so a second opener gets ERROR_SHARING_VIOLATION (os error 32).
    let out = open_log("daemon.relaunch.out.log")
        .map_err(|e| (errors::BIND_FAILED, format!("打开 daemon.relaunch.out.log 失败: {e}")))?;
    let err = open_log("daemon.relaunch.err.log")
        .map_err(|e| (errors::BIND_FAILED, format!("打开 daemon.relaunch.err.log 失败: {e}")))?;
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(out))
        .stderr(std::process::Stdio::from(err));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
    }

    let child = cmd
        .spawn()
        .map_err(|e| (errors::BIND_FAILED, format!("启动新后端失败: {e}")))?;
    tracing::info!(
        target: "audit",
        model,
        kind,
        target = target.unwrap_or(""),
        pid = child.id(),
        port,
        "relaunching backend for another device"
    );
    Ok((format!("http://127.0.0.1:{port}/?token={token}"), child.id()))
}
