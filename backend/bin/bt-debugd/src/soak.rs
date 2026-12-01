//! In-process soak harness (AC-23 / V13): drives the real host actor and pipeline against the
//! simulated firmware for a configurable duration, sampling RSS and counting link drops.
//!
//! It deliberately does **not** bind a port or touch the COM port, so it can run on a build
//! machine. The result is a JSON report (stdout or `--output`); exit code 0 = pass.

use crate::metrics;
use crate::pipeline::ServerEvent;
use crate::server::{AppState, LinkSpec};
use crate::settings::Performance;
use pdef::{Access, ModelTable};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

pub struct SoakOptions {
    pub seconds: u64,
    pub interval_ms: u64,
    pub config_dir: PathBuf,
    pub output: Option<PathBuf>,
    /// OI-10: streaming CSV (time, RSS, write/read counters, link drops, CRC errors) + verdict.
    pub report: Option<PathBuf>,
}

/// AC-23 threshold: growth ≤ min(10 %, 50 MB) measured from the 10-minute baseline.
const MAX_GROWTH_BYTES: u64 = 50 * 1024 * 1024;
const MAX_GROWTH_PERCENT: f64 = 10.0;

pub async fn run(
    table: ModelTable,
    business: Vec<String>,
    gate: Arc<gate::Gate>,
    perf: Performance,
    opts: SoakOptions,
) -> i32 {
    let (shutdown_tx, _shutdown_rx) = mpsc::channel::<()>(1);
    let (app, pipeline_rx) = AppState::new(
        "soak".into(),
        0,
        opts.config_dir.clone(),
        PathBuf::new(),
        true,
        gate,
        table.clone(),
        business,
        perf,
        shutdown_tx,
        logging::DebugBuffer::new(512),
        crate::host::SimOptions::default(),
    );
    let _pipeline = app.spawn_pipeline(pipeline_rx);
    if let Err((code, message)) = app.connect_link(LinkSpec::Sim).await {
        eprintln!("{code} 模拟链路建立失败: {message}");
        return crate::cli::EXIT_SERVE_FAILED;
    }

    let writable: Vec<(String, pdef::DType, f64, f64, f64, f64)> = table
        .params
        .iter()
        .filter(|p| p.access == Access::Rw)
        .map(|p| (p.id.clone(), p.dtype, p.default, p.min, p.max, p.step))
        .collect();
    if writable.is_empty() {
        eprintln!("参数表没有可写参数，无法做持续调参压测");
        return crate::cli::EXIT_GATE_FAILED;
    }

    let total = Duration::from_secs(opts.seconds.max(1));
    let interval = Duration::from_millis(opts.interval_ms.clamp(20, 60_000));
    let baseline_after = Duration::from_secs((opts.seconds / 10).clamp(5, 600));
    let mut events = app.bus.subscribe();

    let started = Instant::now();
    let mut iterations: u64 = 0;
    let mut writes_ok: u64 = 0;
    let mut writes_failed: u64 = 0;
    let mut reads_ok: u64 = 0;
    let mut reads_failed: u64 = 0;
    let mut read_alls: u64 = 0;
    let mut read_all_failed: u64 = 0;
    let mut group_writes: u64 = 0;
    let mut group_failed: u64 = 0;
    let mut link_drops: u64 = 0;
    let mut error_codes: BTreeMap<u16, u64> = BTreeMap::new();
    let mut rss_samples: Vec<(u64, u64)> = Vec::new();
    let mut baseline_rss: Option<u64> = None;
    let mut next_rss = Duration::ZERO;
    let mut next_read_all = Duration::from_secs(30);
    let mut next_group = Duration::from_secs(300);
    let mut next_csv = Duration::ZERO;
    let mut csv = match opts.report.as_ref() {
        Some(path) => {
            let path = crate::paths::absolute(path);
            match std::fs::File::create(&path) {
                Ok(mut file) => {
                    let header = "elapsed_s,rss_bytes,writes_ok,writes_failed,reads_ok,reads_failed,link_drops,crc_errors\n";
                    if let Err(e) = std::io::Write::write_all(&mut file, header.as_bytes()) {
                        eprintln!("写入 {} 失败: {e}", path.display());
                        return crate::cli::EXIT_SERVE_FAILED;
                    }
                    println!("CSV 报告：{}", path.display());
                    Some(file)
                }
                Err(e) => {
                    eprintln!("创建 {} 失败: {e}", path.display());
                    return crate::cli::EXIT_SERVE_FAILED;
                }
            }
        }
        None => None,
    };

    while started.elapsed() < total {
        let elapsed = started.elapsed();

        // RSS samples every 30 s; the first sample at/after `baseline_after` is the baseline.
        if elapsed >= next_rss {
            let rss = metrics::rss_bytes();
            rss_samples.push((elapsed.as_secs(), rss));
            if baseline_rss.is_none() && elapsed >= baseline_after {
                baseline_rss = Some(rss);
            }
            next_rss = elapsed + Duration::from_secs(30);
        }

        while let Ok(ev) = events.try_recv() {
            if let ServerEvent::Link { connected: false, .. } = ev {
                link_drops += 1;
            }
        }

        let (id, dtype, default, min, max, step) = &writable[(iterations as usize) % writable.len()];
        // Alternate between the default and a step-aligned midpoint so every cycle changes bytes.
        // Enums/bools only accept their declared values, so they stay at the default.
        let value = match dtype {
            pdef::DType::Enum | pdef::DType::Bool => *default,
            _ if iterations.is_multiple_of(2) => *default,
            _ => {
                let mid = (min + max) / 2.0;
                if *step > 0.0 {
                    min + ((mid - min) / step).round() * step
                } else {
                    mid
                }
            }
        };
        match app.host.write(id.clone(), value).await {
            Ok(_) => writes_ok += 1,
            Err(e) => {
                writes_failed += 1;
                *error_codes.entry(e.code).or_default() += 1;
            }
        }
        match app.host.read_param(id.clone()).await {
            Ok(_) => reads_ok += 1,
            Err(e) => {
                reads_failed += 1;
                *error_codes.entry(e.code).or_default() += 1;
            }
        }
        iterations += 1;

        if elapsed >= next_read_all {
            match app.host.read_all().await {
                Ok(_) => read_alls += 1,
                Err(e) => {
                    read_all_failed += 1;
                    *error_codes.entry(e.code).or_default() += 1;
                }
            }
            next_read_all = elapsed + Duration::from_secs(30);
        }

        // One group download every 5 min exercises the batch path and version bump.
        if elapsed >= next_group {
            let group = table.params.first().map(|p| p.group.clone()).unwrap_or_default();
            let mut values = BTreeMap::new();
            for p in table.params.iter().filter(|p| p.group == group && p.access == Access::Rw) {
                values.insert(p.id.clone(), p.default);
            }
            if !values.is_empty() {
                match app.host.write_group(group, values).await {
                    Ok(_) => group_writes += 1,
                    Err(e) => {
                        group_failed += 1;
                        *error_codes.entry(e.code).or_default() += 1;
                    }
                }
            }
            next_group = elapsed + Duration::from_secs(300);
        }

        if elapsed >= next_csv {
            next_csv = elapsed + Duration::from_secs(1);
            if let Some(file) = csv.as_mut() {
                use std::io::Write;
                let _ = writeln!(
                    file,
                    "{},{},{},{},{},{},{},{}",
                    elapsed.as_secs(),
                    metrics::rss_bytes(),
                    writes_ok,
                    writes_failed,
                    reads_ok,
                    reads_failed,
                    link_drops,
                    app.metrics.crc_errors.load(Ordering::Relaxed)
                );
                let _ = file.flush();
            }
        }

        tokio::time::sleep(interval).await;
    }

    let elapsed = started.elapsed();
    let final_rss = metrics::rss_bytes();
    rss_samples.push((elapsed.as_secs(), final_rss));
    let baseline = baseline_rss.unwrap_or_else(|| rss_samples.first().map(|s| s.1).unwrap_or(final_rss));
    let growth = final_rss.saturating_sub(baseline);
    let growth_pct = if baseline > 0 { growth as f64 * 100.0 / baseline as f64 } else { 0.0 };
    let allowed = ((baseline as f64 * MAX_GROWTH_PERCENT / 100.0) as u64).min(MAX_GROWTH_BYTES);
    let rss_pass = growth <= allowed;
    let pass = rss_pass && link_drops == 0 && writes_failed == 0 && reads_failed == 0;
    if let Some(mut file) = csv {
        use std::io::Write;
        let _ = writeln!(
            file,
            "# RESULT {} elapsed_s={} writes_ok={} writes_failed={} reads_ok={} reads_failed={} link_drops={} crc_errors={} rss_growth_bytes={}",
            if pass { "PASS" } else { "FAIL" },
            elapsed.as_secs(),
            writes_ok,
            writes_failed,
            reads_ok,
            reads_failed,
            link_drops,
            app.metrics.crc_errors.load(Ordering::Relaxed),
            growth
        );
        let _ = file.flush();
    }
    println!(
        "soak {}：{} s，写 {}/{} 失败，读 {}/{} 失败，断连 {}，RSS 增长 {} B",
        if pass { "PASS" } else { "FAIL" },
        elapsed.as_secs(),
        writes_failed,
        writes_ok + writes_failed,
        reads_failed,
        reads_ok + reads_failed,
        link_drops,
        growth
    );

    let report = serde_json::json!({
        "seconds": elapsed.as_secs(),
        "requestedSeconds": opts.seconds,
        "iterations": iterations,
        "writes": { "ok": writes_ok, "failed": writes_failed },
        "reads": { "ok": reads_ok, "failed": reads_failed },
        "readAlls": { "ok": read_alls, "failed": read_all_failed },
        "groupWrites": { "ok": group_writes, "failed": group_failed },
        "linkDrops": link_drops,
        "errorCodes": error_codes,
        "telemetry": {
            "frames": app.metrics.telemetry_frames.load(Ordering::Relaxed),
            "samples": app.metrics.telemetry_samples.load(Ordering::Relaxed),
        },
        "framesRx": app.metrics.frames_rx.load(Ordering::Relaxed),
        "frameErrors": app.metrics.frame_errors.load(Ordering::Relaxed),
        "crcErrors": app.metrics.crc_errors.load(Ordering::Relaxed),
        "rss": {
            "baselineBytes": baseline,
            "finalBytes": final_rss,
            "growthBytes": growth,
            "growthPercent": (growth_pct * 100.0).round() / 100.0,
            "allowedBytes": allowed,
            "samples": rss_samples.iter().map(|(t, r)| serde_json::json!({ "tSeconds": t, "rssBytes": r })).collect::<Vec<_>>(),
        },
        "pass": pass,
        "rssPass": rss_pass,
    });

    let text = serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".into());
    match opts.output {
        Some(path) => {
            let path = crate::paths::absolute(path);
            if let Err(e) = std::fs::write(&path, &text) {
                eprintln!("写入 {} 失败: {e}", path.display());
                return crate::cli::EXIT_SERVE_FAILED;
            }
            println!("压测完成，报告已写入 {}", path.display());
        }
        None => println!("{text}"),
    }
    if report["pass"].as_bool().unwrap_or(false) {
        crate::cli::EXIT_OK
    } else {
        crate::cli::EXIT_SELFTEST_FAILED
    }
}
