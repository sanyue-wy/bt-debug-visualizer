//! Dual-slot configuration store (R7, R14, R21, R26; AC-08, AC-09, AC-10, AC-24, AC-27).
//!
//! File shape:
//!
//! ```json
//! {"_header":{"magic":"BTDV","schema_version":1,"payload_len":123,"crc32":305419896},
//!  "payload":{ ... }}
//! ```
//!
//! The CRC32 and `payload_len` cover the **raw payload bytes in the file**
//! (`serde_json::value::RawValue`), never a re-serialization: different key order or
//! whitespace must still validate. Every logical file has a primary and a backup slot;
//! writes go to a temporary file in the same directory, are fsynced, then atomically
//! replace `*_primary.json` and only afterwards `*_backup.json`.
//!
//! Read order is primary → backup → defaults. Recovering from the backup rewrites the
//! primary and reports it; both slots unreadable returns defaults plus `BothCorrupt`
//! so the caller can offer a factory reset (never silently overwrite user data).

use errors::{STORE_ARCHIVE_FAILED, STORE_MIGRATION_FAILED, STORE_SCHEMA_TOO_NEW, STORE_WRITE_FAILED};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub const MAGIC: &str = "BTDV";
pub const SCHEMA_VERSION: u32 = 1;

/// Migration callback: rewrites a payload read under an older `schema_version` in place, or
/// reports why the migration could not be applied. Named so the public `load` signature and
/// the private read path stay readable.
pub type MigrationHook<'a> = dyn Fn(u32, &mut serde_json::Value) -> Result<(), String> + 'a;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("{path}: 写入失败: {message}（该槽旧文件保持不变）")]
    Write { path: PathBuf, message: String },
    #[error("{path}: schema 版本 {found} 高于当前支持的 {supported}，请升级上位机")]
    SchemaTooNew { path: PathBuf, found: u32, supported: u32 },
    #[error("{path}: schema 从 v{from} 迁移到 v{to} 失败: {message}")]
    Migration { path: PathBuf, from: u32, to: u32, message: String },
    #[error("{path}: 导入/导出失败: {message}")]
    Archive { path: PathBuf, message: String },
}

impl StoreError {
    pub fn code(&self) -> u16 {
        match self {
            StoreError::Write { .. } => STORE_WRITE_FAILED,
            StoreError::SchemaTooNew { .. } => STORE_SCHEMA_TOO_NEW,
            StoreError::Migration { .. } => STORE_MIGRATION_FAILED,
            StoreError::Archive { .. } => STORE_ARCHIVE_FAILED,
        }
    }
}

/// `car` → `car_primary.json` / `car_backup.json` in the same directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotPair {
    primary: PathBuf,
    backup: PathBuf,
}

impl SlotPair {
    pub fn for_base(base: &Path) -> Self {
        let dir = base.parent().map(Path::to_path_buf).unwrap_or_default();
        let stem = base.file_name().and_then(|n| n.to_str()).unwrap_or("config");
        Self {
            primary: dir.join(format!("{stem}_primary.json")),
            backup: dir.join(format!("{stem}_backup.json")),
        }
    }

    pub fn from_paths(primary: PathBuf, backup: PathBuf) -> Self {
        Self { primary, backup }
    }

