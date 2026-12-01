//! CLI subcommands (R19, V17): shipped with the backend. All local access goes through
//! runtime.json + loopback, so the CLI obeys R34 like any other client.

use crate::paths;
use crate::runtime::{self, RuntimeInfo};
use crate::selftest;
use crate::server;
use crate::single_instance::{InstanceError, SingleInstance, MUTEX_NAME};
use clap::{Parser, Subcommand};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::Duration;

pub const EXIT_OK: i32 = 0;
pub const EXIT_SERVE_FAILED: i32 = 2;
pub const EXIT_NOT_RUNNING: i32 = 3;
pub const EXIT_ALREADY_RUNNING: i32 = 4;
pub const EXIT_SELFTEST_FAILED: i32 = 5;
pub const EXIT_GATE_FAILED: i32 = 6;

#[derive(Debug, Parser)]
#[command(name = "bt-debugd", version, about = "蓝牙模块调试上位机 · 本地后端")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
// `Serve(ServeArgs)` is much larger than the unit variants. The enum is built once at start-up and
// lives on the stack for one `dispatch` call, so the size difference costs nothing; boxing the
// variant would break the `clap` derive, which needs `Args` on the field type.
#[allow(clippy::large_enum_variant)]
pub enum Command {
    /// 启动后端（默认绑定 127.0.0.1 的随机端口）
    Serve(ServeArgs),
    /// 查看运行中的后端状态
    Status,
    /// 停止运行中的后端
    Stop,
    /// 列出串口
    Ports,
    /// 执行自检四项（目录可写、双备份、规则解析、参数表自洽）
    Selftest(SelftestArgs),
    /// 门禁规则工具：手改规则文件后重算 payload_len 与 crc32
    Gate(GateArgs),
    /// 封存配置文件（参数表 / 原因表 / 遥测表 / 设备 Profile）：重算 _header 与 crc32（R14、OI-11）
    Seal(SealArgs),
    /// 通过运行中的后端读取一个参数（AC-32）
    Read(ReadArgs),
    /// 通过运行中的后端写入一个参数（AC-32）
    Write(WriteArgs),
    /// 回放抓包文件：原始 hex 行或结构化 JSON 行（AC-33）
    Replay(ReplayArgs),
    /// 导出持久日志为 zip（调试日志不会进入归档，AC-29）
    ExportLogs,
    /// 查看 / 保存后端调试日志环（AC-28）
    DebugLog(DebugLogArgs),
    /// 连续运行稳定性压测（进程内模拟固件，AC-23 / V13）
    Soak(SoakArgs),
    /// 扫描附近的 BLE 设备（DX-BT24 等透传模组）
    BleScan(BleScanArgs),
}

#[derive(Debug, clap::Args)]
pub struct BleScanArgs {
    /// 扫描时长（毫秒）
    #[arg(long, default_value_t = 4000)]
    pub timeout_ms: u64,
}

#[derive(Debug, clap::Args)]
pub struct ReadArgs {
    /// 参数 ID（见参数表）
    pub id: String,
}

#[derive(Debug, clap::Args)]
pub struct WriteArgs {
    /// 参数 ID
    pub id: String,
    /// 目标值（按参数表范围/步长校验）
    pub value: f64,
}

#[derive(Debug, clap::Args)]
pub struct ReplayArgs {
    /// 抓包文件；`-` 表示从标准输入读取
    pub file: String,
}

#[derive(Debug, clap::Args)]
pub struct DebugLogArgs {
    /// 返回最近的记录条数（最多 2000）
    #[arg(long, default_value_t = 200)]
    pub limit: usize,
    /// 把当前调试环保存为快照文件（文件名带 nonpersistent 标记）
    #[arg(long)]
    pub save: bool,
}

#[derive(Debug, clap::Args)]
pub struct SoakArgs {
    /// 运行时长（秒），默认 8 小时
    #[arg(long, default_value_t = 28800)]
    pub seconds: u64,
    /// 每次读写的间隔（毫秒）
    #[arg(long, default_value_t = 200)]
    pub interval_ms: u64,
    /// 配置目录（默认 %LOCALAPPDATA%\bt-debug-visualizer\config）
    #[arg(long)]
    pub config_dir: Option<PathBuf>,
    /// 型号
    #[arg(long, default_value = "JDY-31")]
    pub model: String,
    /// 业务类型，可重复
    #[arg(long = "business")]
    pub business: Vec<String>,
    /// 结果 JSON 输出路径（默认打印到标准输出）
    #[arg(long)]
    pub output: Option<PathBuf>,
    /// 逐秒 CSV（时间、RSS、读写计数、断连、CRC 错）+ 结尾 PASS/FAIL（OI-10）
    #[arg(long, value_name = "FILE")]
    pub report: Option<PathBuf>,
}

#[derive(Debug, clap::Args)]
pub struct GateArgs {
    #[command(subcommand)]
    pub command: GateCommand,
}

#[derive(Debug, Subcommand)]
pub enum GateCommand {
    /// 重新计算 payload_len 与 crc32 并以规范形式重写文件
    Seal(GateSealArgs),
}

#[derive(Debug, clap::Args)]
pub struct GateSealArgs {
    /// 处理该配置目录下 gate/ 的全部规则文件（默认与 serve 相同）
    #[arg(long)]
    pub config_dir: Option<PathBuf>,
    /// 只处理一个规则文件
    #[arg(long)]
    pub file: Option<PathBuf>,
}

