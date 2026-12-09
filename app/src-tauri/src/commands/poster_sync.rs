//! Owner-controlled poster sharing stored in each existing Telegram content
//! channel. Technical snapshots and custom images are hidden from normal file views.

use crate::commands::media_metadata::{self, MediaMetadata};
use crate::commands::utils::{map_error, resolve_peer};
use crate::commands::{logical_channels, shared_channels, TelegramState};
use crate::db::DbConnection;
use grammers_client::types::{Media, Message, Peer};
use grammers_client::{Client, InputMessage};
use grammers_tl_types as tl;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlite::State as SqliteState;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Manager, State};

const LEGACY_POSTER_FORMAT: &str = "TRP1";
const POSTER_FORMAT: &str = "TRP2";
const LEGACY_POSTER_SETUP_FORMAT: &str = "TRP2";
const POSTER_SETUP_FORMAT: &str = "TRP3";
const SETUP_FILE: &str = ".terarelay-posters-setup.json";
const LEGACY_SETUP_CAPTION: &str = "TRP1:setup";
const SETUP_CAPTION: &str = "TRP3:setup";
const OWNER_FILE: &str = ".terarelay-posters-owner.json";
const OWNER_CAPTION: &str = "TRP1:owner";
const SNAPSHOT_FILE: &str = ".terarelay-posters.json";
const LEGACY_SNAPSHOT_CAPTION: &str = "TRP1:posters";
const SNAPSHOT_CAPTION: &str = "TRP2:posters";
const VIEW_FILE: &str = ".terarelay-view.json";
const VIEW_CAPTION: &str = "TRP1:view";
const CUSTOM_CAPTION: &str = "TRP1:custom";

const MAX_SETUP_BYTES: u64 = 16 * 1024;
const MAX_SNAPSHOT_BYTES: u64 = 2 * 1024 * 1024;
const MAX_SNAPSHOT_ITEMS: usize = 10_000;
const MAX_SNAPSHOT_PARTS: usize = 64;
const MAX_SHARED_OVERVIEW_CHARS: usize = 280;
const MAX_SCAN_MESSAGES: usize = 5_000;
const MAX_RECENT_SNAPSHOT_CANDIDATES: usize = 16;
const MAX_ALIASES_PER_ITEM: usize = 32;
const MAX_CUSTOM_IMAGE_BYTES: u64 = 12 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PosterSyncSetupV1 {
    pub format: String,
    /// Logical TeraRelay channel/view id. Required by TRP3 so shared views
    /// backed by the same Telegram channel never overwrite one another.
    #[serde(default)]
    pub source_channel_id: Option<i64>,
    pub poster_channel_id: i64,
    pub invite_link: String,
    pub revision: i64,
    pub created_at: i64,
    #[serde(default)]
    pub snapshot_message_id: Option<i32>,
    #[serde(default)]
    pub snapshot_revision: Option<i64>,
    #[serde(default)]
    pub snapshot_hash: Option<String>,
    /// Previous separate-channel storage retained only while migrating old setups.
    #[serde(default)]
    pub legacy_poster_channel_id: Option<i64>,
    #[serde(default)]
    pub legacy_invite_link: Option<String>,
    /// Extra snapshot documents after the first. Empty for a library that fits
    /// in one 2 MB snapshot, which older installs continue to read.
    #[serde(default)]
    pub snapshot_part_message_ids: Vec<i32>,
    /// Checksum of the first snapshot document when later parts exist.
    #[serde(default)]
    pub snapshot_part_hash: Option<String>,
    /// The one TMDB key saved for this account. Other signed-in devices reuse it.
    #[serde(default)]
    pub tmdb_api_key: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PosterDataOwnerV1 {
    pub format: String,
    pub source_channel_id: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PosterSnapshotItem {
    pub key: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    pub media_type: String,
    pub title: String,
    #[serde(default)]
    pub original_title: Option<String>,
    #[serde(default)]
    pub year: Option<i32>,
    #[serde(default)]
    pub season: Option<i32>,
    #[serde(default)]
    pub episode: Option<i32>,
    #[serde(default)]
    pub overview: Option<String>,
    #[serde(default)]
    pub poster_path: Option<String>,
    #[serde(default)]
    pub backdrop_path: Option<String>,
    #[serde(default)]
    pub genres: Vec<String>,
    #[serde(default)]
    pub runtime_minutes: Option<i32>,
    #[serde(default)]
    pub rating: Option<f64>,
    #[serde(default)]
    pub vote_count: Option<i64>,
    #[serde(default)]
    pub tmdb_id: Option<i64>,
    pub match_state: String,
    #[serde(default)]
    pub match_confidence: Option<f64>,
    #[serde(default)]
    pub custom_sha256: Option<String>,
    /// Telegram message id of this custom image inside the poster channel.
    /// Excluded from the content hash because it is transport detail only.
    #[serde(default)]
    pub custom_message_id: Option<i32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PosterSnapshotV1 {
    pub format: String,
    pub revision: i64,
    /// Logical TeraRelay channel/view id (not the shared Telegram storage id).
    pub source_channel_id: i64,
    /// Physical Telegram channel id used to store this snapshot and its images.
    #[serde(default)]
    pub source_peer_id: Option<i64>,
    pub created_at: i64,
    pub content_hash: String,
    pub items: Vec<PosterSnapshotItem>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PosterSyncStatus {
    pub configured: bool,
    pub enabled: bool,
    pub role: String,
    pub source_channel_id: i64,
    pub poster_channel_id: Option<i64>,
    pub channel_local: bool,
    pub revision: i64,
    pub content_hash: Option<String>,
    pub item_count: i64,
    pub state: String,
    pub last_error: Option<String>,
    pub last_synced_at: Option<i64>,
}

#[derive(Clone, Debug)]
struct PosterSyncConfig {
    source_channel_id: i64,
    source_peer_id: Option<i64>,
    poster_channel_id: Option<i64>,
    invite_link: Option<String>,
    role: String,
    enabled: bool,
    revision: i64,
    content_hash: Option<String>,
    state: String,
    last_error: Option<String>,
    last_synced_at: Option<i64>,
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs() as i64)
        .unwrap_or(0)
}

/// Poster snapshots are owner-controlled. UI gating is not enough, so every
/// command that can change the shared poster set checks the real Telegram role.
fn require_owner(conn: &sqlite::Connection, folder_id: i64) -> Result<(), String> {
    let backing_id = shared_channels::physical_id(conn, Some(folder_id))?
        .ok_or_else(|| "This channel cannot have shared posters.".to_string())?;
    logical_channels::require_owner_role(conn, backing_id)
}

fn sync_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn is_poster_sync_label(value: &str) -> bool {
    let value = value.trim();
    value.eq_ignore_ascii_case(SETUP_FILE)
        || value.eq_ignore_ascii_case(OWNER_FILE)
        || value.eq_ignore_ascii_case(SNAPSHOT_FILE)
        || value.eq_ignore_ascii_case(VIEW_FILE)
        || value.starts_with(SETUP_CAPTION)
        || value.starts_with(LEGACY_SETUP_CAPTION)
        || value.starts_with(OWNER_CAPTION)
        || value.starts_with(SNAPSHOT_CAPTION)
        || value.starts_with(LEGACY_SNAPSHOT_CAPTION)
        || value.starts_with(VIEW_CAPTION)
        || value.starts_with(CUSTOM_CAPTION)
}

/// Hidden technical documents are filtered from every normal file listing.
/// The Telegram message is left in place; only the file list skips it.
pub fn is_poster_sync_document(file_name: &str, caption: &str) -> bool {
    is_poster_sync_label(file_name)
        || is_poster_sync_label(caption)
        || is_custom_document(file_name, caption)
}

fn is_setup_document(file_name: &str, caption: &str) -> bool {
    file_name.eq_ignore_ascii_case(SETUP_FILE)
        || caption.starts_with(SETUP_CAPTION)
        || caption.starts_with(LEGACY_SETUP_CAPTION)
}

fn is_owner_document(file_name: &str, caption: &str) -> bool {
    file_name.eq_ignore_ascii_case(OWNER_FILE) || caption.starts_with(OWNER_CAPTION)
}

fn is_snapshot_document(file_name: &str, caption: &str) -> bool {
    file_name.eq_ignore_ascii_case(SNAPSHOT_FILE)
        || caption.starts_with(SNAPSHOT_CAPTION)
        || caption.starts_with(LEGACY_SNAPSHOT_CAPTION)
}

/// Custom images may arrive with a `TRP1:custom:<sha>` caption (native publish)
/// or as `<sha>.img` (direct channel upload by the owner). Both forms must be
/// discoverable so an imported snapshot can find its poster bytes.
fn custom_sha_from_document<'a>(file_name: &'a str, caption: &'a str) -> Option<&'a str> {
    if let Some(stem) = file_name.strip_suffix(".img") {
        if stem.len() == 64 && stem.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Some(stem);
        }
    }
    caption
        .strip_prefix(CUSTOM_CAPTION)
        .map(|value| value.strip_prefix(':').unwrap_or(value))
        .map(|value| value.split_whitespace().next().unwrap_or(""))
}

fn is_custom_document(file_name: &str, caption: &str) -> bool {
    custom_sha_from_document(file_name, caption).is_some()
}

pub fn ensure_schema(conn: &sqlite::Connection) -> Result<(), String> {
    conn.execute(
        "CREATE TABLE IF NOT EXISTS poster_sync_config (
            source_channel_id INTEGER PRIMARY KEY,
            source_peer_id INTEGER,
            poster_channel_id INTEGER,
            invite_link TEXT,
            role TEXT NOT NULL DEFAULT 'member',
            enabled INTEGER NOT NULL DEFAULT 1,
            revision INTEGER NOT NULL DEFAULT 0,
            content_hash TEXT,
            state TEXT NOT NULL DEFAULT 'idle',
            last_error TEXT,
            last_synced_at INTEGER,
            updated_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS poster_sync_items (
            source_channel_id INTEGER NOT NULL,
            media_key TEXT NOT NULL,
            item_json TEXT NOT NULL,
            revision INTEGER NOT NULL,
            content_hash TEXT NOT NULL,
            applied_at INTEGER NOT NULL,
            PRIMARY KEY(source_channel_id, media_key)
        );
        CREATE INDEX IF NOT EXISTS idx_poster_sync_items_source
            ON poster_sync_items(source_channel_id, applied_at DESC);",
    )
    .map_err(|error: sqlite::Error| error.to_string())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut text = String::with_capacity(digest.len() * 2);
    for byte in digest {
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn hash_items(items: &[PosterSnapshotItem]) -> String {
    let mut sorted: Vec<PosterSnapshotItem> = items.to_vec();
    sorted.sort_by(|left, right| left.key.cmp(&right.key));
    let mut canonical = Vec::with_capacity(sorted.len());
    for mut item in sorted {
        // Message ids are transport details. They may change when a custom
        // image is re-uploaded even though the visible poster is identical.
        item.custom_message_id = None;
        canonical.push(item);
    }
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    sha256_hex(&bytes)
}

fn snapshot_with_items(
    snapshot: &PosterSnapshotV1,
    items: Vec<PosterSnapshotItem>,
) -> PosterSnapshotV1 {
    let mut part = snapshot.clone();
    part.content_hash = hash_items(&items);
    part.items = items;
    part
}

/// Split a library into snapshot documents that each stay inside the 2 MB
/// Telegram document budget. A library that already fits is returned unchanged.
fn split_snapshot_parts(snapshot: &PosterSnapshotV1) -> Result<Vec<PosterSnapshotV1>, String> {
    let encoded = serde_json::to_vec(snapshot)
        .map_err(|error| format!("Could not encode poster snapshot: {error}"))?;
    if encoded.len() as u64 <= MAX_SNAPSHOT_BYTES && snapshot.items.len() <= MAX_SNAPSHOT_ITEMS {
        return Ok(vec![snapshot.clone()]);
    }

    let mut parts = Vec::new();
    let mut start = 0usize;
    while start < snapshot.items.len() {
        if parts.len() >= MAX_SNAPSHOT_PARTS {
            return Err(
                "This poster library is too large to share. Clear unused matches and try again."
                    .to_string(),
            );
        }
        let mut low = start + 1;
        let mut high = (start + MAX_SNAPSHOT_ITEMS).min(snapshot.items.len());
        let mut best: Option<usize> = None;
        while low <= high {
            let mid = low + (high - low) / 2;
            let part = snapshot_with_items(snapshot, snapshot.items[start..mid].to_vec());
            let bytes = serde_json::to_vec(&part)
                .map_err(|error| format!("Could not encode poster snapshot: {error}"))?;
            if bytes.len() as u64 <= MAX_SNAPSHOT_BYTES {
                best = Some(mid);
                if mid == high {
                    break;
                }
                low = mid + 1;
            } else if mid == start + 1 {
                return Err(
                    "One poster record is too large to share. Shorten that match and try again."
                        .to_string(),
                );
            } else {
                high = mid - 1;
            }
        }
        let end = best.ok_or_else(|| {
            "One poster record is too large to share. Shorten that match and try again.".to_string()
        })?;
        parts.push(snapshot_with_items(
            snapshot,
            snapshot.items[start..end].to_vec(),
        ));
        start = end;
    }
    if parts.is_empty() {
        return Ok(vec![snapshot.clone()]);
    }
    Ok(parts)
}

fn validate_owner(owner: &PosterDataOwnerV1) -> Result<(), String> {
    if owner.format != LEGACY_POSTER_FORMAT || owner.source_channel_id == 0 {
        return Err("Legacy poster archive ownership marker is invalid.".to_string());
    }
    Ok(())
}

fn validate_setup(setup: &PosterSyncSetupV1) -> Result<(), String> {
    if !matches!(
        setup.format.as_str(),
        LEGACY_POSTER_FORMAT | LEGACY_POSTER_SETUP_FORMAT | POSTER_SETUP_FORMAT
    ) {
        return Err("Unsupported poster setup format.".to_string());
    }
    if setup.poster_channel_id == 0 {
        return Err("Poster channel id is invalid.".to_string());
    }
    match setup.format.as_str() {
        LEGACY_POSTER_FORMAT => {
            if setup.source_channel_id.is_some()
                || setup.invite_link.trim().is_empty()
                || setup.invite_link.len() > 2048
            {
                return Err("Legacy poster channel invite link is invalid.".to_string());
            }
        }
        LEGACY_POSTER_SETUP_FORMAT => {
            if setup.source_channel_id.is_some() || !setup.invite_link.is_empty() {
                return Err("Legacy channel-local poster setup is invalid.".to_string());
            }
        }
        POSTER_SETUP_FORMAT => {
            if setup.source_channel_id.is_none_or(|id| id == 0) || !setup.invite_link.is_empty() {
                return Err("View-scoped poster setup is invalid.".to_string());
            }
        }
        _ => unreachable!(),
    }
    match (
        setup.legacy_poster_channel_id,
        setup.legacy_invite_link.as_deref(),
    ) {
        (Some(id), Some(link))
            if id != 0
                && id != setup.poster_channel_id
                && !link.trim().is_empty()
                && link.len() <= 2048
                && parse_invite_hash(link).is_ok() => {}
        (None, None) => {}
        _ => return Err("Legacy poster migration reference is invalid.".to_string()),
    }
    if setup.revision <= 0 || setup.created_at <= 0 {
        return Err("Poster setup revision is invalid.".to_string());
    }
    match (
        setup.snapshot_message_id,
        setup.snapshot_revision,
        setup.snapshot_hash.as_deref(),
    ) {
        (None, None, None) => {}
        (Some(message_id), Some(revision), Some(hash))
            if message_id > 0 && revision > 0 && valid_sha256(hash) => {}
        _ => return Err("Poster setup snapshot reference is invalid.".to_string()),
    }
    if setup.snapshot_part_message_ids.len() > MAX_SNAPSHOT_PARTS.saturating_sub(1)
        || setup
            .snapshot_part_message_ids
            .iter()
            .any(|message_id| *message_id <= 0)
    {
        return Err("Poster setup snapshot parts are invalid.".to_string());
    }
    if setup.snapshot_part_message_ids.is_empty() {
        if setup.snapshot_part_hash.is_some() {
            return Err("Poster setup snapshot parts are invalid.".to_string());
        }
    } else if !setup
        .snapshot_part_hash
        .as_deref()
        .is_some_and(valid_sha256)
    {
        return Err("Poster setup snapshot parts are invalid.".to_string());
    }
    Ok(())
}

fn validate_setup_source(
    setup: &PosterSyncSetupV1,
    source_channel_id: i64,
    source_peer_id: i64,
) -> Result<(), String> {
    validate_setup(setup)?;
    let matches_source = match setup.format.as_str() {
        POSTER_SETUP_FORMAT => {
            setup.source_channel_id == Some(source_channel_id)
                && setup.poster_channel_id == source_peer_id
        }
        LEGACY_POSTER_SETUP_FORMAT => {
            source_channel_id == source_peer_id && setup.poster_channel_id == source_peer_id
        }
        LEGACY_POSTER_FORMAT => source_channel_id == source_peer_id,
        _ => false,
    };
    if !matches_source {
        return Err("Poster setup belongs to a different logical channel.".to_string());
    }
    Ok(())
}

fn setup_uses_source_channel(
    setup: &PosterSyncSetupV1,
    source_channel_id: i64,
    source_peer_id: i64,
) -> bool {
    (setup.format == POSTER_SETUP_FORMAT
        && setup.source_channel_id == Some(source_channel_id)
        && setup.poster_channel_id == source_peer_id)
        || (setup.format == LEGACY_POSTER_SETUP_FORMAT
            && source_channel_id == source_peer_id
            && setup.poster_channel_id == source_peer_id)
}

fn validate_snapshot(snapshot: &PosterSnapshotV1) -> Result<(), String> {
    match snapshot.format.as_str() {
        LEGACY_POSTER_FORMAT => {
            if snapshot.source_peer_id.is_some() {
                return Err(
                    "Legacy poster snapshot contains unexpected channel identity.".to_string(),
                );
            }
        }
        POSTER_FORMAT => {
            if snapshot.source_peer_id.is_none_or(|id| id == 0) {
                return Err("Poster snapshot Telegram channel identity is invalid.".to_string());
            }
        }
        _ => return Err("Unsupported poster snapshot format.".to_string()),
    }
    if snapshot.revision <= 0 || snapshot.created_at <= 0 {
        return Err("Poster snapshot revision is invalid.".to_string());
    }
    if snapshot.source_channel_id == 0 {
        return Err("Poster snapshot source channel is invalid.".to_string());
    }
    if snapshot.items.len() > MAX_SNAPSHOT_ITEMS {
        return Err("Poster snapshot has too many items.".to_string());
    }
    if !valid_sha256(&snapshot.content_hash) {
        return Err("Poster snapshot checksum is invalid.".to_string());
    }
    if hash_items(&snapshot.items) != snapshot.content_hash {
        return Err("Poster snapshot checksum does not match its contents.".to_string());
    }

    let mut keys = HashSet::new();
    for item in &snapshot.items {
        if item.key.trim().is_empty() || item.key.len() > 512 {
            return Err("Poster snapshot contains an invalid key.".to_string());
        }
        if !keys.insert(item.key.as_str()) {
            return Err("Poster snapshot contains duplicate keys.".to_string());
        }
        if item.aliases.len() > MAX_ALIASES_PER_ITEM
            || item
                .aliases
                .iter()
                .any(|alias| alias.trim().is_empty() || alias.len() > 512)
        {
            return Err("Poster snapshot contains invalid aliases.".to_string());
        }
        if item.media_type != "movie" && item.media_type != "tv" {
            return Err("Poster snapshot contains an invalid media type.".to_string());
        }
        if item.title.len() > 512
            || item
                .overview
                .as_deref()
                .is_some_and(|value| value.len() > 8_000)
        {
            return Err("Poster snapshot contains oversized text.".to_string());
        }
        match item.match_state.as_str() {
            "auto" | "manual" | "custom" => {}
            _ => return Err("Poster snapshot contains an invalid match state.".to_string()),
        }
        if let Some(path) = item.poster_path.as_deref() {
            if !path.starts_with('/') || path.len() > 512 || path.contains(char::is_whitespace) {
                return Err("Poster snapshot contains an invalid image path.".to_string());
            }
        }
        if let Some(sha) = item.custom_sha256.as_deref() {
            if !valid_sha256(sha) {
                return Err("Poster snapshot contains an invalid custom image hash.".to_string());
            }
        }
        if item
            .custom_message_id
            .is_some_and(|message_id| message_id <= 0)
            || (item.custom_sha256.is_none() && item.custom_message_id.is_some())
        {
            return Err("Poster snapshot contains an invalid custom image message id.".to_string());
        }
    }
    Ok(())
}

/// TRP2+ snapshots carry both the logical view id and physical Telegram id.
/// TRP1 only carried the physical id, so its legacy migration is safely scoped
/// to that backing channel even when the current TeraRelay view has a local id.
fn validate_snapshot_source(
    snapshot: &PosterSnapshotV1,
    expected_source_channel_id: Option<i64>,
    expected_source_peer_id: Option<i64>,
) -> Result<(), String> {
    let matches_source = match snapshot.format.as_str() {
        POSTER_FORMAT => {
            expected_source_channel_id.is_none_or(|id| id == snapshot.source_channel_id)
                && expected_source_peer_id.is_none_or(|id| snapshot.source_peer_id == Some(id))
        }
        LEGACY_POSTER_FORMAT => match expected_source_peer_id {
            Some(peer_id) => snapshot.source_channel_id == peer_id,
            None => expected_source_channel_id.is_none_or(|id| id == snapshot.source_channel_id),
        },
        _ => false,
    };
    if !matches_source {
        return Err("Poster snapshot belongs to a different Telegram channel.".to_string());
    }
    Ok(())
}

fn parse_invite_hash(link: &str) -> Result<String, String> {
    let trimmed = link.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed.len() > 2048 {
        return Err("Enter a valid private invite link.".to_string());
    }

    let candidate = if let Some(index) = trimmed.find("t.me/") {
        &trimmed[index + 5..]
    } else if let Some(index) = trimmed.find("telegram.me/") {
        &trimmed[index + 12..]
    } else {
        trimmed
    };
    let parts: Vec<&str> = candidate
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    let hash = if parts.len() == 1 {
        parts[0].strip_prefix('+').unwrap_or(parts[0])
    } else if parts.len() >= 2 && parts[0] == "joinchat" {
        parts[1]
    } else {
        return Err("The legacy poster archive invite link is invalid.".to_string());
    };

    if hash.len() < 8
        || hash.len() > 256
        || !hash
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err("That invite link does not look like a Telegram invite hash.".to_string());
    }
    Ok(hash.to_string())
}

fn updates_to_peer(updates: tl::enums::Updates) -> Option<Peer> {
    use tl::enums::Updates;

    let chats = match updates {
        Updates::Combined(updates) => Some(updates.chats),
        Updates::Updates(updates) => Some(updates.chats),
        _ => None,
    };
    chats
        .and_then(|chats| chats.into_iter().next())
        .map(Peer::from_raw)
}

fn peer_raw_id(peer: &Peer) -> Option<i64> {
    match peer {
        Peer::Channel(channel) => Some(channel.raw.id),
        _ => None,
    }
}

async fn find_peer_by_raw_id(
    client: &Client,
    expected_id: i64,
    peer_cache: &std::sync::Arc<tokio::sync::RwLock<HashMap<i64, Peer>>>,
) -> Result<Peer, String> {
    if let Some(peer) = peer_cache.read().await.get(&expected_id).cloned() {
        return Ok(peer);
    }
    let mut dialogs = client.iter_dialogs();
    let mut discovered = HashMap::new();
    while let Some(dialog) = dialogs.next().await.map_err(map_error)? {
        if let Some(id) = peer_raw_id(&dialog.peer) {
            discovered.insert(id, dialog.peer.clone());
            if id == expected_id {
                let mut cache = peer_cache.write().await;
                cache.extend(discovered);
                return Ok(dialog.peer);
            }
        }
    }
    Err(format!(
        "Legacy poster archive {expected_id} was not found. Check the saved invite link and membership."
    ))
}

async fn join_or_resolve_poster_peer(
    client: &Client,
    invite_link: &str,
    expected_id: Option<i64>,
    peer_cache: &std::sync::Arc<tokio::sync::RwLock<HashMap<i64, Peer>>>,
) -> Result<Peer, String> {
    let hash = parse_invite_hash(invite_link)?;

    // This path is used only while migrating a legacy external poster archive.
    // Checking first also covers devices that have already joined the archive.
    match client
        .invoke(&tl::functions::messages::CheckChatInvite { hash: hash.clone() })
        .await
        .map_err(map_error)?
    {
        tl::enums::ChatInvite::Already(already) => {
            let peer = Peer::from_raw(already.chat);
            let id = peer_raw_id(&peer).ok_or_else(|| {
                "The legacy poster archive invite does not point to a channel.".to_string()
            })?;
            if let Some(expected) = expected_id {
                if expected != id {
                    return Err("The legacy poster invite points to a different channel than the saved archive.".to_string());
                }
            }
            peer_cache.write().await.insert(id, peer.clone());
            return Ok(peer);
        }
        tl::enums::ChatInvite::Peek(peek) => {
            let peer = Peer::from_raw(peek.chat);
            let id = peer_raw_id(&peer).ok_or_else(|| {
                "The legacy poster archive invite does not point to a channel.".to_string()
            })?;
            if let Some(expected) = expected_id {
                if expected != id {
                    return Err("The legacy poster invite points to a different channel than the saved archive.".to_string());
                }
            }
        }
        tl::enums::ChatInvite::Invite(_) => {}
    }

    let updates = client
        .invoke(&tl::functions::messages::ImportChatInvite { hash })
        .await
        .map_err(map_error)?;
    if let Some(peer) = updates_to_peer(updates) {
        if let Some(id) = peer_raw_id(&peer) {
            if expected_id.is_none() || expected_id == Some(id) {
                peer_cache.write().await.insert(id, peer.clone());
                return Ok(peer);
            }
        }
    }

    match expected_id {
        Some(id) => find_peer_by_raw_id(client, id, peer_cache).await,
        None => Err("Telegram did not return the legacy poster archive.".to_string()),
    }
}

pub fn custom_image_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|error| error.to_string())?
        .join("posters")
        .join("custom");
    std::fs::create_dir_all(&dir)
        .map_err(|error| format!("Could not create the custom poster store: {error}"))?;
    Ok(dir)
}

pub fn custom_image_path(app: &AppHandle, sha256: &str) -> Result<PathBuf, String> {
    if !valid_sha256(sha256) {
        return Err("Invalid custom poster hash.".to_string());
    }
    Ok(custom_image_dir(app)?.join(format!("{}.img", sha256.to_ascii_lowercase())))
}

/// Keep a durable copy outside the cache so clearing app cache cannot destroy
/// a poster the user supplied.
pub fn persist_custom_image(app: &AppHandle, bytes: &[u8]) -> Result<String, String> {
    let sha = sha256_hex(bytes);
    let path = custom_image_path(app, &sha)?;
    if path.exists() {
        let valid = std::fs::read(&path)
            .map(|existing| {
                sha256_hex(&existing) == sha && media_metadata::is_supported_custom_image(&existing)
            })
            .unwrap_or(false);
        if valid {
            return Ok(sha);
        }
    }
    std::fs::write(&path, bytes)
        .map_err(|error| format!("Could not save the custom poster: {error}"))?;
    Ok(sha)
}

pub(crate) fn read_custom_image(app: &AppHandle, sha: &str) -> Option<Vec<u8>> {
    let path = custom_image_path(app, sha).ok()?;
    let bytes = std::fs::read(path).ok()?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_CUSTOM_IMAGE_BYTES {
        return None;
    }
    if !sha256_hex(&bytes).eq_ignore_ascii_case(sha)
        || !media_metadata::is_supported_custom_image(&bytes)
    {
        return None;
    }
    Some(bytes)
}

async fn stage_bytes(
    app: &AppHandle,
    folder: &str,
    file_name: &str,
    bytes: &[u8],
) -> Result<PathBuf, String> {
    use tokio::io::AsyncWriteExt;

    let root = app
        .path()
        .app_cache_dir()
        .map_err(|error| error.to_string())?
        .join("poster-sync-staging")
        .join(folder);
    tokio::fs::create_dir_all(&root)
        .await
        .map_err(|error| format!("Could not prepare poster sync staging: {error}"))?;

    for _ in 0..8 {
        let parent = root.join(format!("publish-{:032x}", rand::random::<u128>()));
        match tokio::fs::create_dir(&parent).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(format!("Could not reserve poster sync staging: {error}")),
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700))
                .await
                .map_err(|error| format!("Could not protect poster sync staging: {error}"))?;
        }
        let path = parent.join(file_name);
        let result = async {
            let mut file = tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .await
                .map_err(|error| format!("Could not create poster sync staging file: {error}"))?;
            file.write_all(bytes)
                .await
                .map_err(|error| format!("Could not write poster sync staging file: {error}"))?;
            file.flush()
                .await
                .map_err(|error| format!("Could not flush poster sync staging file: {error}"))?;
            Ok::<(), String>(())
        }
        .await;
        if let Err(error) = result {
            let _ = tokio::fs::remove_file(&path).await;
            let _ = tokio::fs::remove_dir(&parent).await;
            return Err(error);
        }
        return Ok(path);
    }
    Err("Unable to reserve a unique poster sync staging directory".to_string())
}

