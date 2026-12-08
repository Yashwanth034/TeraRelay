use serde::Serialize;
use std::collections::HashSet;
use std::path::Path;
use std::time::SystemTime;
use tauri::{AppHandle, Manager};

fn normalize_message_id(message_id: &str) -> Result<String, String> {
    let text = message_id.trim();
    if text.is_empty() || text.len() > 32 || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("Invalid video message ID".to_string());
    }
    let id: i64 = text
        .parse()
        .map_err(|_| "Invalid video message ID".to_string())?;
    if id <= 0 {
        return Err("Invalid video message ID".to_string());
    }
    Ok(id.to_string())
}

/// Stable identity for a cached video; names and stack-primary changes do not
/// create duplicate permanent cache entries.
pub(crate) fn stable_cache_key(
    folder_id: Option<i64>,
    logical_file_id: Option<&str>,
    message_id: &str,
    _name: &str,
) -> Result<String, String> {
    let message_id = normalize_message_id(message_id)?;
    if let Some(logical) = logical_file_id {
        let logical = logical.trim();
        let trimmed = logical.strip_prefix("lf:").unwrap_or(logical);
        let key: String = trimmed
            .chars()
            .filter(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
            })
            .collect();
        if !key.is_empty() && key.chars().count() <= 128 {
            return Ok(key);
        }
    }
    Ok(format!("{}-{}", folder_id.unwrap_or(0), message_id))
}

fn cache_artifact_key(name: &str) -> Option<&str> {
    let rest = name
        .strip_prefix(".terarelay-resume-")
        .or_else(|| name.strip_prefix(".terarelay-download-"))
        .or_else(|| name.strip_prefix(".terarelay-stream-"))?;
    Some(rest.split('.').next().unwrap_or(rest))
}

pub(crate) fn cleanup_cache_artifacts_except(
    root: &Path,
    active_keys: &HashSet<String>,
) -> Result<usize, String> {
    let mut removed = 0usize;
    for entry in std::fs::read_dir(root)
        .map_err(|error| format!("Could not inspect TeraRelay video cache: {error}"))?
    {
        let entry =
            entry.map_err(|error| format!("Could not read TeraRelay video cache: {error}"))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(key) = cache_artifact_key(&name) else {
            continue;
        };
        if active_keys.contains(key) {
            continue;
        }
        let path = entry.path();
        let result = if path.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        if result.is_ok() {
            removed += 1;
        }
    }
    Ok(removed)
}

pub(crate) fn cleanup_cache_artifacts(root: &Path) -> Result<usize, String> {
    cleanup_cache_artifacts_except(root, &HashSet::new())
}

pub const VIDEO_CACHE_MAX_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoCachePruneResult {
    pub removed_files: usize,
    pub removed_bytes: u64,
}

fn prune_complete_video_cache(
    root: &Path,
    max_bytes: u64,
    active_keys: &HashSet<String>,
) -> Result<VideoCachePruneResult, String> {
    if !root.is_dir() {
        return Ok(VideoCachePruneResult::default());
    }
    let mut candidates: Vec<(std::path::PathBuf, u64, SystemTime)> = Vec::new();
    let mut total = 0_u64;
    for entry in std::fs::read_dir(root)
        .map_err(|error| format!("Could not inspect TeraRelay video cache: {error}"))?
    {
        let entry =
            entry.map_err(|error| format!("Could not read TeraRelay video cache: {error}"))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(key) = name.strip_suffix(".video") else {
            continue;
        };
        if active_keys.contains(key) {
            continue;
        }
        let metadata = match entry.metadata() {
            Ok(metadata) if metadata.is_file() => metadata,
            _ => continue,
        };
        let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        total = total.saturating_add(metadata.len());
        candidates.push((entry.path(), metadata.len(), modified));
    }
    if total <= max_bytes {
        return Ok(VideoCachePruneResult::default());
    }
    candidates.sort_by_key(|(_, _, modified)| *modified);
    let mut result = VideoCachePruneResult::default();
    for (path, size, _) in candidates {
        if total <= max_bytes {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(size);
            result.removed_files += 1;
            result.removed_bytes = result.removed_bytes.saturating_add(size);
        }
    }
    Ok(result)
}

#[derive(Debug, Clone, Copy, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppStorageCleanupResult {
    pub removed_artifacts: usize,
    pub removed_cache_files: usize,
    pub removed_bytes: u64,
}

#[tauri::command]
pub fn cmd_cleanup_app_storage(app: AppHandle) -> Result<AppStorageCleanupResult, String> {
    let root = app
        .path()
        .app_data_dir()
        .map(|path| path.join("video-cache"))
        .unwrap_or_else(|_| std::env::temp_dir().join("terarelay-video-cache"));
    if !root.is_dir() {
        return Ok(AppStorageCleanupResult::default());
    }
    let removed_artifacts = cleanup_cache_artifacts(&root)?;
    let prune = prune_complete_video_cache(&root, VIDEO_CACHE_MAX_BYTES, &HashSet::new())?;
    Ok(AppStorageCleanupResult {
        removed_artifacts,
        removed_cache_files: prune.removed_files,
        removed_bytes: prune.removed_bytes,
    })
}

pub(crate) fn cleanup_previous_session_cache_artifacts(root: &Path) -> Result<usize, String> {
    cleanup_cache_artifacts(root)
}

pub(crate) fn cleanup_app_storage_at_startup(root: &Path) -> Result<VideoCachePruneResult, String> {
    cleanup_cache_artifacts(root)?;
    prune_complete_video_cache(root, VIDEO_CACHE_MAX_BYTES, &HashSet::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_cache_key_survives_rename_and_separates_channels() {
        let first = stable_cache_key(Some(-42), Some("lf-123"), "99", "old.mkv").unwrap();
        let renamed = stable_cache_key(Some(-42), Some("lf-123"), "99", "new name.mkv").unwrap();
        assert_eq!(first, renamed);
        assert!(first.starts_with("lf-123"));
        let other_channel = stable_cache_key(Some(43), None, "99", "old.mkv").unwrap();
        assert_eq!(other_channel, "43-99");
        assert!(stable_cache_key(Some(43), None, "../99", "old.mkv").is_err());
    }

    #[test]
    fn cache_cleanup_preserves_active_artifacts_and_complete_files() {
        let root = std::env::temp_dir().join(format!(
            "terarelay-video-cache-cleanup-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".terarelay-resume-active.part"), b"part").unwrap();
        std::fs::write(root.join(".terarelay-resume-stale.part"), b"part").unwrap();
        std::fs::write(root.join("42.video"), b"complete").unwrap();

        let active = HashSet::from(["active".to_string()]);
        assert_eq!(cleanup_cache_artifacts_except(&root, &active).unwrap(), 1);
        assert!(root.join(".terarelay-resume-active.part").exists());
        assert!(!root.join(".terarelay-resume-stale.part").exists());
        assert!(root.join("42.video").exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