    pub fn primary(&self) -> &Path {
        &self.primary
    }
    pub fn backup(&self) -> &Path {
        &self.backup
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotSource {
    Primary,
    Backup,
    Defaults,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreNote {
    PrimaryCorrupt(String),
    BackupCorrupt(String),
    BothCorrupt,
    RecoveredFromBackup,
    PrimaryRewriteFailed(String),
    Migrated { from: u32, to: u32 },
}

#[derive(Debug, Clone)]
pub struct ReadOutcome {
    /// `None` only when no slot could be read (missing or both corrupt).
    pub payload: Option<serde_json::Value>,
    pub source: SlotSource,
    pub schema_version: u32,
    pub notes: Vec<StoreNote>,
}

#[derive(Debug, Clone)]
pub struct TypedReadOutcome<T> {
    /// `None` only when no slot could be read (missing or both corrupt).
    pub payload: Option<T>,
    pub source: SlotSource,
    pub schema_version: u32,
    pub notes: Vec<StoreNote>,
}

#[derive(Debug, Deserialize)]
struct Header {
    magic: String,
    schema_version: u32,
    payload_len: usize,
    crc32: u32,
}

#[derive(Debug, Deserialize)]
struct Envelope<'a> {
    #[serde(rename = "_header")]
    header: Header,
    #[serde(borrow)]
    payload: &'a RawValue,
}

fn parse_slot(text: &str) -> Result<(serde_json::Value, u32), String> {
    let envelope: Envelope<'_> = serde_json::from_str(text).map_err(|e| format!("JSON 解析失败: {e}"))?;
    if envelope.header.magic != MAGIC {
        return Err(format!("magic 应为 \"{MAGIC}\"，实际为 \"{}\"", envelope.header.magic));
    }
    let raw = envelope.payload.get().as_bytes();
    if envelope.header.payload_len != raw.len() {
        return Err(format!(
            "payload_len 不匹配（头部 {}，实际 {}）",
            envelope.header.payload_len,
            raw.len()
        ));
    }
    let crc = crc32fast::hash(raw);
    if envelope.header.crc32 != crc {
        return Err(format!(
            "crc32 不匹配（头部 {:#010x}，实际 {:#010x}）",
            envelope.header.crc32, crc
        ));
    }
    let value: serde_json::Value = serde_json::from_str(envelope.payload.get()).map_err(|e| format!("payload 解析失败: {e}"))?;
    Ok((value, envelope.header.schema_version))
}

/// Read primary → backup → defaults. `migrate` is called when a slot carries an older
/// schema version; it receives the payload and returns the migrated payload.
pub fn load(
    pair: &SlotPair,
    current_schema: u32,
    migrate: Option<&MigrationHook<'_>>,
) -> Result<ReadOutcome, StoreError> {
    let mut notes = Vec::new();
    let mut primary_reason = None;

    if pair.primary().is_file() {
        match std::fs::read_to_string(pair.primary()) {
            Ok(text) => match parse_slot(&text) {
                Ok((payload, version)) => {
                    return finish(pair, payload, version, current_schema, SlotSource::Primary, notes, migrate);
                }
                Err(reason) => {
                    notes.push(StoreNote::PrimaryCorrupt(reason.clone()));
                    primary_reason = Some(reason);
                }
            },
            Err(e) => {
                let reason = format!("读取失败: {e}");
                notes.push(StoreNote::PrimaryCorrupt(reason.clone()));
                primary_reason = Some(reason);
            }
        }
    }

    if pair.backup().is_file() {
        match std::fs::read_to_string(pair.backup()) {
            Ok(text) => match parse_slot(&text) {
                Ok((payload, version)) => {
                    notes.push(StoreNote::RecoveredFromBackup);
                    // Copy the backup's exact bytes back so the payload CRC stays valid.
                    if let Err(e) = atomic_write(pair.primary(), text.as_bytes()) {
                        notes.push(StoreNote::PrimaryRewriteFailed(e.to_string()));
                    }
                    return finish(pair, payload, version, current_schema, SlotSource::Backup, notes, migrate);
                }
                Err(reason) => {
                    notes.push(StoreNote::BackupCorrupt(reason));
                    notes.push(StoreNote::BothCorrupt);
                }
            },
            Err(e) => {
                notes.push(StoreNote::BackupCorrupt(format!("读取失败: {e}")));
                notes.push(StoreNote::BothCorrupt);
            }
        }
    } else if primary_reason.is_some() {
        notes.push(StoreNote::BothCorrupt);
    }

    Ok(ReadOutcome { payload: None, source: SlotSource::Defaults, schema_version: current_schema, notes })
}

/// Read a slot directly into a typed payload after validating the raw JSON bytes.
/// This avoids building an intermediate `serde_json::Value` tree for large append-only fields.
/// Older schemas receive the same migration note as [`load`] when no migration hook is used.
pub fn load_typed<T: DeserializeOwned>(pair: &SlotPair, current_schema: u32) -> Result<TypedReadOutcome<T>, StoreError> {
    let mut notes = Vec::new();
    let mut primary_reason = None;

    if pair.primary().is_file() {
        match std::fs::read_to_string(pair.primary()) {
            Ok(text) => match parse_slot_typed::<T>(&text) {
                Ok((payload, version)) => {
                    return finish_typed(pair, payload, version, current_schema, SlotSource::Primary, notes);
                }
                Err(reason) => {
                    notes.push(StoreNote::PrimaryCorrupt(reason.clone()));
                    primary_reason = Some(reason);
                }
            },
            Err(error) => {
                let reason = format!("读取失败: {error}");
                notes.push(StoreNote::PrimaryCorrupt(reason.clone()));
                primary_reason = Some(reason);
            }
        }
    }

    if pair.backup().is_file() {
        match std::fs::read_to_string(pair.backup()) {
            Ok(text) => match parse_slot_typed::<T>(&text) {
                Ok((payload, version)) => {
                    notes.push(StoreNote::RecoveredFromBackup);
                    if let Err(error) = atomic_write(pair.primary(), text.as_bytes()) {
                        notes.push(StoreNote::PrimaryRewriteFailed(error.to_string()));
                    }
                    return finish_typed(pair, payload, version, current_schema, SlotSource::Backup, notes);
                }
                Err(reason) => {
                    notes.push(StoreNote::BackupCorrupt(reason));
                    notes.push(StoreNote::BothCorrupt);
                }
            },
            Err(error) => {
                notes.push(StoreNote::BackupCorrupt(format!("读取失败: {error}")));
                notes.push(StoreNote::BothCorrupt);
            }
        }
    } else if primary_reason.is_some() {
        notes.push(StoreNote::BothCorrupt);
    }

    Ok(TypedReadOutcome { payload: None, source: SlotSource::Defaults, schema_version: current_schema, notes })
}

fn parse_slot_typed<T: DeserializeOwned>(text: &str) -> Result<(T, u32), String> {
    let envelope: Envelope<'_> = serde_json::from_str(text).map_err(|error| format!("JSON 解析失败: {error}"))?;
    if envelope.header.magic != MAGIC {
        return Err(format!("magic 应为 \"{MAGIC}\"，实际为 \"{}\"", envelope.header.magic));
    }
    let raw = envelope.payload.get().as_bytes();
    if envelope.header.payload_len != raw.len() {
        return Err(format!(
            "payload_len 不匹配（头部 {}，实际 {}）",
            envelope.header.payload_len,
            raw.len()
        ));
    }
    let crc = crc32fast::hash(raw);
    if envelope.header.crc32 != crc {
        return Err(format!("crc32 不匹配（头部 {:#010x}，实际 {:#010x}）", envelope.header.crc32, crc));
    }
    let payload = serde_json::from_str(envelope.payload.get()).map_err(|error| format!("payload 解析失败: {error}"))?;
    Ok((payload, envelope.header.schema_version))
}

fn finish_typed<T>(
    pair: &SlotPair,
    payload: T,
    version: u32,
    current_schema: u32,
    source: SlotSource,
    mut notes: Vec<StoreNote>,
) -> Result<TypedReadOutcome<T>, StoreError> {
    if version > current_schema {
        return Err(StoreError::SchemaTooNew { path: pair.primary().to_path_buf(), found: version, supported: current_schema });
    }
    if version < current_schema {
        notes.push(StoreNote::Migrated { from: version, to: current_schema });
    }
    Ok(TypedReadOutcome { payload: Some(payload), source, schema_version: current_schema, notes })
}

fn finish(
    pair: &SlotPair,
    mut payload: serde_json::Value,
    version: u32,
    current_schema: u32,
    source: SlotSource,
    mut notes: Vec<StoreNote>,
    migrate: Option<&MigrationHook<'_>>,
) -> Result<ReadOutcome, StoreError> {
    if version > current_schema {
        return Err(StoreError::SchemaTooNew { path: pair.primary().to_path_buf(), found: version, supported: current_schema });
    }
    if version < current_schema {
        if let Some(hook) = migrate {
            hook(version, &mut payload).map_err(|message| StoreError::Migration {
                path: pair.primary().to_path_buf(),
                from: version,
                to: current_schema,
                message,
            })?;
        }
        notes.push(StoreNote::Migrated { from: version, to: current_schema });
        return Ok(ReadOutcome { payload: Some(payload), source, schema_version: current_schema, notes });
    }
    Ok(ReadOutcome { payload: Some(payload), source, schema_version: version, notes })
}

/// Serialize `payload` once and write the identical bytes into both slots, primary first.
/// Storage backend seam (OI-09): production uses [`RealFs`]; tests inject ENOSPC without a full
/// disk. Every write goes through `write_atomic`, so a failure leaves the previous slot intact.
pub trait Fs: Send + Sync {
    fn write_atomic(&self, path: &Path, bytes: &[u8]) -> Result<(), StoreError>;
}

pub struct RealFs;

impl Fs for RealFs {
    fn write_atomic(&self, path: &Path, bytes: &[u8]) -> Result<(), StoreError> {
        atomic_write(path, bytes)
    }
}

pub fn save<T: Serialize>(pair: &SlotPair, schema_version: u32, payload: &T) -> Result<(), StoreError> {
    save_with(&RealFs, pair, schema_version, payload)
}

/// [`save`] against an injectable filesystem (OI-09 disk-full test).
pub fn save_with<F: Fs + ?Sized, T: Serialize>(
    fs: &F,
    pair: &SlotPair,
    schema_version: u32,
    payload: &T,
) -> Result<(), StoreError> {
    let payload_bytes = serde_json::to_vec(payload)
        .map_err(|e| StoreError::Write { path: pair.primary().to_path_buf(), message: e.to_string() })?;
    let crc = crc32fast::hash(&payload_bytes);
    let mut file = Vec::with_capacity(payload_bytes.len() + 128);
    write!(
        file,
        "{{\"_header\":{{\"magic\":\"{MAGIC}\",\"schema_version\":{schema_version},\"payload_len\":{},\"crc32\":{crc}}},\"payload\":",
        payload_bytes.len()
    )
    .map_err(|e| StoreError::Write { path: pair.primary().to_path_buf(), message: e.to_string() })?;
    file.extend_from_slice(&payload_bytes);
    file.extend_from_slice(b"}\n");

    fs.write_atomic(pair.primary(), &file)?;
    fs.write_atomic(pair.backup(), &file)?;
    Ok(())
}

/// `car_primary.json` / `car_backup.json` → one slot file. Used by export/import and the
/// self-test; the caller supplies the backup bytes when they differ.
pub fn envelope_bytes(payload_bytes: &[u8], schema_version: u32) -> Vec<u8> {
    let crc = crc32fast::hash(payload_bytes);
    let mut out = Vec::with_capacity(payload_bytes.len() + 128);
    let _ = write!(
        out,
        "{{\"_header\":{{\"magic\":\"{MAGIC}\",\"schema_version\":{schema_version},\"payload_len\":{},\"crc32\":{crc}}},\"payload\":",
        payload_bytes.len()
    );
    out.extend_from_slice(payload_bytes);
    out.extend_from_slice(b"}\n");
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealReport {
    pub path: PathBuf,
    pub schema_version: u32,
    pub payload_len: usize,
    pub crc32: u32,
}

/// Read one sealed config file (`_header` + crc32, no slot fallback). Used by the display tables
/// (`config/reason`, `config/telemetry`) which follow the same R14 envelope as parameter sets.
pub fn load_sealed(path: &Path) -> Result<(serde_json::Value, u32), String> {
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    parse_slot(&text)
}

/// Recompute `_header.payload_len`/`crc32` for a hand-edited config file, keeping the payload
/// bytes as they appear in the file. Files named `*_primary.json` also get a `*_backup.json`
/// copy, so the pair stays identical (AC-08).
pub fn seal_file(path: &Path) -> Result<SealReport, StoreError> {
    let err = |message: String| StoreError::Write { path: path.to_path_buf(), message };
    let text = std::fs::read_to_string(path).map_err(|e| err(e.to_string()))?;
    let (payload, schema_version) = match serde_json::from_str::<Envelope>(&text) {
        Ok(envelope) => (envelope.payload.get().to_string(), envelope.header.schema_version),
        Err(_) => {
            // No usable `_header`: treat the whole document as the payload and re-serialize it.
            let value: serde_json::Value = serde_json::from_str(&text).map_err(|e| err(e.to_string()))?;
            let bytes = serde_json::to_vec(&value).map_err(|e| err(e.to_string()))?;
            (String::from_utf8(bytes).map_err(|e| err(e.to_string()))?, SCHEMA_VERSION)
        }
    };
    let bytes = envelope_bytes(payload.as_bytes(), schema_version);
    let crc = crc32fast::hash(payload.as_bytes());
    atomic_write(path, &bytes)?;

    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        if let Some(stem) = name.strip_suffix("_primary.json") {
            let backup = path.with_file_name(format!("{stem}_backup.json"));
            atomic_write(&backup, &bytes)?;
        }
    }

    Ok(SealReport { path: path.to_path_buf(), schema_version, payload_len: payload.len(), crc32: crc })
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), StoreError> {
    let io_err = |e: std::io::Error| StoreError::Write { path: path.to_path_buf(), message: e.to_string() };
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    if !dir.as_os_str().is_empty() {
        std::fs::create_dir_all(dir).map_err(io_err)?;
    }
    let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(io_err)?;
    tmp.write_all(bytes).map_err(io_err)?;
    tmp.as_file().sync_all().map_err(io_err)?;
    tmp.persist(path).map_err(|e| io_err(e.error))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Archive export / import (R7, AC-08)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestFile {
    pub name: String,
    pub crc32: u32,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub exported_at: String,
    pub software_version: String,
    pub pset_version: u32,
    pub files: Vec<ManifestFile>,
}

pub const MANIFEST_NAME: &str = "manifest.json";

#[derive(Debug, Clone)]
pub struct ExportEntry {
    /// Path inside the zip, using `/` separators, e.g. `params/JDY-31/car/CAR_A_UID/car_primary.json`.
    pub name_in_zip: String,
    pub source: PathBuf,
}

/// Zip the given files plus `manifest.json` (export time, software version, parameter-set
/// version and a CRC32 per file).
pub fn export_zip(
    dest: &Path,
    entries: &[ExportEntry],
    exported_at: &str,
    software_version: &str,
    pset_version: u32,
) -> Result<Manifest, StoreError> {
    let archive_err = |message: String| StoreError::Archive { path: dest.to_path_buf(), message };
    let dir = dest.parent().unwrap_or_else(|| Path::new("."));
    if !dir.as_os_str().is_empty() {
        std::fs::create_dir_all(dir).map_err(|e| archive_err(e.to_string()))?;
    }
    let tmp = tempfile::NamedTempFile::new_in(dir).map_err(|e| archive_err(e.to_string()))?;
    let mut writer = zip::ZipWriter::new(tmp);
    let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);

    let mut manifest = Manifest {
        exported_at: exported_at.to_string(),
        software_version: software_version.to_string(),
        pset_version,
        files: Vec::with_capacity(entries.len()),
    };
    for entry in entries {
        let data = std::fs::read(&entry.source).map_err(|e| archive_err(format!("{}: {e}", entry.source.display())))?;
        writer.start_file(entry.name_in_zip.clone(), options).map_err(|e| archive_err(e.to_string()))?;
        writer.write_all(&data).map_err(|e| archive_err(e.to_string()))?;
        manifest.files.push(ManifestFile {
            name: entry.name_in_zip.clone(),
            crc32: crc32fast::hash(&data),
            size: data.len() as u64,
        });
    }
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| archive_err(e.to_string()))?;
    writer.start_file(MANIFEST_NAME, options).map_err(|e| archive_err(e.to_string()))?;
    writer.write_all(&manifest_bytes).map_err(|e| archive_err(e.to_string()))?;
    let tmp = writer.finish().map_err(|e| archive_err(e.to_string()))?;
    tmp.as_file().sync_all().map_err(|e| archive_err(e.to_string()))?;
    tmp.persist(dest).map_err(|e| archive_err(e.error.to_string()))?;
    Ok(manifest)
}

/// Extract an archive into `dest_dir`. Entry names are sanitised: absolute paths, drive
/// letters and `..` components are rejected (zip-slip). Returns the manifest if present.
pub fn import_zip(zip_path: &Path, dest_dir: &Path) -> Result<Option<Manifest>, StoreError> {
    let archive_err = |message: String| StoreError::Archive { path: zip_path.to_path_buf(), message };
    let file = std::fs::File::open(zip_path).map_err(|e| archive_err(e.to_string()))?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| archive_err(e.to_string()))?;
    let mut manifest = None;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).map_err(|e| archive_err(e.to_string()))?;
        if entry.is_dir() {
            continue;
        }
        let raw_name = entry.name().map_err(|e| archive_err(e.to_string()))?.to_string();
        let Some(name) = safe_entry_name(&raw_name) else {
            return Err(archive_err(format!("包内路径不合法: {raw_name}")));
        };
        let mut data = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut data).map_err(|e| archive_err(e.to_string()))?;
        if name == MANIFEST_NAME {
            manifest = Some(serde_json::from_slice(&data).map_err(|e| archive_err(format!("manifest.json: {e}")))?);
            continue;
        }
        let target = dest_dir.join(&name);
        let parent = target.parent().unwrap_or(dest_dir);
        std::fs::create_dir_all(parent).map_err(|e| archive_err(e.to_string()))?;
        std::fs::write(&target, &data).map_err(|e| archive_err(e.to_string()))?;
    }
    Ok(manifest)
}