#[derive(Debug, clap::Args)]
pub struct ServeArgs {
    /// 只接受 127.0.0.1 的本机端口；0 表示自动选择
    #[arg(long, default_value_t = 0)]
    pub port: u16,
    /// 配置目录（默认 %LOCALAPPDATA%\bt-debug-visualizer\config）
    #[arg(long)]
    pub config_dir: Option<PathBuf>,
    /// 前端构建产物目录（默认 <exe>/dist，开发时回退到 frontend/dist）
    #[arg(long)]
    pub dist: Option<PathBuf>,
    /// 不自动打开浏览器
    #[arg(long)]
    pub no_open: bool,
    /// 用样本字节流文件启动模拟型号适配器（只回放字节，不响应请求）
    #[arg(long)]
    pub mock_file: Option<PathBuf>,
    /// 启动会应答请求的模拟固件（推荐用于联调与演示）
    #[arg(long)]
    pub sim: bool,
    /// 打开真实 SPP 模组的 COM 口（默认 115200/8/1/None/无流控，TODO T2）
    #[arg(long)]
    pub com: Option<String>,
    /// 连接 BLE 透传模组（DX-BT24 等）：设备名（如 BT24）或 MAC（00:11:22:33:44:55）
    #[arg(long, value_name = "NAME|MAC")]
    pub ble: Option<String>,
    /// BLE 服务 UUID（默认 0000ffe0-0000-1000-8000-00805f9b34fb）
    #[arg(long, value_name = "UUID", requires = "ble")]
    pub ble_service: Option<String>,
    /// BLE 通知 UUID（默认 0000ffe1-0000-1000-8000-00805f9b34fb）
    #[arg(long, value_name = "UUID", requires = "ble")]
    pub ble_notify: Option<String>,
    /// BLE 写入 UUID（默认 0000ffe1-0000-1000-8000-00805f9b34fb）
    #[arg(long, value_name = "UUID", requires = "ble")]
    pub ble_write: Option<String>,
    /// 型号（决定门禁规则层与参数表目录；JDY-31 / HC-04）
    #[arg(long, default_value = "JDY-31")]
    pub model: String,
    /// 设备文件名 <设备名_UID>，用于加载设备级门禁规则
    #[arg(long)]
    pub device: Option<String>,
    /// 业务类型，可重复（如 --business gyro --business car）
    #[arg(long = "business")]
    pub business: Vec<String>,
    /// 内部参数：等待该进程退出后再启动（设置页“设备快捷启动”重启后端时使用）。
    #[arg(long, hide = true)]
    pub wait_pid: Option<u32>,

    // ---- simulated firmware (only meaningful with --sim) ----------------------------------
    /// 模拟固件的“Flash”文件：SAVE 与 PSET_VERSION 写入这里
    #[arg(long, value_name = "FILE")]
    pub persist: Option<PathBuf>,
    /// 启动时从 --persist 文件加载（模拟上电重启）
    #[arg(long)]
    pub reboot: bool,
    /// 注入 SET 拒绝：PARAM_ID:code（可重复，code 为十六进制结果码）
    #[arg(long = "reject", value_name = "PARAM:code")]
    pub reject: Vec<String>,
    /// 第 N 次 SET 返回指定结果码：N:code
    #[arg(long = "reject-nth", value_name = "N:code")]
    pub reject_nth: Option<String>,
    /// 模拟设备 UID（24 个十六进制字符）
    #[arg(long, value_name = "24HEX")]
    pub uid: Option<String>,
    /// 模拟设备名称（同名不同 UID / 换模块测试）
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,
    /// 模拟固件不按 (cmd,seq) 去重，并上报 proto_ver 0x00FF（方案 B）
    #[arg(long = "no-dedup")]
    pub no_dedup: bool,
    /// 模拟固件发送的遥测通道，逗号分隔（默认 1,2）
    #[arg(long, value_name = "CH,CH")]
    pub channels: Option<String>,
}

#[derive(Debug, clap::Args)]
pub struct SealArgs {
    /// 要封存的文件（可重复）
    pub files: Vec<PathBuf>,
    /// 未给文件时，处理该配置目录下的 pdef/、reason/、telemetry/、profiles/
    #[arg(long)]
    pub config_dir: Option<PathBuf>,
}

#[derive(Debug, clap::Args)]
pub struct SelftestArgs {
    #[arg(long)]
    pub config_dir: Option<PathBuf>,
}

pub fn dispatch() -> i32 {
    let cli = Cli::parse();
    match cli.command {
        Command::Serve(args) => serve_command(args),
        Command::Status => status_command(),
        Command::Stop => stop_command(),
        Command::Ports => ports_command(),
        Command::Selftest(args) => selftest_command(args),
        Command::Gate(args) => match args.command {
            GateCommand::Seal(seal) => gate_seal_command(seal),
        },
        Command::Seal(args) => seal_command(args),
        Command::Read(args) => read_command(args),
        Command::Write(args) => write_command(args),
        Command::Replay(args) => replay_command(args),
        Command::ExportLogs => call_backend("POST", "/api/logs/export", Some("{}")),
        Command::DebugLog(args) => debug_log_command(args),
        Command::Soak(args) => soak_command(args),
        Command::BleScan(args) => ble_scan_command(args),
    }
}

