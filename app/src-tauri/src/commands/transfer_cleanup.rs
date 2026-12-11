use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

fn push_unique(values: &mut Vec<String>, value: &str) {
    if !value.is_empty() && !values.iter().any(|existing| existing == value) {
        values.push(value.to_string());
    }
}

fn is_windows_drive_path(destination: &str) -> bool {
    let bytes = destination.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

/// Resume files are named from the path stored when the download started.
/// On Windows that path is the canonical `\\?\` form, while Cancel still has
/// the plain path the user picked. Both have to find the same partials.
pub fn path_identity_variants(destination: &str) -> Vec<String> {
    let mut variants = Vec::new();
    push_unique(&mut variants, destination);
    if let Some(stripped) = destination.strip_prefix(r"\\?\") {
        push_unique(&mut variants, stripped);
    } else if is_windows_drive_path(destination) {
        push_unique(&mut variants, &format!(r"\\?\{destination}"));
    }
    let path = Path::new(destination);
    if let (Some(parent), Some(name)) = (
        path.parent()
            .filter(|parent| !parent.as_os_str().is_empty()),
        path.file_name(),
    ) {
        if let Ok(canonical_parent) = std::fs::canonicalize(parent) {
            if let Some(text) = canonical_parent.join(name).to_str() {
                push_unique(&mut variants, text);
                if let Some(stripped) = text.strip_prefix(r"\\?\") {
                    push_unique(&mut variants, stripped);
                } else if is_windows_drive_path(text) {
                    push_unique(&mut variants, &format!(r"\\?\{text}"));
                }
            }
        }
    }
    variants
}

/// Stable artifact prefix shared by staged downloads and their resume journals.
/// It is derived only from data the UI already knows, so dismissed transfers can
/// remove their own partials without deleting another transfer's work.
pub fn transfer_partial_prefix(destination: &str, transfer_id: &str) -> String {
    let identity = serde_json::to_vec(&(destination, transfer_id)).unwrap_or_default();
    format!("{:x}", Sha256::digest(&identity))
}

fn android_transfer_key(transfer_id: &str) -> Option<String> {
    if transfer_id.trim().is_empty() {
        return None;
    }
    Some(format!("{:x}", Sha256::digest(transfer_id.as_bytes())))
}

/// SAF downloads stage inside the app cache before copying to the selected
/// document. The name must stay stable across pause/resume so the resume
/// journal can find the same bytes again.
pub fn android_download_cache_path(cache_dir: &Path, transfer_id: &str) -> Option<PathBuf> {
    android_transfer_key(transfer_id)
        .map(|key| cache_dir.join(format!("terarelay-download-{key}.part")))
}

/// Upload copies live in one stable directory per transfer. Keeping the
/// original filename as the final path component preserves the Telegram
/// display name while still allowing the upload checkpoint to resume.
pub fn android_upload_cache_dir(cache_dir: &Path, transfer_id: &str) -> Option<PathBuf> {
    android_transfer_key(transfer_id).map(|key| cache_dir.join(format!("terarelay-upload-{key}")))
}

pub fn android_upload_cache_path(
    cache_dir: &Path,
    transfer_id: &str,
    file_name: &str,
) -> Option<PathBuf> {
    let directory = android_upload_cache_dir(cache_dir, transfer_id)?;
    let name = Path::new(file_name)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("upload");
    let safe_name: String = name
        .chars()
        .map(|character| match character {
            '/' | '\\' | '\0' => '_',
            other => other,
        })
        .collect();
    Some(directory.join(safe_name))
}

fn remove_file_with_retry(path: &Path) -> Result<bool, String> {
    for attempt in 0..4 {
        match std::fs::remove_file(path) {
            Ok(()) => return Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(_error) if attempt < 3 => {
                std::thread::sleep(std::time::Duration::from_millis(40 * (attempt + 1)));
            }
            Err(error) => {
                return Err(format!(
                    "Could not remove transfer partial '{}': {error}",
                    path.display()
                ));
            }
        }
    }
    Ok(false)
}

/// Remove staged download bytes, resume journals, and leases for one transfer.
/// The completed destination is never touched.
pub fn cleanup_transfer_partials(
    destination: Option<&str>,
    transfer_id: &str,
) -> Result<usize, String> {
    let Some(destination) = destination.filter(|value| !value.is_empty()) else {
        return Ok(0);
    };
    let path = Path::new(destination);
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !parent.is_dir() {
        return Ok(0);
    }
    let mut removed = 0;
    let mut seen = HashSet::new();
    for identity in path_identity_variants(destination) {
        let hash = transfer_partial_prefix(&identity, transfer_id);
        if !seen.insert(hash.clone()) {
            continue;
        }
        removed += remove_partials_with_hash(parent, &hash)?;
    }
    Ok(removed)
}

fn remove_partials_with_hash(parent: &Path, hash: &str) -> Result<usize, String> {
    let prefixes = [
        format!(".terarelay-download-{hash}-"),
        format!(".terarelay-resume-{hash}"),
    ];
    let mut removed = 0;
    for entry in std::fs::read_dir(parent)
        .map_err(|error| format!("Could not inspect transfer staging directory: {error}"))?
    {
        let entry =
            entry.map_err(|error| format!("Could not read transfer staging entry: {error}"))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !prefixes.iter().any(|prefix| name.starts_with(prefix)) {
            continue;
        }
        let path = entry.path();
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(format!(
                    "Could not inspect transfer partial '{}': {error}",
                    path.display()
                ));
            }
        };
        if !metadata.file_type().is_file() {
            continue;
        }
        if remove_file_with_retry(&path)? {
            removed += 1;
        }
    }
    Ok(removed)
}

