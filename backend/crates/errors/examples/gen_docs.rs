//! Generate docs/error-codes.md from the single error table (R18, V16).
//! Run: cargo run -p errors --example gen_docs
//!
//! The table in `src/lib.rs` is the source of truth; this file must never be edited by hand.

use errors::{ERROR_TABLE, Layer, Severity};
use std::fmt::Write as _;
use std::path::PathBuf;

fn main() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../docs/error-codes.md");
    let mut out = String::new();
    out.push_str("# 错误码表\n\n");
    out.push_str("> 本文件由 `backend/crates/errors` 的错误表自动生成，请勿手工编辑。\n");
    out.push_str("> 重新生成：`cargo run -p errors --example gen_docs`（在 `backend/` 下执行）。\n>\n");
    out.push_str("> 分段规则（R18）：1xxx 兼容层、2xxx 校验层、3xxx 门禁层、4xxx 存储层、5xxx 通信层、6xxx 调试层；\n");
    out.push_str("> 层内按十位分组功能。界面只显示「含义」，不显示堆栈（V16）。\n\n");

    let layers = [
        (Layer::Compat, "1xxx 兼容层"),
        (Layer::Validate, "2xxx 校验层"),
        (Layer::Gate, "3xxx 门禁层"),
        (Layer::Store, "4xxx 存储层"),
        (Layer::Comm, "5xxx 通信层"),
        (Layer::Debug, "6xxx 调试层"),
    ];
    for (layer, title) in layers {
        let _ = writeln!(out, "## {title}\n");
        let _ = writeln!(out, "| 码值 | 级别 | 含义 | 建议动作 |");
        let _ = writeln!(out, "|---|---|---|---|");
        for d in ERROR_TABLE.iter().filter(|d| d.layer == layer) {
            let _ = writeln!(out, "| {} | {} | {} | {} |", d.code, severity_label(d.severity), d.meaning, d.action);
        }
        let _ = writeln!(out);
    }

    let _ = writeln!(out, "## 级别说明\n");
    let _ = writeln!(out, "- FATAL：无法继续，进程/功能必须停止（如规则解析失败、端口绑定失败）。");
    let _ = writeln!(out, "- ERROR：操作失败，需要用户处理（如拒绝写入、token 错误）。");
    let _ = writeln!(out, "- WARN：已降级处理，通常自动恢复（如丢帧后重新对齐、心跳超时重连）。");
    let _ = writeln!(out, "- INFO：正常事件记录（如单实例提示、L2 未冻结）。");
    let _ = writeln!(out, "\n共 {} 个错误码。", ERROR_TABLE.len());

    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).expect("create docs dir");
    }
    std::fs::write(&path, out).expect("write docs/error-codes.md");
    println!("wrote {}", path.display());
}

fn severity_label(s: Severity) -> &'static str {
    s.label()
}