/// `bt-debugd ble-scan`: list BLE peripherals so the operator can copy a name or MAC into
/// `serve --ble`. Sorted with modules that advertise the BT24 service first.
fn ble_scan_command(args: BleScanArgs) -> i32 {
    let timeout = std::time::Duration::from_millis(args.timeout_ms.clamp(500, 20_000));
    match transport::list_ble_devices(timeout) {
        Ok(devices) if devices.is_empty() => {
            println!("未发现 BLE 设备（确认蓝牙已打开、模块已上电且未被其他主机连接）");
            EXIT_OK
        }
        Ok(devices) => {
            println!("{:<20} {:<20} {:>5}  提示", "名称", "MAC", "RSSI");
            for d in devices {
                println!(
                    "{:<20} {:<20} {:>5}  {}",
                    d.name.unwrap_or_else(|| "(未广播名称)".into()),
                    d.address,
                    d.rssi.map(|r| format!("{r} dBm")).unwrap_or_else(|| "-".into()),
                    if d.advertises_service { "疑似 BT24（广播 FFE0/FFE1）" } else { "" }
                );
            }
            EXIT_OK
        }
        Err(e) => {
            eprintln!("BLE 扫描失败: {e}");
            EXIT_SERVE_FAILED
        }
    }
}

/// `bt-debugd seal`: recompute the R14 envelope for config files that are not gate rules
/// (parameter tables, reason table, telemetry table, device profiles). Unsealed/tampered
/// files refuse to load.
fn seal_command(args: SealArgs) -> i32 {
    let mut files: Vec<PathBuf> = args.files.into_iter().map(paths::absolute).collect();
    if files.is_empty() {
        let root = config_dir(args.config_dir);
        for sub in ["pdef", "reason", "telemetry", "profiles"] {
            collect_json_files(&root.join(sub), &mut files);
        }
    }
    if files.is_empty() {
        println!("没有找到配置文件（pdef/、reason/、telemetry/、profiles/）");
        return EXIT_OK;
    }
    let mut failed = false;
    for file in files {
        match store::seal_file(&file) {
            Ok(report) => println!(
                "已封存 {}：schema v{}，payload_len={}，crc32={:#010x}",
                report.path.display(),
                report.schema_version,
                report.payload_len,
                report.crc32
            ),
            Err(e) => {
                failed = true;
                eprintln!("封存 {} 失败: {e}", file.display());
            }
        }
    }
    if failed {
        EXIT_GATE_FAILED
    } else {
        EXIT_OK
    }
}

fn collect_json_files(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_json_files(&path, out);
        } else if path.extension().and_then(|x| x.to_str()) == Some("json")
            && !path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .ends_with("_backup.json")
        {
            out.push(path);
        }
    }
}

fn gate_seal_command(args: GateSealArgs) -> i32 {
    let reports = if let Some(file) = args.file {
        let path = paths::absolute(file);
        match gate::seal_file(&path) {
            Ok(report) => vec![report],
            Err(e) => {
                eprintln!("{} {}", e.code(), e);
                return EXIT_GATE_FAILED;
            }
        }
    } else {
        let dir = config_dir(args.config_dir);
        match gate::seal_dir(&dir) {
            Ok(reports) => reports,
            Err(e) => {
                eprintln!("{} {}", e.code(), e);
                return EXIT_GATE_FAILED;
            }
        }
    };
    if reports.is_empty() {
        println!("没有找到规则文件（gate/general.json、gate/model/*.json、gate/device/**/*.json）");
        return EXIT_OK;
    }
    for report in reports {
        println!(
            "已封存 {}：{} 条规则，payload_len={}，crc32={:#010x}",
            report.path.display(),
            report.rule_count,
            report.payload_len,
            report.crc32
        );
    }
    EXIT_OK
}

// ---------------------------------------------------------------------------
// CLI against a running backend (R19, V17, AC-32/33): same loopback + token path as the UI.
// ---------------------------------------------------------------------------

fn running_backend() -> Option<RuntimeInfo> {
    let path = paths::runtime_path();
    match runtime::read(&path) {
        Ok(info) => Some(info),
        Err(_) => {
            eprintln!("后端未运行（找不到 {}）。先运行 `bt-debugd serve`。", path.display());
            None
        }
    }
}

fn print_response(r: HttpResponse) -> i32 {
    match serde_json::from_str::<serde_json::Value>(&r.body) {
        Ok(v) => println!("{}", serde_json::to_string_pretty(&v).unwrap_or(r.body)),
        Err(_) => println!("{}", r.body),
    }
    if r.status == 200 {
        EXIT_OK
    } else {
        EXIT_SERVE_FAILED
    }
}

fn call_backend(method: &str, path_query: &str, body: Option<&str>) -> i32 {
    let Some(info) = running_backend() else { return EXIT_NOT_RUNNING };
    let sep = if path_query.contains('?') { '&' } else { '?' };
    let path = format!("{path_query}{sep}token={}", info.token);
    match http_request(info.port, method, &path, body) {
        Ok(r) => print_response(r),
        Err(e) => {
            eprintln!("请求后端失败: {e}");
            EXIT_SERVE_FAILED
        }
    }
}

/// Percent-encode the characters that can appear in a parameter id (keeps the CLI dependency-free).
fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn read_command(args: ReadArgs) -> i32 {
    let path = format!("/api/param/read?id={}", url_encode(&args.id));
    call_backend("GET", &path, None)
}