/// Remove the stable SAF download cache plus its resume journal and lease.
/// Legacy timestamped cache files for the same message are also reclaimed so
/// cancelling an old transfer cannot leave gigabytes behind.
pub fn cleanup_android_download_cache(
    cache_dir: &Path,
    transfer_id: &str,
    message_id: Option<i32>,
) -> Result<usize, String> {
    let mut removed = 0;
    if let Some(stable) = android_download_cache_path(cache_dir, transfer_id) {
        let stable_text = stable.to_string_lossy().into_owned();
        removed += cleanup_transfer_partials(Some(&stable_text), transfer_id)?;
        if remove_file_with_retry(&stable)? {
            removed += 1;
        }
    }

    let Some(message_id) = message_id else {
        return Ok(removed);
    };
    if !cache_dir.is_dir() {
        return Ok(removed);
    }
    let legacy_prefix = format!("download_{message_id}_");
    for entry in std::fs::read_dir(cache_dir)
        .map_err(|error| format!("Could not inspect Android cache directory: {error}"))?
    {
        let entry =
            entry.map_err(|error| format!("Could not read Android cache entry: {error}"))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with(&legacy_prefix) || !name.ends_with(".part") {
            continue;
        }
        let metadata = match std::fs::symlink_metadata(entry.path()) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        if !metadata.file_type().is_file() {
            continue;
        }
        let path_text = entry.path().to_string_lossy().into_owned();
        removed += cleanup_transfer_partials(Some(&path_text), transfer_id)?;
        if remove_file_with_retry(&entry.path())? {
            removed += 1;
        }
    }
    Ok(removed)
}

/// Remove the stable Android upload source directory owned by one transfer.
pub fn cleanup_android_upload_cache(cache_dir: &Path, transfer_id: &str) -> Result<usize, String> {
    let Some(directory) = android_upload_cache_dir(cache_dir, transfer_id) else {
        return Ok(0);
    };
    match std::fs::remove_dir_all(&directory) {
        Ok(()) => Ok(1),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(format!("Could not remove Android upload cache: {error}")),
    }
}

