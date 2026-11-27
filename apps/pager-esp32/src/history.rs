//! Bounded event metadata and JPEG history stored on the mounted SD card.

use pager_ui::HistoryEntry;
use serde_json::{json, Value};
use std::{
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
};

const HISTORY_DIR: &str = "/sdcard/history";
const EVENTS_FILE: &str = "/sdcard/history/events.json";
const SNAPSHOT_DIR: &str = "/sdcard/history/snapshots";
const MAX_ENTRIES: usize = 1_000;
const MAX_HISTORY_METADATA_BYTES: u64 = pager_dahua::MAX_HISTORY_METADATA_BYTES;

pub struct EventHistory {
    entries: Vec<HistoryEntry>,
    next_id: u64,
    budget_bytes: u64,
    limit_bytes: u64,
    other_used_bytes: u64,
    pending_snapshot_bytes: u64,
}

pub struct SnapshotWritePlan {
    id: u64,
    file_name: String,
    target: PathBuf,
    temporary: PathBuf,
    old_file: Option<String>,
    reserved_bytes: u64,
}

impl SnapshotWritePlan {
    pub fn file_name(&self) -> &str {
        &self.file_name
    }
}

impl EventHistory {
    pub fn load(storage: &crate::storage::Storage) -> Result<Self, String> {
        fs::create_dir_all(SNAPSHOT_DIR)
            .map_err(|_| "could not create SD history directories".to_owned())?;
        recover_metadata()?;
        remove_temporary_snapshots()?;

        let mut entries = read_entries()?;
        let available_snapshots = snapshot_file_names()?;
        let (mut metadata_changed, orphaned_snapshots) =
            pager_ui::reconcile_history_snapshots(&mut entries, &available_snapshots);
        for file_name in orphaned_snapshots {
            fs::remove_file(Path::new(SNAPSHOT_DIR).join(file_name))
                .map_err(|_| "could not remove an unreferenced SD history snapshot".to_owned())?;
        }
        let original_len = entries.len();
        while entries.len() > MAX_ENTRIES {
            remove_oldest_entry(&mut entries)?;
        }
        metadata_changed |= original_len != entries.len();
        let next_id = entries
            .iter()
            .map(|entry| entry.id)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        // Recovery can delete temp files and orphaned JPEGs. Re-read free
        // space after cleanup so those bytes do not remain charged as usage.
        let (total_bytes, free_bytes) = storage.filesystem_capacity()?;
        if total_bytes == 0 || free_bytes > total_bytes {
            return Err("SD card reports invalid filesystem capacity".to_owned());
        }
        let history_used_bytes = storage_usage_bytes()?;
        let (limit_bytes, other_used_bytes) =
            pager_dahua::history_storage_budget(total_bytes, free_bytes, history_used_bytes)
                .ok_or_else(|| "SD card reports invalid filesystem capacity".to_owned())?;
        let mut history = Self {
            entries,
            next_id,
            budget_bytes: total_bytes,
            limit_bytes,
            other_used_bytes,
            pending_snapshot_bytes: 0,
        };
        if metadata_changed {
            history.save()?;
        }
        history.make_room(0, None)?;
        log::info!(
            "[STORAGE] history loaded records={} card={:.2} MiB free={:.2} MiB history-limit={:.2} MiB",
            history.entries.len(),
            total_bytes as f64 / 1_048_576.0,
            free_bytes as f64 / 1_048_576.0,
            history.limit_bytes as f64 / 1_048_576.0
        );
        Ok(history)
    }

    pub fn entries(&self) -> &[HistoryEntry] {
        &self.entries
    }

    /// Refresh the non-history portion of the card budget after config or other SD writes.
    pub fn refresh_capacity(&mut self, storage: &crate::storage::Storage) -> Result<(), String> {
        let (total_bytes, free_bytes) = storage.filesystem_capacity()?;
        if total_bytes == 0 || free_bytes > total_bytes {
            return Err("SD card reports invalid filesystem capacity".to_owned());
        }
        let history_used_bytes = storage_usage_bytes()?;
        let (limit_bytes, other_used_bytes) =
            pager_dahua::history_storage_budget(total_bytes, free_bytes, history_used_bytes)
                .ok_or_else(|| "SD card reports invalid filesystem capacity".to_owned())?;
        self.budget_bytes = total_bytes;
        self.limit_bytes = limit_bytes;
        self.other_used_bytes = other_used_bytes;
        log::info!(
            "[STORAGE] refreshed SD capacity used={:.2} MiB free={:.2} MiB history-limit={:.2} MiB",
            (total_bytes - free_bytes) as f64 / 1_048_576.0,
            free_bytes as f64 / 1_048_576.0,
            self.limit_bytes as f64 / 1_048_576.0
        );
        Ok(())
    }

