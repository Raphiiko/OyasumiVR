pub mod commands;

use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::Path,
    path::PathBuf,
    time::UNIX_EPOCH,
};

use chrono::{DateTime, SecondsFormat, Utc};
use log::warn;
use serde::{Deserialize, Serialize};

pub const CHECKPOINT_FORMAT_VERSION: u32 = 1;

const MAX_NAME_LENGTH: usize = 128;

/// How many restorable checkpoints pruning keeps per schema version vector and reason.
const KEPT_CHECKPOINTS: usize = 2;

/// Stored checkpoints with this reason mix usable and broken stores, so pruning keeps them all.
const UNPRUNED_REASON: &str = "store-recovery";

/// Checkpoint metadata, serialized camelCase for the frontend.
#[derive(Serialize, Deserialize, Clone, Debug, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointMetadata {
    pub format_version: u32,
    pub id: String,
    pub store_name: String,
    pub app_version: String,
    pub reason: String,
    pub created_at: String,
    pub created_at_millis: i64,
    pub sequence: u64,
    pub schema_versions: BTreeMap<String, u32>,
    pub content_checksum: String,
    pub content_size_bytes: u64,
    pub content_file: String,
    #[serde(default)]
    pub content_file_exists: bool,
}

#[derive(Serialize, Clone, Debug, PartialEq, Eq, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotData {
    pub contents: String,
    pub modified_at_millis: u64,
}

pub fn base_dir(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join("StoreProtector")
}

/// Resolve a store file name inside the app data dir.
pub fn store_file_path(app_data_dir: &Path, store_file_name: &str) -> Result<PathBuf, String> {
    validate_name(store_file_name, true)?;
    Ok(app_data_dir.join(store_file_name))
}

fn snapshot_path(base: &Path, store_name: &str) -> PathBuf {
    base.join(format!("{store_name}.dat"))
}

fn checkpoint_dir(base: &Path, store_name: &str) -> PathBuf {
    base.join("checkpoints").join(store_name)
}

fn checkpoint_content_dir(base: &Path, store_name: &str) -> PathBuf {
    checkpoint_dir(base, store_name).join("content")
}

fn quarantine_dir(base: &Path, store_name: &str) -> PathBuf {
    base.join("quarantine").join(store_name)
}

fn validate_name(name: &str, allow_dot: bool) -> Result<(), String> {
    let valid = !name.is_empty()
        && name.len() <= MAX_NAME_LENGTH
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || (allow_dot && c == '.'));
    if valid {
        Ok(())
    } else {
        Err(format!("Invalid name '{name}'"))
    }
}

fn validate_checkpoint_metadata(
    metadata: &CheckpointMetadata,
    store_name: &str,
    checkpoint_id: &str,
) -> Result<(), String> {
    if metadata.format_version != CHECKPOINT_FORMAT_VERSION {
        return Err(format!(
            "Checkpoint '{checkpoint_id}' uses unsupported metadata format {}",
            metadata.format_version
        ));
    }
    if metadata.store_name != store_name || metadata.id != checkpoint_id {
        return Err(format!(
            "Checkpoint '{checkpoint_id}' has mismatched metadata"
        ));
    }
    validate_name(&metadata.content_file, true)
        .map_err(|_| format!("Checkpoint '{checkpoint_id}' has an invalid content file"))
}

fn checksum(bytes: &[u8]) -> String {
    format!("{:x}", md5::compute(bytes))
}

fn is_store_object(bytes: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(bytes)
        .map(|value| value.is_object())
        .unwrap_or(false)
}

