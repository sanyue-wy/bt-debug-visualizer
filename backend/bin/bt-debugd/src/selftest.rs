//! Self-test (R19, V17, AC-31): four checks without a device.
//! 1. config directory writable; 2. dual backup files writable and readable;
//! 3. gate rule files parse; 4. parameter metadata table self-consistent.

use crate::paths;
use pdef::ModelTable;
use serde::Serialize;
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize)]
pub struct CheckResult {
    pub name: &'static str,
    pub ok: bool,
    pub detail: String,
}

impl CheckResult {
    fn pass(name: &'static str, detail: impl Into<String>) -> Self {
        Self { name, ok: true, detail: detail.into() }
    }
    fn fail(name: &'static str, detail: impl Into<String>) -> Self {
        Self { name, ok: false, detail: detail.into() }
    }
}

/// Embedded fallback so the self-test also works on a fresh machine with no config yet.
const SAMPLE_TABLE: &str = include_str!("../../../../config.sample/pdef/HC-05/car_primary.json");

pub fn run(config_dir: &Path) -> Vec<CheckResult> {
    vec![
        check_config_writable(config_dir),
        check_dual_backup(config_dir),
        check_gate_rules(config_dir),
        check_param_table(config_dir),
    ]
}

pub fn all_ok(results: &[CheckResult]) -> bool {
    results.iter().all(|r| r.ok)
}

fn check_config_writable(config_dir: &Path) -> CheckResult {
    const NAME: &str = "目录可写";
    match paths::ensure_config_dirs(config_dir).and_then(|_| {
        let probe = config_dir.join("logs").join(".selftest_probe");
        let mut f = std::fs::File::create(&probe)?;
        f.write_all(b"bt-debugd selftest")?;
        f.sync_all()?;
        std::fs::remove_file(&probe)?;
        Ok(())
    }) {
        Ok(()) => CheckResult::pass(NAME, format!("{} 可写", config_dir.display())),
        Err(e) => CheckResult::fail(NAME, format!("{}: {e}", config_dir.display())),
    }
}

fn check_dual_backup(config_dir: &Path) -> CheckResult {
    const NAME: &str = "双备份读写";
    let probe_dir = config_dir.join("params").join("_selftest");
    let result = (|| -> std::io::Result<()> {
        let _ = std::fs::remove_dir_all(&probe_dir);
        std::fs::create_dir_all(&probe_dir)?;
        let body = br#"{"_header":{"magic":"BTDV","schema_version":1,"payload_len":2,"crc32":0},"payload":{}}"#;
        let primary = probe_dir.join("_primary.json");
        let backup = probe_dir.join("_backup.json");
        for p in [&primary, &backup] {
            let mut f = std::fs::File::create(p)?;
            f.write_all(body)?;
            f.sync_all()?;
        }
        let a = std::fs::read(&primary)?;
        let b = std::fs::read(&backup)?;
        if a != b {
            return Err(std::io::Error::other("primary and backup differ"));
        }
        Ok(())
    })();
    let cleanup = std::fs::remove_dir_all(&probe_dir);
    match (result, cleanup) {
        (Ok(()), _) => CheckResult::pass(NAME, "primary/backup pair written, fsynced and compared"),
        (Err(e), _) => CheckResult::fail(NAME, e.to_string()),
    }
}

fn check_gate_rules(config_dir: &Path) -> CheckResult {
    const NAME: &str = "规则解析";
    let gate_dir = config_dir.join("gate");
    let mut files = Vec::new();
    match collect_json(&gate_dir, &mut files) {
        Ok(()) => {}
        Err(e) => return CheckResult::fail(NAME, format!("{}: {e}", gate_dir.display())),
    }
    if files.is_empty() {
        return CheckResult::pass(NAME, "规则目录为空（各层均无规则）");
    }
    let mut total_rules = 0usize;
    for file in &files {
        // Parse + seal check (T7): an edited rule file must be re-sealed with `gate seal`.
        match gate::verify_file(file) {
            Ok(report) => total_rules += report.rule_count,
            Err(e) => return CheckResult::fail(NAME, format!("{} {}", e.code(), e)),
        }
    }
    CheckResult::pass(NAME, format!("{} 个规则文件、{total_rules} 条规则，校验和一致", files.len()))
}

fn check_param_table(config_dir: &Path) -> CheckResult {
    const NAME: &str = "参数表自洽";
    let pdef_dir = config_dir.join("pdef");
    let mut files = Vec::new();
    if let Err(e) = collect_json(&pdef_dir, &mut files) {
        return CheckResult::fail(NAME, format!("{}: {e}", pdef_dir.display()));
    }
    let (label, table) = if files.is_empty() {
        match ModelTable::from_json_str(SAMPLE_TABLE) {
            Ok(t) => ("内置样例表".to_string(), t),
            Err(e) => return CheckResult::fail(NAME, format!("内置样例表解析失败: {e}")),
        }
    } else {
        match ModelTable::load(&files[0]) {
            Ok(t) => (files[0].display().to_string(), t),
            Err(e) => return CheckResult::fail(NAME, e.to_string()),
        }
    };
    match table.validate() {
        Ok(()) => CheckResult::pass(NAME, format!("{label}: {} 项参数自洽", table.params.len())),
        Err(issues) => {
            let detail = issues.iter().take(3).map(|i| format!("{}: {}", i.param_id, i.message)).collect::<Vec<_>>().join("; ");
            CheckResult::fail(NAME, format!("{label}: {} 项问题，前几项: {detail}", issues.len()))
        }
    }
}

fn collect_json(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            collect_json(&path, out)?;
        } else if path.extension().and_then(|s| s.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("json")) {
            out.push(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selftest_covers_four_checks_and_passes_on_empty_config() {
        let dir = tempfile::tempdir().unwrap();
        let results = run(dir.path());
        assert_eq!(results.len(), 4);
        let names: Vec<_> = results.iter().map(|r| r.name).collect();
        assert_eq!(names, vec!["目录可写", "双备份读写", "规则解析", "参数表自洽"]);
        assert!(all_ok(&results), "{results:#?}");
    }

    #[test]
    fn corrupt_gate_file_fails_with_location() {
        let dir = tempfile::tempdir().unwrap();
        let gate = dir.path().join("gate");
        std::fs::create_dir_all(&gate).unwrap();
        std::fs::write(gate.join("bad.json"), "{\n  \"a\": 1,\n  oops\n}\n").unwrap();
        let results = run(dir.path());
        let gate_result = results.iter().find(|r| r.name == "规则解析").unwrap();
        assert!(!gate_result.ok);
        // V23: the message must name the file and the line/column.
        assert!(gate_result.detail.contains("bad.json"), "{}", gate_result.detail);
        assert!(gate_result.detail.matches(':').count() >= 2, "{}", gate_result.detail);
    }

    #[test]
    fn inconsistent_param_table_fails() {
        let dir = tempfile::tempdir().unwrap();
        let pdef = dir.path().join("pdef").join("HC-05");
        std::fs::create_dir_all(&pdef).unwrap();
        let mut table = ModelTable::from_json_str(SAMPLE_TABLE).unwrap();
        table.params[0].default = 100.0;
        let file = pdef.join("car.json");
        std::fs::write(&file, serde_json::to_string(&table).unwrap()).unwrap();
        // Sealed tables are required; the self-test must reach the value checks, not stop at
        // "not sealed".
        store::seal_file(&file).unwrap();
        let results = run(dir.path());
        let r = results.iter().find(|r| r.name == "参数表自洽").unwrap();
        assert!(!r.ok);
        assert!(r.detail.contains("默认值"), "{}", r.detail);
    }
}