fn safe_entry_name(name: &str) -> Option<String> {
    let normalized = name.replace('\\', "/");
    if normalized.is_empty() || normalized.starts_with('/') {
        return None;
    }
    if normalized.len() > 1 && normalized.as_bytes()[1] == b':' {
        return None;
    }
    let mut parts = Vec::new();
    for part in normalized.split('/') {
        match part {
            "" | "." => continue,
            ".." => return None,
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[derive(Debug, Deserialize, PartialEq, Serialize)]
    struct TypedPayload {
        value: u32,
    }

    fn pair(dir: &Path) -> SlotPair {
        SlotPair::for_base(&dir.join("car"))
    }

    #[test]
    fn save_then_load_roundtrips_with_header_and_backup() {
        let dir = tempfile::tempdir().unwrap();
        let slots = pair(dir.path());
        let payload = json!({"name": "CAR_A", "values": {"POS_KP": 2.4}});
        save(&slots, SCHEMA_VERSION, &payload).unwrap();

        assert!(slots.primary().is_file());
        assert!(slots.backup().is_file());
        let text = std::fs::read_to_string(slots.primary()).unwrap();
        assert!(text.contains("\"_header\""));
        assert!(text.contains("\"magic\":\"BTDV\""));

        let outcome = load(&slots, SCHEMA_VERSION, None).unwrap();
        assert_eq!(outcome.payload, Some(payload));
        assert_eq!(outcome.source, SlotSource::Primary);
        assert!(outcome.notes.is_empty());
    }

    #[test]
    fn typed_load_deserializes_directly_and_recovers_from_a_bad_primary() {
        let dir = tempfile::tempdir().unwrap();
        let slots = pair(dir.path());
        save(&slots, SCHEMA_VERSION, &TypedPayload { value: 42 }).unwrap();

        let outcome = load_typed::<TypedPayload>(&slots, SCHEMA_VERSION).unwrap();
        assert_eq!(outcome.payload, Some(TypedPayload { value: 42 }));
        assert_eq!(outcome.source, SlotSource::Primary);

        // A valid envelope with the wrong typed payload must use the intact backup slot.
        std::fs::write(slots.primary(), envelope_bytes(br#"{"other":7}"#, SCHEMA_VERSION)).unwrap();
        let recovered = load_typed::<TypedPayload>(&slots, SCHEMA_VERSION).unwrap();
        assert_eq!(recovered.payload, Some(TypedPayload { value: 42 }));
        assert_eq!(recovered.source, SlotSource::Backup);
        assert!(recovered.notes.contains(&StoreNote::RecoveredFromBackup));
        assert!(recovered.notes.iter().any(|note| matches!(note, StoreNote::PrimaryCorrupt(_))));
    }

    #[test]
    fn typed_load_preserves_schema_version_rules() {
        let dir = tempfile::tempdir().unwrap();
        let slots = pair(dir.path());
        std::fs::write(slots.primary(), envelope_bytes(br#"{"value":7}"#, 0)).unwrap();
        let older = load_typed::<TypedPayload>(&slots, SCHEMA_VERSION).unwrap();
        assert_eq!(older.schema_version, SCHEMA_VERSION);
        assert!(older.notes.contains(&StoreNote::Migrated { from: 0, to: SCHEMA_VERSION }));

        std::fs::write(slots.primary(), envelope_bytes(br#"{"value":7}"#, SCHEMA_VERSION + 1)).unwrap();
        let error = load_typed::<TypedPayload>(&slots, SCHEMA_VERSION).unwrap_err();
        assert!(matches!(error, StoreError::SchemaTooNew { found, supported, .. }
            if found == SCHEMA_VERSION + 1 && supported == SCHEMA_VERSION));
    }

    #[test]
    fn write_failure_is_4001_and_leaves_the_existing_slots_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let slots = pair(dir.path());
        save(&slots, SCHEMA_VERSION, &json!({"a": 1})).unwrap();
        let before = std::fs::read(slots.primary()).unwrap();

        // A file where the directory should be: the temp file cannot be created, which is the
        // same failure mode as a full/unwritable config directory (AC-10).
        let blocker = dir.path().join("blocked");
        std::fs::write(&blocker, b"x").unwrap();
        let bad = SlotPair::for_base(&blocker.join("set"));
        let err = save(&bad, SCHEMA_VERSION, &json!({"a": 2})).unwrap_err();
        assert_eq!(err.code(), errors::STORE_WRITE_FAILED);
        assert!(err.to_string().contains("旧文件保持不变"));
        assert_eq!(std::fs::read(slots.primary()).unwrap(), before);
    }

    /// OI-09: an injected `ERROR_DISK_FULL` (Windows 112) must be 4001 and must not touch the
    /// existing slots, so the UI can show a notice and keep the last good set.
    struct FullDisk;

    impl Fs for FullDisk {
        fn write_atomic(&self, path: &Path, _bytes: &[u8]) -> Result<(), StoreError> {
            Err(StoreError::Write {
                path: path.to_path_buf(),
                message: std::io::Error::from_raw_os_error(112).to_string(),
            })
        }
    }

    #[test]
    fn disk_full_is_4001_and_keeps_both_slots() {
        let dir = tempfile::tempdir().unwrap();
        let slots = pair(dir.path());
        save(&slots, SCHEMA_VERSION, &json!({"a": 1})).unwrap();
        let primary = std::fs::read(slots.primary()).unwrap();
        let backup = std::fs::read(slots.backup()).unwrap();

        let err = save_with(&FullDisk, &slots, SCHEMA_VERSION, &json!({"a": 2})).unwrap_err();
        assert_eq!(err.code(), errors::STORE_WRITE_FAILED);
        assert!(err.to_string().contains("写入失败"));
        assert_eq!(std::fs::read(slots.primary()).unwrap(), primary);
        assert_eq!(std::fs::read(slots.backup()).unwrap(), backup);

        // The enumerator/load path still sees the old value: no half-written parameter set.
        let outcome = load(&slots, SCHEMA_VERSION, None).unwrap();
        assert_eq!(outcome.payload, Some(json!({"a": 1})));
    }

    #[test]
    fn crc_covers_raw_payload_bytes_not_reserialization() {
        let dir = tempfile::tempdir().unwrap();
        let slots = pair(dir.path());
        // Pretty-printed, non-canonical key order: a re-serialization would produce other bytes.
        let raw = b"{\n  \"b\": 2,\n  \"a\": 1\n}";
        std::fs::write(slots.primary(), envelope_bytes(raw, SCHEMA_VERSION)).unwrap();
        std::fs::write(slots.backup(), envelope_bytes(raw, SCHEMA_VERSION)).unwrap();
        let outcome = load(&slots, SCHEMA_VERSION, None).unwrap();
        assert_eq!(outcome.payload, Some(json!({"b": 2, "a": 1})));
    }

    #[test]
    fn corrupt_primary_falls_back_to_backup_and_rewrites_primary() {
        let dir = tempfile::tempdir().unwrap();
        let slots = pair(dir.path());
        let payload = json!({"v": 7});
        save(&slots, SCHEMA_VERSION, &payload).unwrap();
        std::fs::write(slots.primary(), "{not json").unwrap();

        let outcome = load(&slots, SCHEMA_VERSION, None).unwrap();
        assert_eq!(outcome.source, SlotSource::Backup);
        assert_eq!(outcome.payload, Some(payload));
        assert!(outcome.notes.contains(&StoreNote::RecoveredFromBackup));
        assert!(outcome.notes.iter().any(|n| matches!(n, StoreNote::PrimaryCorrupt(_))));
        // Primary is repaired and readable again.
        let again = load(&slots, SCHEMA_VERSION, None).unwrap();
        assert_eq!(again.source, SlotSource::Primary);
    }

    #[test]
    fn missing_primary_is_restored_from_the_backup() {
        let dir = tempfile::tempdir().unwrap();
        let slots = pair(dir.path());
        save(&slots, SCHEMA_VERSION, &json!({"v": 3})).unwrap();
        std::fs::remove_file(slots.primary()).unwrap();
        let outcome = load(&slots, SCHEMA_VERSION, None).unwrap();
        assert_eq!(outcome.source, SlotSource::Backup);
        assert_eq!(outcome.payload, Some(json!({"v": 3})));
        assert!(slots.primary().is_file(), "primary must be rewritten from the backup");
        assert_eq!(load(&slots, SCHEMA_VERSION, None).unwrap().source, SlotSource::Primary);
    }

    #[test]
    fn tampered_payload_is_detected_by_crc() {
        let dir = tempfile::tempdir().unwrap();
        let slots = pair(dir.path());
        save(&slots, SCHEMA_VERSION, &json!({"v": 1})).unwrap();
        let text = std::fs::read_to_string(slots.primary()).unwrap().replace("\"v\":1", "\"v\":2");
        std::fs::write(slots.primary(), text).unwrap();
        let outcome = load(&slots, SCHEMA_VERSION, None).unwrap();
        // Backup still holds v=1, primary is rejected.
        assert_eq!(outcome.source, SlotSource::Backup);
        assert_eq!(outcome.payload, Some(json!({"v": 1})));
    }

    #[test]
    fn both_corrupt_returns_defaults_with_note() {
        let dir = tempfile::tempdir().unwrap();
        let slots = pair(dir.path());
        std::fs::write(slots.primary(), "garbage").unwrap();
        std::fs::write(slots.backup(), "{}").unwrap();
        let outcome = load(&slots, SCHEMA_VERSION, None).unwrap();
        assert_eq!(outcome.source, SlotSource::Defaults);
        assert!(outcome.payload.is_none());
        assert!(outcome.notes.contains(&StoreNote::BothCorrupt));
    }

    #[test]
    fn missing_files_are_defaults_without_noise() {
        let dir = tempfile::tempdir().unwrap();
        let outcome = load(&pair(dir.path()), SCHEMA_VERSION, None).unwrap();
        assert_eq!(outcome.source, SlotSource::Defaults);
        assert!(outcome.notes.is_empty());
    }

    #[test]
    fn newer_schema_is_refused_and_older_schema_runs_the_migration_hook() {
        let dir = tempfile::tempdir().unwrap();
        let slots = pair(dir.path());
        std::fs::write(slots.primary(), envelope_bytes(br#"{"old":true}"#, 9)).unwrap();
        let err = load(&slots, SCHEMA_VERSION, None).unwrap_err();
        assert_eq!(err.code(), STORE_SCHEMA_TOO_NEW);
        assert!(matches!(err, StoreError::SchemaTooNew { found: 9, supported: 1, .. }));

        std::fs::write(slots.primary(), envelope_bytes(br#"{"old":true}"#, 0)).unwrap();
        let hook = |from: u32, payload: &mut serde_json::Value| {
            assert_eq!(from, 0);
            payload["added"] = json!(1);
            Ok(())
        };
        let outcome = load(&slots, SCHEMA_VERSION, Some(&hook)).unwrap();
        assert_eq!(outcome.schema_version, SCHEMA_VERSION);
        assert_eq!(outcome.payload, Some(json!({"old": true, "added": 1})));
        assert!(outcome.notes.contains(&StoreNote::Migrated { from: 0, to: 1 }));

        let failing = |_: u32, _: &mut serde_json::Value| Err("boom".to_string());
        std::fs::write(slots.primary(), envelope_bytes(br#"{"old":true}"#, 0)).unwrap();
        std::fs::write(slots.backup(), envelope_bytes(br#"{"old":true}"#, 0)).unwrap();
        let err = load(&slots, SCHEMA_VERSION, Some(&failing)).unwrap_err();
        assert_eq!(err.code(), STORE_MIGRATION_FAILED);
    }

    #[test]
    fn seal_file_repairs_the_header_and_writes_the_backup_slot() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("car_primary.json");
        std::fs::write(
            &primary,
            r#"{"_header":{"magic":"BTDV","schema_version":1,"payload_len":0,"crc32":0},"payload":{"a":1}}"#,
        )
        .unwrap();
        let report = seal_file(&primary).unwrap();
        assert_eq!(report.payload_len, 7);
        assert_eq!(report.crc32, crc32fast::hash(b"{\"a\":1}"));

        let backup = dir.path().join("car_backup.json");
        assert_eq!(std::fs::read(&primary).unwrap(), std::fs::read(&backup).unwrap());
        let outcome = load(&SlotPair::from_paths(primary, backup), SCHEMA_VERSION, None).unwrap();
        assert_eq!(outcome.source, SlotSource::Primary);
        assert_eq!(outcome.payload, Some(json!({"a": 1})));
    }

    #[test]
    fn export_zip_writes_manifest_with_crc_and_import_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let file_a = src.join("a_primary.json");
        let file_b = src.join("a_backup.json");
        std::fs::write(&file_a, b"{\"x\":1}").unwrap();
        std::fs::write(&file_b, b"{\"x\":1}").unwrap();
        let zip_path = dir.path().join("export.zip");
        let manifest = export_zip(
            &zip_path,
            &[
                ExportEntry { name_in_zip: "params/a_primary.json".into(), source: file_a.clone() },
                ExportEntry { name_in_zip: "params/a_backup.json".into(), source: file_b.clone() },
            ],
            "2026-11-15T10:00:00Z",
            "0.1.0",
            3,
        )
        .unwrap();
        assert_eq!(manifest.files.len(), 2);
        assert_eq!(manifest.files[0].crc32, crc32fast::hash(b"{\"x\":1}"));
        assert_eq!(manifest.pset_version, 3);

        let dest = dir.path().join("imported");
        let read_back = import_zip(&zip_path, &dest).unwrap().unwrap();
        assert_eq!(read_back, manifest);
        assert_eq!(std::fs::read(dest.join("params/a_primary.json")).unwrap(), b"{\"x\":1}");
    }

    #[test]
    fn import_rejects_zip_slip_paths() {
        assert!(safe_entry_name("../evil.json").is_none());
        assert!(safe_entry_name("/abs.json").is_none());
        assert!(safe_entry_name("C:/x.json").is_none());
        assert!(safe_entry_name("a/../../b.json").is_none());
        assert_eq!(safe_entry_name("a\\b.json").as_deref(), Some("a/b.json"));
        assert_eq!(safe_entry_name("./a//b.json").as_deref(), Some("a/b.json"));
    }
}