async fn upload_document(
    client: &Client,
    app: &AppHandle,
    peer: &Peer,
    folder: &str,
    file_name: &str,
    caption: &str,
    bytes: &[u8],
) -> Result<i32, String> {
    let path = stage_bytes(app, folder, file_name, bytes).await?;
    let result = async {
        let mut file = tokio::fs::File::open(&path)
            .await
            .map_err(|error| format!("Could not open poster sync staging file: {error}"))?;
        let uploaded = client
            .upload_stream(&mut file, bytes.len(), file_name.to_string())
            .await
            .map_err(map_error)?;
        let sent = client
            .send_message(peer, InputMessage::new().text(caption).file(uploaded))
            .await
            .map_err(map_error)?;
        Ok::<i32, String>(sent.id())
    }
    .await;
    let _ = tokio::fs::remove_file(&path).await;
    if let Some(parent) = path.parent() {
        let _ = tokio::fs::remove_dir(parent).await;
    }
    result
}

async fn download_document_bytes(
    client: &Client,
    media: &Media,
    max_bytes: u64,
) -> Result<Vec<u8>, String> {
    let mut data = Vec::new();
    let mut download = client.iter_download(media).chunk_size(64 * 1024);
    while let Some(chunk) = download.next().await.map_err(map_error)? {
        if data.len() as u64 + chunk.len() as u64 > max_bytes {
            return Err("Poster sync document exceeds the safety limit.".to_string());
        }
        data.extend_from_slice(&chunk);
    }
    if data.is_empty() {
        return Err("Poster sync document is empty.".to_string());
    }
    Ok(data)
}

async fn find_documents<F>(
    client: &Client,
    peer: &Peer,
    predicate: F,
    max_bytes: u64,
) -> Result<Vec<(i32, Vec<u8>)>, String>
where
    F: Fn(&str, &str) -> bool,
{
    let mut found = Vec::new();
    let mut messages = client.iter_messages(peer).limit(MAX_SCAN_MESSAGES);
    let mut scanned = 0usize;
    while let Some(message) = messages.next().await.map_err(map_error)? {
        scanned += 1;
        if scanned > MAX_SCAN_MESSAGES {
            break;
        }
        if let Some(Media::Document(document)) = message.media() {
            if predicate(document.name(), message.text()) {
                match download_document_bytes(client, &Media::Document(document), max_bytes).await {
                    Ok(bytes) => found.push((message.id(), bytes)),
                    Err(error) => log::warn!("Ignoring invalid poster sync document: {error}"),
                }
            }
        }
    }
    Ok(found)
}