fn write_command(args: WriteArgs) -> i32 {
    let body = serde_json::json!({ "id": args.id, "value": args.value }).to_string();
    call_backend("POST", "/api/param/write", Some(&body))
}

fn debug_log_command(args: DebugLogArgs) -> i32 {
    if args.save {
        call_backend("POST", "/api/logs/debug/save", Some("{}"))
    } else {
        let path = format!("/api/logs/debug?limit={}", args.limit.min(2000));
        call_backend("GET", &path, None)
    }
}

/// Parse one replay line into a `frames[]` entry.
///
/// Accepted forms (blank lines and `#` comments are skipped):
/// * `AA BB CC 00` / `aabbcc00`            — raw COBS bytes exactly as captured
/// * `{"cmd":17,"seq":1,"payloadHex":"..."}` — structured L2 (cmd/seq/payload)
/// * `{"hex":"aabbcc00"}`                  — same as the first form
fn parse_replay_line(line: &str, index: usize) -> Result<serde_json::Value, serde_json::Value> {
    let trimmed = line.trim();
    if trimmed.starts_with('{') {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            return Err(serde_json::json!({ "index": index, "error": "JSON 解析失败" }));
        };
        if v.get("hex").is_some() || (v.get("cmd").is_some() && v.get("seq").is_some()) {
            return Ok(v);
        }
        return Err(serde_json::json!({ "index": index, "error": "需要 hex 或 cmd/seq/payloadHex" }));
    }
    // Firmware serial log line (OI-15): `[1234] TX 03 12 04 01 03 AE CF 00` / `[1234] RX <hex>`.
    if let Some(rest) = trimmed.strip_prefix('[') {
        let (stamp, rest) = rest
            .split_once(']')
            .ok_or_else(|| serde_json::json!({ "index": index, "error": "缺少 ]" }))?;
        stamp
            .trim()
            .parse::<u64>()
            .map_err(|_| serde_json::json!({ "index": index, "error": "时间戳必须是整数毫秒" }))?;
        let rest = rest.trim();
        let (tag, body) = rest.split_at(2.min(rest.len()));
        if !tag.eq_ignore_ascii_case("TX") && !tag.eq_ignore_ascii_case("RX") {
            return Err(serde_json::json!({ "index": index, "error": "需要 TX 或 RX 标记" }));
        }
        let hex = hex_only(body.trim())
            .ok_or_else(|| serde_json::json!({ "index": index, "error": "TX/RX 后需要十六进制字节" }))?;
        return Ok(serde_json::json!({ "hex": hex }));
    }
    let mut hex = String::new();
    for ch in trimmed.chars() {
        match ch {
            '0'..='9' | 'a'..='f' | 'A'..='F' => hex.push(ch),
            ' ' | '\t' | ':' | ',' | '-' => {}
            _ => return Err(serde_json::json!({ "index": index, "error": format!("非法字符 {ch:?}") })),
        }
    }
    if hex.is_empty() || !hex.len().is_multiple_of(2) {
        return Err(serde_json::json!({ "index": index, "error": "hex 长度必须为偶数且非空" }));
    }
    Ok(serde_json::json!({ "hex": hex }))
}

/// Strict hex for `[ms] TX|RX <hex>` log lines: spaces/colons/commas allowed, even length.
fn hex_only(text: &str) -> Option<String> {
    let mut hex = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '0'..='9' | 'a'..='f' | 'A'..='F' => hex.push(ch),
            ' ' | '\t' | ':' | ',' => {}
            _ => return None,
        }
    }
    (hex.len().is_multiple_of(2) && !hex.is_empty()).then_some(hex)
}

fn replay_command(args: ReplayArgs) -> i32 {
    let text = if args.file == "-" {
        let mut buf = String::new();
        if let Err(e) = std::io::stdin().read_to_string(&mut buf) {
            eprintln!("读取标准输入失败: {e}");
            return EXIT_SERVE_FAILED;
        }
        buf
    } else {
        match std::fs::read_to_string(paths::absolute(PathBuf::from(&args.file))) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("读取 {} 失败: {e}", args.file);
                return EXIT_SERVE_FAILED;
            }
        }
    };

    let mut frames = Vec::new();
    let mut parse_errors = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        match parse_replay_line(trimmed, i + 1) {
            Ok(v) => frames.push(v),
            Err(e) => parse_errors.push(e),
        }
    }
    if frames.is_empty() {
        eprintln!("没有可回放的帧（解析失败 {} 行）", parse_errors.len());
        return EXIT_GATE_FAILED;
    }
    if frames.len() > 2000 {
        eprintln!("单次最多回放 2000 帧，当前 {}", frames.len());
        return EXIT_GATE_FAILED;
    }
    eprintln!("回放 {} 帧，解析失败 {} 行", frames.len(), parse_errors.len());
    let body = serde_json::json!({ "frames": frames }).to_string();
    call_backend("POST", "/api/replay", Some(&body))
}

