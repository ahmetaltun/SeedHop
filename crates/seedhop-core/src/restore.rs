use crate::{CoreError, Engine, Result, TorrentRecord, adapter, layout_journal, storage, v2};
use serde_json::Value;
use std::{collections::HashSet, io::Read, path::Path};

#[derive(Clone)]
pub(crate) struct SavedTransfer {
    pub number: usize,
    pub id: String,
    pub error: Option<String>,
    pub saved: Value,
}

impl SavedTransfer {
    pub(crate) fn record(&self) -> TorrentRecord {
        let destination = self.saved["output_folder"].as_str().unwrap_or_default();
        let name = self.saved["name"]
            .as_str()
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                Path::new(destination)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| self.id.clone());
        let error_kind = self
            .error
            .as_deref()
            .map(|message| {
                let lower = message.to_ascii_lowercase();
                if lower.contains("approve")
                    || lower.contains("permission")
                    || lower.contains("access")
                    || lower.contains("grant")
                {
                    "storage_permission"
                } else if lower.contains("unavailable") || lower.contains("reconnect") {
                    "storage_missing"
                } else {
                    "storage"
                }
            })
            .unwrap_or("storage");
        TorrentRecord {
            id: self.id.clone(),
            name,
            destination: destination.to_owned(),
            state: "error".into(),
            error: self.error.clone(),
            error_kind: Some(error_kind.into()),
            paused_intent: self.saved["is_paused"].as_bool().unwrap_or(true),
            ..Default::default()
        }
    }
}

pub(crate) fn load(dir: &Path, unavailable: &[String]) -> Result<Vec<SavedTransfer>> {
    let mut unavailable_paths = HashSet::new();
    for entry in unavailable {
        unavailable_paths.insert(entry.clone());
        if let Ok(canonical) = std::fs::canonicalize(entry) {
            unavailable_paths.insert(canonical.to_string_lossy().into_owned());
        }
    }
    let file = match std::fs::File::open(dir.join("session.json")) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(storage::io_error(error)),
    };
    let value: Value =
        serde_json::from_reader(file).map_err(|e| CoreError::CorruptState(e.to_string()))?;
    let rows = value["torrents"]
        .as_object()
        .ok_or_else(|| CoreError::CorruptState("Invalid session database".into()))?;
    let mut entries = Vec::with_capacity(rows.len());
    let mut seen = HashSet::new();
    for (number, saved) in rows {
        let number = number
            .parse()
            .map_err(|_| CoreError::CorruptState("Invalid saved transfer number".into()))?;
        let hash = saved["info_hash"].as_str().unwrap_or("");
        let id = saved["info_hash_v2"].as_str().unwrap_or(hash);
        if hash.len() != 40
            || !hash.bytes().all(|c| c.is_ascii_hexdigit())
            || !matches!(id.len(), 40 | 64)
            || !id.bytes().all(|c| c.is_ascii_hexdigit())
            || !seen.insert(id)
        {
            return Err(CoreError::CorruptState(
                "Invalid or duplicate saved identity".into(),
            ));
        }
        if saved["info_hash_v2"].is_string() {
            let version = match saved.get("file_name_mapping_version") {
                None => 0,
                Some(value) => value.as_u64().ok_or_else(|| {
                    CoreError::CorruptState("Invalid filename mapping version".into())
                })?,
            };
            match version {
                0 => {}
                1 => {
                    let names = saved["file_names"].as_object().ok_or_else(|| {
                        CoreError::CorruptState("Saved filename map is missing".into())
                    })?;
                    if names.is_empty() {
                        return Err(CoreError::CorruptState(
                            "Saved filename map is incomplete".into(),
                        ));
                    }
                }
                _ => {
                    return Err(CoreError::CorruptState(
                        "Saved filename mapping version is unsupported".into(),
                    ));
                }
            }
        }
        let folder = saved["output_folder"].as_str().unwrap_or_default();
        let is_unavailable = unavailable_paths.contains(folder)
            || std::fs::canonicalize(folder).ok().is_some_and(|canonical| {
                unavailable_paths.contains(canonical.to_string_lossy().as_ref())
            });
        entries.push(SavedTransfer {
            number,
            id: id.to_owned(),
            saved: saved.clone(),
            error: is_unavailable
                .then(|| "Approve the saved destination in Settings and retry.".into()),
        });
    }
    entries.sort_by_key(|e| e.number);
    Ok(entries)
}