    pub fn entry_ids(&self) -> Vec<u64> {
        self.entries.iter().map(|entry| entry.id).collect()
    }

    pub fn record(
        &mut self,
        timestamp: String,
        camera_name: String,
        description: String,
    ) -> Result<u64, String> {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        self.entries.push(HistoryEntry {
            id,
            camera_name,
            timestamp,
            description,
            snapshot_file: None,
        });
        while self.entries.len() > MAX_ENTRIES {
            remove_oldest_entry(&mut self.entries)?;
        }
        if !self.make_room(0, None)? {
            self.entries.retain(|entry| entry.id != id);
            self.save()?;
            return Err("history reached 90% of SD capacity".to_owned());
        }
        self.save()?;
        log::info!(
            "[STORAGE] history metadata saved; records={}",
            self.entries.len()
        );
        Ok(id)
    }

    pub fn prepare_snapshot_write(
        &mut self,
        id: u64,
        timestamp_ms: u64,
        jpeg_len: usize,
    ) -> Result<SnapshotWritePlan, String> {
        let index = self
            .entries
            .iter()
            .position(|entry| entry.id == id)
            .ok_or_else(|| "history entry expired before its snapshot arrived".to_owned())?;
        let old_file = self.entries[index].snapshot_file.clone();
        let mut file_timestamp = timestamp_ms;
        let (file_name, target, temporary) = loop {
            let file_name = format!("{file_timestamp}.jpg");
            let target = Path::new(SNAPSHOT_DIR).join(&file_name);
            let temporary = Path::new(SNAPSHOT_DIR).join(format!("{file_timestamp}.jpg.tmp"));
            if !target.exists() && !temporary.exists() {
                break (file_name, target, temporary);
            }
            file_timestamp = file_timestamp.saturating_add(1);
        };

        // Reserve the JPEG plus room for the filename in metadata so multiple
        // pending writes cannot exceed the configured history budget.
        let reserved_bytes = (jpeg_len as u64).saturating_add(128);
        if !self.make_room(reserved_bytes, Some(id))? {
            return Err("history reached 90% of SD capacity".to_owned());
        }
        self.pending_snapshot_bytes = self.pending_snapshot_bytes.saturating_add(reserved_bytes);
        Ok(SnapshotWritePlan {
            id,
            file_name,
            target,
            temporary,
            old_file,
            reserved_bytes,
        })
    }

    pub fn write_snapshot_file(plan: &SnapshotWritePlan, jpeg: &[u8]) -> Result<(), String> {
        if !jpeg.starts_with(&[0xff, 0xd8, 0xff]) || !jpeg.ends_with(&[0xff, 0xd9]) {
            return Err("snapshot is not a complete JPEG".to_owned());
        }
        let write_result = (|| {
            let mut file = File::create(&plan.temporary)
                .map_err(|_| "could not create temporary snapshot file".to_owned())?;
            file.write_all(jpeg)
                .map_err(|_| "snapshot write failed".to_owned())?;
            file.sync_all()
                .map_err(|_| "snapshot flush failed".to_owned())?;
            fs::rename(&plan.temporary, &plan.target)
                .map_err(|_| "snapshot could not be finalized".to_owned())?;
            Ok(())
        })();
        if write_result.is_err() {
            let _ = fs::remove_file(&plan.temporary);
            let _ = fs::remove_file(&plan.target);
        }
        write_result
    }