/// Parameter table (R22): explicit `--business`, or the only business type present in
/// `config/pdef/<model>/`. Missing/ambiguous tables refuse to start because every UI control and
/// validation rule derives from this file (AC-38).
fn load_table(
    config_dir: &std::path::Path,
    model: &str,
    business: &[String],
) -> Result<(pdef::ModelTable, Vec<String>), (u16, String)> {
    let dir = config_dir.join("pdef").join(model);
    if !business.is_empty() {
        let overlay = pdef::load_overlay(&dir, business).map_err(|e| (e.code(), e.to_string()))?;
        for decision in &overlay.decisions {
            tracing::info!(
                target: "audit",
                param = %decision.param_id,
                field = decision.field,
                chosen = %decision.chosen,
                sources = ?decision.sources,
                reason = %decision.reason,
                "pdef overlay decision"
            );
        }
        tracing::info!(
            target: "audit",
            model,
            business = %overlay.table.business_type,
            params = overlay.table.params.len(),
            "parameter table loaded"
        );
        return Ok((overlay.table, business.to_vec()));
    }

    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .map_err(|e| (errors::PARAM_TABLE_INVALID, format!("读取参数表目录 {} 失败: {e}", dir.display())))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension().and_then(|x| x.to_str()) == Some("json")
                && !p.file_name().and_then(|n| n.to_str()).unwrap_or("").ends_with("_backup.json")
        })
        .collect();
    files.sort();
    match files.len() {
        1 => {
            let table = pdef::ModelTable::load(&files[0])
                .map_err(|e| (errors::PARAM_TABLE_INVALID, e.to_string()))?;
            tracing::info!(
                target: "audit",
                model,
                business = %table.business_type,
                params = table.params.len(),
                "parameter table loaded"
            );
            Ok((table.clone(), vec![table.business_type]))
        }
        0 => Err((
            errors::PARAM_TABLE_INVALID,
            format!("{} 下没有参数表；请用 --business 指定业务类型", dir.display()),
        )),
        _ => Err((
            errors::PARAM_TABLE_INVALID,
            format!("{} 下有多个参数表，请用 --business 指定其中之一", dir.display()),
        )),
    }
}

/// T7: load general → model → device rules, verify every seal, then check tightness against the
/// stacked parameter table. Any failure refuses start.
fn load_gate(
    config_dir: &std::path::Path,
    model: &str,
    device: Option<&str>,
    table: Option<&pdef::ModelTable>,
) -> Result<std::sync::Arc<gate::Gate>, (u16, String)> {
    let rules = gate::Gate::load(config_dir, model, device).map_err(|e| (e.code(), e.to_string()))?;
    match table {
        Some(table) => rules.validate(table).map_err(|e| (e.code(), e.to_string()))?,
        None => rules.validate_structural().map_err(|e| (e.code(), e.to_string()))?,
    }
    Ok(std::sync::Arc::new(rules))
}

/// Translate `serve --ble …` flags into a BLE link config (DX-BT24 defaults).
fn build_ble_config(args: &ServeArgs) -> Result<Option<transport::BleConfig>, String> {
    let Some(target) = args.ble.as_deref() else {
        return Ok(None);
    };
    let mut cfg = transport::BleConfig::from_target(target);
    let parse = |flag: &str, value: &Option<String>| -> Result<Option<uuid::Uuid>, String> {
        value
            .as_deref()
            .map(|s| uuid::Uuid::parse_str(s).map_err(|_| format!("{flag} UUID 不合法: {s}")))
            .transpose()
    };
    if let Some(u) = parse("--ble-service", &args.ble_service)? {
        cfg.service = u;
    }
    if let Some(u) = parse("--ble-notify", &args.ble_notify)? {
        cfg.notify = u;
    }
    if let Some(u) = parse("--ble-write", &args.ble_write)? {
        cfg.write = u;
    }
    Ok(Some(cfg))
}

fn config_dir(arg: Option<PathBuf>) -> PathBuf {
    arg.map(paths::absolute).unwrap_or_else(paths::default_config_dir)
}

/// Translate `serve --sim …` flags into simulated-firmware options (docs/hw-validation.md).
fn build_sim_options(args: &ServeArgs) -> Result<crate::host::SimOptions, String> {
    let mut sim = crate::host::SimOptions {
        persist: args.persist.clone().map(paths::absolute),
        reboot: args.reboot,
        no_dedup: args.no_dedup,
        name: args.name.clone(),
        ..Default::default()
    };
    for spec in &args.reject {
        sim.reject.push(crate::host::SimOptions::parse_reject_spec(spec)?);
    }
    if let Some(spec) = &args.reject_nth {
        sim.reject_nth = Some(crate::host::SimOptions::parse_reject_nth_spec(spec)?);
    }
    if let Some(uid) = &args.uid {
        sim.uid = Some(crate::host::SimOptions::parse_uid(uid)?);
    }
    if let Some(channels) = &args.channels {
        sim.channels = crate::host::SimOptions::parse_channels(channels)?;
    }
    Ok(sim)
}

fn soak_command(args: SoakArgs) -> i32 {
    let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("无法创建异步运行时: {e}");
            return EXIT_SERVE_FAILED;
        }
    };
    rt.block_on(soak_async(args))
}