impl Engine {
    pub(crate) fn unavailable_ids(&self) -> Vec<String> {
        self.unavailable
            .lock()
            .unwrap()
            .values()
            .map(|e| e.id.clone())
            .collect()
    }

    pub(crate) fn unavailable_transfer(&self, id: &str) -> Option<SavedTransfer> {
        self.unavailable
            .lock()
            .unwrap()
            .values()
            .find(|e| e.id == id)
            .cloned()
    }

    pub(crate) async fn restore_entry(&self, entry: &SavedTransfer) -> Result<()> {
        let state = self.state.require_library()?;
        let saved = &entry.saved;
        if self
            .storage_recovery
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|r| r.torrent_id == entry.id)
        {
            layout_journal::ensure_active_root(state)?;
        }
        let folder = saved["output_folder"]
            .as_str()
            .ok_or_else(|| CoreError::CorruptState("Missing destination".into()))?;
        if !Path::new(folder).is_dir() {
            return Err(CoreError::Storage(format!(
                "The saved destination is unavailable: {folder}. Reconnect the drive and retry."
            )));
        }
        let hash = saved["info_hash"].as_str().unwrap_or_default();
        let name = format!("{hash}.torrent");
        let file = crate::storage_receipt::open_relative(&state.join("session"), &name)?
            .ok_or_else(|| {
                CoreError::Storage(format!(
                    "Restore the matching metadata file {name} and retry."
                ))
            })?;
        let mut bytes = Vec::new();
        file.take(32 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map_err(storage::io_error)?;
        let preview = adapter::preview(bytes)?;
        if preview.id != entry.id {
            return Err(CoreError::CorruptState(format!(
                "Saved identity differs from {name}. Restore the matching metadata and retry."
            )));
        }
        let mut paths: Vec<_> = preview.files.iter().map(|f| f.name.clone()).collect();
        if saved["info_hash_v2"].is_string() {
            let version = match saved.get("file_name_mapping_version") {
                None => 0,
                Some(value) => value.as_u64().ok_or_else(|| {
                    CoreError::CorruptState("Invalid filename mapping version".into())
                })?,
            };
            match version {
                0 => {
                    paths = v2::Metainfo::legacy_storage_paths(&preview.torrent_bytes)
                        .map_err(|e| CoreError::CorruptState(e.to_string()))?
                        .ok_or_else(|| {
                            CoreError::CorruptState("Saved v2 layout is missing".into())
                        })?
                        .into_iter()
                        .map(|parts| parts.join("/"))
                        .collect()
                }
                1 => {
                    let names = saved["file_names"].as_object().ok_or_else(|| {
                        CoreError::CorruptState("Saved filename map is missing".into())
                    })?;
                    if names.len() != paths.len()
                        || !(0..paths.len()).all(|i| names.contains_key(&i.to_string()))
                    {
                        return Err(CoreError::CorruptState(
                            "Saved filename map is incomplete".into(),
                        ));
                    }
                }
                _ => {
                    return Err(CoreError::CorruptState(
                        "Saved filename mapping version is unsupported".into(),
                    ));
                }
            }
        }
        if let Some(names) = saved["file_names"].as_object() {
            for (index, name) in names {
                let index: usize = index
                    .parse()
                    .map_err(|_| CoreError::CorruptState("Invalid renamed file index".into()))?;
                let path = paths
                    .get_mut(index)
                    .ok_or_else(|| CoreError::CorruptState("Invalid renamed file index".into()))?;
                *path = name
                    .as_str()
                    .ok_or_else(|| CoreError::CorruptState("Invalid renamed file path".into()))?
                    .into();
            }
        }

        storage::validate_destination(Path::new(folder), &paths)?;
        let queued = self.queue.lock().unwrap().max_active > 0
            || self.scheduling.lock().unwrap().config.enabled;
        self.session
            .restore_saved(entry.number, preview.torrent_bytes.into(), queued)
            .await
            .map_err(adapter::engine_error)?;
        if let Ok(handle) = self.handle(&entry.id) {
            let opened = handle.opened_file_identities();
            let _ = crate::storage_receipt::OwnershipStore::record_opened_files(
                state, &entry.id, &opened, true,
            );
        }
        Ok(())
    }
}