    pub fn finish_snapshot_write(
        &mut self,
        plan: SnapshotWritePlan,
        write_result: Result<(), String>,
    ) -> Result<String, String> {
        self.pending_snapshot_bytes = self
            .pending_snapshot_bytes
            .saturating_sub(plan.reserved_bytes);
        write_result?;

        let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == plan.id) else {
            let _ = fs::remove_file(&plan.target);
            return Err("history entry expired before its snapshot was attached".to_owned());
        };
        let old_file = entry.snapshot_file.replace(plan.file_name.clone());
        if let Err(error) = self.save() {
            if let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == plan.id) {
                entry.snapshot_file = old_file.clone();
            }
            let _ = self.save();
            let _ = fs::remove_file(&plan.target);
            return Err(error);
        }
        if let Some(old_file) = old_file.or(plan.old_file) {
            if old_file != plan.file_name {
                if let Ok(path) = Self::snapshot_path(&old_file) {
                    let _ = fs::remove_file(path);
                }
            }
        }
        log::info!(
            "[STORAGE] history snapshot saved size={} bytes; history used={:.2}/{:.2} MiB",
            file_size(&plan.target)?,
            self.usage_bytes()? as f64 / 1_048_576.0,
            self.budget_bytes as f64 / 1_048_576.0
        );
        Ok(plan.file_name)
    }

    pub fn snapshot_path(file_name: &str) -> Result<PathBuf, String> {
        if Path::new(file_name)
            .file_name()
            .and_then(|name| name.to_str())
            != Some(file_name)
            || !file_name.ends_with(".jpg")
        {
            return Err("invalid snapshot filename in history metadata".to_owned());
        }
        Ok(Path::new(SNAPSHOT_DIR).join(file_name))
    }

    fn make_room(&mut self, additional: u64, protected_id: Option<u64>) -> Result<bool, String> {
        loop {
            let metadata_size = serialized_entries(&self.entries)?.len() as u64;
            let current_metadata_size = file_size(Path::new(EVENTS_FILE))?;
            let projected = self
                .other_used_bytes
                .saturating_add(self.usage_bytes()?.saturating_sub(current_metadata_size))
                .saturating_add(metadata_size)
                .saturating_add(self.pending_snapshot_bytes)
                .saturating_add(additional);
            if projected <= self.limit_bytes {
                return Ok(true);
            }
            let Some(index) = self
                .entries
                .iter()
                .position(|entry| entry.snapshot_file.is_some() && Some(entry.id) != protected_id)
            else {
                return Ok(false);
            };
            remove_entry_at(&mut self.entries, index)?;
            self.save()?;
        }
    }

    fn usage_bytes(&self) -> Result<u64, String> {
        storage_usage_bytes()
    }

    fn save(&self) -> Result<(), String> {
        fs::create_dir_all(HISTORY_DIR)
            .map_err(|_| "could not create SD history directory".to_owned())?;
        let bytes = serialized_entries(&self.entries)?;
        let current = Path::new(EVENTS_FILE);
        let temporary = Path::new("/sdcard/history/events.tmp");
        let backup = Path::new("/sdcard/history/events.bak");
        let mut file = File::create(temporary)
            .map_err(|_| "could not create temporary history metadata".to_owned())?;
        file.write_all(&bytes)
            .map_err(|_| "history metadata write failed".to_owned())?;
        file.sync_all()
            .map_err(|_| "history metadata flush failed".to_owned())?;
        if current.exists() {
            let _ = fs::remove_file(backup);
            fs::rename(current, backup)
                .map_err(|_| "could not preserve previous history metadata".to_owned())?;
        }
        if fs::rename(temporary, current).is_err() {
            if backup.exists() {
                let _ = fs::rename(backup, current);
            }
            return Err("history metadata could not be finalized".to_owned());
        }
        let _ = fs::remove_file(backup);
        Ok(())
    }
}

fn serialized_entries(entries: &[HistoryEntry]) -> Result<Vec<u8>, String> {
    let values: Vec<Value> = entries
        .iter()
        .map(|entry| {
            json!({
                "id": entry.id,
                "timestamp": entry.timestamp,
                "camera_name": entry.camera_name,
                "description": entry.description,
                "snapshot_file": entry.snapshot_file,
            })
        })
        .collect();
    serde_json::to_vec_pretty(&values)
        .map_err(|_| "history metadata serialization failed".to_owned())
}