async fn soak_async(args: SoakArgs) -> i32 {
    let config_dir = config_dir(args.config_dir.clone());
    if let Err(e) = paths::ensure_config_dirs(&config_dir) {
        eprintln!("创建配置目录 {} 失败: {e}", config_dir.display());
        return EXIT_SERVE_FAILED;
    }
    let log_cfg = logging::LoggingConfig::new(config_dir.join("logs"));
    let _log_guard = match logging::init(&log_cfg) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("日志初始化失败: {e}");
            return EXIT_SERVE_FAILED;
        }
    };
    let (table, business) = match load_table(&config_dir, &args.model, &args.business) {
        Ok(t) => t,
        Err((code, message)) => {
            eprintln!("{code} 参数表加载失败，拒绝启动: {message}");
            return EXIT_GATE_FAILED;
        }
    };
    let (perf, perf_notes) = crate::settings::load(&config_dir);
    for note in &perf_notes {
        tracing::warn!(target: "audit", "performance.json: {note}");
    }
    let gate = match load_gate(&config_dir, &args.model, None, Some(&table)) {
        Ok(gate) => gate,
        Err((code, message)) => {
            eprintln!("{code} 门禁规则加载失败，拒绝启动: {message}");
            return EXIT_GATE_FAILED;
        }
    };
    println!(
        "开始稳定性压测：{} 秒，间隔 {} ms，配置目录 {}",
        args.seconds,
        args.interval_ms,
        config_dir.display()
    );
    crate::soak::run(
        table,
        business,
        gate,
        perf,
        crate::soak::SoakOptions {
            seconds: args.seconds,
            interval_ms: args.interval_ms,
            config_dir,
            output: args.output,
            report: args.report,
        },
    )
    .await
}

/// Wait until `pid` exits (or the timeout elapses). Used by `serve --wait-pid`.
#[cfg(windows)]
fn wait_for_process_exit(pid: u32, timeout: std::time::Duration) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    unsafe {
        let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            // Already gone (or access denied: nothing to wait for).
            return true;
        }
        let ms = timeout.as_millis().min(u32::MAX as u128) as u32;
        let result = WaitForSingleObject(handle, ms);
        CloseHandle(handle);
        result == WAIT_OBJECT_0
    }
}

#[cfg(not(windows))]
fn wait_for_process_exit(_pid: u32, _timeout: std::time::Duration) -> bool {
    true
}

fn serve_command(args: ServeArgs) -> i32 {
    let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("无法创建异步运行时: {e}");
            return EXIT_SERVE_FAILED;
        }
    };
    rt.block_on(serve_async(args))
}