async fn document_bytes_by_id<F>(
    client: &Client,
    peer: &Peer,
    message_id: i32,
    predicate: F,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>, String>
where
    F: Fn(&str, &str) -> bool,
{
    if message_id <= 0 {
        return Ok(None);
    }
    let messages = client
        .get_messages_by_id(peer, &[message_id])
        .await
        .map_err(map_error)?;
    let Some(Some(message)) = messages.into_iter().next() else {
        return Ok(None);
    };
    let Some(Media::Document(document)) = message.media() else {
        return Ok(None);
    };
    if !predicate(document.name(), message.text()) {
        return Ok(None);
    }
    download_document_bytes(client, &Media::Document(document), max_bytes)
        .await
        .map(Some)
        .or_else(|error| {
            log::warn!("Ignoring invalid poster sync document {message_id}: {error}");
            Ok(None)
        })
}

async fn find_custom_image_bytes(
    client: &Client,
    peer: &Peer,
    sha: &str,
    preferred_message_id: Option<i32>,
) -> Result<Option<Vec<u8>>, String> {
    let matches_sha = |name: &str, caption: &str| {
        custom_sha_from_document(name, caption).is_some_and(|found| found.eq_ignore_ascii_case(sha))
    };

    if let Some(message_id) = preferred_message_id {
        if let Some(bytes) = document_bytes_by_id(
            client,
            peer,
            message_id,
            matches_sha,
            MAX_CUSTOM_IMAGE_BYTES,
        )
        .await?
        {
            if sha256_hex(&bytes).eq_ignore_ascii_case(sha)
                && media_metadata::is_supported_custom_image(&bytes)
            {
                return Ok(Some(bytes));
            }
        }
    }

    let docs = find_documents(client, peer, matches_sha, MAX_CUSTOM_IMAGE_BYTES).await?;
    Ok(docs.into_iter().map(|(_, bytes)| bytes).find(|bytes| {
        sha256_hex(bytes).eq_ignore_ascii_case(sha)
            && media_metadata::is_supported_custom_image(bytes)
    }))
}

fn parse_json<T: for<'de> Deserialize<'de>>(bytes: &[u8], label: &str) -> Result<T, String> {
    serde_json::from_slice(bytes).map_err(|error| format!("Invalid {label}: {error}"))
}

fn load_config(
    conn: &sqlite::Connection,
    source_channel_id: i64,
) -> Result<Option<PosterSyncConfig>, String> {
    ensure_schema(conn)?;
    let mut statement = conn
        .prepare(
            "SELECT source_channel_id, source_peer_id, poster_channel_id, invite_link, role,
                    enabled, revision, content_hash, state, last_error, last_synced_at
             FROM poster_sync_config WHERE source_channel_id = ? LIMIT 1",
        )
        .map_err(|error: sqlite::Error| error.to_string())?;
    statement
        .bind((1, source_channel_id))
        .map_err(|error: sqlite::Error| error.to_string())?;
    if statement
        .next()
        .map_err(|error: sqlite::Error| error.to_string())?
        != SqliteState::Row
    {
        return Ok(None);
    }
    Ok(Some(PosterSyncConfig {
        source_channel_id: statement.read::<i64, _>(0).map_err(|e| e.to_string())?,
        source_peer_id: statement.read::<Option<i64>, _>(1).ok().flatten(),
        poster_channel_id: statement.read::<Option<i64>, _>(2).ok().flatten(),
        invite_link: statement.read::<Option<String>, _>(3).ok().flatten(),
        role: statement
            .read::<String, _>(4)
            .unwrap_or_else(|_| "member".to_string()),
        enabled: statement.read::<i64, _>(5).unwrap_or(1) != 0,
        revision: statement.read::<i64, _>(6).unwrap_or(0),
        content_hash: statement.read::<Option<String>, _>(7).ok().flatten(),
        state: statement
            .read::<String, _>(8)
            .unwrap_or_else(|_| "idle".to_string()),
        last_error: statement.read::<Option<String>, _>(9).ok().flatten(),
        last_synced_at: statement.read::<Option<i64>, _>(10).ok().flatten(),
    }))
}

fn save_config(conn: &sqlite::Connection, config: &PosterSyncConfig) -> Result<(), String> {
    let mut statement = conn
        .prepare(
            "INSERT INTO poster_sync_config (
                source_channel_id, source_peer_id, poster_channel_id, invite_link, role,
                enabled, revision, content_hash, state, last_error, last_synced_at, updated_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(source_channel_id) DO UPDATE SET
                source_peer_id=excluded.source_peer_id,
                poster_channel_id=excluded.poster_channel_id,
                invite_link=excluded.invite_link,
                role=excluded.role,
                enabled=excluded.enabled,
                revision=excluded.revision,
                content_hash=excluded.content_hash,
                state=excluded.state,
                last_error=excluded.last_error,
                last_synced_at=excluded.last_synced_at,
                updated_at=excluded.updated_at",
        )
        .map_err(|error: sqlite::Error| error.to_string())?;
    statement
        .bind((1, config.source_channel_id))
        .map_err(|e| e.to_string())?;
    statement
        .bind((2, config.source_peer_id))
        .map_err(|e| e.to_string())?;
    statement
        .bind((3, config.poster_channel_id))
        .map_err(|e| e.to_string())?;
    statement
        .bind((4, config.invite_link.as_deref()))
        .map_err(|e| e.to_string())?;
    statement
        .bind((5, config.role.as_str()))
        .map_err(|e| e.to_string())?;
    statement
        .bind((6, if config.enabled { 1_i64 } else { 0_i64 }))
        .map_err(|e| e.to_string())?;
    statement
        .bind((7, config.revision))
        .map_err(|e| e.to_string())?;
    statement
        .bind((8, config.content_hash.as_deref()))
        .map_err(|e| e.to_string())?;
    statement
        .bind((9, config.state.as_str()))
        .map_err(|e| e.to_string())?;
    statement
        .bind((10, config.last_error.as_deref()))
        .map_err(|e| e.to_string())?;
    statement
        .bind((11, config.last_synced_at))
        .map_err(|e| e.to_string())?;
    statement
        .bind((12, now_unix()))
        .map_err(|e| e.to_string())?;
    statement
        .next()
        .map_err(|error: sqlite::Error| error.to_string())?;
    Ok(())
}

fn config_status(
    conn: &sqlite::Connection,
    source_channel_id: i64,
    config: Option<&PosterSyncConfig>,
) -> Result<PosterSyncStatus, String> {
    // The local config may be absent on the owner device or carry a stale role
    // from a previous login. Resolve the real backing channel every time.
    let role = if require_owner(conn, source_channel_id).is_ok() {
        "owner"
    } else {
        "member"
    };
    let item_count = {
        let query = if role == "owner" {
            "SELECT COUNT(*) FROM media_metadata WHERE channel_id = ? AND match_state IN ('auto', 'manual', 'custom')"
        } else {
            "SELECT COUNT(*) FROM poster_sync_items WHERE source_channel_id = ?"
        };
        let mut statement = conn.prepare(query).map_err(|error| error.to_string())?;
        statement
            .bind((1, source_channel_id))
            .map_err(|error| error.to_string())?;
        statement.next().map_err(|error| error.to_string())?;
        statement.read::<i64, _>(0).unwrap_or(0)
    };
    Ok(match config {
        Some(config) => PosterSyncStatus {
            configured: true,
            enabled: config.enabled,
            role: role.to_string(),
            source_channel_id: config.source_channel_id,
            poster_channel_id: config.poster_channel_id,
            channel_local: config.source_peer_id.is_some()
                && config.poster_channel_id == config.source_peer_id,
            revision: config.revision,
            content_hash: config.content_hash.clone(),
            item_count,
            state: config.state.clone(),
            last_error: config.last_error.clone(),
            last_synced_at: config.last_synced_at,
        },
        None => PosterSyncStatus {
            configured: false,
            enabled: role == "owner",
            role: role.to_string(),
            source_channel_id,
            poster_channel_id: None,
            channel_local: false,
            revision: 0,
            content_hash: None,
            item_count,
            state: "idle".to_string(),
            last_error: None,
            last_synced_at: None,
        },
    })
}

fn portable_aliases(aliases: &[String], folder_id: i64, source_peer_id: i64) -> Vec<String> {
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    let local_msg_prefix = format!("msg:{folder_id}:");
    let local_name_prefix = format!("name:{folder_id}:");
    for alias in aliases {
        let mut values = vec![alias.clone()];
        if let Some(rest) = alias.strip_prefix(&local_msg_prefix) {
            values.push(format!("msg:{source_peer_id}:{rest}"));
        }
        if let Some(rest) = alias.strip_prefix(&local_name_prefix) {
            values.push(format!("name:{source_peer_id}:{rest}"));
        }
        for value in values {
            let portable = value.starts_with("lf:")
                || value.starts_with("stack:")
                || value.starts_with("msg:")
                || value.starts_with("name:");
            if portable && seen.insert(value.clone()) {
                result.push(value);
            }
        }
    }
    result.sort();
    result.truncate(MAX_ALIASES_PER_ITEM);
    result
}

/// Translate portable aliases back into this device's folder-scoped aliases.
/// A file's `msg:`/`name:` alias contains the local folder id, which differs
/// between devices even though it points at the same Telegram message.
fn localized_aliases(aliases: &[String], source_peer_id: i64, folder_id: i64) -> Vec<String> {
    let mut result = aliases.to_vec();
    let msg_prefix = format!("msg:{source_peer_id}:");
    let name_prefix = format!("name:{source_peer_id}:");
    for alias in aliases {
        if let Some(rest) = alias.strip_prefix(&msg_prefix) {
            result.push(format!("msg:{folder_id}:{rest}"));
        }
        if let Some(rest) = alias.strip_prefix(&name_prefix) {
            result.push(format!("name:{folder_id}:{rest}"));
        }
    }
    result.sort();
    result.dedup();
    result.truncate(MAX_ALIASES_PER_ITEM * 2);
    result
}

fn valid_custom_sha(sha: &str) -> bool {
    sha.len() == 64 && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn stored_custom_sha_for(conn: &sqlite::Connection, media_key: &str) -> Option<String> {
    let mut statement = conn
        .prepare("SELECT value FROM media_metadata_meta WHERE key = ? LIMIT 1")
        .ok()?;
    statement
        .bind((1, format!("custom-poster:{media_key}").as_str()))
        .ok()?;
    if statement.next().ok()? != SqliteState::Row {
        return None;
    }
    let sha = statement.read::<String, _>(0).ok()?;
    valid_custom_sha(&sha).then_some(sha)
}

fn synced_custom_sha_for(conn: &sqlite::Connection, media_key: &str) -> Option<String> {
    let mut statement = conn
        .prepare(
            "SELECT psi.item_json
             FROM poster_sync_items psi
             INNER JOIN media_metadata mm
                ON mm.media_key = psi.media_key
               AND mm.channel_id = psi.source_channel_id
             WHERE psi.media_key = ?
             ORDER BY psi.revision DESC, psi.applied_at DESC
             LIMIT 1",
        )
        .ok()?;
    statement.bind((1, media_key)).ok()?;
    if statement.next().ok()? != SqliteState::Row {
        return None;
    }

    let bytes = statement.read::<String, _>(0).ok()?;
    let item: serde_json::Value = serde_json::from_str(&bytes).ok()?;
    if item.get("key")?.as_str()? != media_key || item.get("matchState")?.as_str()? != "custom" {
        return None;
    }

    let sha = item.get("customSha256")?.as_str()?;
    valid_custom_sha(sha).then(|| sha.to_ascii_lowercase())
}

pub(crate) fn custom_sha_for(conn: &sqlite::Connection, media_key: &str) -> Option<String> {
    stored_custom_sha_for(conn, media_key).or_else(|| synced_custom_sha_for(conn, media_key))
}

fn set_custom_sha(
    conn: &sqlite::Connection,
    media_key: &str,
    sha: Option<&str>,
) -> Result<(), String> {
    if sha.is_none() || custom_sha_for(conn, media_key).as_deref() != sha {
        let message_key = format!("custom-poster-message:{media_key}");
        let mut statement = conn
            .prepare("DELETE FROM media_metadata_meta WHERE key = ?")
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .bind((1, message_key.as_str()))
            .map_err(|error| error.to_string())?;
        statement.next().map_err(|error| error.to_string())?;
    }

    let key = format!("custom-poster:{media_key}");
    let mut statement = conn
        .prepare(match sha {
            Some(_) => {
                "INSERT INTO media_metadata_meta(key, value) VALUES (?, ?)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value"
            }
            None => "DELETE FROM media_metadata_meta WHERE key = ?",
        })
        .map_err(|e: sqlite::Error| e.to_string())?;
    statement
        .bind((1, key.as_str()))
        .map_err(|e| e.to_string())?;
    if let Some(sha) = sha {
        statement.bind((2, sha)).map_err(|e| e.to_string())?;
    }
    statement.next().map_err(|e: sqlite::Error| e.to_string())?;
    Ok(())
}

fn custom_message_id_for(conn: &sqlite::Connection, media_key: &str) -> Option<i32> {
    let mut statement = conn
        .prepare("SELECT value FROM media_metadata_meta WHERE key = ? LIMIT 1")
        .ok()?;
    statement
        .bind((1, format!("custom-poster-message:{media_key}").as_str()))
        .ok()?;
    if statement.next().ok()? != SqliteState::Row {
        return None;
    }
    statement.read::<String, _>(0).ok()?.parse().ok()
}

fn set_custom_message_id(
    conn: &sqlite::Connection,
    media_key: &str,
    message_id: i32,
) -> Result<(), String> {
    let mut statement = conn
        .prepare(
            "INSERT INTO media_metadata_meta(key, value) VALUES (?, ?)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        )
        .map_err(|error: sqlite::Error| error.to_string())?;
    statement
        .bind((1, format!("custom-poster-message:{media_key}").as_str()))
        .map_err(|error| error.to_string())?;
    statement
        .bind((2, message_id.to_string().as_str()))
        .map_err(|error| error.to_string())?;
    statement
        .next()
        .map_err(|error: sqlite::Error| error.to_string())?;
    Ok(())
}

/// Recover a custom hash for posters created before the durable store existed.
fn recover_legacy_custom_sha(
    app: &AppHandle,
    conn: &sqlite::Connection,
    source_channel_id: i64,
) -> Result<(), String> {
    let keys: Vec<String> = {
        let mut statement = conn
            .prepare(
                "SELECT media_key FROM media_metadata
                  WHERE channel_id = ? AND match_state = 'custom'",
            )
            .map_err(|e: sqlite::Error| e.to_string())?;
        statement
            .bind((1, source_channel_id))
            .map_err(|e| e.to_string())?;
        let mut values = Vec::new();
        while statement.next().map_err(|e: sqlite::Error| e.to_string())? == SqliteState::Row {
            values.push(statement.read::<String, _>(0).map_err(|e| e.to_string())?);
        }
        values
    };
    for media_key in keys {
        if custom_sha_for(conn, &media_key).is_some() {
            continue;
        }
        let Some(bytes) = media_metadata::cached_custom_bytes(app, &media_key) else {
            continue;
        };
        let sha = persist_custom_image(app, &bytes)?;
        set_custom_sha(conn, &media_key, Some(&sha))?;
    }
    Ok(())
}

fn build_snapshot(
    conn: &sqlite::Connection,
    source_channel_id: i64,
    source_peer_id: i64,
    revision: i64,
) -> Result<PosterSnapshotV1, String> {
    let mut items = Vec::new();
    let mut statement = conn
        .prepare(
            "SELECT media_key FROM media_metadata
              WHERE channel_id = ? AND match_state IN ('auto', 'manual', 'custom')
              ORDER BY media_key ASC",
        )
        .map_err(|error: sqlite::Error| error.to_string())?;
    statement
        .bind((1, source_channel_id))
        .map_err(|error: sqlite::Error| error.to_string())?;
    let mut media_keys = Vec::new();
    while statement
        .next()
        .map_err(|error: sqlite::Error| error.to_string())?
        == SqliteState::Row
    {
        media_keys.push(statement.read::<String, _>(0).map_err(|e| e.to_string())?);
    }
    drop(statement);

    for media_key in media_keys {
        let Some(metadata) = media_metadata::load_metadata(conn, &media_key)? else {
            continue;
        };
        let mut aliases = Vec::new();
        let mut statement = conn
            .prepare(
                "SELECT alias FROM media_metadata_aliases WHERE media_key = ? ORDER BY alias ASC",
            )
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .bind((1, media_key.as_str()))
            .map_err(|e| e.to_string())?;
        while statement
            .next()
            .map_err(|error: sqlite::Error| error.to_string())?
            == SqliteState::Row
        {
            aliases.push(statement.read::<String, _>(0).map_err(|e| e.to_string())?);
        }
        drop(statement);

        items.push(PosterSnapshotItem {
            key: metadata.media_key.clone(),
            aliases: portable_aliases(&aliases, source_channel_id, source_peer_id),
            media_type: metadata.media_type,
            title: metadata.title,
            original_title: metadata.original_title,
            year: metadata.year,
            season: metadata.season,
            episode: metadata.episode,
            overview: metadata.overview.and_then(|overview| {
                let trimmed = overview.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.chars().take(MAX_SHARED_OVERVIEW_CHARS).collect())
                }
            }),
            poster_path: metadata.poster_path,
            backdrop_path: metadata.backdrop_path,
            genres: metadata.genres,
            runtime_minutes: metadata.runtime_minutes,
            rating: metadata.rating,
            vote_count: metadata.vote_count,
            tmdb_id: metadata.tmdb_id,
            match_state: metadata.match_state,
            match_confidence: metadata.match_confidence,
            custom_sha256: custom_sha_for(conn, &metadata.media_key),
            custom_message_id: None,
        });
    }

    items.sort_by(|left, right| left.key.cmp(&right.key));
    let content_hash = hash_items(&items);
    Ok(PosterSnapshotV1 {
        format: POSTER_FORMAT.to_string(),
        revision,
        source_channel_id,
        source_peer_id: Some(source_peer_id),
        created_at: now_unix(),
        content_hash,
        items,
    })
}

fn local_override_exists(
    conn: &sqlite::Connection,
    item: &PosterSnapshotItem,
    aliases: &[String],
) -> Result<bool, String> {
    let mut candidates = Vec::with_capacity(aliases.len() + 1);
    candidates.push(item.key.as_str());
    for alias in aliases {
        candidates.push(alias.as_str());
    }

    for candidate in candidates {
        let mut media_key: Option<String> = None;
        {
            let mut statement = conn
                .prepare("SELECT media_key FROM media_metadata_aliases WHERE alias = ? LIMIT 1")
                .map_err(|e: sqlite::Error| e.to_string())?;
            statement.bind((1, candidate)).map_err(|e| e.to_string())?;
            if statement.next().map_err(|e: sqlite::Error| e.to_string())? == SqliteState::Row {
                media_key = statement.read::<String, _>(0).ok();
            }
        }
        let Some(media_key) = media_key.or_else(|| Some(candidate.to_string())) else {
            continue;
        };
        let mut statement = conn
            .prepare(
                "SELECT sync_source, match_state FROM media_metadata WHERE media_key = ? LIMIT 1",
            )
            .map_err(|e: sqlite::Error| e.to_string())?;
        statement
            .bind((1, media_key.as_str()))
            .map_err(|e| e.to_string())?;
        if statement.next().map_err(|e: sqlite::Error| e.to_string())? == SqliteState::Row {
            let origin = statement
                .read::<String, _>("sync_source")
                .unwrap_or_else(|_| "local".to_string());
            let state = statement
                .read::<String, _>("match_state")
                .unwrap_or_default();
            if origin == "local" && (state == "manual" || state == "custom") {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn local_metadata_exists(
    conn: &sqlite::Connection,
    source_channel_id: i64,
    item: &PosterSnapshotItem,
    aliases: &[String],
) -> Result<bool, String> {
    let mut candidates = Vec::with_capacity(aliases.len() + 1);
    candidates.push(item.key.as_str());
    candidates.extend(aliases.iter().map(String::as_str));
    for candidate in candidates {
        let media_key = {
            let mut statement = conn
                .prepare("SELECT media_key FROM media_metadata_aliases WHERE alias = ? LIMIT 1")
                .map_err(|error| error.to_string())?;
            statement
                .bind((1, candidate))
                .map_err(|error| error.to_string())?;
            if statement.next().map_err(|error| error.to_string())? == SqliteState::Row {
                statement
                    .read::<String, _>(0)
                    .map_err(|error| error.to_string())?
            } else {
                candidate.to_string()
            }
        };
        let mut statement = conn
            .prepare(
                "SELECT 1 FROM media_metadata
                 WHERE media_key = ? AND channel_id = ? AND COALESCE(sync_source, 'local') != 'shared'
                 LIMIT 1",
            )
            .map_err(|error| error.to_string())?;
        statement
            .bind((1, media_key.as_str()))
            .map_err(|error| error.to_string())?;
        statement
            .bind((2, source_channel_id))
            .map_err(|error| error.to_string())?;
        if statement.next().map_err(|error| error.to_string())? == SqliteState::Row {
            return Ok(true);
        }
    }
    Ok(false)
}

fn snapshot_item_should_preserve_local_metadata(
    conn: &sqlite::Connection,
    role: &str,
    source_channel_id: i64,
    item: &PosterSnapshotItem,
    aliases: &[String],
) -> Result<bool, String> {
    if role == "owner" {
        // Owner devices may have different local databases. Preserve an owner's
        // local record when it exists, but import the snapshot on a fresh device.
        local_metadata_exists(conn, source_channel_id, item, aliases)
    } else {
        // Members may override a shared poster locally with an explicit choice.
        local_override_exists(conn, item, aliases)
    }
}

fn upsert_shared_metadata(
    conn: &sqlite::Connection,
    source_channel_id: i64,
    item: &PosterSnapshotItem,
    aliases: &[String],
    revision: i64,
) -> Result<(), String> {
    let _ = revision;
    let genres_json = serde_json::to_string(&item.genres)
        .map_err(|error| format!("Could not encode poster genres: {error}"))?;
    let metadata = MediaMetadata {
        media_key: item.key.clone(),
        media_type: item.media_type.clone(),
        title: item.title.clone(),
        original_title: item.original_title.clone(),
        year: item.year,
        season: item.season,
        episode: item.episode,
        overview: item.overview.clone(),
        poster_path: item.poster_path.clone(),
        backdrop_path: item.backdrop_path.clone(),
        genres: item.genres.clone(),
        runtime_minutes: item.runtime_minutes,
        rating: item.rating,
        vote_count: item.vote_count,
        tmdb_id: item.tmdb_id,
        match_state: item.match_state.clone(),
        match_confidence: item.match_confidence,
        updated_at: now_unix(),
    };

    {
        let mut statement = conn
            .prepare(
                "INSERT INTO media_metadata (
                    media_key, channel_id, media_type, title, original_title, year, season,
                    episode, overview, poster_path, backdrop_path, genres_json,
                    runtime_minutes, rating, vote_count, tmdb_id, match_state,
                    match_confidence, updated_at, sync_source
                 ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'shared')
                 ON CONFLICT(media_key) DO UPDATE SET
                    channel_id=excluded.channel_id,
                    media_type=excluded.media_type,
                    title=excluded.title,
                    original_title=excluded.original_title,
                    year=excluded.year,
                    season=excluded.season,
                    episode=excluded.episode,
                    overview=excluded.overview,
                    poster_path=excluded.poster_path,
                    backdrop_path=excluded.backdrop_path,
                    genres_json=excluded.genres_json,
                    runtime_minutes=excluded.runtime_minutes,
                    rating=excluded.rating,
                    vote_count=excluded.vote_count,
                    tmdb_id=excluded.tmdb_id,
                    match_state=excluded.match_state,
                    match_confidence=excluded.match_confidence,
                    updated_at=excluded.updated_at,
                    sync_source='shared'",
            )
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .bind((1, metadata.media_key.as_str()))
            .map_err(|e| e.to_string())?;
        statement
            .bind((2, source_channel_id))
            .map_err(|e| e.to_string())?;
        statement
            .bind((3, metadata.media_type.as_str()))
            .map_err(|e| e.to_string())?;
        statement
            .bind((4, metadata.title.as_str()))
            .map_err(|e| e.to_string())?;
        statement
            .bind((5, metadata.original_title.as_deref()))
            .map_err(|e| e.to_string())?;
        statement
            .bind((6, metadata.year.map(i64::from)))
            .map_err(|e| e.to_string())?;
        statement
            .bind((7, metadata.season.map(i64::from)))
            .map_err(|e| e.to_string())?;
        statement
            .bind((8, metadata.episode.map(i64::from)))
            .map_err(|e| e.to_string())?;
        statement
            .bind((9, metadata.overview.as_deref()))
            .map_err(|e| e.to_string())?;
        statement
            .bind((10, metadata.poster_path.as_deref()))
            .map_err(|e| e.to_string())?;
        statement
            .bind((11, metadata.backdrop_path.as_deref()))
            .map_err(|e| e.to_string())?;
        statement
            .bind((12, genres_json.as_str()))
            .map_err(|e| e.to_string())?;
        statement
            .bind((13, metadata.runtime_minutes.map(i64::from)))
            .map_err(|e| e.to_string())?;
        statement
            .bind((14, metadata.rating))
            .map_err(|e| e.to_string())?;
        statement
            .bind((15, metadata.vote_count))
            .map_err(|e| e.to_string())?;
        statement
            .bind((16, metadata.tmdb_id))
            .map_err(|e| e.to_string())?;
        statement
            .bind((17, metadata.match_state.as_str()))
            .map_err(|e| e.to_string())?;
        statement
            .bind((18, metadata.match_confidence))
            .map_err(|e| e.to_string())?;
        statement
            .bind((19, metadata.updated_at))
            .map_err(|e| e.to_string())?;
        statement
            .next()
            .map_err(|error: sqlite::Error| error.to_string())?;
    }

    let mut all_aliases = vec![item.key.clone()];
    all_aliases.extend(aliases.iter().cloned());
    all_aliases.sort();
    all_aliases.dedup();
    for alias in all_aliases {
        if alias.len() > 512 {
            continue;
        }
        let mut statement = conn
            .prepare(
                "INSERT INTO media_metadata_aliases (alias, media_key) VALUES (?, ?)
                 ON CONFLICT(alias) DO UPDATE SET media_key=excluded.media_key",
            )
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .bind((1, alias.as_str()))
            .map_err(|e| e.to_string())?;
        statement
            .bind((2, item.key.as_str()))
            .map_err(|e| e.to_string())?;
        statement
            .next()
            .map_err(|error: sqlite::Error| error.to_string())?;
    }

    set_custom_sha(conn, &item.key, item.custom_sha256.as_deref())?;
    if let Some(message_id) = item.custom_message_id {
        set_custom_message_id(conn, &item.key, message_id)?;
    }
    record_poster_sync_item(conn, source_channel_id, item, revision)?;
    Ok(())
}

fn record_poster_sync_item(
    conn: &sqlite::Connection,
    source_channel_id: i64,
    item: &PosterSnapshotItem,
    revision: i64,
) -> Result<(), String> {
    let mut statement = conn
        .prepare(
            "INSERT INTO poster_sync_items (source_channel_id, media_key, item_json, revision, content_hash, applied_at)
             VALUES (?, ?, ?, ?, ?, ?)
             ON CONFLICT(source_channel_id, media_key) DO UPDATE SET
                item_json=excluded.item_json,
                revision=excluded.revision,
                content_hash=excluded.content_hash,
                applied_at=excluded.applied_at",
        )
        .map_err(|error| error.to_string())?;
    let item_json = serde_json::to_string(item)
        .map_err(|error| format!("Could not store poster sync item: {error}"))?;
    statement
        .bind((1, source_channel_id))
        .map_err(|error| error.to_string())?;
    statement
        .bind((2, item.key.as_str()))
        .map_err(|error| error.to_string())?;
    statement
        .bind((3, item_json.as_str()))
        .map_err(|error| error.to_string())?;
    statement
        .bind((4, revision))
        .map_err(|error| error.to_string())?;
    statement
        .bind((5, snapshot_item_hash(item).as_str()))
        .map_err(|error| error.to_string())?;
    statement
        .bind((6, now_unix()))
        .map_err(|error| error.to_string())?;
    statement.next().map_err(|error| error.to_string())?;
    Ok(())
}

fn snapshot_item_hash(item: &PosterSnapshotItem) -> String {
    let mut clone = item.clone();
    clone.custom_message_id = None;
    sha256_hex(&serde_json::to_vec(&clone).unwrap_or_default())
}

fn delete_shared_metadata(conn: &sqlite::Connection, media_key: &str) -> Result<(), String> {
    let origin = {
        let mut statement = conn
            .prepare("SELECT sync_source FROM media_metadata WHERE media_key = ? LIMIT 1")
            .map_err(|e: sqlite::Error| e.to_string())?;
        statement.bind((1, media_key)).map_err(|e| e.to_string())?;
        if statement.next().map_err(|e: sqlite::Error| e.to_string())? != SqliteState::Row {
            None
        } else {
            Some(
                statement
                    .read::<String, _>("sync_source")
                    .unwrap_or_else(|_| "local".to_string()),
            )
        }
    };
    if origin.as_deref() == Some("shared") {
        media_metadata::delete_metadata(conn, media_key)?;
    }
    Ok(())
}

async fn custom_images_by_message_id(
    client: &Client,
    poster_peer: &Peer,
    items: &[PosterSnapshotItem],
    missing_shas: &HashSet<String>,
) -> Result<HashMap<String, Vec<u8>>, String> {
    let candidates: Vec<(&PosterSnapshotItem, i32)> = items
        .iter()
        .filter_map(|item| {
            if item.match_state != "custom" {
                return None;
            }
            let sha = item.custom_sha256.as_deref()?.to_ascii_lowercase();
            if !missing_shas.contains(&sha) {
                return None;
            }
            Some((item, item.custom_message_id?))
        })
        .collect();

    let mut found = HashMap::new();
    for chunk in candidates.chunks(100) {
        let ids: Vec<i32> = chunk
            .iter()
            .map(|(_, message_id)| *message_id)
            .filter(|id| *id > 0)
            .collect();
        if ids.is_empty() {
            continue;
        }
        let messages = client
            .get_messages_by_id(poster_peer, &ids)
            .await
            .map_err(map_error)?;
        for ((item, _), message) in chunk.iter().zip(messages) {
            let Some(message) = message else {
                continue;
            };
            let Some(Media::Document(document)) = message.media() else {
                continue;
            };
            let Some(expected_sha) = item.custom_sha256.as_deref() else {
                continue;
            };
            if !custom_sha_from_document(document.name(), message.text())
                .is_some_and(|found| found.eq_ignore_ascii_case(expected_sha))
            {
                continue;
            }
            let bytes = match download_document_bytes(
                client,
                &Media::Document(document),
                MAX_CUSTOM_IMAGE_BYTES,
            )
            .await
            {
                Ok(bytes) => bytes,
                Err(error) => {
                    log::warn!(
                        "Could not retrieve shared custom poster {}: {error}",
                        item.key
                    );
                    continue;
                }
            };
            if media_metadata::is_supported_custom_image(&bytes)
                && sha256_hex(&bytes).eq_ignore_ascii_case(expected_sha)
            {
                found
                    .entry(expected_sha.to_ascii_lowercase())
                    .or_insert(bytes);
            }
        }
    }
    Ok(found)
}

fn snapshot_apply_is_current(
    config: &PosterSyncConfig,
    snapshot: &PosterSnapshotV1,
    force: bool,
    custom_images_available: bool,
) -> bool {
    !force
        && custom_images_available
        && config.state == "synced"
        && snapshot.revision <= config.revision
        && config.content_hash.as_deref() == Some(snapshot.content_hash.as_str())
}

async fn apply_snapshot(
    app: &AppHandle,
    db: &DbConnection,
    client: &Client,
    poster_peer: &Peer,
    config: &PosterSyncConfig,
    snapshot: &PosterSnapshotV1,
) -> Result<(), String> {
    validate_snapshot(snapshot)?;
    validate_snapshot_source(
        snapshot,
        Some(config.source_channel_id),
        config.source_peer_id,
    )?;
    if snapshot.revision < config.revision {
        return Err(format!(
            "Refusing to replace poster revision {} with older revision {}.",
            config.revision, snapshot.revision
        ));
    }

    let mut missing_custom_shas = HashSet::new();
    for item in &snapshot.items {
        if item.match_state != "custom" {
            continue;
        }
        if let Some(sha) = item.custom_sha256.as_deref() {
            if read_custom_image(app, sha).is_none() {
                missing_custom_shas.insert(sha.to_ascii_lowercase());
            }
        }
    }

    // Prefer direct Telegram message IDs, then retain hash-based discovery
    // for older snapshots that did not carry image message references.
    let mut downloaded_custom_images =
        custom_images_by_message_id(client, poster_peer, &snapshot.items, &missing_custom_shas)
            .await?;
    let remaining_shas: HashSet<String> = missing_custom_shas
        .difference(&downloaded_custom_images.keys().cloned().collect())
        .cloned()
        .collect();
    if !remaining_shas.is_empty() {
        let docs = find_documents(
            client,
            poster_peer,
            |name, caption| {
                custom_sha_from_document(name, caption)
                    .is_some_and(|found| remaining_shas.contains(&found.to_ascii_lowercase()))
            },
            MAX_CUSTOM_IMAGE_BYTES,
        )
        .await?;
        for (_, bytes) in docs {
            if !media_metadata::is_supported_custom_image(&bytes) {
                continue;
            }
            let sha = sha256_hex(&bytes);
            if remaining_shas.contains(&sha) {
                downloaded_custom_images.entry(sha).or_insert(bytes);
            }
        }
    }

    let mut usable_items = Vec::new();
    let mut missing_custom_items_to_track = Vec::new();
    let mut custom_keys_to_clear = Vec::new();
    let mut missing_custom_count = 0usize;
    for item in &snapshot.items {
        if item.match_state == "custom" {
            let Some(sha) = item.custom_sha256.as_deref() else {
                missing_custom_count += 1;
                missing_custom_items_to_track.push(item.clone());
                continue;
            };
            if read_custom_image(app, sha).is_none() {
                let normalized = sha.to_ascii_lowercase();
                if let Some(bytes) = downloaded_custom_images.get(&normalized) {
                    let _ = persist_custom_image(app, bytes)?;
                }
            }
            if read_custom_image(app, sha).is_none() {
                // Keep the previous poster rather than replacing it with a
                // broken custom item, and retry this snapshot on the next poll.
                missing_custom_count += 1;
                log::warn!(
                    "Skipping shared custom poster {}: image unavailable",
                    item.key
                );
            } else {
                custom_keys_to_clear.push(item.key.clone());
                usable_items.push(item.clone());
            }
        } else {
            usable_items.push(item.clone());
        }
    }

    {
        let conn = db.lock().map_err(|_| "DB poisoned".to_string())?;
        ensure_schema(&conn)?;
        conn.execute("BEGIN")
            .map_err(|e: sqlite::Error| e.to_string())?;
        let result = (|| -> Result<(), String> {
            let mut previous_keys = Vec::new();
            {
                let mut statement = conn
                    .prepare("SELECT media_key FROM poster_sync_items WHERE source_channel_id = ?")
                    .map_err(|e: sqlite::Error| e.to_string())?;
                statement
                    .bind((1, config.source_channel_id))
                    .map_err(|e| e.to_string())?;
                while statement.next().map_err(|e: sqlite::Error| e.to_string())?
                    == SqliteState::Row
                {
                    previous_keys.push(statement.read::<String, _>(0).map_err(|e| e.to_string())?);
                }
            }
            let current_keys: HashSet<&str> = snapshot
                .items
                .iter()
                .map(|item| item.key.as_str())
                .collect();
            for key in previous_keys {
                if current_keys.contains(key.as_str()) {
                    continue;
                }
                delete_shared_metadata(&conn, &key)?;
                let mut statement = conn
                    .prepare(
                        "DELETE FROM poster_sync_items WHERE source_channel_id = ? AND media_key = ?",
                    )
                    .map_err(|e: sqlite::Error| e.to_string())?;
                statement
                    .bind((1, config.source_channel_id))
                    .map_err(|e| e.to_string())?;
                statement
                    .bind((2, key.as_str()))
                    .map_err(|e| e.to_string())?;
                statement.next().map_err(|e: sqlite::Error| e.to_string())?;
            }

            let source_peer_id = config.source_peer_id.unwrap_or(
                snapshot
                    .source_peer_id
                    .unwrap_or(snapshot.source_channel_id),
            );
            for item in &missing_custom_items_to_track {
                record_poster_sync_item(&conn, config.source_channel_id, item, snapshot.revision)?;
            }
            for item in &usable_items {
                let aliases =
                    localized_aliases(&item.aliases, source_peer_id, config.source_channel_id);
                let preserve_local = snapshot_item_should_preserve_local_metadata(
                    &conn,
                    &config.role,
                    config.source_channel_id,
                    item,
                    &aliases,
                )?;
                if preserve_local {
                    // Owner-local metadata is authoritative for current snapshots.
                    // Legacy archive migration may fill gaps, but never overwrite
                    // anything already recorded locally on the owner device.
                    // Members retain their explicit manual/custom overrides.
                    record_poster_sync_item(
                        &conn,
                        config.source_channel_id,
                        item,
                        snapshot.revision,
                    )?;
                    continue;
                }
                upsert_shared_metadata(
                    &conn,
                    config.source_channel_id,
                    item,
                    &aliases,
                    snapshot.revision,
                )?;
            }

            let mut next = config.clone();
            next.revision = snapshot.revision.max(config.revision);
            next.content_hash = Some(snapshot.content_hash.clone());
            if missing_custom_count == 0 {
                next.state = "synced".to_string();
                next.last_error = None;
                next.last_synced_at = Some(now_unix());
            } else {
                next.state = "partial".to_string();
                next.last_error = Some(format!(
                    "{missing_custom_count} shared custom poster image(s) are unavailable on this device. TeraRelay will retry automatically."
                ));
            }
            save_config(&conn, &next)?;
            Ok(())
        })();
        match result {
            Ok(()) => conn
                .execute("COMMIT")
                .map_err(|e: sqlite::Error| e.to_string())?,
            Err(error) => {
                let _ = conn.execute("ROLLBACK");
                return Err(error);
            }
        }
    }

    for media_key in custom_keys_to_clear {
        media_metadata::delete_artwork_cache(app, &media_key)?;
    }
    Ok(())
}

/// A channel with nothing pinned makes `channels.getMessages` return
/// MESSAGE_IDS_EMPTY. That is "no pinned message", not a setup failure.
async fn pinned_message(client: &Client, peer: &Peer) -> Result<Option<Message>, String> {
    match client.get_pinned_message(peer).await {
        Ok(message) => Ok(message),
        Err(error) => {
            let message = map_error(error);
            if message.contains("MESSAGE_IDS_EMPTY") {
                Ok(None)
            } else {
                Err(message)
            }
        }
    }
}

async fn latest_owner(client: &Client, peer: &Peer) -> Result<Option<PosterDataOwnerV1>, String> {
    if let Some(message) = pinned_message(client, peer).await? {
        if let Some(Media::Document(document)) = message.media() {
            if is_owner_document(document.name(), message.text()) {
                if let Ok(bytes) =
                    download_document_bytes(client, &Media::Document(document), MAX_SETUP_BYTES)
                        .await
                {
                    if let Ok(owner) =
                        parse_json::<PosterDataOwnerV1>(&bytes, "legacy poster archive owner")
                    {
                        if validate_owner(&owner).is_ok() {
                            return Ok(Some(owner));
                        }
                    }
                }
            }
        }
    }
    Ok(None)
}

async fn legacy_poster_data_sources(client: &Client, peer: &Peer) -> Result<HashSet<i64>, String> {
    let mut sources = HashSet::new();
    let mut messages = client.iter_messages(peer).limit(MAX_SCAN_MESSAGES);
    let mut scanned = 0usize;
    while let Some(message) = messages.next().await.map_err(map_error)? {
        scanned += 1;
        if let Some(Media::Document(document)) = message.media() {
            if is_snapshot_document(document.name(), message.text()) {
                let bytes = match download_document_bytes(
                    client,
                    &Media::Document(document),
                    MAX_SNAPSHOT_BYTES,
                )
                .await
                {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        log::warn!("Ignoring invalid legacy poster snapshot: {error}");
                        continue;
                    }
                };
                if let Ok(snapshot) = parse_json::<PosterSnapshotV1>(&bytes, "poster snapshot") {
                    if validate_snapshot(&snapshot).is_ok() {
                        sources.insert(snapshot.source_channel_id);
                    }
                }
            }
        }
    }
    if scanned >= MAX_SCAN_MESSAGES {
        return Err(
            "Legacy poster archive is too large to verify safely; migration was stopped without changing its contents."
                .to_string(),
        );
    }
    Ok(sources)
}

async fn verify_poster_data_owner(
    client: &Client,
    poster_peer: &Peer,
    source_peer_id: i64,
) -> Result<bool, String> {
    if let Some(owner) = latest_owner(client, poster_peer).await? {
        if owner.source_channel_id != source_peer_id {
            return Err(
                "This legacy poster archive belongs to a different content channel and cannot be migrated here."
                    .to_string(),
            );
        }
        // A pinned marker is only written after the legacy history has been
        // checked, so subsequent boots need not rescan the entire archive.
        return Ok(true);
    }

    let legacy_sources = legacy_poster_data_sources(client, poster_peer).await?;
    if !legacy_sources.is_empty() && !legacy_sources.contains(&source_peer_id) {
        return Err(
            "This legacy poster archive does not contain this content channel.".to_string(),
        );
    }
    // Mixed legacy archives are read safely: snapshot selection is restricted
    // to this exact Telegram source id, and custom images are hash-verified.
    // The old archive is never modified by this migration path.
    Ok(false)
}

async fn latest_setup(
    client: &Client,
    peer: &Peer,
    source_channel_id: i64,
    source_peer_id: i64,
) -> Result<Option<PosterSyncSetupV1>, String> {
    // One Telegram channel can back many logical TeraRelay views. A pinned
    // setup marker therefore cannot identify the correct view on its own.
    // Scan bounded setup documents and select only this logical channel's marker.
    let docs = find_documents(client, peer, is_setup_document, MAX_SETUP_BYTES).await?;
    let mut best: Option<(i64, i32, PosterSyncSetupV1)> = None;
    for (message_id, bytes) in docs {
        let setup: PosterSyncSetupV1 = match parse_json(&bytes, "poster setup") {
            Ok(setup) => setup,
            Err(error) => {
                log::warn!("Ignoring invalid poster setup document: {error}");
                continue;
            }
        };
        if validate_setup_source(&setup, source_channel_id, source_peer_id).is_err() {
            continue;
        }
        let is_newer = best.as_ref().is_none_or(|(revision, best_id, _)| {
            setup.revision > *revision || (setup.revision == *revision && message_id > *best_id)
        });
        if is_newer {
            best = Some((setup.revision, message_id, setup));
        }
    }
    Ok(best.map(|(_, _, setup)| setup))
}

async fn snapshot_by_setup_reference(
    client: &Client,
    peer: &Peer,
    setup: &PosterSyncSetupV1,
    expected_source_channel_id: i64,
    expected_source_peer_id: i64,
) -> Result<Option<PosterSnapshotV1>, String> {
    let Some(message_id) = setup.snapshot_message_id else {
        return Ok(None);
    };
    let Some(bytes) = document_bytes_by_id(
        client,
        peer,
        message_id,
        is_snapshot_document,
        MAX_SNAPSHOT_BYTES,
    )
    .await?
    else {
        return Ok(None);
    };
    let snapshot: PosterSnapshotV1 = match parse_json(&bytes, "poster snapshot") {
        Ok(snapshot) => snapshot,
        Err(error) => {
            log::warn!("Ignoring referenced poster snapshot: {error}");
            return Ok(None);
        }
    };
    if validate_snapshot(&snapshot).is_err()
        || validate_snapshot_source(
            &snapshot,
            Some(expected_source_channel_id),
            Some(expected_source_peer_id),
        )
        .is_err()
        || Some(snapshot.revision) != setup.snapshot_revision
    {
        log::warn!("Referenced poster snapshot did not match its setup marker.");
        return Ok(None);
    }
    if setup.snapshot_part_message_ids.is_empty() {
        if Some(snapshot.content_hash.as_str()) != setup.snapshot_hash.as_deref() {
            log::warn!("Referenced poster snapshot did not match its setup marker.");
            return Ok(None);
        }
        return Ok(Some(snapshot));
    }
    if setup.snapshot_part_hash.as_deref() != Some(snapshot.content_hash.as_str()) {
        log::warn!("Referenced poster snapshot did not match its setup marker.");
        return Ok(None);
    }

    let mut items = snapshot.items.clone();
    for message_id in &setup.snapshot_part_message_ids {
        let Some(bytes) = document_bytes_by_id(
            client,
            peer,
            *message_id,
            is_snapshot_document,
            MAX_SNAPSHOT_BYTES,
        )
        .await?
        else {
            log::warn!("A later poster snapshot part is missing.");
            return Ok(None);
        };
        let part: PosterSnapshotV1 = match parse_json(&bytes, "poster snapshot") {
            Ok(part) => part,
            Err(error) => {
                log::warn!("Ignoring an invalid poster snapshot part: {error}");
                return Ok(None);
            }
        };
        if validate_snapshot(&part).is_err()
            || validate_snapshot_source(
                &part,
                Some(expected_source_channel_id),
                Some(expected_source_peer_id),
            )
            .is_err()
            || part.revision != snapshot.revision
        {
            log::warn!("A later poster snapshot part did not match the first part.");
            return Ok(None);
        }
        items.extend(part.items);
    }
    let merged = snapshot_with_items(&snapshot, items);
    if Some(merged.content_hash.as_str()) != setup.snapshot_hash.as_deref() {
        log::warn!("Combined poster snapshot did not match its setup checksum.");
        return Ok(None);
    }
    Ok(Some(merged))
}

async fn latest_snapshot(
    client: &Client,
    peer: &Peer,
    expected_source_channel_id: i64,
    expected_source_peer_id: i64,
) -> Result<Option<PosterSnapshotV1>, String> {
    // Successful publishes pin a setup marker that references the active
    // snapshot. This bounded history check is only for unpinned/interrupted
    // publishes and old installations; downloading every historical snapshot
    // on each publish would make channel sync progressively slower forever.
    let mut messages = client.iter_messages(peer).limit(MAX_SCAN_MESSAGES);
    let mut candidates = 0usize;
    let mut best: Option<(i64, i32, PosterSnapshotV1)> = None;
    while let Some(message) = messages.next().await.map_err(map_error)? {
        let Some(Media::Document(document)) = message.media() else {
            continue;
        };
        if !is_snapshot_document(document.name(), message.text()) {
            continue;
        }
        candidates += 1;
        let bytes =
            match download_document_bytes(client, &Media::Document(document), MAX_SNAPSHOT_BYTES)
                .await
            {
                Ok(bytes) => bytes,
                Err(error) => {
                    log::warn!("Ignoring invalid poster snapshot: {error}");
                    if candidates >= MAX_RECENT_SNAPSHOT_CANDIDATES {
                        break;
                    }
                    continue;
                }
            };
        let snapshot: PosterSnapshotV1 = match parse_json(&bytes, "poster snapshot") {
            Ok(snapshot) => snapshot,
            Err(error) => {
                log::warn!("Ignoring invalid poster snapshot: {error}");
                if candidates >= MAX_RECENT_SNAPSHOT_CANDIDATES {
                    break;
                }
                continue;
            }
        };
        if validate_snapshot(&snapshot).is_err()
            || validate_snapshot_source(
                &snapshot,
                Some(expected_source_channel_id),
                Some(expected_source_peer_id),
            )
            .is_err()
        {
            if candidates >= MAX_RECENT_SNAPSHOT_CANDIDATES {
                break;
            }
            continue;
        }
        let is_newer = best.as_ref().is_none_or(|(revision, best_id, _)| {
            snapshot.revision > *revision
                || (snapshot.revision == *revision && message.id() > *best_id)
        });
        if is_newer {
            best = Some((snapshot.revision, message.id(), snapshot));
        }
        if candidates >= MAX_RECENT_SNAPSHOT_CANDIDATES {
            break;
        }
    }
    Ok(best.map(|(_, _, snapshot)| snapshot))
}

async fn publish_setup_marker(
    client: &Client,
    app: &AppHandle,
    source_peer: &Peer,
    setup: &PosterSyncSetupV1,
) -> Result<i32, String> {
    validate_setup(setup)?;
    let bytes = serde_json::to_vec(setup)
        .map_err(|error| format!("Could not encode poster setup: {error}"))?;
    upload_document(
        client,
        app,
        source_peer,
        "setup",
        SETUP_FILE,
        &format!(
            "{SETUP_CAPTION}:{}:{}",
            setup.source_channel_id.unwrap_or_default(),
            setup.revision
        ),
        &bytes,
    )
    .await
}

fn record_error(db: &DbConnection, source_channel_id: i64, error: &str) {
    if let Ok(conn) = db.lock() {
        if let Ok(Some(mut config)) = load_config(&conn, source_channel_id) {
            config.state = "error".to_string();
            config.last_error = Some(error.to_string());
            let _ = save_config(&conn, &config);
        }
    }
}

#[tauri::command]
pub fn cmd_poster_sync_status(
    folder_id: i64,
    db_pool: State<'_, DbConnection>,
) -> Result<PosterSyncStatus, String> {
    let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
    ensure_schema(&conn)?;
    let config = load_config(&conn, folder_id)?;
    config_status(&conn, folder_id, config.as_ref())
}

#[tauri::command]
pub fn cmd_poster_sync_disable(
    folder_id: i64,
    db_pool: State<'_, DbConnection>,
) -> Result<PosterSyncStatus, String> {
    let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
    ensure_schema(&conn)?;
    require_owner(&conn, folder_id)?;
    let mut config = load_config(&conn, folder_id)?.unwrap_or(PosterSyncConfig {
        source_channel_id: folder_id,
        source_peer_id: None,
        poster_channel_id: None,
        invite_link: None,
        role: "member".to_string(),
        enabled: false,
        revision: 0,
        content_hash: None,
        state: "idle".to_string(),
        last_error: None,
        last_synced_at: None,
    });
    config.enabled = false;
    config.state = "idle".to_string();
    config.last_error = None;
    save_config(&conn, &config)?;
    config_status(&conn, folder_id, Some(&config))
}

#[tauri::command]
pub async fn cmd_poster_sync_configure(
    folder_id: i64,
    app: AppHandle,
    state: State<'_, TelegramState>,
    db_pool: State<'_, DbConnection>,
) -> Result<PosterSyncStatus, String> {
    let _guard = sync_lock().lock().await;
    let db = db_pool.inner().clone();
    {
        let conn = db.lock().map_err(|_| "DB poisoned".to_string())?;
        ensure_schema(&conn)?;
        require_owner(&conn, folder_id)?;
        recover_legacy_custom_sha(&app, &conn, folder_id)?;
    }
    let client = state
        .client
        .lock()
        .await
        .clone()
        .ok_or_else(|| "Telegram client is not connected".to_string())?;
    let source_peer = resolve_peer(&client, Some(folder_id), &state.peer_cache).await?;
    let source_peer_id = peer_raw_id(&source_peer)
        .ok_or_else(|| "This channel cannot be used for shared posters.".to_string())?;
    let previous_config = {
        let conn = db.lock().map_err(|_| "DB poisoned".to_string())?;
        load_config(&conn, folder_id)?
    };

    let result = async {
        let previous_setup = latest_setup(&client, &source_peer, folder_id, source_peer_id).await?;
        let legacy_reference = previous_setup
            .as_ref()
            .and_then(|setup| {
                if setup.format == LEGACY_POSTER_FORMAT && setup.poster_channel_id != source_peer_id
                {
                    Some((setup.poster_channel_id, setup.invite_link.clone()))
                } else {
                    setup
                        .legacy_poster_channel_id
                        .zip(setup.legacy_invite_link.clone())
                }
            })
            .or_else(|| {
                previous_config.as_ref().and_then(|config| {
                    config
                        .poster_channel_id
                        .filter(|id| *id != source_peer_id)
                        .zip(config.invite_link.clone())
                })
            });
        let setup = PosterSyncSetupV1 {
            format: POSTER_SETUP_FORMAT.to_string(),
            source_channel_id: Some(folder_id),
            poster_channel_id: source_peer_id,
            invite_link: String::new(),
            revision: previous_setup
                .as_ref()
                .map_or(now_unix().max(1), |current| {
                    current.revision.saturating_add(1)
                }),
            created_at: now_unix(),
            snapshot_message_id: None,
            snapshot_revision: None,
            snapshot_hash: None,
            legacy_poster_channel_id: legacy_reference.as_ref().map(|(id, _)| *id),
            legacy_invite_link: legacy_reference.map(|(_, link)| link),
            snapshot_part_message_ids: Vec::new(),
            snapshot_part_hash: None,
            tmdb_api_key: {
                let conn = db.lock().map_err(|_| "DB poisoned".to_string())?;
                media_metadata::shareable_tmdb_api_key(&app, &conn)
            },
        };
        publish_setup_marker(&client, &app, &source_peer, &setup).await?;

        let status = {
            let conn = db.lock().map_err(|_| "DB poisoned".to_string())?;
            let mut config = load_config(&conn, folder_id)?.unwrap_or(PosterSyncConfig {
                source_channel_id: folder_id,
                source_peer_id: Some(source_peer_id),
                poster_channel_id: Some(source_peer_id),
                invite_link: None,
                role: "owner".to_string(),
                enabled: true,
                revision: 0,
                content_hash: None,
                state: "configured".to_string(),
                last_error: None,
                last_synced_at: None,
            });
            config.source_peer_id = Some(source_peer_id);
            config.poster_channel_id = Some(source_peer_id);
            config.invite_link = None;
            config.role = "owner".to_string();
            config.enabled = true;
            config.state = "configured".to_string();
            config.last_error = None;
            save_config(&conn, &config)?;
            config_status(&conn, folder_id, Some(&config))?
        };

        Ok::<PosterSyncStatus, String>(status)
    }
    .await;

    match result {
        Ok(status) => Ok(status),
        Err(error) => {
            record_error(&db, folder_id, &error);
            Err(error)
        }
    }
}

#[tauri::command]
pub async fn cmd_poster_sync_publish(
    folder_id: i64,
    app: AppHandle,
    state: State<'_, TelegramState>,
    db_pool: State<'_, DbConnection>,
) -> Result<PosterSyncStatus, String> {
    let _guard = sync_lock().lock().await;
    let db = db_pool.inner().clone();
    {
        let conn = db.lock().map_err(|_| "DB poisoned".to_string())?;
        ensure_schema(&conn)?;
        require_owner(&conn, folder_id)?;
        recover_legacy_custom_sha(&app, &conn, folder_id)?;
    }
    let config = {
        let conn = db.lock().map_err(|_| "DB poisoned".to_string())?;
        load_config(&conn, folder_id)?
            .ok_or_else(|| "Enable poster sharing for this channel first.".to_string())?
    };
    if !config.enabled {
        let conn = db.lock().map_err(|_| "DB poisoned".to_string())?;
        return config_status(&conn, folder_id, Some(&config));
    }
    let client = state
        .client
        .lock()
        .await
        .clone()
        .ok_or_else(|| "Telegram client is not connected".to_string())?;
    let source_peer = resolve_peer(&client, Some(folder_id), &state.peer_cache).await?;
    let source_peer_id = peer_raw_id(&source_peer)
        .ok_or_else(|| "This channel cannot be used for shared posters.".to_string())?;
    let poster_peer = source_peer.clone();

    let result = async {
        let existing_setup =
            latest_setup(&client, &source_peer, folder_id, source_peer_id).await?;
        if let Some(setup) = existing_setup.as_ref() {
            validate_setup_source(setup, folder_id, source_peer_id)?;
        }
        let referenced_snapshot = match existing_setup.as_ref() {
            Some(setup) => {
                snapshot_by_setup_reference(
                    &client, &poster_peer, setup, folder_id, source_peer_id,
                )
                .await?
            }
            None => None,
        };
        // Look at channel history as well as the pinned reference. A different
        // owner device may have uploaded a newer valid snapshot while its setup
        // marker was still being pinned.
        let latest_remote_snapshot =
            latest_snapshot(&client, &poster_peer, folder_id, source_peer_id).await?;
        let next_revision = config
            .revision
            .max(
                existing_setup
                    .as_ref()
                    .and_then(|setup| setup.snapshot_revision)
                    .unwrap_or(0),
            )
            .max(
                latest_remote_snapshot
                    .as_ref()
                    .map(|snapshot| snapshot.revision)
                    .unwrap_or(0),
            )
            .saturating_add(1)
            .max(1);
        let mut snapshot = {
            let conn = db.lock().map_err(|_| "DB poisoned".to_string())?;
            build_snapshot(&conn, folder_id, source_peer_id, next_revision)?
        };
        let legacy_reference = existing_setup
            .as_ref()
            .and_then(|setup| {
                if setup.format == LEGACY_POSTER_FORMAT && setup.poster_channel_id != source_peer_id {
                    Some((setup.poster_channel_id, setup.invite_link.clone()))
                } else {
                    setup
                        .legacy_poster_channel_id
                        .zip(setup.legacy_invite_link.clone())
                }
            })
            .or_else(|| {
                config
                    .poster_channel_id
                    .filter(|id| *id != source_peer_id)
                    .zip(config.invite_link.clone())
            });
        let legacy_poster_peer = if snapshot.items.iter().any(|item| {
            item.match_state == "custom" && item.custom_sha256.is_some()
        }) {
            if let Some((legacy_id, legacy_invite)) = legacy_reference {
                let peer = match find_peer_by_raw_id(&client, legacy_id, &state.peer_cache).await {
                    Ok(peer) => Ok(peer),
                    Err(_) => {
                        join_or_resolve_poster_peer(
                            &client,
                            &legacy_invite,
                            Some(legacy_id),
                            &state.peer_cache,
                        )
                        .await
                    }
                };
                match peer {
                    Ok(peer) => match verify_poster_data_owner(&client, &peer, source_peer_id).await {
                        Ok(_) => Some(peer),
                        Err(error) => {
                            log::warn!("Ignoring legacy poster storage during migration: {error}");
                            None
                        }
                    },
                    Err(error) => {
                        log::warn!("Legacy poster storage is unavailable during migration: {error}");
                        None
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

        // Resolve custom image transport ids before hashing (they are excluded
        // from the hash, but the snapshot must still carry them for readers).
        let mut missing_custom_count = 0usize;
        for item in snapshot.items.iter_mut() {
            if item.match_state != "custom" {
                continue;
            }
            let Some(sha) = item.custom_sha256.as_deref() else {
                missing_custom_count += 1;
                continue;
            };
            let cached_message_id = {
                let conn = db.lock().map_err(|_| "DB poisoned".to_string())?;
                custom_message_id_for(&conn, &item.key)
            };
            if let Some(cached_message_id) = cached_message_id {
                let cached_bytes = document_bytes_by_id(
                    &client,
                    &poster_peer,
                    cached_message_id,
                    |name, caption| {
                        custom_sha_from_document(name, caption)
                            .is_some_and(|found| found.eq_ignore_ascii_case(sha))
                    },
                    MAX_CUSTOM_IMAGE_BYTES,
                )
                .await?;
                if cached_bytes.as_deref().is_some_and(|bytes| {
                    sha256_hex(bytes) == sha && media_metadata::is_supported_custom_image(bytes)
                }) {
                    item.custom_message_id = Some(cached_message_id);
                    continue;
                }
            }

            let docs = find_documents(
                &client,
                &poster_peer,
                |name, caption| {
                    custom_sha_from_document(name, caption)
                        .is_some_and(|found| found.eq_ignore_ascii_case(sha))
                },
                MAX_CUSTOM_IMAGE_BYTES,
            )
            .await?;
            if let Some((message_id, _)) = docs.into_iter().find(|(_, bytes)| {
                sha256_hex(bytes) == sha && media_metadata::is_supported_custom_image(bytes)
            }) {
                item.custom_message_id = Some(message_id);
                let conn = db.lock().map_err(|_| "DB poisoned".to_string())?;
                set_custom_message_id(&conn, &item.key, message_id)?;
                continue;
            }
            let bytes = match read_custom_image(&app, sha) {
                Some(bytes) => Some(bytes),
                None => match legacy_poster_peer.as_ref() {
                    Some(legacy_peer) => {
                        find_custom_image_bytes(
                            &client,
                            legacy_peer,
                            sha,
                            cached_message_id,
                        )
                        .await?
                    }
                    None => None,
                },
            };
            let Some(bytes) = bytes else {
                // Keep the record in the snapshot so receivers preserve any
                // already-shared poster. Other recoverable posters still publish.
                missing_custom_count += 1;
                continue;
            };
            let message_id = upload_document(
                &client,
                &app,
                &poster_peer,
                "custom",
                &format!("{sha}.img"),
                &format!("{CUSTOM_CAPTION}:{sha}"),
                &bytes,
            )
            .await?;
            {
                let conn = db.lock().map_err(|_| "DB poisoned".to_string())?;
                set_custom_message_id(&conn, &item.key, message_id)?;
            }
            item.custom_message_id = Some(message_id);
        }

        snapshot
            .items
            .sort_by(|left, right| left.key.cmp(&right.key));
        snapshot.content_hash = hash_items(&snapshot.items);

        let setup_reference_is_current = referenced_snapshot
            .as_ref()
            .is_some_and(|referenced| {
                latest_remote_snapshot.as_ref().is_some_and(|latest| {
                    referenced.revision == latest.revision
                        && referenced.content_hash == latest.content_hash
                })
            });
        if config.content_hash.as_deref() == Some(snapshot.content_hash.as_str())
            && setup_reference_is_current
        {
            let mut unchanged = config.clone();
            unchanged.poster_channel_id = Some(source_peer_id);
            unchanged.invite_link = None;
            unchanged.role = "owner".to_string();
            unchanged.revision = latest_remote_snapshot
                .as_ref()
                .map_or(config.revision, |latest| latest.revision);
            unchanged.content_hash = Some(snapshot.content_hash.clone());
            unchanged.state = if missing_custom_count == 0 {
                "synced".to_string()
            } else {
                "partial".to_string()
            };
            unchanged.last_error = if missing_custom_count == 0 {
                None
            } else {
                Some(format!(
                    "{missing_custom_count} custom poster image(s) are unavailable on this device; existing shared posters were preserved."
                ))
            };
            let status = {
                let conn = db.lock().map_err(|_| "DB poisoned".to_string())?;
                save_config(&conn, &unchanged)?;
                config_status(&conn, folder_id, Some(&unchanged))?
            };
            return Ok(status);
        }

        let parts = split_snapshot_parts(&snapshot)?;
        let mut message_ids = Vec::with_capacity(parts.len());
        for part in &parts {
            let bytes = serde_json::to_vec(part)
                .map_err(|error| format!("Could not encode poster snapshot: {error}"))?;
            if bytes.len() as u64 > MAX_SNAPSHOT_BYTES {
                return Err("Poster snapshot exceeds the safety limit.".to_string());
            }
            let message_id = upload_document(
                &client,
                &app,
                &poster_peer,
                "snapshot",
                SNAPSHOT_FILE,
                &format!(
                    "{SNAPSHOT_CAPTION}:{}:{}",
                    part.revision,
                    &part.content_hash[..12]
                ),
                &bytes,
            )
            .await?;
            message_ids.push(message_id);
        }
        let message_id = message_ids[0];
        let part_message_ids = message_ids[1..].to_vec();
        let part_hash = if part_message_ids.is_empty() {
            None
        } else {
            Some(parts[0].content_hash.clone())
        };

        let setup = PosterSyncSetupV1 {
            format: POSTER_SETUP_FORMAT.to_string(),
            source_channel_id: Some(folder_id),
            poster_channel_id: source_peer_id,
            invite_link: String::new(),
            revision: existing_setup
                .as_ref()
                .map_or(now_unix().max(1), |current| {
                    current.revision.saturating_add(1)
                }),
            created_at: now_unix(),
            snapshot_message_id: Some(message_id),
            snapshot_revision: Some(snapshot.revision),
            snapshot_hash: Some(snapshot.content_hash.clone()),
            legacy_poster_channel_id: None,
            legacy_invite_link: None,
            snapshot_part_message_ids: part_message_ids,
            snapshot_part_hash: part_hash,
            tmdb_api_key: {
                let conn = db.lock().map_err(|_| "DB poisoned".to_string())?;
                media_metadata::shareable_tmdb_api_key(&app, &conn)
            },
        };
        publish_setup_marker(&client, &app, &source_peer, &setup).await?;

        let mut next = config.clone();
        next.poster_channel_id = Some(source_peer_id);
        next.invite_link = None;
        next.role = "owner".to_string();
        next.revision = snapshot.revision;
        next.content_hash = Some(snapshot.content_hash.clone());
        next.state = if missing_custom_count == 0 {
            "synced".to_string()
        } else {
            "partial".to_string()
        };
        next.last_error = if missing_custom_count == 0 {
            None
        } else {
            Some(format!(
                "{missing_custom_count} custom poster image(s) are unavailable on this device; existing shared posters were preserved."
            ))
        };
        next.last_synced_at = Some(now_unix());
        let status = {
            let conn = db.lock().map_err(|_| "DB poisoned".to_string())?;
            save_config(&conn, &next)?;
            config_status(&conn, folder_id, Some(&next))?
        };
        Ok::<PosterSyncStatus, String>(status)
    }
    .await;

    match result {
        Ok(status) => Ok(status),
        Err(error) => {
            record_error(&db, folder_id, &error);
            Err(error)
        }
    }
}

fn channel_view_cleanup_due(folder_id: i64) -> bool {
    static CLEANED: std::sync::Mutex<Option<HashSet<i64>>> = std::sync::Mutex::new(None);
    let Ok(mut guard) = CLEANED.lock() else {
        return false;
    };
    guard.get_or_insert_with(HashSet::new).insert(folder_id)
}

async fn delete_channel_view_messages(client: &Client, peer: &Peer) {
    let mut ids = Vec::new();
    let mut messages = client.iter_messages(peer).limit(200);
    while let Ok(Some(message)) = messages.next().await {
        let name = match message.media() {
            Some(Media::Document(document)) => document.name().to_string(),
            _ => String::new(),
        };
        if name.eq_ignore_ascii_case(VIEW_FILE) || message.text().starts_with(VIEW_CAPTION) {
            ids.push(message.id());
        }
    }
    if ids.is_empty() {
        return;
    }
    if let Err(error) = client.delete_messages(peer, &ids).await {
        log::warn!("Could not remove old channel sort messages: {error}");
    }
}

#[tauri::command]
pub async fn cmd_set_channel_view_sort(
    folder_id: i64,
    sort: String,
    state: State<'_, TelegramState>,
    db_pool: State<'_, DbConnection>,
) -> Result<String, String> {
    if !media_metadata::valid_view_sort(&sort) {
        return Err("Choose a channel sort from the list.".to_string());
    }
    {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        require_owner(&conn, folder_id)?;
        media_metadata::save_channel_view_sort(&conn, folder_id, &sort)?;
    }
    // Sort is a local view. It must not post a new file into the Telegram channel.
    if let Some(client) = state.client.lock().await.clone() {
        if let Ok(peer) = resolve_peer(&client, Some(folder_id), &state.peer_cache).await {
            delete_channel_view_messages(&client, &peer).await;
        }
    }
    Ok(sort)
}

#[tauri::command]
pub async fn cmd_poster_sync_bootstrap(
    folder_id: i64,
    force: Option<bool>,
    app: AppHandle,
    state: State<'_, TelegramState>,
    db_pool: State<'_, DbConnection>,
) -> Result<PosterSyncStatus, String> {
    let _guard = sync_lock().lock().await;
    let db = db_pool.inner().clone();
    {
        let conn = db.lock().map_err(|_| "DB poisoned".to_string())?;
        ensure_schema(&conn)?;
    }
    let config = {
        let conn = db.lock().map_err(|_| "DB poisoned".to_string())?;
        load_config(&conn, folder_id)?
    };
    if config.as_ref().is_some_and(|config| !config.enabled) {
        let conn = db.lock().map_err(|_| "DB poisoned".to_string())?;
        return config_status(&conn, folder_id, config.as_ref());
    }
    let client = state
        .client
        .lock()
        .await
        .clone()
        .ok_or_else(|| "Telegram client is not connected".to_string())?;
    let source_peer = resolve_peer(&client, Some(folder_id), &state.peer_cache).await?;
    let owner_can_clean_sort = {
        let conn = db.lock().map_err(|_| "DB poisoned".to_string())?;
        require_owner(&conn, folder_id).is_ok()
    };
    if owner_can_clean_sort && channel_view_cleanup_due(folder_id) {
        delete_channel_view_messages(&client, &source_peer).await;
    }
    let source_peer_id = peer_raw_id(&source_peer)
        .ok_or_else(|| "This channel cannot use shared posters.".to_string())?;

    let result = async {
        let mut setup = latest_setup(&client, &source_peer, folder_id, source_peer_id).await?;
        if let Some(setup) = setup.as_ref() {
            validate_setup_source(setup, folder_id, source_peer_id)?;
        }
        let channel_local = setup.as_ref().is_some_and(|setup| {
            setup_uses_source_channel(setup, folder_id, source_peer_id)
        });
        let mut config = match config {
            Some(config) => config,
            None => {
                let Some(setup) = setup.as_ref() else {
                    let conn = db.lock().map_err(|_| "DB poisoned".to_string())?;
                    return config_status(&conn, folder_id, None);
                };
                PosterSyncConfig {
                    source_channel_id: folder_id,
                    source_peer_id: Some(source_peer_id),
                    poster_channel_id: Some(if channel_local {
                        source_peer_id
                    } else {
                        setup.poster_channel_id
                    }),
                    invite_link: if channel_local {
                        None
                    } else {
                        Some(setup.invite_link.clone())
                    },
                    role: {
                        let conn = db.lock().map_err(|_| "DB poisoned".to_string())?;
                        if require_owner(&conn, folder_id).is_ok() {
                            "owner".to_string()
                        } else {
                            "member".to_string()
                        }
                    },
                    enabled: true,
                    revision: 0,
                    content_hash: None,
                    state: "idle".to_string(),
                    last_error: None,
                    last_synced_at: None,
                }
            }
        };
        config.source_peer_id = Some(source_peer_id);
        if let Some(setup) = setup.as_ref() {
            config.poster_channel_id = Some(if channel_local {
                source_peer_id
            } else {
                setup.poster_channel_id
            });
            config.invite_link = if channel_local {
                None
            } else {
                Some(setup.invite_link.clone())
            };
        }
        let (poster_peer, poster_channel_id) = if channel_local {
            (source_peer.clone(), source_peer_id)
        } else {
            let invite_link = config.invite_link.clone().ok_or_else(|| {
                "The saved legacy poster archive invite link is unavailable.".to_string()
            })?;
            // Legacy installs may still point at a second channel. Prefer an
            // already-joined peer so expired invite links do not break them.
            let poster_peer = match config.poster_channel_id {
                Some(id) => match find_peer_by_raw_id(&client, id, &state.peer_cache).await {
                    Ok(peer) => peer,
                    Err(_) => {
                        join_or_resolve_poster_peer(
                            &client,
                            &invite_link,
                            Some(id),
                            &state.peer_cache,
                        )
                        .await?
                    }
                },
                None => {
                    join_or_resolve_poster_peer(&client, &invite_link, None, &state.peer_cache)
                        .await?
                }
            };
            let poster_channel_id = peer_raw_id(&poster_peer)
                .ok_or_else(|| "The saved legacy poster archive is unavailable.".to_string())?;
            verify_poster_data_owner(&client, &poster_peer, source_peer_id).await?;
            (poster_peer, poster_channel_id)
        };
        config.poster_channel_id = Some(poster_channel_id);
        config.role = {
            let conn = db.lock().map_err(|_| "DB poisoned".to_string())?;
            if require_owner(&conn, folder_id).is_ok() {
                "owner".to_string()
            } else {
                "member".to_string()
            }
        };

        {
            let conn = db.lock().map_err(|_| "DB poisoned".to_string())?;
            save_config(&conn, &config)?;
            if let Some(shared_key) = setup.as_ref().and_then(|setup| setup.tmdb_api_key.clone()) {
                let already = media_metadata::read_stored_tmdb_api_key(&conn)?;
                if already.as_deref() != Some(shared_key.as_str()) {
                    media_metadata::write_stored_tmdb_api_key(&conn, Some(&shared_key))?;
                }
            }
        }
        if config.role == "owner" {
            if let Some(setup_doc) = setup.as_mut() {
                let local_key = {
                    let conn = db.lock().map_err(|_| "DB poisoned".to_string())?;
                    media_metadata::shareable_tmdb_api_key(&app, &conn)
                };
                if let Some(local_key) = local_key {
                    if setup_doc.tmdb_api_key.as_deref() != Some(local_key.as_str()) {
                        setup_doc.tmdb_api_key = Some(local_key);
                        setup_doc.revision = setup_doc.revision.saturating_add(1);
                        publish_setup_marker(&client, &app, &source_peer, setup_doc).await?;
                    }
                }
            }
        }

        let mut snapshot_peer = poster_peer.clone();
        let referenced_snapshot = match setup.as_ref() {
            Some(setup) => {
                snapshot_by_setup_reference(
                    &client, &poster_peer, setup, folder_id, source_peer_id,
                )
                .await?
            }
            None => None,
        };
        let latest_remote_snapshot =
            latest_snapshot(&client, &poster_peer, folder_id, source_peer_id).await?;
        let mut snapshot = match (referenced_snapshot, latest_remote_snapshot) {
            (Some(referenced), Some(latest)) if latest.revision > referenced.revision => {
                Some(latest)
            }
            (Some(referenced), Some(latest))
                if latest.revision == referenced.revision
                    && latest.content_hash != referenced.content_hash =>
            {
                return Err(
                    "Conflicting poster snapshots use the same revision. Existing posters were left unchanged."
                        .to_string(),
                );
            }
            (Some(referenced), _) => Some(referenced),
            (None, latest) => latest,
        };

        // A TRP2 setup may be visible before the owner finishes migrating the
        // previous snapshot. Keep legacy posters readable during that window.
        if snapshot.is_none() && channel_local {
            if let Some((legacy_id, legacy_invite)) = setup.as_ref().and_then(|setup| {
                setup
                    .legacy_poster_channel_id
                    .zip(setup.legacy_invite_link.clone())
            }) {
                let legacy_peer =
                    match find_peer_by_raw_id(&client, legacy_id, &state.peer_cache).await {
                        Ok(peer) => Ok(peer),
                        Err(_) => {
                            join_or_resolve_poster_peer(
                                &client,
                                &legacy_invite,
                                Some(legacy_id),
                                &state.peer_cache,
                            )
                            .await
                        }
                    }?;
                verify_poster_data_owner(&client, &legacy_peer, source_peer_id).await?;
                snapshot = latest_snapshot(&client, &legacy_peer, folder_id, source_peer_id).await?;
                if snapshot.is_some() {
                    snapshot_peer = legacy_peer;
                }
            }
        }
        let Some(snapshot) = snapshot else {
            let conn = db.lock().map_err(|_| "DB poisoned".to_string())?;
            config.state = "idle".to_string();
            config.last_error = Some("No poster snapshot is available yet.".to_string());
            save_config(&conn, &config)?;
            return config_status(&conn, folder_id, Some(&config));
        };
        let custom_images_available = snapshot.items.iter().all(|item| {
            item.match_state != "custom"
                || item
                    .custom_sha256
                    .as_deref()
                    .is_some_and(|sha| read_custom_image(&app, sha).is_some())
        });
        // A forced refresh re-applies the same snapshot so a cleared local
        // override can reveal the shared poster again. Missing/corrupt custom
        // images also bypass this shortcut so the next poll can recover them.
        if snapshot_apply_is_current(
            &config,
            &snapshot,
            force.unwrap_or(false),
            custom_images_available,
        ) {
            let conn = db.lock().map_err(|_| "DB poisoned".to_string())?;
            config.state = "synced".to_string();
            config.last_error = None;
            save_config(&conn, &config)?;
            return config_status(&conn, folder_id, Some(&config));
        }
        apply_snapshot(&app, &db, &client, &snapshot_peer, &config, &snapshot).await?;
        let conn = db.lock().map_err(|_| "DB poisoned".to_string())?;
        let latest_config = load_config(&conn, folder_id)?;
        config_status(&conn, folder_id, latest_config.as_ref())
    }
    .await;

    match result {
        Ok(status) => Ok(status),
        Err(error) => {
            record_error(&db, folder_id, &error);
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_item(key: &str) -> PosterSnapshotItem {
        PosterSnapshotItem {
            key: key.to_string(),
            aliases: vec![format!("lf:{key}")],
            media_type: "movie".to_string(),
            title: "Movie".to_string(),
            original_title: None,
            year: Some(2024),
            season: None,
            episode: None,
            overview: None,
            poster_path: Some("/poster.jpg".to_string()),
            backdrop_path: None,
            genres: Vec::new(),
            runtime_minutes: None,
            rating: None,
            vote_count: None,
            tmdb_id: Some(1),
            match_state: "manual".to_string(),
            match_confidence: Some(1.0),
            custom_sha256: None,
            custom_message_id: None,
        }
    }

    fn snapshot(items: Vec<PosterSnapshotItem>) -> PosterSnapshotV1 {
        let hash = hash_items(&items);
        PosterSnapshotV1 {
            format: POSTER_FORMAT.to_string(),
            revision: 1,
            source_channel_id: 777,
            source_peer_id: Some(777),
            created_at: 1,
            content_hash: hash,
            items,
        }
    }

    #[test]
    fn snapshot_hash_ignores_transport_message_ids() {
        let mut first = sample_item("lf:1");
        let mut second = first.clone();
        first.custom_message_id = Some(10);
        second.custom_message_id = Some(99);
        assert_eq!(hash_items(&[first]), hash_items(&[second]));
    }

    #[test]
    fn snapshot_validation_rejects_tampered_content() {
        let mut value = snapshot(vec![sample_item("lf:1")]);
        value.items[0].title = "Changed".to_string();
        assert!(validate_snapshot(&value).is_err());
    }

    #[test]
    fn snapshot_validation_rejects_non_positive_custom_message_ids() {
        let mut value = snapshot(vec![sample_item("lf:1")]);
        value.items[0].custom_message_id = Some(0);
        value.content_hash = hash_items(&value.items);
        assert!(validate_snapshot(&value).is_err());
    }

    #[test]
    fn snapshot_apply_retries_until_custom_images_are_available() {
        let value = snapshot(vec![sample_item("lf:1")]);
        let config = PosterSyncConfig {
            source_channel_id: -42,
            source_peer_id: Some(777),
            poster_channel_id: Some(777),
            invite_link: None,
            role: "member".to_string(),
            enabled: true,
            revision: value.revision,
            content_hash: Some(value.content_hash.clone()),
            state: "synced".to_string(),
            last_error: None,
            last_synced_at: Some(1),
        };
        assert!(snapshot_apply_is_current(&config, &value, false, true));
        assert!(!snapshot_apply_is_current(&config, &value, false, false));
        assert!(!snapshot_apply_is_current(&config, &value, true, true));

        let mut partial = config;
        partial.state = "partial".to_string();
        assert!(!snapshot_apply_is_current(&partial, &value, false, true));
    }

    #[test]
    fn portable_aliases_include_source_peer_forms() {
        let aliases = vec![
            "msg:-42:15".to_string(),
            "name:-42:inception.mkv:100".to_string(),
            "client:local-only".to_string(),
        ];
        let portable = portable_aliases(&aliases, -42, 777);
        assert!(portable.contains(&"msg:-42:15".to_string()));
        assert!(portable.contains(&"msg:777:15".to_string()));
        assert!(portable.contains(&"name:777:inception.mkv:100".to_string()));
        assert!(!portable.iter().any(|alias| alias.starts_with("client:")));
    }

    #[test]
    fn invite_hash_supports_private_and_joinchat_links() {
        assert_eq!(
            parse_invite_hash("https://t.me/+ABCDEFGH123").unwrap(),
            "ABCDEFGH123"
        );
        assert_eq!(
            parse_invite_hash("https://t.me/joinchat/ABCDEFGH123").unwrap(),
            "ABCDEFGH123"
        );
        assert!(parse_invite_hash("https://example.com/+ABCDEFGH123").is_err());
        assert!(parse_invite_hash("https://t.me/c/123/456").is_err());
    }

    #[test]
    fn technical_documents_are_detected() {
        assert!(is_poster_sync_document(".terarelay-posters-setup.json", ""));
        assert!(is_poster_sync_document(".terarelay-posters-owner.json", ""));
        assert!(is_poster_sync_document("file", "TRP1:owner:-100123"));
        assert!(is_poster_sync_document("file", "TRP1:posters:4:abc"));
        assert!(is_poster_sync_document("custom.img", "TRP1:custom:abc"));
        assert!(is_poster_sync_document("TRP1:setup:1795957294", ""));
        assert!(is_poster_sync_document("TRP3:setup:-42:1", ""));
        assert!(is_poster_sync_document("TRP2:posters:4:abc", ""));
        assert!(is_poster_sync_document("TRP1:posters:4:abc", ""));
        assert!(is_poster_sync_document("TRP1:view:oldest", ""));
        assert!(!is_poster_sync_document("Movie.mkv", "Movie.mkv"));
    }

    #[test]
    fn poster_data_owner_marker_requires_a_valid_source_channel() {
        let owner = PosterDataOwnerV1 {
            format: LEGACY_POSTER_FORMAT.to_string(),
            source_channel_id: -100123,
        };
        assert!(validate_owner(&owner).is_ok());

        let mut invalid_format = owner.clone();
        invalid_format.format = "TRP0".to_string();
        assert!(validate_owner(&invalid_format).is_err());

        let mut invalid_source = owner;
        invalid_source.source_channel_id = 0;
        assert!(validate_owner(&invalid_source).is_err());
    }

    #[test]
    fn schema_init_is_idempotent() {
        let conn = sqlite::open(":memory:").unwrap();
        ensure_schema(&conn).unwrap();
        ensure_schema(&conn).unwrap();
        let mut statement = conn
            .prepare("SELECT COUNT(*) FROM poster_sync_items")
            .unwrap();
        assert_eq!(statement.next().unwrap(), SqliteState::Row);
        assert_eq!(statement.read::<i64, _>(0).unwrap(), 0);
    }

    #[test]
    fn sync_status_resolves_owner_role_without_a_config_record() {
        let conn = sqlite::open(":memory:").unwrap();
        crate::db::init_media_metadata_schema(&conn).unwrap();
        ensure_schema(&conn).unwrap();
        shared_channels::init_schema(&conn).unwrap();
        conn.execute(
            "CREATE TABLE logical_channels (
                logical_id TEXT PRIMARY KEY,
                backing_channel_id INTEGER NOT NULL UNIQUE,
                name TEXT NOT NULL,
                role TEXT NOT NULL,
                storage_version INTEGER NOT NULL,
                created_at INTEGER NOT NULL,
                joined_at INTEGER NOT NULL
            );
            INSERT INTO logical_channels
                (logical_id, backing_channel_id, name, role, storage_version, created_at, joined_at)
            VALUES ('owner-view', 777, 'Owner view', 'owner', 1, 1, 1);
            INSERT INTO shared_channel_views
                (channel_id, logical_id, storage_channel_id, name, created_at, updated_at)
            VALUES (-42, 'owner-view', 777, 'Owner view', 1, 1);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO media_metadata
                (media_key, channel_id, media_type, title, match_state, updated_at, sync_source)
             VALUES ('owner-item', -42, 'movie', 'Owner item', 'manual', 1, 'local')",
        )
        .unwrap();

        let status = config_status(&conn, -42, None).unwrap();
        assert_eq!(status.role, "owner");
        assert!(status.enabled);
        assert_eq!(status.item_count, 1);

        let hash = "a".repeat(64);
        let owner_config = PosterSyncConfig {
            source_channel_id: -42,
            source_peer_id: Some(777),
            poster_channel_id: Some(777),
            invite_link: None,
            role: "owner".to_string(),
            enabled: true,
            revision: 3,
            content_hash: Some(hash.clone()),
            state: "synced".to_string(),
            last_error: None,
            last_synced_at: Some(100),
        };
        let status = config_status(&conn, -42, Some(&owner_config)).unwrap();
        assert!(status.channel_local);
        assert_eq!(status.content_hash.as_deref(), Some(hash.as_str()));
        assert_eq!(status.item_count, 1);

        conn.execute("UPDATE logical_channels SET role = 'member' WHERE backing_channel_id = 777")
            .unwrap();
        let status = config_status(&conn, -42, Some(&owner_config)).unwrap();
        assert_eq!(status.role, "member");
        assert_eq!(status.item_count, 0);

        let mut legacy = owner_config;
        legacy.poster_channel_id = Some(-100999);
        legacy.invite_link = Some("https://t.me/+ABCDEFGH".to_string());
        let status = config_status(&conn, -42, Some(&legacy)).unwrap();
        assert!(!status.channel_local);
        assert_eq!(status.role, "member");
    }

    #[test]
    fn legacy_owner_import_fills_missing_items_without_overwriting_local_metadata() {
        let conn = sqlite::open(":memory:").unwrap();
        crate::db::init_media_metadata_schema(&conn).unwrap();
        ensure_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO media_metadata
                (media_key, channel_id, media_type, title, match_state, updated_at, sync_source)
             VALUES ('local-auto', -42, 'movie', 'Local title', 'auto', 1, 'local');
             INSERT INTO media_metadata_aliases (alias, media_key)
             VALUES ('lf:existing', 'local-auto');
             INSERT INTO media_metadata
                (media_key, channel_id, media_type, title, match_state, updated_at, sync_source)
             VALUES ('shared-auto', -42, 'movie', 'Shared title', 'auto', 1, 'shared');
             INSERT INTO media_metadata_aliases (alias, media_key)
             VALUES ('lf:shared', 'shared-auto');",
        )
        .unwrap();

        let existing = sample_item("lf:existing");
        assert!(local_metadata_exists(&conn, -42, &existing, &existing.aliases).unwrap());

        let missing = sample_item("lf:missing");
        assert!(!local_metadata_exists(&conn, -42, &missing, &missing.aliases).unwrap());

        let shared = sample_item("lf:shared");
        assert!(!local_metadata_exists(&conn, -42, &shared, &shared.aliases).unwrap());

        let other_channel = sample_item("lf:existing");
        assert!(
            !local_metadata_exists(&conn, -43, &other_channel, &other_channel.aliases).unwrap()
        );
    }

    #[test]
    fn current_snapshot_imports_on_fresh_owner_device_and_preserves_local_items() {
        let conn = sqlite::open(":memory:").unwrap();
        crate::db::init_media_metadata_schema(&conn).unwrap();
        ensure_schema(&conn).unwrap();

        let item = sample_item("lf:shared-current");
        let aliases = vec!["lf:shared-current".to_string()];

        // A second device logged into the same owner account has no local row.
        // It must import the modern snapshot rather than assuming local data exists.
        assert!(!snapshot_item_should_preserve_local_metadata(
            &conn, "owner", -42, &item, &aliases
        )
        .unwrap());
        upsert_shared_metadata(&conn, -42, &item, &aliases, 7).unwrap();

        let imported = media_metadata::load_metadata(&conn, &item.key)
            .unwrap()
            .expect("shared snapshot should be imported on the fresh owner device");
        assert_eq!(imported.title, item.title);
        let mut source = conn
            .prepare("SELECT channel_id, sync_source FROM media_metadata WHERE media_key = ?")
            .unwrap();
        source.bind((1, item.key.as_str())).unwrap();
        assert_eq!(source.next().unwrap(), SqliteState::Row);
        assert_eq!(source.read::<i64, _>(0).unwrap(), -42);
        assert_eq!(source.read::<String, _>(1).unwrap(), "shared");

        // On an owner device that already has a local record, keep that record.
        conn.execute(
            "UPDATE media_metadata
                SET title = 'Owner local choice', match_state = 'manual', sync_source = 'local'
              WHERE media_key = 'lf:shared-current'",
        )
        .unwrap();
        assert!(
            snapshot_item_should_preserve_local_metadata(&conn, "owner", -42, &item, &aliases)
                .unwrap()
        );

        // Member-side explicit manual/custom choices remain protected too.
        assert!(snapshot_item_should_preserve_local_metadata(
            &conn, "member", -42, &item, &aliases
        )
        .unwrap());
    }

    #[test]
    fn custom_sha_for_recovers_from_channel_scoped_sync_record() {
        let conn = sqlite::open(":memory:").unwrap();
        crate::db::init_media_metadata_schema(&conn).unwrap();
        ensure_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO media_metadata
                (media_key, channel_id, media_type, title, match_state, updated_at, sync_source)
             VALUES ('lf:recover', -42, 'movie', 'Recovered poster', 'custom', 1, 'local')",
        )
        .unwrap();

        let expected_hash = "b".repeat(64);
        let mut item = sample_item("lf:recover");
        item.match_state = "custom".to_string();
        item.custom_sha256 = Some(expected_hash.clone());
        record_poster_sync_item(&conn, -42, &item, 2).unwrap();

        assert_eq!(
            custom_sha_for(&conn, "lf:recover").as_deref(),
            Some(expected_hash.as_str())
        );

        let local_override = "a".repeat(64);
        let mut stored = conn
            .prepare(
                "INSERT INTO media_metadata_meta (key, value) VALUES ('custom-poster:lf:recover', ?)",
            )
            .unwrap();
        stored.bind((1, local_override.as_str())).unwrap();
        stored.next().unwrap();
        assert_eq!(
            custom_sha_for(&conn, "lf:recover").as_deref(),
            Some(local_override.as_str())
        );
    }

    #[test]
    fn custom_sha_for_does_not_import_another_channels_sync_record() {
        let conn = sqlite::open(":memory:").unwrap();
        crate::db::init_media_metadata_schema(&conn).unwrap();
        ensure_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO media_metadata
                (media_key, channel_id, media_type, title, match_state, updated_at, sync_source)
             VALUES ('lf:other-channel', -43, 'movie', 'Other channel poster', 'custom', 1, 'local')",
        )
        .unwrap();

        let mut item = sample_item("lf:other-channel");
        item.match_state = "custom".to_string();
        item.custom_sha256 = Some("c".repeat(64));
        record_poster_sync_item(&conn, -42, &item, 2).unwrap();

        assert_eq!(custom_sha_for(&conn, "lf:other-channel"), None);
    }

    #[test]
    fn missing_custom_sha_tracking_does_not_replace_existing_shared_poster() {
        let conn = sqlite::open(":memory:").unwrap();
        crate::db::init_media_metadata_schema(&conn).unwrap();
        ensure_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO media_metadata
                (media_key, channel_id, media_type, title, match_state, updated_at, sync_source)
             VALUES ('lf:one', -42, 'movie', 'Existing poster', 'custom', 1, 'shared');
            INSERT INTO media_metadata_meta (key, value)
             VALUES ('custom-poster:lf:one', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa');",
        ).unwrap();

        let mut item = sample_item("lf:one");
        item.title = "Missing custom image".to_string();
        item.match_state = "custom".to_string();
        item.custom_sha256 = None;
        item.custom_message_id = None;
        record_poster_sync_item(&conn, -42, &item, 2).unwrap();

        let mut metadata = conn.prepare("SELECT title, match_state, sync_source FROM media_metadata WHERE media_key = 'lf:one'").unwrap();
        assert_eq!(metadata.next().unwrap(), SqliteState::Row);
        assert_eq!(metadata.read::<String, _>(0).unwrap(), "Existing poster");
        assert_eq!(metadata.read::<String, _>(1).unwrap(), "custom");
        assert_eq!(metadata.read::<String, _>(2).unwrap(), "shared");

        let mut custom_hash = conn
            .prepare("SELECT value FROM media_metadata_meta WHERE key = 'custom-poster:lf:one'")
            .unwrap();
        assert_eq!(custom_hash.next().unwrap(), SqliteState::Row);
        assert_eq!(
            custom_hash.read::<String, _>(0).unwrap(),
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        );
        let mut sync_item = conn.prepare("SELECT revision FROM poster_sync_items WHERE source_channel_id = -42 AND media_key = 'lf:one'").unwrap();
        assert_eq!(sync_item.next().unwrap(), SqliteState::Row);
        assert_eq!(sync_item.read::<i64, _>(0).unwrap(), 2);
    }

    #[test]
    fn setup_validation_accepts_only_complete_documents() {
        let valid = PosterSyncSetupV1 {
            format: LEGACY_POSTER_FORMAT.to_string(),
            source_channel_id: None,
            poster_channel_id: -100555,
            invite_link: "https://t.me/+ABCDEFGH".to_string(),
            revision: 1,
            created_at: 1,
            snapshot_message_id: None,
            snapshot_revision: None,
            snapshot_hash: None,
            legacy_poster_channel_id: None,
            legacy_invite_link: None,
            snapshot_part_message_ids: Vec::new(),
            snapshot_part_hash: None,
            tmdb_api_key: None,
        };
        assert!(validate_setup(&valid).is_ok());

        let mut with_snapshot = valid.clone();
        with_snapshot.snapshot_message_id = Some(42);
        with_snapshot.snapshot_revision = Some(7);
        with_snapshot.snapshot_hash = Some("a".repeat(64));
        assert!(validate_setup(&with_snapshot).is_ok());

        let mut incomplete_snapshot = with_snapshot.clone();
        incomplete_snapshot.snapshot_hash = None;
        assert!(validate_setup(&incomplete_snapshot).is_err());

        let mut missing_message = valid.clone();
        missing_message.snapshot_revision = Some(7);
        missing_message.snapshot_hash = Some("a".repeat(64));
        assert!(validate_setup(&missing_message).is_err());

        let mut missing_revision = valid.clone();
        missing_revision.snapshot_message_id = Some(42);
        missing_revision.snapshot_hash = Some("a".repeat(64));
        assert!(validate_setup(&missing_revision).is_err());

        let mut missing_hash = valid.clone();
        missing_hash.snapshot_message_id = Some(42);
        missing_hash.snapshot_revision = Some(7);
        assert!(validate_setup(&missing_hash).is_err());

        let mut bad_message_id = with_snapshot.clone();
        bad_message_id.snapshot_message_id = Some(0);
        assert!(validate_setup(&bad_message_id).is_err());

        let mut bad_revision = with_snapshot.clone();
        bad_revision.snapshot_revision = Some(0);
        assert!(validate_setup(&bad_revision).is_err());

        let mut bad_hash = with_snapshot.clone();
        bad_hash.snapshot_hash = Some("xyz".to_string());
        assert!(validate_setup(&bad_hash).is_err());

        let mut bad_format = valid.clone();
        bad_format.format = "TRP0".to_string();
        assert!(validate_setup(&bad_format).is_err());

        let mut bad_id = valid.clone();
        bad_id.poster_channel_id = 0;
        assert!(validate_setup(&bad_id).is_err());

        let mut empty_link = valid.clone();
        empty_link.invite_link = "   ".to_string();
        assert!(validate_setup(&empty_link).is_err());

        let local = PosterSyncSetupV1 {
            format: POSTER_SETUP_FORMAT.to_string(),
            source_channel_id: Some(-100777),
            poster_channel_id: -100777,
            invite_link: String::new(),
            revision: 1,
            created_at: 1,
            snapshot_message_id: None,
            snapshot_revision: None,
            snapshot_hash: None,
            legacy_poster_channel_id: None,
            legacy_invite_link: None,
            snapshot_part_message_ids: Vec::new(),
            snapshot_part_hash: None,
            tmdb_api_key: None,
        };
        assert!(validate_setup(&local).is_ok());
        assert!(validate_setup_source(&local, -100777, -100777).is_ok());
        assert!(validate_setup_source(&local, -100778, -100777).is_err());
        assert!(validate_setup_source(&local, -100777, -100778).is_err());

        let mut invalid_local = local.clone();
        invalid_local.invite_link = "https://t.me/+unused".to_string();
        assert!(validate_setup(&invalid_local).is_err());

        let mut partial_legacy = local.clone();
        partial_legacy.legacy_poster_channel_id = Some(-100999);
        assert!(validate_setup(&partial_legacy).is_err());

        let mut self_referencing_legacy = local.clone();
        self_referencing_legacy.legacy_poster_channel_id = Some(-100777);
        self_referencing_legacy.legacy_invite_link = Some("https://t.me/+ABCDEFGH".to_string());
        assert!(validate_setup(&self_referencing_legacy).is_err());

        let mut invalid_legacy_invite = local;
        invalid_legacy_invite.legacy_poster_channel_id = Some(-100999);
        invalid_legacy_invite.legacy_invite_link =
            Some("https://example.com/+ABCDEFGH".to_string());
        assert!(validate_setup(&invalid_legacy_invite).is_err());
    }

    #[test]
    fn localized_aliases_map_source_peer_ids_to_this_device() {
        let aliases = vec![
            "lf:99".to_string(),
            "msg:777:15".to_string(),
            "name:777:inception.mkv:100".to_string(),
        ];
        let localized = localized_aliases(&aliases, 777, -42);
        assert!(localized.contains(&"lf:99".to_string()));
        assert!(localized.contains(&"msg:-42:15".to_string()));
        assert!(localized.contains(&"name:-42:inception.mkv:100".to_string()));
    }

    #[test]
    fn large_poster_libraries_split_without_passing_the_document_limit() {
        let mut items = Vec::new();
        for index in 0..300 {
            let mut item = sample_item(&format!("lf:{index:04}"));
            item.overview = Some("x".repeat(8_000));
            items.push(item);
        }
        let whole = snapshot(items);
        let parts = split_snapshot_parts(&whole).unwrap();
        assert!(parts.len() >= 2);
        assert!(parts.len() <= MAX_SNAPSHOT_PARTS);
        let mut combined = Vec::new();
        for part in &parts {
            let bytes = serde_json::to_vec(part).unwrap();
            assert!(bytes.len() as u64 <= MAX_SNAPSHOT_BYTES);
            validate_snapshot(part).unwrap();
            combined.extend(part.items.clone());
        }
        assert_eq!(combined.len(), whole.items.len());
        assert_eq!(hash_items(&combined), whole.content_hash);
    }

    #[test]
    fn partial_snapshot_can_preserve_custom_poster_without_replacing_existing_artwork() {
        let mut item = sample_item("lf:1");
        item.match_state = "custom".to_string();
        item.custom_sha256 = None;
        item.custom_message_id = None;
        assert!(validate_snapshot(&snapshot(vec![item])).is_ok());
    }

    #[test]
    fn view_scoped_snapshot_rejects_another_view_on_the_same_storage_channel() {
        let mut value = snapshot(vec![sample_item("lf:one")]);
        value.source_channel_id = -42;
        value.source_peer_id = Some(777);
        assert!(validate_snapshot_source(&value, Some(-42), Some(777)).is_ok());
        assert!(validate_snapshot_source(&value, Some(-43), Some(777)).is_err());
        assert!(validate_snapshot_source(&value, Some(-42), Some(778)).is_err());
    }

    const GENERATED_SETUP_JSON: &str = r#"{
        "format": "TRP1",
        "posterChannelId": -1186739962237388,
        "inviteLink": "https://t.me/+TeraRelayPosterData",
        "revision": 5,
        "createdAt": 1000
    }"#;

    const GENERATED_SNAPSHOT_JSON: &str = r#"{
        "format": "TRP1",
        "revision": 5,
        "sourceChannelId": 777,
        "createdAt": 1000,
        "contentHash": "c13d50b4f362f37a8cc99174f806394c2bd73132552cf8afc2f48a885c710c07",
        "items": [{
            "key": "lf:one",
            "aliases": ["lf:one", "msg:-42:15", "msg:777:15", "stack:s1"],
            "mediaType": "movie",
            "title": "One",
            "originalTitle": "Uno",
            "year": 2024,
            "season": null,
            "episode": null,
            "overview": "Overview",
            "posterPath": "/one.jpg",
            "backdropPath": null,
            "genres": ["Drama"],
            "runtimeMinutes": 120,
            "rating": 1.0,
            "voteCount": 80,
            "tmdbId": 11,
            "matchState": "manual",
            "matchConfidence": 0.96,
            "customSha256": null,
            "customMessageId": null
        }]
    }"#;

    fn generated_snapshot() -> PosterSnapshotV1 {
        let mut snapshot: PosterSnapshotV1 = serde_json::from_str(GENERATED_SNAPSHOT_JSON).unwrap();
        snapshot.content_hash = hash_items(&snapshot.items);
        snapshot
    }

    #[test]
    fn generated_trp1_documents_pass_validation() {
        let setup: PosterSyncSetupV1 = serde_json::from_str(GENERATED_SETUP_JSON).unwrap();
        assert_eq!(setup.poster_channel_id, -1186739962237388);
        assert!(validate_setup(&setup).is_ok());

        let snapshot = generated_snapshot();
        assert!(validate_snapshot(&snapshot).is_ok());
        assert!(validate_snapshot_source(&snapshot, Some(777), Some(777)).is_ok());
        assert!(validate_snapshot_source(&snapshot, Some(-42), Some(777)).is_ok());
        assert!(validate_snapshot_source(&snapshot, Some(778), Some(777)).is_ok());
        assert!(validate_snapshot_source(&snapshot, Some(-42), Some(778)).is_err());
        assert!(validate_snapshot_source(&snapshot, None, None).is_ok());
        assert!(snapshot.items[0]
            .aliases
            .contains(&"msg:777:15".to_string()));
        assert_eq!(snapshot.items[0].poster_path.as_deref(), Some("/one.jpg"));
    }

    #[test]
    fn generated_hash_excludes_custom_transport_message_id() {
        let mut snapshot = generated_snapshot();
        let expected = snapshot.content_hash.clone();
        snapshot.items[0].custom_message_id = Some(4321);
        assert_eq!(hash_items(&snapshot.items), expected);
    }

    #[test]
    fn generated_hash_matches_cross_language_fixture() {
        let snapshot = generated_snapshot();
        assert_eq!(
            snapshot.content_hash,
            "c13d50b4f362f37a8cc99174f806394c2bd73132552cf8afc2f48a885c710c07"
        );
    }

    #[test]
    fn applying_snapshot_item_writes_shared_source_and_localized_aliases() {
        let conn = sqlite::open(":memory:").unwrap();
        crate::db::init_media_metadata_schema(&conn).unwrap();
        ensure_schema(&conn).unwrap();

        let item = sample_item("shared");
        let portable = vec!["lf:shared".to_string(), "msg:777:15".to_string()];
        let localized = localized_aliases(&portable, 777, -42);
        upsert_shared_metadata(&conn, -42, &item, &localized, 1).unwrap();

        let mut statement = conn
            .prepare("SELECT channel_id, sync_source FROM media_metadata WHERE media_key = ?")
            .unwrap();
        statement.bind((1, "shared")).unwrap();
        assert_eq!(statement.next().unwrap(), SqliteState::Row);
        assert_eq!(statement.read::<i64, _>(0).unwrap(), -42);
        assert_eq!(statement.read::<String, _>(1).unwrap(), "shared");

        let mut statement = conn
            .prepare("SELECT media_key FROM media_metadata_aliases WHERE alias = ?")
            .unwrap();
        statement.bind((1, "msg:-42:15")).unwrap();
        assert_eq!(statement.next().unwrap(), SqliteState::Row);
        assert_eq!(statement.read::<String, _>(0).unwrap(), "shared");
    }

    #[test]
    fn shared_custom_poster_keeps_its_message_reference_and_clears_it_when_replaced() {
        let conn = sqlite::open(":memory:").unwrap();
        crate::db::init_media_metadata_schema(&conn).unwrap();
        ensure_schema(&conn).unwrap();

        let sha = "a".repeat(64);
        let mut custom = sample_item("custom-key");
        custom.match_state = "custom".to_string();
        custom.custom_sha256 = Some(sha.clone());
        custom.custom_message_id = Some(42);
        upsert_shared_metadata(&conn, -42, &custom, &custom.aliases, 1).unwrap();

        assert_eq!(
            custom_sha_for(&conn, "custom-key").as_deref(),
            Some(sha.as_str())
        );
        assert_eq!(custom_message_id_for(&conn, "custom-key"), Some(42));

        let mut replacement = custom;
        replacement.match_state = "manual".to_string();
        replacement.custom_sha256 = None;
        replacement.custom_message_id = None;
        upsert_shared_metadata(&conn, -42, &replacement, &replacement.aliases, 2).unwrap();

        assert_eq!(custom_sha_for(&conn, "custom-key"), None);
        assert_eq!(custom_message_id_for(&conn, "custom-key"), None);
    }

    #[test]
    fn custom_image_filename_convention_is_hidden_and_discoverable() {
        let sha = "a".repeat(64);
        let file_name = format!("{sha}.img");
        assert!(is_poster_sync_document(&file_name, ""));
        assert!(is_custom_document(&file_name, ""));
        assert!(is_custom_document(
            "custom.img",
            "TRP1:custom:0123456789abcdef"
        ));
        assert!(!is_custom_document("poster.jpg", ""));
        assert_eq!(custom_sha_from_document(&file_name, ""), Some(sha.as_str()));
        assert_eq!(
            custom_sha_from_document("custom.img", "TRP1:custom:0123456789abcdef"),
            Some("0123456789abcdef")
        );
        assert_eq!(custom_sha_from_document("poster.jpg", ""), None);
    }

    #[test]
    fn local_manual_poster_is_protected_from_shared_snapshot() {
        let conn = sqlite::open(":memory:").unwrap();
        crate::db::init_media_metadata_schema(&conn).unwrap();
        ensure_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO media_metadata
                (media_key, channel_id, media_type, title, match_state, sync_source, updated_at)
             VALUES ('local-key', -42, 'movie', 'Local choice', 'manual', 'local', 1)",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO media_metadata_aliases (alias, media_key)
             VALUES ('lf:1', 'local-key')",
        )
        .unwrap();

        let item = sample_item("shared-key");
        let aliases = vec!["lf:1".to_string()];
        assert!(local_override_exists(&conn, &item, &aliases).unwrap());

        // A poster that arrived from a snapshot is not a local override.
        conn.execute(
            "UPDATE media_metadata SET sync_source = 'shared' WHERE media_key = 'local-key'",
        )
        .unwrap();
        assert!(!local_override_exists(&conn, &item, &aliases).unwrap());
    }
}