fn read_entries() -> Result<Vec<HistoryEntry>, String> {
    let file = match File::open(EVENTS_FILE) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err("history metadata could not be read".to_owned()),
    };
    let bytes =
        pager_dahua::read_limited_bytes(file, MAX_HISTORY_METADATA_BYTES).map_err(|error| {
            match error {
                pager_dahua::BoundedReadError::Read => "history metadata read failed".to_owned(),
                pager_dahua::BoundedReadError::TooLarge => {
                    "history metadata exceeds the device limit".to_owned()
                }
                pager_dahua::BoundedReadError::InsufficientMemory => {
                    "insufficient free memory for history metadata".to_owned()
                }
            }
        })?;
    let values: Vec<Value> = serde_json::from_slice(&bytes)
        .map_err(|_| "history metadata is invalid JSON".to_owned())?;
    values
        .into_iter()
        .map(|value| {
            Ok(HistoryEntry {
                id: value
                    .get("id")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| "history record has no valid id".to_owned())?,
                timestamp: required_string(&value, "timestamp")?,
                camera_name: required_string(&value, "camera_name")?,
                description: required_string(&value, "description")?,
                snapshot_file: value
                    .get("snapshot_file")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            })
        })
        .collect()
}

fn required_string(value: &Value, key: &str) -> Result<String, String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("history record has invalid {key}"))
}

fn recover_metadata() -> Result<(), String> {
    let current = Path::new(EVENTS_FILE);
    let temporary = Path::new("/sdcard/history/events.tmp");
    let backup = Path::new("/sdcard/history/events.bak");
    if !current.exists() && backup.exists() {
        fs::rename(backup, current)
            .map_err(|_| "could not recover previous history metadata".to_owned())?;
    } else if current.exists() {
        let _ = fs::remove_file(backup);
    }
    let _ = fs::remove_file(temporary);
    Ok(())
}

fn remove_temporary_snapshots() -> Result<(), String> {
    let files = fs::read_dir(SNAPSHOT_DIR)
        .map_err(|_| "could not read SD snapshot directory".to_owned())?;
    for file in files {
        let file = file.map_err(|_| "could not read SD snapshot entry".to_owned())?;
        if file
            .path()
            .extension()
            .is_some_and(|extension| extension == "tmp")
        {
            fs::remove_file(file.path())
                .map_err(|_| "could not remove an incomplete snapshot".to_owned())?;
        }
    }
    Ok(())
}

fn snapshot_file_names() -> Result<Vec<String>, String> {
    let files = fs::read_dir(SNAPSHOT_DIR)
        .map_err(|_| "could not read SD snapshot directory".to_owned())?;
    let mut names = Vec::new();
    for file in files {
        let file = file.map_err(|_| "could not read SD snapshot entry".to_owned())?;
        if !file
            .file_type()
            .map_err(|_| "could not inspect SD snapshot entry".to_owned())?
            .is_file()
            || file
                .path()
                .extension()
                .is_none_or(|extension| extension != "jpg")
        {
            continue;
        }
        if let Some(name) = file.file_name().to_str() {
            names.push(name.to_owned());
        }
    }
    Ok(names)
}

fn remove_oldest_entry(entries: &mut Vec<HistoryEntry>) -> Result<(), String> {
    if entries.is_empty() {
        return Ok(());
    }
    remove_entry_at(entries, 0)
}

fn remove_entry_at(entries: &mut Vec<HistoryEntry>, index: usize) -> Result<(), String> {
    let entry = entries.remove(index);
    if let Some(file_name) = entry.snapshot_file {
        let path = EventHistory::snapshot_path(&file_name)?;
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err("could not prune old SD history snapshot".to_owned()),
        }
    }
    Ok(())
}

fn file_size(path: &Path) -> Result<u64, String> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(metadata.len()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(_) => Err("could not inspect SD history metadata".to_owned()),
    }
}

fn storage_usage_bytes() -> Result<u64, String> {
    let mut bytes = file_size(Path::new(EVENTS_FILE))?;
    let files =
        fs::read_dir(SNAPSHOT_DIR).map_err(|_| "could not read SD history directory".to_owned())?;
    for item in files {
        let item = item.map_err(|_| "could not read SD history entry".to_owned())?;
        if item.file_type().map(|kind| kind.is_file()).unwrap_or(false) {
            bytes = bytes.saturating_add(
                item.metadata()
                    .map_err(|_| "could not inspect SD history file".to_owned())?
                    .len(),
            );
        }
    }
    Ok(bytes)
}