async fn serve_async(args: ServeArgs) -> i32 {
    // Settings → 设备快捷启动 starts the replacement process slightly before the old one
    // has finished shutting down (BLE disconnect, log flush). Wait here instead of racing
    // the single-instance mutex or the module's GATT link.
    if let Some(pid) = args.wait_pid {
        if !wait_for_process_exit(pid, std::time::Duration::from_secs(20)) {
            eprintln!("等待旧后端进程 {pid} 退出超时");
            return EXIT_SERVE_FAILED;
        }
    }
    // Built before any field of `args` is moved out (it is passed by reference).
    let sim = match build_sim_options(&args) {
        Ok(sim) => sim,
        Err(message) => {
            eprintln!("模拟固件参数错误: {message}");
            return EXIT_SERVE_FAILED;
        }
    };
    // Built before any field of `args` is moved out (it is passed by reference).
    let ble_spec = match build_ble_config(&args) {
        Ok(cfg) => cfg.map(server::LinkSpec::Ble),
        Err(message) => {
            eprintln!("BLE 参数错误: {message}");
            return EXIT_SERVE_FAILED;
        }
    };
    if !args.sim
        && (sim.persist.is_some() || sim.reboot || !sim.reject.is_empty() || sim.reject_nth.is_some()
            || sim.uid.is_some() || sim.no_dedup || !sim.channels.is_empty())
    {
        tracing::warn!(target: "audit", "sim options ignored without --sim");
        eprintln!("提示：模拟固件参数仅在 --sim 时生效");
    }
    let config_dir = config_dir(args.config_dir.clone());
    match paths::ensure_config_dirs(&config_dir) {
        Ok(()) => {}
        Err(e) => {
            eprintln!("创建配置目录 {} 失败: {e}", config_dir.display());
            return EXIT_SERVE_FAILED;
        }
    }

    let log_cfg = logging::LoggingConfig::new(config_dir.join("logs"));
    let _log_guard = match logging::init(&log_cfg) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("日志初始化失败: {e}");
            return EXIT_SERVE_FAILED;
        }
    };

    let (table, business) = match load_table(&config_dir, &args.model, &args.business) {
        Ok(t) => t,
        Err((code, message)) => {
            tracing::error!(target: "audit", code, "参数表加载失败: {message}");
            eprintln!("{code} 参数表加载失败，拒绝启动: {message}");
            return EXIT_GATE_FAILED;
        }
    };
    let (perf, perf_notes) = crate::settings::load(&config_dir);
    for note in &perf_notes {
        tracing::warn!(target: "audit", "performance.json: {note}");
    }

    // T7/V23: rule files are read-only config; parse/seal errors refuse start.
    let gate = match load_gate(&config_dir, &args.model, args.device.as_deref(), Some(&table)) {
        Ok(gate) => gate,
        Err((code, message)) => {
            tracing::error!(target: "audit", code, "门禁规则加载失败: {message}");
            eprintln!("{code} 门禁规则加载失败，拒绝启动: {message}");
            return EXIT_GATE_FAILED;
        }
    };

    // R8: one backend per user session holds the COM port.
    let _instance = match SingleInstance::acquire(MUTEX_NAME) {
        Ok(i) => i,
        Err(InstanceError::AlreadyRunning) => {
            eprintln!("后端已在运行。使用 `bt-debugd status` 查看，或先 `bt-debugd stop`。");
            return EXIT_ALREADY_RUNNING;
        }
        Err(e) => {
            eprintln!("{e}");
            return EXIT_SERVE_FAILED;
        }
    };

    // A relaunched backend receives its fresh token through the environment, so the new
    // URL can be handed to the page before this process exits. Never trust other values.
    let token = match std::env::var("BTDV_RELAUNCH_TOKEN")
        .ok()
        .filter(|t| t.len() == 64 && t.chars().all(|c| c.is_ascii_hexdigit()))
    {
        Some(t) => t,
        None => match crate::security::generate_token() {
            Ok(t) => t,
            Err(e) => {
                eprintln!("生成一次性 token 失败: {e}");
                return EXIT_SERVE_FAILED;
            }
        },
    };

    let listener = match server::bind_loopback(args.port).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!(target: "audit", code = errors::BIND_FAILED, "{}", e);
            eprintln!("{e}");
            return EXIT_SERVE_FAILED;
        }
    };
    let port = match listener.local_addr() {
        Ok(a) => a.port(),
        Err(e) => {
            eprintln!("读取本地端口失败: {e}");
            return EXIT_SERVE_FAILED;
        }
    };

    let runtime_path = paths::runtime_path();
    let info = RuntimeInfo::new(std::process::id(), port, token.clone(), env!("CARGO_PKG_VERSION"), args.mock_file.is_some());
    if let Err(e) = runtime::write(&runtime_path, &info) {
        eprintln!("写入 runtime.json 失败: {e}");
        return EXIT_SERVE_FAILED;
    }

    if !args.no_open {
        let url = format!("http://127.0.0.1:{port}/?token={token}");
        let _ = std::process::Command::new("cmd").args(["/C", "start", "", &url]).spawn();
    }
    let dist_dir = args.dist.map(paths::absolute).unwrap_or_else(default_dist_dir);

    let (shutdown_tx, shutdown_rx) = tokio::sync::mpsc::channel::<()>(1);
    let (app, pipeline_rx) = server::AppState::new(
        token.clone(),
        port,
        config_dir.clone(),
        dist_dir.clone(),
        args.mock_file.is_some() || args.sim,
        gate,
        table,
        business,
        perf,
        shutdown_tx,
        _log_guard.debug.clone(),
        sim,
    );
    let _pipeline = app.spawn_pipeline(pipeline_rx);
    server::spawn_watchdog(app.clone());

    let initial = if args.sim {
        Some(server::LinkSpec::Sim)
    } else if let Some(file) = args.mock_file.clone() {
        Some(server::LinkSpec::Mock(paths::absolute(file)))
    } else if ble_spec.is_some() {
        ble_spec
    } else {
        args.com.clone().map(server::LinkSpec::Spp)
    };
    if args.ble.is_some() && args.com.is_some() {
        tracing::warn!(target: "audit", "--ble 与 --com 同时给出，使用 --ble");
    }
    if let Some(spec) = initial {
        let retry = matches!(spec, server::LinkSpec::Ble(_));
        match app.connect_link(spec.clone()).await {
            Ok(()) => tracing::info!(target: "audit", port, "link opened and handshake started"),
            Err((code, message)) => {
                tracing::error!(target: "audit", code, "链路打开失败: {message}");
                eprintln!("链路打开失败: {message}（后端继续运行，可在界面重连）");
                if retry {
                    // A relaunched backend often scans while the module is still dropping the
                    // old GATT link; retry quietly in the background instead of giving up.
                    server::spawn_startup_retry(
                        app.clone(),
                        spec,
                        10,
                        std::time::Duration::from_secs(5),
                    );
                }
            }
        }
    }

    tracing::info!(target: "audit", port, mock = args.mock_file.is_some(), "bt-debugd listening on 127.0.0.1");
    println!("bt-debugd 已启动: http://127.0.0.1:{port}/?token={token}");
    println!("runtime: {}", runtime_path.display());

    let app_router = server::router(app.clone());
    let result = server::run_server(listener, app_router, shutdown_rx).await;

    runtime::remove(&runtime_path);
    {
        let mut rt = app.device.lock().unwrap();
        rt.disconnect();
    }
    tracing::info!(target: "audit", "bt-debugd stopped");
    match result {
        Ok(()) => EXIT_OK,
        Err(e) => {
            eprintln!("服务异常退出: {e}");
            EXIT_SERVE_FAILED
        }
    }
}

/// `<exe>/dist` for a copied release; the workspace path is a development convenience.
pub fn default_dist_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join("dist");
            if candidate.join("index.html").exists() {
                return candidate;
            }
        }
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../frontend/dist")
}

// ---------------------------------------------------------------------------
// HTTP helpers (tiny local client; keeps the CLI free of a heavy dependency)
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct HttpResponse {
    status: u16,
    body: String,
}

