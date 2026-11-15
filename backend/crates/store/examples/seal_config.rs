//! Recompute the `_header` of hand-edited config files (pdef tables, parameter sets).
//!
//!     cargo run -p store --example seal_config -- <file>...
//!
//! A file named `*_primary.json` also gets an identical `*_backup.json` copy.

fn main() {
    let paths: Vec<String> = std::env::args().skip(1).collect();
    if paths.is_empty() {
        eprintln!("用法: cargo run -p store --example seal_config -- <file>...");
        std::process::exit(2);
    }
    let mut failed = false;
    for path in paths {
        match store::seal_file(std::path::Path::new(&path)) {
            Ok(report) => println!(
                "已封存 {}：schema v{}，payload_len={}，crc32={:#010x}",
                report.path.display(),
                report.schema_version,
                report.payload_len,
                report.crc32
            ),
            Err(e) => {
                eprintln!("{} {}", e.code(), e);
                failed = true;
            }
        }
    }
    if failed {
        std::process::exit(1);
    }
}