/// Write via a temp file, fsync, verify the written bytes, then rename over
/// the target, so a crash never leaves a half-written file under a final name.
fn write_file_atomic(path: &Path, contents: &[u8]) -> Result<(), String> {
    let dir = path
        .parent()
        .ok_or_else(|| format!("'{}' has no parent directory", path.display()))?;
    fs::create_dir_all(dir)
        .map_err(|e| format!("Failed to create directory '{}': {e}", dir.display()))?;
    let file_name = path
        .file_name()
        .ok_or_else(|| format!("'{}' has no file name", path.display()))?
        .to_string_lossy();
    let tmp_path = dir.join(format!("{file_name}.tmp-{}", uuid::Uuid::new_v4().simple()));
    let result = (|| -> Result<(), String> {
        fs::write(&tmp_path, contents)
            .map_err(|e| format!("Failed to write '{}': {e}", tmp_path.display()))?;
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&tmp_path)
            .map_err(|e| format!("Failed to open '{}': {e}", tmp_path.display()))?;
        file.sync_all()
            .map_err(|e| format!("Failed to flush '{}': {e}", tmp_path.display()))?;
        let written = fs::read(&tmp_path)
            .map_err(|e| format!("Failed to verify '{}': {e}", tmp_path.display()))?;
        if written != contents {
            return Err(format!(
                "Verified bytes of '{}' do not match the expected contents",
                tmp_path.display()
            ));
        }
        drop(file);
        rename_replacing(&tmp_path, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    result
}

#[cfg(windows)]
fn rename_replacing(from: &Path, to: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };
    let from_wide: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let to_wide: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    let moved = unsafe {
        MoveFileExW(
            from_wide.as_ptr(),
            to_wide.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if moved != 0 {
        Ok(())
    } else {
        Err(format!(
            "Failed to move '{}' into place: {}",
            from.display(),
            std::io::Error::last_os_error()
        ))
    }
}

#[cfg(not(windows))]
fn rename_replacing(from: &Path, to: &Path) -> Result<(), String> {
    fs::rename(from, to).map_err(|e| format!("Failed to move '{}' into place: {e}", from.display()))
}

/// Overwrite the rolling latest-known-good snapshot for a store.
pub fn save_snapshot(base: &Path, store_name: &str, contents: &str) -> Result<(), String> {
    validate_name(store_name, false)?;
    if !is_store_object(contents.as_bytes()) {
        return Err(format!(
            "Snapshot contents for store '{store_name}' are not a JSON object"
        ));
    }
    write_file_atomic(&snapshot_path(base, store_name), contents.as_bytes())
}

/// Read the rolling snapshot without touching the live store. None means no
/// viable snapshot exists.
pub fn read_snapshot(base: &Path, store_name: &str) -> Result<Option<SnapshotData>, String> {
    validate_name(store_name, false)?;
    let snapshot = snapshot_path(base, store_name);
    if !snapshot.is_file() {
        return Ok(None);
    }
    let metadata = fs::metadata(&snapshot)
        .map_err(|e| format!("Failed to read snapshot metadata for store '{store_name}': {e}"))?;
    let bytes = fs::read(&snapshot)
        .map_err(|e| format!("Failed to read snapshot of store '{store_name}': {e}"))?;
    if !is_store_object(&bytes) {
        return Err(format!(
            "Snapshot of store '{store_name}' is not a JSON object"
        ));
    }
    let contents = String::from_utf8(bytes)
        .map_err(|e| format!("Snapshot of store '{store_name}' is not valid UTF-8: {e}"))?;
    let modified_at_millis = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default();
    Ok(Some(SnapshotData {
        contents,
        modified_at_millis,
    }))
}

/// Replace a corrupt live store file with the rolling snapshot. False means no
/// viable snapshot; the live file is left untouched in that case.
pub fn restore_snapshot(base: &Path, store_name: &str, live_path: &Path) -> Result<bool, String> {
    validate_name(store_name, false)?;
    let snapshot = snapshot_path(base, store_name);
    if !snapshot.is_file() {
        return Ok(false);
    }
    let bytes = fs::read(&snapshot)
        .map_err(|e| format!("Failed to read snapshot of store '{store_name}': {e}"))?;
    if !is_store_object(&bytes) {
        return Ok(false);
    }
    write_file_atomic(live_path, &bytes)?;
    Ok(true)
}

/// Create an immutable checkpoint; content identical to the newest one returns that one.
pub fn create_checkpoint(
    base: &Path,
    store_name: &str,
    contents: &str,
    reason: &str,
    app_version: &str,
    schema_versions: BTreeMap<String, u32>,
) -> Result<CheckpointMetadata, String> {
    validate_name(store_name, false)?;
    if !is_store_object(contents.as_bytes()) {
        return Err(format!(
            "Checkpoint contents for store '{store_name}' are not a JSON object"
        ));
    }
    let checksum = checksum(contents.as_bytes());
    let existing = list_checkpoints(base, store_name)?;
    // an older match keeps its age, so returning it would rank this content below newer checkpoints
    if let Some(metadata) = existing.first().filter(|metadata| {
        metadata.content_checksum == checksum
            && read_checkpoint(base, store_name, &metadata.id).as_deref() == Ok(contents)
    }) {
        return Ok(metadata.clone());
    }
    let content_file = format!("{checksum}.dat");
    let content_path = checkpoint_content_dir(base, store_name).join(&content_file);
    write_file_atomic(&content_path, contents.as_bytes())?;
    // a clock that moved backward must not rank this checkpoint below older ones
    let created_at = existing
        .first()
        .and_then(|newest| DateTime::from_timestamp_millis(newest.created_at_millis))
        .map_or_else(Utc::now, |newest| newest.max(Utc::now()));
    let sequence = existing.iter().map(|m| m.sequence).max().unwrap_or(0) + 1;
    let id = format!(
        "{}-{}-{}",
        created_at.timestamp_millis(),
        sequence,
        uuid::Uuid::new_v4().simple()
    );
    let metadata = CheckpointMetadata {
        format_version: CHECKPOINT_FORMAT_VERSION,
        id: id.clone(),
        store_name: store_name.to_string(),
        app_version: app_version.to_string(),
        reason: reason.to_string(),
        created_at: created_at.to_rfc3339_opts(SecondsFormat::Millis, true),
        created_at_millis: created_at.timestamp_millis(),
        sequence,
        schema_versions,
        content_checksum: checksum,
        content_size_bytes: contents.len() as u64,
        content_file,
        content_file_exists: true,
    };
    let metadata_path = checkpoint_dir(base, store_name).join(format!("{id}.json"));
    let metadata_bytes = serde_json::to_vec_pretty(&metadata)
        .map_err(|e| format!("Failed to serialize checkpoint metadata: {e}"))?;
    write_file_atomic(&metadata_path, &metadata_bytes)?;
    Ok(metadata)
}

/// List a store's checkpoints, newest first, skipping unreadable entries.
pub fn list_checkpoints(base: &Path, store_name: &str) -> Result<Vec<CheckpointMetadata>, String> {
    validate_name(store_name, false)?;
    let mut checkpoints: Vec<CheckpointMetadata> = Vec::new();
    let entries = match fs::read_dir(checkpoint_dir(base, store_name)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(checkpoints),
        Err(error) => {
            return Err(format!(
                "Failed to list checkpoints for store '{store_name}': {error}"
            ));
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else { continue };
        let Ok(mut metadata) = serde_json::from_slice::<CheckpointMetadata>(&bytes) else {
            continue;
        };
        let Some(checkpoint_id) = path.file_stem().and_then(|value| value.to_str()) else {
            continue;
        };
        if validate_checkpoint_metadata(&metadata, store_name, checkpoint_id).is_err() {
            continue;
        }
        metadata.content_file_exists = checkpoint_content_dir(base, store_name)
            .join(&metadata.content_file)
            .is_file();
        checkpoints.push(metadata);
    }
    checkpoints.sort_by_key(|m| std::cmp::Reverse((m.created_at_millis, m.sequence)));
    Ok(checkpoints)
}

/// Read checkpoint contents, verifying the stored checksum first.
pub fn read_checkpoint(
    base: &Path,
    store_name: &str,
    checkpoint_id: &str,
) -> Result<String, String> {
    validate_name(store_name, false)?;
    validate_name(checkpoint_id, false)?;
    let metadata_path = checkpoint_dir(base, store_name).join(format!("{checkpoint_id}.json"));
    let bytes = fs::read(&metadata_path)
        .map_err(|_| format!("Checkpoint '{checkpoint_id}' was not found"))?;
    let metadata: CheckpointMetadata = serde_json::from_slice(&bytes)
        .map_err(|e| format!("Checkpoint '{checkpoint_id}' has unreadable metadata: {e}"))?;
    validate_checkpoint_metadata(&metadata, store_name, checkpoint_id)?;
    let content_path = checkpoint_content_dir(base, store_name).join(&metadata.content_file);
    let content = fs::read(&content_path)
        .map_err(|_| format!("Checkpoint '{checkpoint_id}' is missing its content"))?;
    if content.len() as u64 != metadata.content_size_bytes {
        return Err(format!(
            "Checkpoint '{checkpoint_id}' failed size verification"
        ));
    }
    if checksum(&content) != metadata.content_checksum {
        return Err(format!(
            "Checkpoint '{checkpoint_id}' failed checksum verification"
        ));
    }
    String::from_utf8(content)
        .map_err(|_| format!("Checkpoint '{checkpoint_id}' is not valid UTF-8"))
}

/// Delete superseded checkpoints and return how many. Every schema version vector keeps its newest
/// restorable checkpoints per reason, so a rollback to any schema still finds the newest match.
pub fn prune_checkpoints(base: &Path, store_name: &str) -> Result<u32, String> {
    let checkpoints = list_checkpoints(base, store_name)?;

    // group by schema and reason, newest first
    let mut groups: BTreeMap<_, Vec<&CheckpointMetadata>> = BTreeMap::new();
    for checkpoint in &checkpoints {
        groups
            .entry((&checkpoint.schema_versions, &checkpoint.reason))
            .or_default()
            .push(checkpoint);
    }

    // unreadable checkpoints do not count toward the ones to keep
    let mut superseded: Vec<&CheckpointMetadata> = Vec::new();
    for ((_, reason), group) in groups {
        if reason == UNPRUNED_REASON || group.len() <= KEPT_CHECKPOINTS {
            continue;
        }
        let mut restorable = 0;
        for checkpoint in group {
            if restorable == KEPT_CHECKPOINTS {
                superseded.push(checkpoint);
            } else if read_checkpoint(base, store_name, &checkpoint.id).is_ok() {
                restorable += 1;
            }
        }
    }
    if superseded.is_empty() {
        return Ok(0);
    }

    let superseded_ids: HashSet<&str> = superseded.iter().map(|m| m.id.as_str()).collect();
    let remaining = read_metadata_text(base, store_name, &superseded_ids)?;
    let mut pruned = 0;
    for checkpoint in superseded {
        let content_is_shared = remaining.contains(&checkpoint.content_file);
        match delete_checkpoint(base, store_name, checkpoint, content_is_shared) {
            Ok(()) => pruned += 1,
            Err(e) => warn!(
                "[StoreSafety] Failed to prune checkpoint '{}': {e}",
                checkpoint.id
            ),
        }
    }
    Ok(pruned)
}

/// The raw text of every metadata file except the given ones, including files with a format this
/// build cannot parse. Fails when any file cannot be read.
fn read_metadata_text(
    base: &Path,
    store_name: &str,
    except_ids: &HashSet<&str>,
) -> Result<String, String> {
    let read_text = || -> std::io::Result<String> {
        let mut text = String::new();
        for entry in fs::read_dir(checkpoint_dir(base, store_name))? {
            let path = entry?.path();
            let is_excepted = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .is_some_and(|stem| except_ids.contains(stem));
            if is_excepted || path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            text.push_str(&String::from_utf8_lossy(&fs::read(&path)?));
        }
        Ok(text)
    };
    read_text().map_err(|e| format!("Failed to read checkpoints of store '{store_name}': {e}"))
}

fn delete_checkpoint(
    base: &Path,
    store_name: &str,
    checkpoint: &CheckpointMetadata,
    keep_content: bool,
) -> std::io::Result<()> {
    // content goes first: its metadata lets the next prune finish an interrupted one
    if !keep_content {
        let content_path = checkpoint_content_dir(base, store_name).join(&checkpoint.content_file);
        match fs::remove_file(content_path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    fs::remove_file(checkpoint_dir(base, store_name).join(format!("{}.json", checkpoint.id)))
}

/// Move unusable live store bytes aside; None when there is no live file.
pub fn quarantine_store(
    base: &Path,
    store_name: &str,
    live_path: &Path,
) -> Result<Option<String>, String> {
    validate_name(store_name, false)?;
    if !live_path.is_file() {
        return Ok(None);
    }
    let dir = quarantine_dir(base, store_name);
    fs::create_dir_all(&dir).map_err(|e| format!("Failed to create quarantine directory: {e}"))?;
    let id = format!(
        "{}-{}",
        Utc::now().timestamp_millis(),
        uuid::Uuid::new_v4().simple()
    );
    let destination = dir.join(format!("{id}.dat"));
    fs::rename(live_path, &destination)
        .map_err(|e| format!("Failed to quarantine store '{store_name}': {e}"))?;
    Ok(Some(destination.to_string_lossy().into_owned()))
}

/// Crash-safely replace a physical store file with new contents.
pub fn replace_store(live_path: &Path, contents: &str) -> Result<(), String> {
    if !is_store_object(contents.as_bytes()) {
        return Err(format!(
            "Replacement contents for '{}' are not a JSON object",
            live_path.display()
        ));
    }
    write_file_atomic(live_path, contents.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn setup() -> (TempDir, TempDir) {
        (TempDir::new().unwrap(), TempDir::new().unwrap())
    }

    fn live_path(live_dir: &Path) -> PathBuf {
        live_dir.join("settings.dat")
    }

    fn dir_entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn checkpoint_metadata_is_stable() {
        let (base, _) = setup();
        let mut schema_versions = BTreeMap::new();
        schema_versions.insert("Z_STORE".to_string(), 8);
        schema_versions.insert("A_STORE".to_string(), 2);
        let contents = r#"{"AUTOMATION_CONFIGS":{"version":8}}"#;
        let metadata = create_checkpoint(
            base.path(),
            "settings",
            contents,
            "pre-migration",
            "26.8.0-beta.6",
            schema_versions.clone(),
        )
        .unwrap();
        assert_eq!(metadata.format_version, CHECKPOINT_FORMAT_VERSION);
        assert_eq!(metadata.store_name, "settings");
        assert_eq!(metadata.app_version, "26.8.0-beta.6");
        assert_eq!(metadata.reason, "pre-migration");
        assert_eq!(metadata.schema_versions, schema_versions);
        assert_eq!(
            metadata.content_checksum,
            "612547ae6afca607839b5fb6d9b7d07c"
        );
        assert_eq!(metadata.content_size_bytes, 36);
        assert_eq!(metadata.sequence, 1);
        assert_eq!(
            metadata.content_file,
            "612547ae6afca607839b5fb6d9b7d07c.dat"
        );
        assert!(metadata.content_file_exists);
        let created_at = chrono::DateTime::parse_from_rfc3339(&metadata.created_at).unwrap();
        assert_eq!(created_at.timestamp_millis(), metadata.created_at_millis);
        let raw = fs::read_to_string(
            checkpoint_dir(base.path(), "settings").join(format!("{}.json", metadata.id)),
        )
        .unwrap();
        let stored: CheckpointMetadata = serde_json::from_str(&raw).unwrap();
        assert_eq!(stored.id, metadata.id);
        assert_eq!(stored.content_checksum, metadata.content_checksum);
        assert_eq!(stored.schema_versions, metadata.schema_versions);
        assert!(stored.content_file_exists);
        let mut previous_key = 0;
        for key in [
            "formatVersion",
            "id",
            "storeName",
            "appVersion",
            "reason",
            "createdAt",
            "createdAtMillis",
            "sequence",
            "schemaVersions",
            "contentChecksum",
            "contentSizeBytes",
            "contentFile",
            "contentFileExists",
        ] {
            let key = format!("\"{key}\"");
            let position = raw.find(&key).unwrap_or_else(|| panic!("missing {key}"));
            assert!(position > previous_key, "unstable key order at {key}");
            previous_key = position;
        }
        assert!(raw.find("\"A_STORE\": 2").unwrap() < raw.find("\"Z_STORE\": 8").unwrap());
    }

    #[test]
    fn checkpoints_deduplicate_by_content_hash() {
        let (base, _) = setup();
        let contents = r#"{"SLEEP_MODE":true}"#;
        let first = create_checkpoint(
            base.path(),
            "settings",
            contents,
            "pre-migration",
            "1.0.0",
            BTreeMap::new(),
        )
        .unwrap();
        let second = create_checkpoint(
            base.path(),
            "settings",
            contents,
            "manual",
            "2.0.0",
            BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(first.id, second.id);
        assert_eq!(
            dir_entries(&checkpoint_dir(base.path(), "settings")),
            vec![format!("{}.json", first.id), "content".to_string()]
        );
        assert_eq!(
            dir_entries(&checkpoint_content_dir(base.path(), "settings")).len(),
            1
        );
    }

    #[test]
    fn checkpoint_deduplication_recreates_missing_content() {
        let (base, _) = setup();
        let contents = r#"{"SLEEP_MODE":true}"#;
        let first = create_checkpoint(
            base.path(),
            "settings",
            contents,
            "pre-migration",
            "1.0.0",
            BTreeMap::new(),
        )
        .unwrap();
        fs::remove_file(checkpoint_content_dir(base.path(), "settings").join(first.content_file))
            .unwrap();
        let replacement = create_checkpoint(
            base.path(),
            "settings",
            contents,
            "store-recovery",
            "1.0.0",
            BTreeMap::new(),
        )
        .unwrap();
        assert_ne!(replacement.id, first.id);
        assert_eq!(
            read_checkpoint(base.path(), "settings", &replacement.id).unwrap(),
            contents
        );
    }

    #[test]
    fn checkpoint_deduplication_replaces_corrupt_content() {
        let (base, _) = setup();
        let contents = r#"{"SLEEP_MODE":true}"#;
        let first = create_checkpoint(
            base.path(),
            "settings",
            contents,
            "pre-migration",
            "1.0.0",
            BTreeMap::new(),
        )
        .unwrap();
        fs::write(
            checkpoint_content_dir(base.path(), "settings").join(first.content_file),
            "corrupt",
        )
        .unwrap();
        let replacement = create_checkpoint(
            base.path(),
            "settings",
            contents,
            "store-recovery",
            "1.0.0",
            BTreeMap::new(),
        )
        .unwrap();
        assert_ne!(replacement.id, first.id);
        assert_eq!(
            read_checkpoint(base.path(), "settings", &replacement.id).unwrap(),
            contents
        );
    }

    fn checkpoint(base: &Path, contents: &str, reason: &str, version: u32) -> CheckpointMetadata {
        let schema_versions = BTreeMap::from([("CONFIG".to_string(), version)]);
        create_checkpoint(base, "settings", contents, reason, "1.0.0", schema_versions).unwrap()
    }

    fn listed_ids(base: &Path) -> Vec<String> {
        list_checkpoints(base, "settings")
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect()
    }

    #[test]
    fn content_saved_again_after_other_content_becomes_the_newest_checkpoint() {
        let (base, _) = setup();
        let first = checkpoint(base.path(), r#"{"v":"x"}"#, "schema-migration", 1);
        let other = checkpoint(base.path(), r#"{"v":"y"}"#, "schema-migration", 1);
        let again = checkpoint(base.path(), r#"{"v":"x"}"#, "schema-migration", 1);
        assert_eq!(
            listed_ids(base.path()),
            vec![again.id.clone(), other.id, first.id]
        );
        assert_eq!(
            read_checkpoint(base.path(), "settings", &again.id).unwrap(),
            r#"{"v":"x"}"#
        );
    }

    #[test]
    fn a_checkpoint_saved_after_the_clock_moved_backward_stays_the_newest() {
        let (base, _) = setup();
        for step in 0..2 {
            let contents = format!(r#"{{"step":{step}}}"#);
            let mut metadata = checkpoint(base.path(), &contents, "schema-migration", 1);
            metadata.created_at_millis += 3_600_000;
            let path =
                checkpoint_dir(base.path(), "settings").join(format!("{}.json", metadata.id));
            fs::write(path, serde_json::to_vec(&metadata).unwrap()).unwrap();
        }

        let latest = checkpoint(base.path(), r#"{"step":2}"#, "schema-migration", 1);

        assert_eq!(prune_checkpoints(base.path(), "settings").unwrap(), 1);
        assert_eq!(listed_ids(base.path()).first(), Some(&latest.id));
    }

    #[test]
    fn pruning_keeps_every_store_recovery_and_the_newest_two_of_other_reasons_per_schema() {
        let (base, _) = setup();
        let save = |step: u32, reason: &str, version: u32| {
            checkpoint(
                base.path(),
                &format!(r#"{{"step":{step}}}"#),
                reason,
                version,
            )
        };
        let old_schema = save(1, "normalization", 1);
        let recoveries: [_; 3] = std::array::from_fn(|i| save(20 + i as u32, "store-recovery", 2));
        let migration = save(3, "schema-migration", 2);
        let superseded: Vec<_> = (4..8).map(|step| save(step, "normalization", 2)).collect();
        let kept = [save(8, "normalization", 2), save(9, "normalization", 2)];
        // an earlier prune stopped between the content and the metadata
        let content_dir = checkpoint_content_dir(base.path(), "settings");
        fs::remove_file(content_dir.join(&superseded[0].content_file)).unwrap();

        assert_eq!(prune_checkpoints(base.path(), "settings").unwrap(), 4);

        let mut expected = vec![&kept[1], &kept[0], &migration];
        expected.extend(recoveries.iter().rev());
        expected.push(&old_schema);
        let expected_ids: Vec<_> = expected.iter().map(|m| m.id.clone()).collect();
        assert_eq!(listed_ids(base.path()), expected_ids);
        let mut expected_content: Vec<_> =
            expected.iter().map(|m| m.content_file.clone()).collect();
        expected_content.sort();
        assert_eq!(dir_entries(&content_dir), expected_content);
        assert_eq!(prune_checkpoints(base.path(), "settings").unwrap(), 0);
    }

    #[test]
    fn pruning_keeps_content_that_another_checkpoint_still_references() {
        let (base, _) = setup();
        let shared = checkpoint(base.path(), r#"{"v":"shared"}"#, "normalization", 1);
        let foreign = checkpoint(base.path(), r#"{"v":"foreign"}"#, "normalization", 1);
        for step in 0..2 {
            let contents = format!(r#"{{"step":{step}}}"#);
            checkpoint(base.path(), &contents, "normalization", 1);
        }
        let resaved = checkpoint(base.path(), r#"{"v":"shared"}"#, "store-recovery", 1);
        // metadata in a format this build cannot parse
        let newer_format = format!(
            r#"{{"formatVersion":2,"files":["{}"]}}"#,
            foreign.content_file
        );
        let dir = checkpoint_dir(base.path(), "settings");
        fs::write(dir.join("newer.json"), newer_format).unwrap();

        assert_eq!(prune_checkpoints(base.path(), "settings").unwrap(), 2);

        assert!(!listed_ids(base.path()).contains(&shared.id));
        assert_eq!(
            read_checkpoint(base.path(), "settings", &resaved.id).unwrap(),
            r#"{"v":"shared"}"#
        );
        assert!(checkpoint_content_dir(base.path(), "settings")
            .join(&foreign.content_file)
            .is_file());
    }

    #[test]
    fn pruning_does_not_count_checkpoints_that_cannot_be_restored() {
        let (base, _) = setup();
        let saved: Vec<_> = (0..5)
            .map(|step| {
                let contents = format!(r#"{{"step":{step}}}"#);
                checkpoint(base.path(), &contents, "normalization", 1)
            })
            .collect();
        let content_dir = checkpoint_content_dir(base.path(), "settings");
        fs::write(content_dir.join(&saved[4].content_file), "corrupt").unwrap();
        fs::remove_file(content_dir.join(&saved[3].content_file)).unwrap();

        assert_eq!(prune_checkpoints(base.path(), "settings").unwrap(), 1);

        for restorable in &saved[1..3] {
            assert!(read_checkpoint(base.path(), "settings", &restorable.id).is_ok());
        }
    }

    #[test]
    fn checkpoints_list_newest_first() {
        let (base, _) = setup();
        let oldest = create_checkpoint(
            base.path(),
            "settings",
            r#"{"step":1}"#,
            "r1",
            "1.0.0",
            BTreeMap::new(),
        )
        .unwrap();
        let middle = create_checkpoint(
            base.path(),
            "settings",
            r#"{"step":2}"#,
            "r2",
            "1.0.0",
            BTreeMap::new(),
        )
        .unwrap();
        let newest = create_checkpoint(
            base.path(),
            "settings",
            r#"{"step":3}"#,
            "r3",
            "1.0.0",
            BTreeMap::new(),
        )
        .unwrap();
        let list = list_checkpoints(base.path(), "settings").unwrap();
        assert_eq!(
            list.iter().map(|m| m.id.clone()).collect::<Vec<_>>(),
            vec![newest.id.clone(), middle.id.clone(), oldest.id.clone()]
        );
        assert!(newest.sequence > middle.sequence && middle.sequence > oldest.sequence);
        assert!(list.first().unwrap().content_file_exists);
        assert_eq!(
            serde_json::to_value(list.first().unwrap()).unwrap()["contentFileExists"],
            true
        );
    }

    #[test]
    fn snapshot_write_leaves_no_temp_files() {
        let (base, live_dir) = setup();
        save_snapshot(base.path(), "settings", r#"{"a":1}"#).unwrap();
        assert_eq!(dir_entries(base.path()), vec!["settings.dat".to_string()]);
        fs::write(live_path(live_dir.path()), r#"{"old":true}"#).unwrap();
        replace_store(&live_path(live_dir.path()), r#"{"b":2}"#).unwrap();
        assert_eq!(
            dir_entries(live_dir.path()),
            vec!["settings.dat".to_string()]
        );
        assert_eq!(
            fs::read_to_string(live_path(live_dir.path())).unwrap(),
            r#"{"b":2}"#
        );
    }

    #[test]
    fn snapshot_write_replaces_existing_snapshot() {
        let (base, _) = setup();
        save_snapshot(base.path(), "settings", r#"{"v":1}"#).unwrap();
        save_snapshot(base.path(), "settings", r#"{"v":2}"#).unwrap();
        assert_eq!(
            fs::read_to_string(snapshot_path(base.path(), "settings")).unwrap(),
            r#"{"v":2}"#
        );
    }

    #[test]
    fn snapshot_and_replacement_contents_must_be_json_objects() {
        let (base, live_dir) = setup();
        let live = live_path(live_dir.path());
        for contents in ["", "not json", r#"["array"]"#, "3"] {
            assert!(save_snapshot(base.path(), "settings", contents).is_err());
            assert!(replace_store(&live, contents).is_err());
        }
        assert!(!snapshot_path(base.path(), "settings").exists());
        assert!(!live.exists());
    }

    #[test]
    fn restore_snapshot_recovers_corrupt_live_store() {
        let (base, live_dir) = setup();
        let live = live_path(live_dir.path());
        for corrupt in ["", "{", r#"{"torn":"#] {
            fs::write(&live, corrupt).unwrap();
            save_snapshot(base.path(), "settings", r#"{"good":true}"#).unwrap();
            assert!(restore_snapshot(base.path(), "settings", &live).unwrap());
            assert_eq!(fs::read_to_string(&live).unwrap(), r#"{"good":true}"#);
        }
    }

    #[test]
    fn restore_snapshot_rejects_invalid_snapshot() {
        let (base, live_dir) = setup();
        let live = live_path(live_dir.path());
        fs::write(&live, r#"{"original":true}"#).unwrap();
        for snapshot_bytes in ["", "not json", r#"["array"]"#, r#"42"#] {
            fs::write(snapshot_path(base.path(), "settings"), snapshot_bytes).unwrap();
            assert!(!restore_snapshot(base.path(), "settings", &live).unwrap());
            assert_eq!(fs::read_to_string(&live).unwrap(), r#"{"original":true}"#);
        }
    }

    #[test]
    fn restore_snapshot_without_snapshot_returns_false() {
        let (base, live_dir) = setup();
        assert!(!restore_snapshot(base.path(), "settings", &live_path(live_dir.path())).unwrap());
    }

    #[test]
    fn read_snapshot_returns_contents_without_touching_live() {
        let (base, live_dir) = setup();
        let live = live_path(live_dir.path());
        fs::write(&live, r#"{"original":true}"#).unwrap();
        save_snapshot(base.path(), "settings", r#"{"good":true}"#).unwrap();
        assert_eq!(
            read_snapshot(base.path(), "settings")
                .unwrap()
                .unwrap()
                .contents,
            r#"{"good":true}"#
        );
        assert_eq!(fs::read_to_string(&live).unwrap(), r#"{"original":true}"#);
    }

    #[test]
    fn read_snapshot_returns_none_for_missing_snapshot_and_rejects_invalid_snapshot() {
        let (base, _) = setup();
        assert_eq!(read_snapshot(base.path(), "settings").unwrap(), None);
        for snapshot_bytes in ["", "not json", r#"["array"]"#, r#"42"#] {
            fs::write(snapshot_path(base.path(), "settings"), snapshot_bytes).unwrap();
            assert!(read_snapshot(base.path(), "settings").is_err());
        }
        assert!(read_snapshot(base.path(), "../evil").is_err());
    }

    #[test]
    fn read_checkpoint_detects_corruption() {
        let (base, _) = setup();
        let contents = r#"{"data":1}"#;
        let metadata = create_checkpoint(
            base.path(),
            "settings",
            contents,
            "pre-migration",
            "1.0.0",
            BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(
            read_checkpoint(base.path(), "settings", &metadata.id).unwrap(),
            contents
        );
        let content_path =
            checkpoint_content_dir(base.path(), "settings").join(&metadata.content_file);
        fs::write(&content_path, r#"{"data":2}"#).unwrap();
        assert!(read_checkpoint(base.path(), "settings", &metadata.id)
            .unwrap_err()
            .contains("checksum"));
        fs::write(&content_path, r#"{"data":"too long"}"#).unwrap();
        assert!(read_checkpoint(base.path(), "settings", &metadata.id)
            .unwrap_err()
            .contains("size"));
        fs::remove_file(&content_path).unwrap();
        assert!(read_checkpoint(base.path(), "settings", &metadata.id)
            .unwrap_err()
            .contains("missing"));
        let list = list_checkpoints(base.path(), "settings").unwrap();
        assert_eq!(list.len(), 1);
        assert!(!list[0].content_file_exists);
    }

    #[test]
    fn checkpoint_metadata_must_match_its_file_name() {
        let (base, _) = setup();
        let metadata = create_checkpoint(
            base.path(),
            "settings",
            r#"{"data":1}"#,
            "pre-migration",
            "1.0.0",
            BTreeMap::new(),
        )
        .unwrap();
        let metadata_path =
            checkpoint_dir(base.path(), "settings").join(format!("{}.json", metadata.id));
        let mut stored: CheckpointMetadata =
            serde_json::from_str(&fs::read_to_string(&metadata_path).unwrap()).unwrap();
        stored.id = "different".to_string();
        fs::write(&metadata_path, serde_json::to_vec(&stored).unwrap()).unwrap();
        assert!(list_checkpoints(base.path(), "settings")
            .unwrap()
            .is_empty());
        assert!(read_checkpoint(base.path(), "settings", &metadata.id)
            .unwrap_err()
            .contains("mismatched"));
    }

    #[test]
    fn quarantine_store_preserves_bytes() {
        let (base, live_dir) = setup();
        let live = live_path(live_dir.path());
        assert_eq!(
            quarantine_store(base.path(), "settings", &live).unwrap(),
            None
        );
        fs::write(&live, r#"{"broken":"bytes"}"#).unwrap();
        let quarantined = quarantine_store(base.path(), "settings", &live)
            .unwrap()
            .expect("live file should be quarantined");
        assert!(!live.exists());
        assert_eq!(
            fs::read_to_string(&quarantined).unwrap(),
            r#"{"broken":"bytes"}"#
        );
        assert!(quarantined.contains("quarantine"));
        assert_eq!(
            quarantine_store(base.path(), "settings", &live).unwrap(),
            None
        );
    }

    #[test]
    fn names_are_validated() {
        let (base, live_dir) = setup();
        for name in ["", "..", "../evil", "a/b", "a\\b", ".hidden", "sp ace"] {
            assert!(
                validate_name(name, false).is_err(),
                "{name} should be rejected"
            );
        }
        assert!(save_snapshot(base.path(), "../evil", "{}").is_err());
        assert!(create_checkpoint(base.path(), "a/b", "{}", "r", "1", BTreeMap::new()).is_err());
        assert!(restore_snapshot(base.path(), "..", &live_path(live_dir.path())).is_err());
        assert!(validate_name("settings", false).is_ok());
        assert!(validate_name("event_log-1", false).is_ok());
        assert!(validate_name("settings.dat", true).is_ok());
        assert!(validate_name("..", true).is_err());
    }

    #[test]
    fn checkpoint_contents_must_be_a_json_object() {
        let (base, _) = setup();
        for contents in ["", "not json", r#"[1,2]"#, r#"3"#] {
            assert!(create_checkpoint(
                base.path(),
                "settings",
                contents,
                "pre-migration",
                "1.0.0",
                BTreeMap::new()
            )
            .is_err());
        }
    }
}