fn http_request(port: u16, method: &str, path_query: &str, body: Option<&str>) -> Result<HttpResponse, String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).map_err(|e| format!("连接 127.0.0.1:{port} 失败: {e}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(5))).ok();
    let body = body.unwrap_or("");
    let content_type = if body.is_empty() { "" } else { "Content-Type: application/json\r\n" };
    let req = format!(
        "{method} {path_query} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n{content_type}Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).map_err(|e| format!("发送请求失败: {e}"))?;

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).map_err(|e| format!("读取响应失败: {e}"))?;
    let text = String::from_utf8_lossy(&raw);
    let (head, payload) = text.split_once("\r\n\r\n").ok_or("响应格式不合法")?;
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or("缺少状态码")?;
    let chunked = head.to_ascii_lowercase().contains("transfer-encoding: chunked");
    let body = if chunked { decode_chunked(payload)? } else { payload.to_string() };
    Ok(HttpResponse { status, body })
}

fn decode_chunked(mut s: &str) -> Result<String, String> {
    let mut out = String::new();
    loop {
        let (size_line, rest) = s.split_once("\r\n").ok_or("chunked 数据不完整")?;
        let size = usize::from_str_radix(size_line.trim(), 16).map_err(|_| "chunk 长度非法")?;
        if size == 0 {
            return Ok(out);
        }
        let (chunk, rest2) = rest.split_at(size.min(rest.len()));
        out.push_str(chunk);
        s = rest2.strip_prefix("\r\n").unwrap_or(rest2);
    }
}

fn status_command() -> i32 {
    let path = paths::runtime_path();
    let info = match runtime::read(&path) {
        Ok(i) => i,
        Err(_) => {
            println!("后端未运行（找不到 {}）", path.display());
            return EXIT_NOT_RUNNING;
        }
    };
    match http_request(info.port, "GET", &format!("/health?token={}", info.token), None) {
        Ok(resp) if resp.status == 200 => {
            println!("已运行: pid={} port={} mock={}", info.pid, info.port, info.mock);
            match serde_json::from_str::<serde_json::Value>(&resp.body) {
                Ok(v) => println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default()),
                Err(_) => println!("{}", resp.body),
            }
            EXIT_OK
        }
        Ok(resp) => {
            println!("后端响应异常: HTTP {} {}", resp.status, resp.body);
            EXIT_NOT_RUNNING
        }
        Err(e) => {
            println!("后端未响应: {e}（runtime.json 可能已过期）");
            EXIT_NOT_RUNNING
        }
    }
}

fn stop_command() -> i32 {
    let path = paths::runtime_path();
    let info = match runtime::read(&path) {
        Ok(i) => i,
        Err(_) => {
            println!("后端未运行");
            return EXIT_NOT_RUNNING;
        }
    };
    let resp = http_request(info.port, "POST", &format!("/api/shutdown?token={}", info.token), Some(""));
    match resp {
        Ok(r) if r.status == 200 => {}
        Ok(r) => {
            println!("停止请求被拒绝: HTTP {} {}", r.status, r.body);
            return EXIT_SERVE_FAILED;
        }
        Err(e) => {
            println!("停止请求失败: {e}");
            return EXIT_SERVE_FAILED;
        }
    }
    for _ in 0..50 {
        std::thread::sleep(Duration::from_millis(100));
        if http_request(info.port, "GET", &format!("/health?token={}", info.token), None).is_err() {
            println!("已停止");
            return EXIT_OK;
        }
    }
    println!("停止请求已发送，但后端仍在响应；请检查进程 {}", info.pid);
    EXIT_SERVE_FAILED
}

fn ports_command() -> i32 {
    match transport::list_ports() {
        Ok(ports) if ports.is_empty() => {
            println!("未发现串口");
            EXIT_OK
        }
        Ok(ports) => {
            println!("{:<12} {:<10} 产品", "端口", "类型");
            for p in ports {
                println!("{:<12} {:<10} {}", p.port_name, p.kind, p.product.unwrap_or_default());
            }
            EXIT_OK
        }
        Err(e) => {
            eprintln!("枚举串口失败: {e}");
            EXIT_SERVE_FAILED
        }
    }
}

fn selftest_command(args: SelftestArgs) -> i32 {
    let dir = config_dir(args.config_dir);
    let results = selftest::run(&dir);
    for r in &results {
        println!("[{}] {:<8} {}", if r.ok { "PASS" } else { "FAIL" }, r.name, r.detail);
    }
    if selftest::all_ok(&results) {
        println!("自检通过（4/4），配置目录: {}", dir.display());
        EXIT_OK
    } else {
        println!("自检失败；配置目录: {}", dir.display());
        EXIT_SELFTEST_FAILED
    }
}
#[cfg(test)]
mod replay_parse_tests {
    use super::*;

    #[test]
    fn raw_hex_and_json_lines_are_unchanged() {
        assert_eq!(parse_replay_line("03 12 04 01 03 AE CF 00", 1).unwrap()["hex"], "0312040103AECF00");
        let json = parse_replay_line(r#"{"cmd":17,"seq":2,"payloadHex":"06"}"#, 2).unwrap();
        assert_eq!(json["seq"], 2);
    }

    #[test]
    fn btdbg_log_lines_are_accepted() {
        // OI-15: `[ms] TX|RX <hex>` — feed a serial log straight into replay.
        let tx = parse_replay_line("[1234] TX 03 12 04 01 03 AE CF 00", 1).unwrap();
        assert_eq!(tx["hex"], "0312040103AECF00");
        let rx = parse_replay_line("[1235] rx 03 92 04 01 02", 2).unwrap();
        assert_eq!(rx["hex"], "0392040102");
        assert!(parse_replay_line("[12x] TX 00", 3).is_err());
        assert!(parse_replay_line("[1] XX 00", 4).is_err());
        assert!(parse_replay_line("[1] TX 0", 5).is_err());
    }
}