#[tauri::command]
pub fn cmd_cleanup_transfer_partials(
    transfer_id: String,
    destination: Option<String>,
    message_id: Option<i32>,
    app_handle: tauri::AppHandle,
) -> Result<usize, String> {
    #[cfg(target_os = "android")]
    {
        use tauri::Manager;
        if destination
            .as_deref()
            .is_some_and(|value| value.starts_with("content://"))
        {
            if let Ok(cache_dir) = app_handle.path().app_cache_dir() {
                return if message_id.is_some() {
                    cleanup_android_download_cache(&cache_dir, &transfer_id, message_id)
                } else {
                    cleanup_android_upload_cache(&cache_dir, &transfer_id)
                };
            }
        }
    }
    #[cfg(not(target_os = "android"))]
    let _ = (&app_handle, message_id);
    cleanup_transfer_partials(destination.as_deref(), &transfer_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "terarelay-transfer-cleanup-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn cleanup_removes_only_partial_files_for_one_transfer() {
        let root = temp_dir("owned");
        let destination = root.join("movie.mkv");
        let prefix = transfer_partial_prefix(destination.to_str().unwrap(), "transfer-a");
        let owned_stage = root.join(format!(".terarelay-download-{prefix}-123-456.part"));
        let owned_journal = root.join(format!(".terarelay-resume-{prefix}.sqlite"));
        let owned_lease = root.join(format!(".terarelay-resume-{prefix}.lock.sqlite"));
        let foreign = root.join(".terarelay-resume-foreign.sqlite");
        std::fs::write(&owned_stage, b"partial").unwrap();
        std::fs::write(&owned_journal, b"journal").unwrap();
        std::fs::write(&owned_lease, b"lease").unwrap();
        std::fs::write(&foreign, b"other").unwrap();
        std::fs::write(&destination, b"complete").unwrap();

        assert_eq!(
            cleanup_transfer_partials(Some(destination.to_str().unwrap()), "transfer-a").unwrap(),
            3
        );
        assert!(!owned_stage.exists());
        assert!(!owned_journal.exists());
        assert!(!owned_lease.exists());
        assert!(foreign.exists());
        assert_eq!(std::fs::read(&destination).unwrap(), b"complete");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cleanup_without_a_destination_is_a_no_op() {
        assert_eq!(cleanup_transfer_partials(None, "transfer-a").unwrap(), 0);
    }

    #[test]
    fn windows_plain_path_matches_the_verbatim_resume_name() {
        let plain = r"C:\Users\yash\Videos\Movie.mkv";
        let stored = r"\\?\C:\Users\yash\Videos\Movie.mkv";
        let variants = path_identity_variants(plain);
        assert!(variants.iter().any(|value| value == stored));
        assert!(path_identity_variants(stored)
            .iter()
            .any(|value| value == plain));

        let root = temp_dir("verbatim-match");
        let hash = transfer_partial_prefix(stored, "transfer-a");
        let stage = root.join(format!(".terarelay-resume-{hash}.part"));
        let journal = root.join(format!(".terarelay-resume-{hash}.sqlite"));
        let finished = root.join("Movie.mkv");
        std::fs::write(&stage, b"partial").unwrap();
        std::fs::write(&journal, b"journal").unwrap();
        std::fs::write(&finished, b"keep").unwrap();
        assert_eq!(remove_partials_with_hash(&root, &hash).unwrap(), 2);
        assert!(!stage.exists());
        assert!(!journal.exists());
        assert_eq!(std::fs::read(&finished).unwrap(), b"keep");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn android_cache_paths_are_stable_per_transfer() {
        let cache = Path::new("/tmp/terarelay-cache");
        let first = android_download_cache_path(cache, "transfer-a").unwrap();
        assert_eq!(
            first,
            android_download_cache_path(cache, "transfer-a").unwrap()
        );
        assert_ne!(
            first,
            android_download_cache_path(cache, "transfer-b").unwrap()
        );
        let upload = android_upload_cache_path(cache, "transfer-a", "../movie.mkv").unwrap();
        assert_eq!(upload.file_name().unwrap().to_string_lossy(), "movie.mkv");
        assert_eq!(
            upload.parent().unwrap(),
            android_upload_cache_dir(cache, "transfer-a")
                .unwrap()
                .as_path()
        );
    }

    #[test]
    fn android_download_cleanup_removes_stable_cache_and_resume_artifacts() {
        let root = temp_dir("android-download");
        let stable = android_download_cache_path(&root, "transfer-a").unwrap();
        let stable_text = stable.to_string_lossy().into_owned();
        let hash = transfer_partial_prefix(&stable_text, "transfer-a");
        let stage = root.join(format!(".terarelay-resume-{hash}.part"));
        let journal = root.join(format!(".terarelay-resume-{hash}.sqlite"));
        let lease = root.join(format!(".terarelay-resume-{hash}.lock.sqlite"));
        std::fs::write(&stable, b"partial").unwrap();
        std::fs::write(&stage, b"partial").unwrap();
        std::fs::write(&journal, b"journal").unwrap();
        std::fs::write(&lease, b"lease").unwrap();

        assert_eq!(
            cleanup_android_download_cache(&root, "transfer-a", None).unwrap(),
            4
        );
        assert!(!stable.exists());
        assert!(!stage.exists());
        assert!(!journal.exists());
        assert!(!lease.exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn android_download_cleanup_removes_legacy_message_cache() {
        let root = temp_dir("android-legacy");
        let legacy = root.join("download_42_1700000000000.part");
        let foreign = root.join("download_43_1700000000000.part");
        std::fs::write(&legacy, b"partial").unwrap();
        std::fs::write(&foreign, b"other").unwrap();

        assert_eq!(
            cleanup_android_download_cache(&root, "transfer-a", Some(42)).unwrap(),
            1
        );
        assert!(!legacy.exists());
        assert!(foreign.exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn android_upload_cleanup_removes_only_owned_cache_copies() {
        let root = temp_dir("android-upload");
        let owned = android_upload_cache_path(&root, "transfer-a", "movie.mkv").unwrap();
        let foreign = android_upload_cache_path(&root, "transfer-b", "movie.mkv").unwrap();
        std::fs::create_dir_all(owned.parent().unwrap()).unwrap();
        std::fs::create_dir_all(foreign.parent().unwrap()).unwrap();
        std::fs::write(&owned, b"source").unwrap();
        std::fs::write(&foreign, b"other").unwrap();

        assert_eq!(
            cleanup_android_upload_cache(&root, "transfer-a").unwrap(),
            1
        );
        assert!(!owned.exists());
        assert!(foreign.exists());
        let _ = std::fs::remove_dir_all(root);
    }
}
