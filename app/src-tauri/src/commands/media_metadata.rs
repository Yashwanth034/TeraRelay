use crate::db::DbConnection;
use base64::{engine::general_purpose, Engine as _};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlite::State as SqliteState;
use std::fs::{FileTimes, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Manager, State};

const TMDB_API_BASE: &str = "https://api.themoviedb.org/3";
const TMDB_IMAGE_BASE: &str = "https://image.tmdb.org/t/p";
const TMDB_KEYRING_SERVICE: &str = "io.terarelay.desktop.tmdb";
const MAX_LOOKUP_FILES: usize = 100;
const MAX_FETCH_FILES: usize = 500;
const MAX_CUSTOM_POSTER_BYTES: u64 = 12 * 1024 * 1024;
const MAX_ARTWORK_BYTES: usize = 12 * 1024 * 1024;
const ARTWORK_CACHE_MAX_BYTES: u64 = 512 * 1024 * 1024;
const ARTWORK_CACHE_TARGET_BYTES: u64 = 384 * 1024 * 1024;
const ARTWORK_CACHE_MAX_FILES: usize = 6_000;
const ARTWORK_CACHE_TARGET_FILES: usize = 4_500;
const ARTWORK_CACHE_PRUNE_INTERVAL_BYTES: u64 = 32 * 1024 * 1024;
const ARTWORK_CACHE_PRUNE_INTERVAL_SECS: u64 = 60 * 60;
static ARTWORK_CACHE_TEMP_ID: AtomicU64 = AtomicU64::new(0);
static ARTWORK_CACHE_PRUNE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static ARTWORK_CACHE_WRITTEN_BYTES: AtomicU64 = AtomicU64::new(0);
static ARTWORK_CACHE_LAST_PRUNE_AT: AtomicU64 = AtomicU64::new(0);
const AUTO_MATCH_MIN_CONFIDENCE: f64 = 0.85;
const TMDB_REQUEST_GAP: Duration = Duration::from_millis(140);

const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "m4v", "mkv", "mov", "avi", "webm", "wmv", "flv", "ts", "mts", "m2ts", "mpeg", "mpg",
    "3gp", "ogv",
];

const TECHNICAL_TOKENS: &[&str] = &[
    "2160p",
    "1080p",
    "720p",
    "480p",
    "4k",
    "uhd",
    "hdr",
    "hdr10",
    "hdr10+",
    "dv",
    "dolbyvision",
    "bluray",
    "blu-ray",
    "brrip",
    "bdrip",
    "webdl",
    "web-dl",
    "webrip",
    "remux",
    "x264",
    "x265",
    "h264",
    "h265",
    "hevc",
    "av1",
    "aac",
    "dts",
    "atmos",
    "truehd",
    "ddp",
    "proper",
    "repack",
    "extended",
    "uncut",
    "dubbed",
    "subbed",
    "10bit",
    "8bit",
    "hdcam",
    "camrip",
    "web",
];

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaFileRef {
    /// Frontend-stable key used only to map the response back to a card.
    pub client_key: String,
    #[serde(default)]
    pub logical_file_id: Option<String>,
    #[serde(default)]
    pub stack_id: Option<String>,
    #[serde(default)]
    pub folder_id: Option<i64>,
    #[serde(default)]
    pub message_id: Option<i64>,
    pub name: String,
    #[serde(default)]
    pub size: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaMetadata {
    pub media_key: String,
    pub media_type: String,
    pub title: String,
    pub original_title: Option<String>,
    pub year: Option<i32>,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub overview: Option<String>,
    pub poster_path: Option<String>,
    pub backdrop_path: Option<String>,
    pub genres: Vec<String>,
    pub runtime_minutes: Option<i32>,
    pub rating: Option<f64>,
    pub vote_count: Option<i64>,
    pub tmdb_id: Option<i64>,
    pub match_state: String,
    pub match_confidence: Option<f64>,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaMetadataMatch {
    pub client_key: String,
    pub metadata: MediaMetadata,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelMediaSettings {
    pub channel_id: i64,
    pub mode: String,
    pub auto_match: bool,
    #[serde(default = "default_view_sort")]
    pub view_sort: String,
}

fn default_view_sort() -> String {
    "oldest".to_string()
}

pub(crate) fn valid_view_sort(sort: &str) -> bool {
    matches!(
        sort,
        "oldest" | "newest" | "az" | "za" | "yearAsc" | "yearDesc"
    )
}

fn ensure_view_sort_column(conn: &sqlite::Connection) -> Result<(), String> {
    match conn.execute(
        "ALTER TABLE channel_media_settings ADD COLUMN view_sort TEXT NOT NULL DEFAULT 'oldest'",
    ) {
        Ok(()) => Ok(()),
        Err(error) => {
            let message = error.to_string().to_lowercase();
            if message.contains("duplicate") || message.contains("already exists") {
                Ok(())
            } else {
                Err(error.to_string())
            }
        }
    }
}

pub(crate) fn save_channel_view_sort(
    conn: &sqlite::Connection,
    channel_id: i64,
    sort: &str,
) -> Result<(), String> {
    if !valid_view_sort(sort) {
        return Err("Choose a channel sort from the list.".to_string());
    }
    ensure_view_sort_column(conn)?;
    let mut statement = conn
        .prepare(
            "INSERT INTO channel_media_settings (channel_id, mode, auto_match, updated_at, view_sort)
             VALUES (?, 'mixed', 1, ?, ?)
             ON CONFLICT(channel_id) DO UPDATE SET
                view_sort=excluded.view_sort,
                updated_at=excluded.updated_at",
        )
        .map_err(|error: sqlite::Error| error.to_string())?;
    statement
        .bind((1, channel_id))
        .map_err(|error| error.to_string())?;
    statement
        .bind((2, now_unix()))
        .map_err(|error| error.to_string())?;
    statement
        .bind((3, sort))
        .map_err(|error| error.to_string())?;
    statement
        .next()
        .map_err(|error: sqlite::Error| error.to_string())?;
    Ok(())
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FetchPostersResult {
    pub matched: u32,
    pub skipped: u32,
    pub failed: u32,
    pub errors: Vec<String>,
    pub matches: Vec<MediaMetadataMatch>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TmdbKeyStatus {
    pub available: bool,
    pub has_key: bool,
    pub source: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TmdbSearchResult {
    pub tmdb_id: i64,
    pub media_type: String,
    pub title: String,
    pub original_title: Option<String>,
    pub year: Option<i32>,
    pub overview: Option<String>,
    pub poster_url: Option<String>,
    pub backdrop_url: Option<String>,
    pub rating: Option<f64>,
    pub vote_count: Option<i64>,
}

#[derive(Clone, Debug, Default)]
struct ParsedMediaName {
    title: String,
    year: Option<i32>,
    season: Option<i32>,
    episode: Option<i32>,
    is_tv: bool,
}

#[derive(Clone, Debug, Default)]
struct TmdbSearchItem {
    id: i64,
    media_type: String,
    title: Option<String>,
    name: Option<String>,
    original_title: Option<String>,
    original_name: Option<String>,
    release_date: Option<String>,
    first_air_date: Option<String>,
    overview: Option<String>,
    poster_path: Option<String>,
    backdrop_path: Option<String>,
    vote_average: Option<f64>,
    vote_count: Option<i64>,
    popularity: Option<f64>,
}

#[derive(Clone, Debug, Default)]
struct TmdbDetails {
    id: i64,
    title: Option<String>,
    name: Option<String>,
    original_title: Option<String>,
    original_name: Option<String>,
    release_date: Option<String>,
    first_air_date: Option<String>,
    overview: Option<String>,
    poster_path: Option<String>,
    backdrop_path: Option<String>,
    genres: Vec<String>,
    runtime: Option<i32>,
    episode_run_time: Vec<i32>,
    vote_average: Option<f64>,
    vote_count: Option<i64>,
}

#[derive(Deserialize)]
struct TmdbSearchResponse {
    #[serde(default)]
    results: Vec<TmdbSearchItemRaw>,
}

#[derive(Deserialize)]
struct TmdbSearchItemRaw {
    id: i64,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    original_title: Option<String>,
    #[serde(default)]
    original_name: Option<String>,
    #[serde(default)]
    release_date: Option<String>,
    #[serde(default)]
    first_air_date: Option<String>,
    #[serde(default)]
    overview: Option<String>,
    #[serde(default)]
    poster_path: Option<String>,
    #[serde(default)]
    backdrop_path: Option<String>,
    #[serde(default)]
    vote_average: Option<f64>,
    #[serde(default)]
    vote_count: Option<i64>,
    #[serde(default)]
    popularity: Option<f64>,
}

#[derive(Deserialize)]
struct TmdbDetailsRaw {
    id: i64,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    original_title: Option<String>,
    #[serde(default)]
    original_name: Option<String>,
    #[serde(default)]
    release_date: Option<String>,
    #[serde(default)]
    first_air_date: Option<String>,
    #[serde(default)]
    overview: Option<String>,
    #[serde(default)]
    poster_path: Option<String>,
    #[serde(default)]
    backdrop_path: Option<String>,
    #[serde(default)]
    genres: Vec<TmdbGenreRaw>,
    #[serde(default)]
    runtime: Option<i32>,
    #[serde(default)]
    episode_run_time: Vec<i32>,
    #[serde(default)]
    vote_average: Option<f64>,
    #[serde(default)]
    vote_count: Option<i64>,
}

#[derive(Deserialize)]
struct TmdbGenreRaw {
    #[serde(default)]
    name: String,
}

fn require_poster_owner(conn: &sqlite::Connection, folder_id: i64) -> Result<(), String> {
    let backing_id = crate::commands::shared_channels::physical_id(conn, Some(folder_id))?
        .ok_or_else(|| "This channel cannot use movie posters.".to_string())?;
    crate::commands::logical_channels::require_owner_role(conn, backing_id)
}

/// TMDB credentials and poster settings are owner-only even though the
/// Settings dialog has no folder id to pass. A device with only joined
/// channels must not be able to install a key or search TMDB.
fn require_any_poster_owner(conn: &sqlite::Connection) -> Result<(), String> {
    let mut statement = conn
        .prepare("SELECT 1 FROM logical_channels WHERE role = 'owner' LIMIT 1")
        .map_err(|error: sqlite::Error| error.to_string())?;
    if statement
        .next()
        .map_err(|error: sqlite::Error| error.to_string())?
        == sqlite::State::Row
    {
        Ok(())
    } else {
        Err("Only a channel owner can manage movie posters.".to_string())
    }
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn is_video_name(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|value| value.to_str())
        .map(|extension| {
            VIDEO_EXTENSIONS
                .iter()
                .any(|candidate| extension.eq_ignore_ascii_case(candidate))
        })
        .unwrap_or(false)
}

fn is_technical_token(token: &str) -> bool {
    let cleaned = token.trim_matches(|character: char| {
        !character.is_ascii_alphanumeric() && character != '+' && character != '-'
    });
    TECHNICAL_TOKENS
        .iter()
        .any(|candidate| cleaned.eq_ignore_ascii_case(candidate))
}

fn parse_season_episode_token(token: &str) -> Option<(Option<i32>, Option<i32>)> {
    let upper = token.to_ascii_uppercase();
    if let Some(s_position) = upper.find('S') {
        let rest = &upper[s_position + 1..];
        if let Some(e_position) = rest.find('E') {
            let season_text = &rest[..e_position];
            let episode_text: String = rest[e_position + 1..]
                .chars()
                .take_while(|character| character.is_ascii_digit())
                .collect();
            if !season_text.is_empty()
                && season_text
                    .chars()
                    .all(|character| character.is_ascii_digit())
            {
                return Some((season_text.parse().ok(), episode_text.parse().ok()));
            }
        }
    }

    if let Some((left, right)) = token.split_once(['x', 'X']) {
        if !left.is_empty()
            && !right.is_empty()
            && left.len() <= 2
            && right.len() <= 3
            && left.chars().all(|character| character.is_ascii_digit())
            && right.chars().all(|character| character.is_ascii_digit())
        {
            return Some((left.parse().ok(), right.parse().ok()));
        }
    }

    if let Some(rest) = upper.strip_prefix('E') {
        if !rest.is_empty()
            && rest.len() <= 3
            && rest.chars().all(|character| character.is_ascii_digit())
        {
            return Some((None, rest.parse().ok()));
        }
    }

    None
}

fn parse_media_name(raw: &str) -> ParsedMediaName {
    let stem = Path::new(raw)
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or(raw);
    let spaced = stem.replace(['.', '_'], " ").replace('+', " ");
    let cleaned: String = spaced
        .chars()
        .map(|character| match character {
            '[' | ']' | '(' | ')' | '{' | '}' => ' ',
            other => other,
        })
        .collect();
    let tokens: Vec<&str> = cleaned.split_whitespace().collect();
    if tokens.is_empty() {
        return ParsedMediaName {
            title: stem.trim().to_string(),
            ..Default::default()
        };
    }

    let mut season = None;
    let mut episode = None;
    let mut marker_index = tokens.len();
    let mut index = 0;
    while index < tokens.len() {
        let token = tokens[index];
        if let Some((parsed_season, parsed_episode)) = parse_season_episode_token(token) {
            if parsed_season.is_some() {
                season = parsed_season;
            }
            if parsed_episode.is_some() {
                episode = parsed_episode;
            }
            marker_index = marker_index.min(index);
            index += 1;
            continue;
        }
        if token.eq_ignore_ascii_case("season") && index + 1 < tokens.len() {
            if let Ok(value) = tokens[index + 1].parse::<i32>() {
                season = Some(value);
                marker_index = marker_index.min(index);
                index += 2;
                continue;
            }
        }
        if token.eq_ignore_ascii_case("episode") && index + 1 < tokens.len() {
            if let Ok(value) = tokens[index + 1].parse::<i32>() {
                episode = Some(value);
                marker_index = marker_index.min(index);
                index += 2;
                continue;
            }
        }
        index += 1;
    }

    let technical_index = tokens.iter().position(|token| is_technical_token(token));

    let mut year_candidates = Vec::new();
    for (token_index, token) in tokens.iter().enumerate() {
        let candidate = token.split('-').next().unwrap_or(token);
        if candidate.len() == 4
            && candidate
                .chars()
                .all(|character| character.is_ascii_digit())
        {
            if let Ok(value) = candidate.parse::<i32>() {
                if (1900..=2100).contains(&value) {
                    year_candidates.push((token_index, value));
                }
            }
        }
    }

    let mut year = None;
    let mut year_index = None;
    if let Some((candidate_index, value)) = year_candidates.last().copied() {
        let first_token_is_title_number = candidate_index == 0
            && tokens.len() > 1
            && (is_technical_token(tokens[1]) || parse_season_episode_token(tokens[1]).is_some());
        if !first_token_is_title_number && (candidate_index > 0 || tokens.len() > 1) {
            year = Some(value);
            year_index = Some(candidate_index);
        }
    }

    let mut start = 0;
    let mut end = tokens.len();
    if let Some(candidate_index) = year_index {
        if candidate_index == 0 {
            start = 1;
        } else {
            end = end.min(candidate_index);
        }
    }
    if marker_index < end {
        end = marker_index;
    }
    if let Some(technical) = technical_index {
        if technical < end {
            end = technical;
        }
    }
    if start >= end {
        start = 0;
        end = tokens.len();
    }

    let mut title = tokens[start..end].join(" ");
    title = title
        .trim_matches(|character: char| {
            character.is_ascii_punctuation() || character.is_whitespace()
        })
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if title.is_empty() {
        title = spaced.trim().to_string();
    }

    ParsedMediaName {
        title,
        year,
        season,
        episode,
        is_tv: season.is_some() || episode.is_some(),
    }
}

fn normalized_title(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character.to_ascii_lowercase()
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn alias_keys(file: &MediaFileRef) -> Vec<String> {
    let mut aliases = Vec::new();
    if let Some(stack) = file
        .stack_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        aliases.push(format!("stack:{stack}"));
    }
    if let Some(logical) = file
        .logical_file_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        aliases.push(format!("lf:{logical}"));
    }
    if let (Some(folder), Some(message)) = (file.folder_id, file.message_id) {
        aliases.push(format!("msg:{folder}:{message}"));
    }
    if let Some(folder) = file.folder_id {
        let name = file.name.trim().to_lowercase();
        if file.size > 0 && !name.is_empty() && !name.eq_ignore_ascii_case("photo.jpg") {
            aliases.push(format!("name:{folder}:{name}:{}", file.size));
        }
    }
    if aliases.is_empty() {
        aliases.push(format!("client:{}", file.client_key));
    }
    aliases
}

fn find_metadata_key(
    conn: &sqlite::Connection,
    aliases: &[String],
) -> Result<Option<String>, String> {
    for alias in aliases {
        let mut statement = conn
            .prepare("SELECT media_key FROM media_metadata_aliases WHERE alias = ? LIMIT 1")
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .bind((1, alias.as_str()))
            .map_err(|error: sqlite::Error| error.to_string())?;
        if statement
            .next()
            .map_err(|error: sqlite::Error| error.to_string())?
            == SqliteState::Row
        {
            return statement
                .read::<String, _>(0)
                .map(Some)
                .map_err(|error| error.to_string());
        }
    }
    Ok(None)
}

pub(crate) fn load_metadata(
    conn: &sqlite::Connection,
    media_key: &str,
) -> Result<Option<MediaMetadata>, String> {
    let mut statement = conn
        .prepare(
            "SELECT media_key, media_type, title, original_title, year, season, episode,
                    overview, poster_path, backdrop_path, genres_json, runtime_minutes,
                    rating, vote_count, tmdb_id, match_state, match_confidence, updated_at
             FROM media_metadata WHERE media_key = ? LIMIT 1",
        )
        .map_err(|error: sqlite::Error| error.to_string())?;
    statement
        .bind((1, media_key))
        .map_err(|error: sqlite::Error| error.to_string())?;
    if statement
        .next()
        .map_err(|error: sqlite::Error| error.to_string())?
        != SqliteState::Row
    {
        return Ok(None);
    }

    let genres_json = statement
        .read::<String, _>("genres_json")
        .unwrap_or_else(|_| "[]".to_string());
    let genres = serde_json::from_str::<Vec<String>>(&genres_json).unwrap_or_default();
    Ok(Some(MediaMetadata {
        media_key: statement
            .read::<String, _>("media_key")
            .map_err(|error| error.to_string())?,
        media_type: statement
            .read::<String, _>("media_type")
            .map_err(|error| error.to_string())?,
        title: statement
            .read::<String, _>("title")
            .map_err(|error| error.to_string())?,
        original_title: statement
            .read::<Option<String>, _>("original_title")
            .ok()
            .flatten(),
        year: statement
            .read::<Option<i64>, _>("year")
            .ok()
            .flatten()
            .and_then(|value| i32::try_from(value).ok()),
        season: statement
            .read::<Option<i64>, _>("season")
            .ok()
            .flatten()
            .and_then(|value| i32::try_from(value).ok()),
        episode: statement
            .read::<Option<i64>, _>("episode")
            .ok()
            .flatten()
            .and_then(|value| i32::try_from(value).ok()),
        overview: statement
            .read::<Option<String>, _>("overview")
            .ok()
            .flatten(),
        poster_path: statement
            .read::<Option<String>, _>("poster_path")
            .ok()
            .flatten(),
        backdrop_path: statement
            .read::<Option<String>, _>("backdrop_path")
            .ok()
            .flatten(),
        genres,
        runtime_minutes: statement
            .read::<Option<i64>, _>("runtime_minutes")
            .ok()
            .flatten()
            .and_then(|value| i32::try_from(value).ok()),
        rating: statement.read::<Option<f64>, _>("rating").ok().flatten(),
        vote_count: statement
            .read::<Option<i64>, _>("vote_count")
            .ok()
            .flatten(),
        tmdb_id: statement.read::<Option<i64>, _>("tmdb_id").ok().flatten(),
        match_state: statement
            .read::<String, _>("match_state")
            .map_err(|error| error.to_string())?,
        match_confidence: statement
            .read::<Option<f64>, _>("match_confidence")
            .ok()
            .flatten(),
        updated_at: statement
            .read::<i64, _>("updated_at")
            .map_err(|error| error.to_string())?,
    }))
}

fn find_metadata_for_file(
    conn: &sqlite::Connection,
    file: &MediaFileRef,
) -> Result<Option<MediaMetadata>, String> {
    let aliases = alias_keys(file);
    let Some(media_key) = find_metadata_key(conn, &aliases)? else {
        return Ok(None);
    };
    load_metadata(conn, &media_key)
}

fn upsert_metadata(
    conn: &sqlite::Connection,
    channel_id: i64,
    file: &MediaFileRef,
    metadata: &MediaMetadata,
) -> Result<(), String> {
    let aliases = alias_keys(file);
    let genres_json = serde_json::to_string(&metadata.genres)
        .map_err(|error| format!("Could not encode movie genres: {error}"))?;

    {
        let mut statement = conn
            .prepare(
                "INSERT INTO media_metadata (
                    media_key, channel_id, media_type, title, original_title, year, season,
                    episode, overview, poster_path, backdrop_path, genres_json,
                    runtime_minutes, rating, vote_count, tmdb_id, match_state,
                    match_confidence, updated_at, sync_source
                 ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'local')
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
                    sync_source='local'",
            )
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .bind((1, metadata.media_key.as_str()))
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .bind((2, channel_id))
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .bind((3, metadata.media_type.as_str()))
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .bind((4, metadata.title.as_str()))
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .bind((5, metadata.original_title.as_deref()))
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .bind((6, metadata.year.map(i64::from)))
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .bind((7, metadata.season.map(i64::from)))
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .bind((8, metadata.episode.map(i64::from)))
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .bind((9, metadata.overview.as_deref()))
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .bind((10, metadata.poster_path.as_deref()))
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .bind((11, metadata.backdrop_path.as_deref()))
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .bind((12, genres_json.as_str()))
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .bind((13, metadata.runtime_minutes.map(i64::from)))
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .bind((14, metadata.rating))
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .bind((15, metadata.vote_count))
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .bind((16, metadata.tmdb_id))
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .bind((17, metadata.match_state.as_str()))
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .bind((18, metadata.match_confidence))
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .bind((19, metadata.updated_at))
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .next()
            .map_err(|error: sqlite::Error| error.to_string())?;
    }

    for alias in aliases {
        let mut statement = conn
            .prepare(
                "INSERT INTO media_metadata_aliases (alias, media_key) VALUES (?, ?)
                 ON CONFLICT(alias) DO UPDATE SET media_key=excluded.media_key",
            )
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .bind((1, alias.as_str()))
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .bind((2, metadata.media_key.as_str()))
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .next()
            .map_err(|error: sqlite::Error| error.to_string())?;
    }

    if metadata.match_state != "custom" {
        for key in [
            format!("custom-poster:{}", metadata.media_key),
            format!("custom-poster-message:{}", metadata.media_key),
        ] {
            let mut statement = conn
                .prepare("DELETE FROM media_metadata_meta WHERE key = ?")
                .map_err(|error: sqlite::Error| error.to_string())?;
            statement
                .bind((1, key.as_str()))
                .map_err(|error: sqlite::Error| error.to_string())?;
            statement
                .next()
                .map_err(|error: sqlite::Error| error.to_string())?;
        }
    }

    Ok(())
}

pub(crate) fn delete_metadata(conn: &sqlite::Connection, media_key: &str) -> Result<(), String> {
    {
        let mut statement = conn
            .prepare("DELETE FROM media_metadata_aliases WHERE media_key = ?")
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .bind((1, media_key))
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .next()
            .map_err(|error: sqlite::Error| error.to_string())?;
    }
    for key in [
        format!("custom-poster:{media_key}"),
        format!("custom-poster-message:{media_key}"),
    ] {
        let mut statement = conn
            .prepare("DELETE FROM media_metadata_meta WHERE key = ?")
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .bind((1, key.as_str()))
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .next()
            .map_err(|error: sqlite::Error| error.to_string())?;
    }
    let mut statement = conn
        .prepare("DELETE FROM media_metadata WHERE media_key = ?")
        .map_err(|error: sqlite::Error| error.to_string())?;
    statement
        .bind((1, media_key))
        .map_err(|error: sqlite::Error| error.to_string())?;
    statement
        .next()
        .map_err(|error: sqlite::Error| error.to_string())?;
    Ok(())
}

fn load_channel_settings(
    conn: &sqlite::Connection,
    channel_id: i64,
) -> Result<ChannelMediaSettings, String> {
    ensure_view_sort_column(conn)?;
    let mut statement = conn
        .prepare(
            "SELECT mode, auto_match, view_sort FROM channel_media_settings WHERE channel_id = ?",
        )
        .map_err(|error: sqlite::Error| error.to_string())?;
    statement
        .bind((1, channel_id))
        .map_err(|error: sqlite::Error| error.to_string())?;
    if statement
        .next()
        .map_err(|error: sqlite::Error| error.to_string())?
        == SqliteState::Row
    {
        let mode = statement
            .read::<String, _>(0)
            .map_err(|error| error.to_string())?;
        let auto_match = statement
            .read::<i64, _>(1)
            .map_err(|error| error.to_string())?
            != 0;
        let view_sort = statement
            .read::<String, _>(2)
            .unwrap_or_else(|_| default_view_sort());
        let view_sort = if valid_view_sort(&view_sort) {
            view_sort
        } else {
            default_view_sort()
        };
        return Ok(ChannelMediaSettings {
            channel_id,
            mode,
            auto_match,
            view_sort,
        });
    }
    Ok(ChannelMediaSettings {
        channel_id,
        mode: "mixed".to_string(),
        // Posters are fetched automatically for new and existing channels.
        // Personal channels are the only opt-out, and the fetch path still
        // uses a conservative filename gate before contacting TMDB.
        auto_match: true,
        view_sort: default_view_sort(),
    })
}

fn save_channel_settings(
    conn: &sqlite::Connection,
    settings: &ChannelMediaSettings,
) -> Result<(), String> {
    let mut statement = conn
        .prepare(
            "INSERT INTO channel_media_settings (channel_id, mode, auto_match, updated_at)
             VALUES (?, ?, ?, ?)
             ON CONFLICT(channel_id) DO UPDATE SET
                mode=excluded.mode,
                auto_match=excluded.auto_match,
                updated_at=excluded.updated_at",
        )
        .map_err(|error: sqlite::Error| error.to_string())?;
    statement
        .bind((1, settings.channel_id))
        .map_err(|error: sqlite::Error| error.to_string())?;
    statement
        .bind((2, settings.mode.as_str()))
        .map_err(|error: sqlite::Error| error.to_string())?;
    statement
        .bind((3, if settings.auto_match { 1_i64 } else { 0_i64 }))
        .map_err(|error: sqlite::Error| error.to_string())?;
    statement
        .bind((4, now_unix()))
        .map_err(|error: sqlite::Error| error.to_string())?;
    statement
        .next()
        .map_err(|error: sqlite::Error| error.to_string())?;
    Ok(())
}

fn valid_channel_mode(mode: &str) -> bool {
    matches!(mode, "movies" | "mixed" | "personal")
}

fn year_from_date(date: Option<&str>) -> Option<i32> {
    date?.get(0..4)?.parse::<i32>().ok()
}

fn tmdb_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(12))
        .timeout(Duration::from_secs(25))
        .user_agent("TeraRelay/0.2.6 (local movie metadata)")
        .build()
        .map_err(|_| "Could not create the TMDB client.".to_string())
}

static LAST_TMDB_REQUEST: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);

async fn respect_tmdb_rate_limit() {
    let wait = {
        let guard = LAST_TMDB_REQUEST
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .map(|last| TMDB_REQUEST_GAP.saturating_sub(last.elapsed()))
            .unwrap_or_default()
    };
    if !wait.is_zero() {
        tokio::time::sleep(wait).await;
    }
    if let Ok(mut guard) = LAST_TMDB_REQUEST.lock() {
        *guard = Some(Instant::now());
    }
}

async fn tmdb_get(
    client: &reqwest::Client,
    api_key: &str,
    path: &str,
    params: &[(&str, String)],
) -> Result<serde_json::Value, String> {
    respect_tmdb_rate_limit().await;
    let mut url = reqwest::Url::parse(&format!("{TMDB_API_BASE}{path}"))
        .map_err(|_| "Could not build a TMDB request.".to_string())?;
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("api_key", api_key);
        query.append_pair("language", "en-US");
        for (key, value) in params {
            query.append_pair(key, value);
        }
    }
    let response =
        client.get(url).send().await.map_err(|_| {
            "Could not reach TMDB. Check your connection and try again.".to_string()
        })?;
    let status = response.status();
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return Err("TMDB rejected the saved API key. Update it in Settings.".to_string());
    }
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err("TMDB rate limit reached. Try again in a moment.".to_string());
    }
    if !status.is_success() {
        return Err(format!("TMDB returned HTTP {status}."));
    }
    let body = response
        .text()
        .await
        .map_err(|_| "Could not read the TMDB response.".to_string())?;
    serde_json::from_str(&body).map_err(|_| "TMDB returned an unexpected response.".to_string())
}

async fn search_tmdb(
    client: &reqwest::Client,
    api_key: &str,
    media_type: &str,
    query: &str,
    year: Option<i32>,
) -> Result<Vec<TmdbSearchItem>, String> {
    let path = if media_type == "tv" {
        "/search/tv"
    } else {
        "/search/movie"
    };
    let mut params = vec![
        ("query", query.to_string()),
        ("include_adult", "false".to_string()),
    ];
    if let Some(year) = year {
        params.push((
            if media_type == "tv" {
                "first_air_date_year"
            } else {
                "year"
            },
            year.to_string(),
        ));
    }
    let response = tmdb_get(client, api_key, path, &params).await?;
    let parsed: TmdbSearchResponse = serde_json::from_value(response)
        .map_err(|_| "TMDB search returned an unexpected response.".to_string())?;
    Ok(parsed
        .results
        .into_iter()
        .map(|item| TmdbSearchItem {
            id: item.id,
            media_type: media_type.to_string(),
            title: item.title,
            name: item.name,
            original_title: item.original_title,
            original_name: item.original_name,
            release_date: item.release_date,
            first_air_date: item.first_air_date,
            overview: item.overview,
            poster_path: item.poster_path,
            backdrop_path: item.backdrop_path,
            vote_average: item.vote_average,
            vote_count: item.vote_count,
            popularity: item.popularity,
        })
        .collect())
}

fn candidate_title(item: &TmdbSearchItem) -> &str {
    item.title
        .as_deref()
        .or(item.name.as_deref())
        .unwrap_or_default()
}

fn candidate_year(item: &TmdbSearchItem) -> Option<i32> {
    year_from_date(
        item.release_date
            .as_deref()
            .or(item.first_air_date.as_deref()),
    )
}

fn candidate_score(item: &TmdbSearchItem, parsed: &ParsedMediaName) -> f64 {
    let query = normalized_title(&parsed.title);
    let title = normalized_title(candidate_title(item));
    let title_score = if !query.is_empty() && title == query {
        1.0
    } else if !query.is_empty() && (title.starts_with(&query) || query.starts_with(&title)) {
        0.72
    } else if !query.is_empty() && title.contains(&query) {
        0.5
    } else {
        0.18
    };
    let year_score = match (parsed.year, candidate_year(item)) {
        (Some(expected), Some(actual)) if expected == actual => 0.5,
        (Some(_), Some(_)) => 0.0,
        _ => 0.08,
    };
    title_score + year_score + item.popularity.unwrap_or(0.0) * 0.0001
}

fn confidence_for(item: &TmdbSearchItem, parsed: &ParsedMediaName) -> f64 {
    let query = normalized_title(&parsed.title);
    let title = normalized_title(candidate_title(item));
    let exact_title = !query.is_empty() && title == query;
    let same_year = match (parsed.year, candidate_year(item)) {
        (Some(expected), Some(actual)) => expected == actual,
        _ => false,
    };
    if exact_title && same_year {
        0.96
    } else if exact_title {
        0.82
    } else if title.starts_with(&query) || query.starts_with(&title) {
        0.66
    } else {
        0.42
    }
}

async fn fetch_details(
    client: &reqwest::Client,
    api_key: &str,
    media_type: &str,
    tmdb_id: i64,
) -> Result<TmdbDetails, String> {
    let path = if media_type == "tv" {
        format!("/tv/{tmdb_id}")
    } else {
        format!("/movie/{tmdb_id}")
    };
    let response = tmdb_get(client, api_key, &path, &[]).await?;
    let raw: TmdbDetailsRaw = serde_json::from_value(response)
        .map_err(|_| "TMDB details returned an unexpected response.".to_string())?;
    Ok(TmdbDetails {
        id: raw.id,
        title: raw.title,
        name: raw.name,
        original_title: raw.original_title,
        original_name: raw.original_name,
        release_date: raw.release_date,
        first_air_date: raw.first_air_date,
        overview: raw.overview,
        poster_path: raw.poster_path,
        backdrop_path: raw.backdrop_path,
        genres: raw
            .genres
            .into_iter()
            .map(|genre| genre.name)
            .filter(|name| !name.trim().is_empty())
            .collect(),
        runtime: raw.runtime,
        episode_run_time: raw.episode_run_time,
        vote_average: raw.vote_average,
        vote_count: raw.vote_count,
    })
}

fn metadata_from_details(
    media_key: String,
    media_type: &str,
    parsed: &ParsedMediaName,
    details: &TmdbDetails,
    match_state: &str,
    match_confidence: Option<f64>,
) -> MediaMetadata {
    let title = details
        .title
        .clone()
        .or_else(|| details.name.clone())
        .unwrap_or_else(|| parsed.title.clone());
    let original_title = details
        .original_title
        .clone()
        .or_else(|| details.original_name.clone());
    let year = year_from_date(
        details
            .release_date
            .as_deref()
            .or(details.first_air_date.as_deref()),
    )
    .or(parsed.year);
    MediaMetadata {
        media_key,
        media_type: media_type.to_string(),
        title,
        original_title,
        year,
        season: parsed.season,
        episode: parsed.episode,
        overview: details
            .overview
            .clone()
            .filter(|value| !value.trim().is_empty()),
        poster_path: details.poster_path.clone(),
        backdrop_path: details.backdrop_path.clone(),
        genres: details.genres.clone(),
        runtime_minutes: details
            .runtime
            .or_else(|| details.episode_run_time.first().copied()),
        rating: details.vote_average,
        vote_count: details.vote_count,
        tmdb_id: Some(details.id),
        match_state: match_state.to_string(),
        match_confidence,
        updated_at: now_unix(),
    }
}

async fn resolve_one(
    client: &reqwest::Client,
    api_key: &str,
    file: &MediaFileRef,
    parsed: &ParsedMediaName,
    media_key: String,
) -> Result<MediaMetadata, String> {
    let media_type = if parsed.is_tv { "tv" } else { "movie" };
    let mut candidates =
        search_tmdb(client, api_key, media_type, &parsed.title, parsed.year).await?;
    if candidates.is_empty() && parsed.year.is_some() {
        candidates = search_tmdb(client, api_key, media_type, &parsed.title, None).await?;
    }
    let best = candidates
        .into_iter()
        .max_by(|left, right| {
            candidate_score(left, parsed)
                .partial_cmp(&candidate_score(right, parsed))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .ok_or_else(|| "No TMDB match found.".to_string())?;
    let confidence = confidence_for(&best, parsed);
    if confidence < AUTO_MATCH_MIN_CONFIDENCE {
        return Err(format!(
            "TMDB match is ambiguous (confidence {:.0}%). Choose the correct title manually.",
            confidence * 100.0
        ));
    }
    let details = fetch_details(client, api_key, media_type, best.id).await?;
    let _ = file;
    Ok(metadata_from_details(
        media_key,
        media_type,
        parsed,
        &details,
        "auto",
        Some(confidence),
    ))
}

fn artwork_kind(kind: &str) -> Result<(&'static str, &'static str), String> {
    match kind {
        "poster" => Ok(("poster_path", "w342")),
        "posterLarge" => Ok(("poster_path", "w500")),
        "backdrop" => Ok(("backdrop_path", "w300")),
        "backdropLarge" => Ok(("backdrop_path", "w780")),
        _ => Err("Unknown poster artwork size.".to_string()),
    }
}

fn artwork_cache_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app
        .path()
        .app_cache_dir()
        .map_err(|error: tauri::Error| error.to_string())?
        .join("posters");
    std::fs::create_dir_all(&dir)
        .map_err(|error| format!("Could not create the poster cache: {error}"))?;
    prune_artwork_cache_if_due(&dir);
    Ok(dir)
}

fn artwork_cache_prefix(media_key: &str) -> String {
    let digest = Sha256::digest(media_key.as_bytes());
    digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>()
}

fn artwork_cache_name(media_key: &str, kind: &str) -> String {
    format!("{}-{kind}.jpg", artwork_cache_prefix(media_key))
}

pub(crate) fn delete_artwork_cache(app: &AppHandle, media_key: &str) -> Result<(), String> {
    let cache_dir = artwork_cache_dir(app)?;
    let prefix = format!("{}-", artwork_cache_prefix(media_key));
    for entry in std::fs::read_dir(&cache_dir)
        .map_err(|error| format!("Could not read the poster cache: {error}"))?
        .flatten()
    {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with(&prefix) && entry.path().is_file() {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    Ok(())
}

pub(crate) fn is_supported_custom_image(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xFF, 0xD8, 0xFF])
        || bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || bytes.starts_with(b"GIF87a")
        || bytes.starts_with(b"GIF89a")
        || (bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP")
}

fn valid_artwork_bytes(bytes: &[u8]) -> bool {
    !bytes.is_empty() && bytes.len() <= MAX_ARTWORK_BYTES && is_supported_custom_image(bytes)
}

fn read_cached_artwork(path: &Path) -> Option<Vec<u8>> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_ARTWORK_BYTES as u64 {
        let _ = std::fs::remove_file(path);
        return None;
    }

    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(_) => return None,
    };
    if !valid_artwork_bytes(&bytes) {
        let _ = std::fs::remove_file(path);
        return None;
    }
    if let Ok(file) = OpenOptions::new().read(true).open(path) {
        let _ = file.set_times(FileTimes::new().set_accessed(SystemTime::now()));
    }
    Some(bytes)
}

fn read_cached_artwork_for_metadata(path: &Path, updated_at: i64) -> Option<Vec<u8>> {
    let metadata = std::fs::metadata(path).ok()?;
    let modified_at = metadata
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs() as i64;
    if modified_at < updated_at {
        let _ = std::fs::remove_file(path);
        return None;
    }
    read_cached_artwork(path)
}

fn is_owned_artwork_cache_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".jpg") else {
        return false;
    };
    let Some((prefix, kind)) = stem.split_once('-') else {
        return false;
    };
    prefix.len() == 32
        && prefix.bytes().all(|byte| byte.is_ascii_hexdigit())
        && matches!(
            kind,
            "poster" | "posterLarge" | "backdrop" | "backdropLarge"
        )
}

fn prune_artwork_cache_if_due(cache_dir: &Path) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let previous = ARTWORK_CACHE_LAST_PRUNE_AT.load(Ordering::Relaxed);
    if now.saturating_sub(previous) < ARTWORK_CACHE_PRUNE_INTERVAL_SECS {
        return;
    }
    if ARTWORK_CACHE_LAST_PRUNE_AT
        .compare_exchange(previous, now, Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
    {
        prune_artwork_cache(cache_dir);
    }
}

fn prune_artwork_cache(cache_dir: &Path) {
    let Ok(_guard) = ARTWORK_CACHE_PRUNE_LOCK.lock() else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(cache_dir) else {
        return;
    };

    let mut files = Vec::new();
    let mut total_bytes = 0_u64;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !is_owned_artwork_cache_name(&name) {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let last_used = metadata
            .accessed()
            .or_else(|_| metadata.modified())
            .unwrap_or(UNIX_EPOCH);
        total_bytes = total_bytes.saturating_add(metadata.len());
        files.push((last_used, metadata.len(), path));
    }

    if total_bytes <= ARTWORK_CACHE_MAX_BYTES && files.len() <= ARTWORK_CACHE_MAX_FILES {
        return;
    }

    files.sort_by_key(|(modified, _, _)| *modified);
    while !files.is_empty()
        && (total_bytes > ARTWORK_CACHE_TARGET_BYTES || files.len() > ARTWORK_CACHE_TARGET_FILES)
    {
        let (_, bytes, path) = files.remove(0);
        if std::fs::remove_file(path).is_ok() {
            total_bytes = total_bytes.saturating_sub(bytes);
        }
    }
}

fn write_cache_bytes(cache_dir: &Path, name: &str, bytes: &[u8]) -> Result<(), String> {
    if !valid_artwork_bytes(bytes) {
        return Err(
            "Poster image data is empty, unsupported, or exceeds the cache limit.".to_string(),
        );
    }

    let path = cache_dir.join(name);
    let nonce = ARTWORK_CACHE_TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let temporary = cache_dir.join(format!("{name}.tmp-{}-{nonce}", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(|error| format!("Could not create a temporary poster cache file: {error}"))?;
    if let Err(error) = file.write_all(bytes) {
        let _ = std::fs::remove_file(&temporary);
        return Err(format!("Could not write the poster cache: {error}"));
    }
    drop(file);

    if let Err(error) = std::fs::rename(&temporary, &path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(format!("Could not finalize the poster cache: {error}"));
    }
    let should_prune = ARTWORK_CACHE_WRITTEN_BYTES
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |pending| {
            let total = pending.saturating_add(bytes.len() as u64);
            Some(if total >= ARTWORK_CACHE_PRUNE_INTERVAL_BYTES {
                total - ARTWORK_CACHE_PRUNE_INTERVAL_BYTES
            } else {
                total
            })
        })
        .map(|pending| {
            pending.saturating_add(bytes.len() as u64) >= ARTWORK_CACHE_PRUNE_INTERVAL_BYTES
        })
        .unwrap_or(false);
    if should_prune {
        prune_artwork_cache(cache_dir);
    }
    Ok(())
}

pub(crate) fn cached_custom_bytes(app: &AppHandle, media_key: &str) -> Option<Vec<u8>> {
    let path = artwork_cache_dir(app)
        .ok()?
        .join(artwork_cache_name(media_key, "poster"));
    read_cached_artwork(&path)
}

fn artwork_data_url(bytes: Vec<u8>) -> String {
    let mime = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        "image/gif"
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else {
        "image/jpeg"
    };
    format!(
        "data:{mime};base64,{}",
        general_purpose::STANDARD.encode(bytes)
    )
}

fn valid_remote_artwork_path(path: &str) -> bool {
    path.starts_with('/') && !path.contains("..") && path.len() <= 512
}

async fn download_artwork_to_cache(
    app: &AppHandle,
    client: &reqwest::Client,
    media_key: &str,
    kind: &str,
    remote_path: Option<&str>,
) -> Result<bool, String> {
    let Some(remote_path) = remote_path else {
        return Ok(false);
    };
    if !valid_remote_artwork_path(remote_path) {
        return Ok(false);
    }
    let (_, size) = artwork_kind(kind)?;
    let cache_dir = artwork_cache_dir(app)?;
    let cache_path = cache_dir.join(artwork_cache_name(media_key, kind));
    if read_cached_artwork(&cache_path).is_some() {
        return Ok(true);
    }
    let url = format!("{TMDB_IMAGE_BASE}/{size}{remote_path}");
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|_| "Could not download TMDB artwork.".to_string())?;
    if !response.status().is_success() {
        return Ok(false);
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|_| "Could not read TMDB artwork.".to_string())?;
    if !valid_artwork_bytes(&bytes) {
        return Ok(false);
    }
    write_cache_bytes(&cache_dir, &artwork_cache_name(media_key, kind), &bytes)?;
    Ok(true)
}

async fn prefetch_artwork(app: &AppHandle, client: &reqwest::Client, metadata: &MediaMetadata) {
    let _ = download_artwork_to_cache(
        app,
        client,
        &metadata.media_key,
        "backdrop",
        metadata.backdrop_path.as_deref(),
    )
    .await;
    let _ = download_artwork_to_cache(
        app,
        client,
        &metadata.media_key,
        "poster",
        metadata.poster_path.as_deref(),
    )
    .await;
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
fn tmdb_profile_key(app: &AppHandle) -> Result<String, String> {
    let app_data = app
        .path()
        .app_data_dir()
        .map_err(|error: tauri::Error| error.to_string())?;
    let digest = Sha256::digest(app_data.to_string_lossy().as_bytes());
    let suffix = digest[..12]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    Ok(format!("tmdb-api-{suffix}"))
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
fn tmdb_keyring_entry(app: &AppHandle) -> Result<keyring::Entry, String> {
    keyring::Entry::new(TMDB_KEYRING_SERVICE, &tmdb_profile_key(app)?)
        .map_err(|error| format!("OS credential storage is unavailable: {error}"))
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
fn keyring_tmdb_api_key(app: &AppHandle) -> Result<Option<String>, String> {
    match tmdb_keyring_entry(app)?.get_password() {
        Ok(value) => {
            let value = value.trim().to_string();
            Ok((!value.is_empty()).then_some(value))
        }
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(error) => Err(format!(
            "Could not read the TMDB API key from OS credential storage: {error}"
        )),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
fn keyring_tmdb_api_key(_app: &AppHandle) -> Result<Option<String>, String> {
    Ok(None)
}

fn env_tmdb_api_key() -> Option<String> {
    ["TERARELAY_TMDB_API_KEY", "TMDB_API_KEY"]
        .iter()
        .find_map(|name| {
            std::env::var(name)
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        })
}

fn valid_tmdb_api_key(api_key: &str) -> bool {
    (8..=256).contains(&api_key.len())
        && !api_key
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
}

pub(crate) fn read_stored_tmdb_api_key(
    conn: &sqlite::Connection,
) -> Result<Option<String>, String> {
    let mut statement = conn
        .prepare("SELECT value FROM media_metadata_meta WHERE key = 'tmdb-api-key' LIMIT 1")
        .map_err(|error: sqlite::Error| error.to_string())?;
    if statement
        .next()
        .map_err(|error: sqlite::Error| error.to_string())?
        != SqliteState::Row
    {
        return Ok(None);
    }
    let value = statement
        .read::<String, _>(0)
        .map_err(|error: sqlite::Error| error.to_string())?;
    let value = value.trim();
    Ok(valid_tmdb_api_key(value).then(|| value.to_string()))
}

pub(crate) fn write_stored_tmdb_api_key(
    conn: &sqlite::Connection,
    api_key: Option<&str>,
) -> Result<(), String> {
    if let Some(api_key) = api_key {
        if !valid_tmdb_api_key(api_key) {
            return Err("Enter a valid TMDB API key.".to_string());
        }
        let mut statement = conn
            .prepare(
                "INSERT INTO media_metadata_meta(key, value) VALUES ('tmdb-api-key', ?)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            )
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .bind((1, api_key))
            .map_err(|error: sqlite::Error| error.to_string())?;
        statement
            .next()
            .map_err(|error: sqlite::Error| error.to_string())?;
        return Ok(());
    }
    let mut statement = conn
        .prepare("DELETE FROM media_metadata_meta WHERE key = 'tmdb-api-key'")
        .map_err(|error: sqlite::Error| error.to_string())?;
    statement
        .next()
        .map_err(|error: sqlite::Error| error.to_string())?;
    Ok(())
}

fn resolve_tmdb_api_key(
    app: &AppHandle,
    conn: &sqlite::Connection,
) -> Result<Option<(String, String)>, String> {
    if let Some(key) = env_tmdb_api_key() {
        return Ok(Some((key, "env".to_string())));
    }
    if let Some(key) = read_stored_tmdb_api_key(conn)? {
        return Ok(Some((key, "saved".to_string())));
    }
    if let Some(key) = keyring_tmdb_api_key(app)? {
        write_stored_tmdb_api_key(conn, Some(&key))?;
        return Ok(Some((key, "saved".to_string())));
    }
    Ok(None)
}

pub(crate) fn shareable_tmdb_api_key(app: &AppHandle, conn: &sqlite::Connection) -> Option<String> {
    resolve_tmdb_api_key(app, conn)
        .ok()
        .flatten()
        .map(|(key, _)| key)
}

fn key_status(app: &AppHandle, conn: &sqlite::Connection) -> TmdbKeyStatus {
    match resolve_tmdb_api_key(app, conn) {
        Ok(Some((_, source))) => TmdbKeyStatus {
            available: true,
            has_key: true,
            source,
        },
        Ok(None) => TmdbKeyStatus {
            available: true,
            has_key: false,
            source: "none".to_string(),
        },
        Err(_) => TmdbKeyStatus {
            available: false,
            has_key: false,
            source: "none".to_string(),
        },
    }
}

#[tauri::command]
pub fn cmd_get_media_metadata(
    files: Vec<MediaFileRef>,
    db_pool: State<'_, DbConnection>,
) -> Result<Vec<MediaMetadataMatch>, String> {
    if files.len() > MAX_LOOKUP_FILES {
        return Err("Too many files requested at once.".to_string());
    }
    let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
    let mut matches = Vec::new();
    for file in files {
        if let Some(metadata) = find_metadata_for_file(&conn, &file)? {
            matches.push(MediaMetadataMatch {
                client_key: file.client_key,
                metadata,
            });
        }
    }
    Ok(matches)
}

/// Read the channel's poster metadata through one SQLite statement. Keeping
/// the metadata columns in the outer query avoids preparing a second statement
/// for every alias while the channel cursor is active.
fn load_channel_metadata(
    conn: &sqlite::Connection,
    folder_id: i64,
    limit: i64,
    offset: i64,
) -> Result<Vec<MediaMetadataMatch>, String> {
    let mut statement = conn
        .prepare(
            "SELECT a.alias,
                    m.media_key, m.media_type, m.title, m.original_title, m.year,
                    m.season, m.episode, NULL, m.poster_path, m.backdrop_path,
                    m.genres_json, m.runtime_minutes, m.rating, m.vote_count, m.tmdb_id,
                    m.match_state, m.match_confidence, m.updated_at
             FROM media_metadata_aliases a
             JOIN media_metadata m ON m.media_key = a.media_key
             WHERE m.channel_id = ?
             ORDER BY a.rowid
             LIMIT ? OFFSET ?",
        )
        .map_err(|error: sqlite::Error| error.to_string())?;
    statement
        .bind((1, folder_id))
        .map_err(|error: sqlite::Error| error.to_string())?;
    statement
        .bind((2, limit))
        .map_err(|error: sqlite::Error| error.to_string())?;
    statement
        .bind((3, offset))
        .map_err(|error: sqlite::Error| error.to_string())?;

    let mut matches = Vec::new();
    while statement
        .next()
        .map_err(|error: sqlite::Error| error.to_string())?
        == SqliteState::Row
    {
        let alias = statement
            .read::<String, _>(0)
            .map_err(|error: sqlite::Error| error.to_string())?;
        let genres_json = statement
            .read::<String, _>(11)
            .unwrap_or_else(|_| "[]".to_string());
        let genres = serde_json::from_str::<Vec<String>>(&genres_json).unwrap_or_default();
        let metadata = MediaMetadata {
            media_key: statement.read::<String, _>(1).map_err(|e| e.to_string())?,
            media_type: statement.read::<String, _>(2).map_err(|e| e.to_string())?,
            title: statement.read::<String, _>(3).map_err(|e| e.to_string())?,
            original_title: statement.read::<Option<String>, _>(4).ok().flatten(),
            year: statement
                .read::<Option<i64>, _>(5)
                .ok()
                .flatten()
                .and_then(|value| i32::try_from(value).ok()),
            season: statement
                .read::<Option<i64>, _>(6)
                .ok()
                .flatten()
                .and_then(|value| i32::try_from(value).ok()),
            episode: statement
                .read::<Option<i64>, _>(7)
                .ok()
                .flatten()
                .and_then(|value| i32::try_from(value).ok()),
            overview: statement.read::<Option<String>, _>(8).ok().flatten(),
            poster_path: statement.read::<Option<String>, _>(9).ok().flatten(),
            backdrop_path: statement.read::<Option<String>, _>(10).ok().flatten(),
            genres,
            runtime_minutes: statement
                .read::<Option<i64>, _>(12)
                .ok()
                .flatten()
                .and_then(|value| i32::try_from(value).ok()),
            rating: statement.read::<Option<f64>, _>(13).ok().flatten(),
            vote_count: statement.read::<Option<i64>, _>(14).ok().flatten(),
            tmdb_id: statement.read::<Option<i64>, _>(15).ok().flatten(),
            match_state: statement.read::<String, _>(16).map_err(|e| e.to_string())?,
            match_confidence: statement.read::<Option<f64>, _>(17).ok().flatten(),
            updated_at: statement.read::<i64, _>(18).map_err(|e| e.to_string())?,
        };
        matches.push(MediaMetadataMatch {
            client_key: alias,
            metadata,
        });
    }
    Ok(matches)
}

#[tauri::command]
pub fn cmd_get_channel_media_metadata(
    folder_id: i64,
    limit: Option<i64>,
    offset: Option<i64>,
    db_pool: State<'_, DbConnection>,
) -> Result<Vec<MediaMetadataMatch>, String> {
    // One page stays small enough for the WebKit IPC bridge. Callers walk
    // offset until a short page comes back instead of loading a whole library.
    let limit = limit.unwrap_or(400).clamp(1, 500);
    let offset = offset.unwrap_or(0).max(0);
    let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
    load_channel_metadata(&conn, folder_id, limit, offset)
}

#[tauri::command]
pub async fn cmd_fetch_media_posters(
    folder_id: i64,
    files: Vec<MediaFileRef>,
    force: bool,
    auto: Option<bool>,
    app: AppHandle,
    db_pool: State<'_, DbConnection>,
) -> Result<FetchPostersResult, String> {
    if files.len() > MAX_FETCH_FILES {
        return Err(format!(
            "Choose at most {MAX_FETCH_FILES} files per poster fetch."
        ));
    }
    if files.is_empty() {
        return Ok(FetchPostersResult {
            matched: 0,
            skipped: 0,
            failed: 0,
            errors: Vec::new(),
            matches: Vec::new(),
        });
    }

    let settings = {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        require_poster_owner(&conn, folder_id)?;
        load_channel_settings(&conn, folder_id)?
    };
    if settings.mode == "personal" {
        return Err(
            "This channel is set to Personal. Switch it to Movies & TV or Mixed before fetching posters."
                .to_string(),
        );
    }

    let (api_key, _) = {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        resolve_tmdb_api_key(&app, &conn)?.ok_or_else(|| {
            "The TMDB API key saved on your computer is not on this device yet. Open this channel once on that computer.".to_string()
        })?
    };
    let client = tmdb_client()?;
    let db = db_pool.inner().clone();

    let mut result = FetchPostersResult {
        matched: 0,
        skipped: 0,
        failed: 0,
        errors: Vec::new(),
        matches: Vec::new(),
    };

    for file in files {
        if !is_video_name(&file.name) {
            result.skipped += 1;
            continue;
        }
        let parsed = parse_media_name(&file.name);
        // Automatic matching is deliberately conservative: a generic personal
        // clip such as IMG_1234.mp4 is never sent to TMDB. Manual matching can
        // still resolve any video the user explicitly chooses.
        if (auto.unwrap_or(false) || settings.mode == "mixed")
            && parsed.year.is_none()
            && !parsed.is_tv
        {
            result.skipped += 1;
            continue;
        }
        let mut replace_existing = false;
        {
            let existing = {
                let conn = db.lock().map_err(|_| "DB poisoned".to_string())?;
                find_metadata_for_file(&conn, &file)?
            };
            if let Some(existing) = existing {
                // A poster the user chose by hand is permanent until they
                // change or clear it. Neither auto-match nor a forced fetch
                // may overwrite it.
                if existing.match_state == "manual" || existing.match_state == "custom" || !force {
                    result.skipped += 1;
                    continue;
                }
                replace_existing = true;
            }
        }

        let media_key = alias_keys(&file)[0].clone();
        match resolve_one(&client, &api_key, &file, &parsed, media_key).await {
            Ok(metadata) => {
                {
                    let conn = db.lock().map_err(|_| "DB poisoned".to_string())?;
                    upsert_metadata(&conn, folder_id, &file, &metadata)?;
                }
                if replace_existing {
                    delete_artwork_cache(&app, &metadata.media_key)?;
                }
                prefetch_artwork(&app, &client, &metadata).await;
                result.matched += 1;
                result.matches.push(MediaMetadataMatch {
                    client_key: file.client_key,
                    metadata,
                });
            }
            Err(error) => {
                result.failed += 1;
                if result.errors.len() < 20 {
                    result.errors.push(format!("{}: {error}", file.name));
                }
            }
        }
        tokio::time::sleep(TMDB_REQUEST_GAP).await;
    }

    Ok(result)
}

#[tauri::command]
pub async fn cmd_search_tmdb_media(
    query: String,
    media_type: Option<String>,
    app: AppHandle,
    db_pool: State<'_, DbConnection>,
) -> Result<Vec<TmdbSearchResult>, String> {
    {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        require_any_poster_owner(&conn)?;
    }
    let query = query.trim();
    if query.len() < 2 {
        return Ok(Vec::new());
    }
    if query.len() > 200 {
        return Err("Search text is too long.".to_string());
    }
    let (api_key, _) = {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        resolve_tmdb_api_key(&app, &conn)?.ok_or_else(|| {
            "The TMDB API key saved on your computer is not on this device yet. Open this channel once on that computer.".to_string()
        })?
    };
    let client = tmdb_client()?;
    let requested = media_type.as_deref().unwrap_or("all");
    let kinds: Vec<&str> = match requested {
        "movie" => vec!["movie"],
        "tv" => vec!["tv"],
        _ => vec!["movie", "tv"],
    };

    let mut items = Vec::new();
    for kind in &kinds {
        match search_tmdb(&client, &api_key, kind, query, None).await {
            Ok(mut found) => items.append(&mut found),
            Err(error) if kinds.len() > 1 => {
                log::warn!("TMDB {kind} search failed: {error}");
            }
            Err(error) => return Err(error),
        }
    }
    items.sort_by(|left, right| {
        right
            .popularity
            .unwrap_or(0.0)
            .partial_cmp(&left.popularity.unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    items.truncate(20);

    Ok(items
        .into_iter()
        .map(|item| {
            let title = candidate_title(&item).to_string();
            let original_title = item
                .original_title
                .clone()
                .or_else(|| item.original_name.clone());
            let year = candidate_year(&item);
            let overview = item
                .overview
                .clone()
                .filter(|value| !value.trim().is_empty());
            let poster_url = item
                .poster_path
                .as_deref()
                .filter(|path| valid_remote_artwork_path(path))
                .map(|path| format!("{TMDB_IMAGE_BASE}/w342{path}"));
            let backdrop_url = item
                .backdrop_path
                .as_deref()
                .filter(|path| valid_remote_artwork_path(path))
                .map(|path| format!("{TMDB_IMAGE_BASE}/w780{path}"));
            TmdbSearchResult {
                tmdb_id: item.id,
                media_type: item.media_type,
                title,
                original_title,
                year,
                overview,
                poster_url,
                backdrop_url,
                rating: item.vote_average,
                vote_count: item.vote_count,
            }
        })
        .collect())
}

#[tauri::command]
pub async fn cmd_set_media_metadata(
    folder_id: i64,
    file: MediaFileRef,
    tmdb_id: i64,
    media_type: String,
    app: AppHandle,
    db_pool: State<'_, DbConnection>,
) -> Result<MediaMetadata, String> {
    if media_type != "movie" && media_type != "tv" {
        return Err("Choose either a movie or a TV match.".to_string());
    }
    if tmdb_id <= 0 {
        return Err("TMDB match is invalid.".to_string());
    }
    {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        require_poster_owner(&conn, folder_id)?;
    }
    let (api_key, _) = {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        resolve_tmdb_api_key(&app, &conn)?.ok_or_else(|| {
            "The TMDB API key saved on your computer is not on this device yet. Open this channel once on that computer.".to_string()
        })?
    };
    let client = tmdb_client()?;
    let details = fetch_details(&client, &api_key, &media_type, tmdb_id).await?;
    let parsed = parse_media_name(&file.name);
    let media_key = alias_keys(&file)[0].clone();
    let metadata = metadata_from_details(
        media_key,
        &media_type,
        &parsed,
        &details,
        "manual",
        Some(1.0),
    );
    {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        upsert_metadata(&conn, folder_id, &file, &metadata)?;
    }
    // The cache name is keyed to the file, not the TMDB result, so a manual
    // replacement must clear the old image before caching the chosen one.
    delete_artwork_cache(&app, &metadata.media_key)?;
    prefetch_artwork(&app, &client, &metadata).await;
    Ok(metadata)
}

/// Save an image the user picked from their own files as this file's poster.
/// The image is copied into the local artwork cache; the source file is never
/// moved, renamed, uploaded, or modified. It stays until the user replaces or
/// clears it, and auto-matching will not overwrite it.
#[tauri::command]
pub fn cmd_set_custom_poster(
    folder_id: i64,
    file: MediaFileRef,
    path: String,
    app: AppHandle,
    db_pool: State<'_, DbConnection>,
) -> Result<MediaMetadata, String> {
    {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        require_poster_owner(&conn, folder_id)?;
    }
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("Choose an image file first.".to_string());
    }
    let source = Path::new(trimmed);
    let info =
        std::fs::metadata(source).map_err(|error| format!("Could not read that image: {error}"))?;
    if !info.is_file() {
        return Err("That selection is not an image file.".to_string());
    }
    if info.len() == 0 || info.len() > MAX_CUSTOM_POSTER_BYTES {
        return Err("Choose an image smaller than 12 MB.".to_string());
    }
    let bytes =
        std::fs::read(source).map_err(|error| format!("Could not read that image: {error}"))?;
    if !is_supported_custom_image(&bytes) {
        return Err("Choose a JPG, PNG, WebP, or GIF image.".to_string());
    }

    let media_key = alias_keys(&file)[0].clone();
    let metadata = MediaMetadata {
        media_key: media_key.clone(),
        media_type: "movie".to_string(),
        title: file.name.clone(),
        original_title: None,
        year: None,
        season: None,
        episode: None,
        overview: None,
        poster_path: None,
        backdrop_path: None,
        genres: Vec::new(),
        runtime_minutes: None,
        rating: None,
        vote_count: None,
        tmdb_id: None,
        match_state: "custom".to_string(),
        match_confidence: Some(1.0),
        updated_at: now_unix(),
    };

    let sha = crate::commands::poster_sync::persist_custom_image(&app, &bytes)?;
    {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        upsert_metadata(&conn, folder_id, &file, &metadata)?;
        let mut statement = conn
            .prepare(
                "INSERT INTO media_metadata_meta(key, value) VALUES (?, ?)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            )
            .map_err(|error: sqlite::Error| error.to_string())?;
        let key = format!("custom-poster:{media_key}");
        statement
            .bind((1, key.as_str()))
            .map_err(|error| error.to_string())?;
        statement
            .bind((2, sha.as_str()))
            .map_err(|error| error.to_string())?;
        statement
            .next()
            .map_err(|error: sqlite::Error| error.to_string())?;
    }
    delete_artwork_cache(&app, &media_key)?;
    let cache_dir = artwork_cache_dir(&app)?;
    write_cache_bytes(
        &cache_dir,
        &artwork_cache_name(&media_key, "poster"),
        &bytes,
    )?;
    write_cache_bytes(
        &cache_dir,
        &artwork_cache_name(&media_key, "posterLarge"),
        &bytes,
    )?;
    Ok(metadata)
}

#[tauri::command]
pub fn cmd_clear_media_metadata(
    file: MediaFileRef,
    app: AppHandle,
    db_pool: State<'_, DbConnection>,
) -> Result<bool, String> {
    let media_key = {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        let folder_id = file
            .folder_id
            .ok_or_else(|| "Open the channel before clearing a poster.".to_string())?;
        require_poster_owner(&conn, folder_id)?;
        find_metadata_for_file(&conn, &file)?.map(|metadata| metadata.media_key)
    };
    let Some(media_key) = media_key else {
        return Ok(false);
    };
    {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        delete_metadata(&conn, &media_key)?;
    }
    delete_artwork_cache(&app, &media_key)?;
    Ok(true)
}

#[tauri::command]
pub async fn cmd_get_media_artwork(
    media_key: String,
    kind: String,
    force_refresh: Option<bool>,
    app: AppHandle,
    db_pool: State<'_, DbConnection>,
) -> Result<String, String> {
    let (field, size) = artwork_kind(&kind)?;
    let force_refresh = force_refresh.unwrap_or(false);
    let cache_dir = artwork_cache_dir(&app)?;
    let cache_path = cache_dir.join(artwork_cache_name(&media_key, &kind));

    let (metadata, custom_sha) = {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        (
            load_metadata(&conn, &media_key)?,
            crate::commands::poster_sync::custom_sha_for(&conn, &media_key),
        )
    };
    let Some(metadata) = metadata else {
        return Ok(String::new());
    };

    if metadata.match_state == "custom" {
        if kind != "poster" && kind != "posterLarge" {
            return Ok(String::new());
        }

        let mut cached = if force_refresh {
            None
        } else {
            read_cached_artwork(&cache_path)
        };
        if let (Some(expected), Some(bytes)) = (custom_sha.as_deref(), cached.as_ref()) {
            let actual = format!("{:x}", Sha256::digest(bytes));
            if actual != expected {
                let _ = std::fs::remove_file(&cache_path);
                cached = None;
            }
        }

        let bytes = if let Some(bytes) = cached {
            bytes
        } else if let Some(sha) = custom_sha {
            let Some(bytes) = crate::commands::poster_sync::read_custom_image(&app, &sha) else {
                return Err(
                    "The custom poster image is not available in the local durable store."
                        .to_string(),
                );
            };
            if !valid_artwork_bytes(&bytes) || format!("{:x}", Sha256::digest(&bytes)) != sha {
                return Err(
                    "The recovered custom poster failed image or SHA-256 validation.".to_string(),
                );
            }
            write_cache_bytes(
                &cache_dir,
                &artwork_cache_name(&media_key, "poster"),
                &bytes,
            )?;
            write_cache_bytes(
                &cache_dir,
                &artwork_cache_name(&media_key, "posterLarge"),
                &bytes,
            )?;
            bytes
        } else {
            return Ok(String::new());
        };

        return Ok(artwork_data_url(bytes));
    }

    let remote_path = if field == "poster_path" {
        metadata.poster_path
    } else {
        metadata.backdrop_path
    };
    let Some(remote_path) = remote_path else {
        return Ok(String::new());
    };
    if !valid_remote_artwork_path(&remote_path) {
        return Err("TMDB returned an invalid artwork path.".to_string());
    }

    if force_refresh {
        let _ = std::fs::remove_file(&cache_path);
    }
    let bytes = match if force_refresh {
        None
    } else {
        read_cached_artwork_for_metadata(&cache_path, metadata.updated_at)
    } {
        Some(bytes) => bytes,
        None => {
            let client = tmdb_client()?;
            let url = format!("{TMDB_IMAGE_BASE}/{size}{remote_path}");
            let response = client
                .get(url)
                .send()
                .await
                .map_err(|_| "Could not download TMDB artwork.".to_string())?;
            if !response.status().is_success() {
                return Err(format!("TMDB artwork returned HTTP {}.", response.status()));
            }
            let bytes = response
                .bytes()
                .await
                .map_err(|_| "Could not read TMDB artwork.".to_string())?;
            let bytes = bytes.to_vec();
            if !valid_artwork_bytes(&bytes) {
                return Err(
                    "TMDB returned an unsupported, empty, or oversized artwork image.".to_string(),
                );
            }
            write_cache_bytes(&cache_dir, &artwork_cache_name(&media_key, &kind), &bytes)?;
            bytes
        }
    };

    Ok(artwork_data_url(bytes))
}

#[tauri::command]
pub fn cmd_get_channel_media_settings(
    folder_id: i64,
    db_pool: State<'_, DbConnection>,
) -> Result<ChannelMediaSettings, String> {
    let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
    load_channel_settings(&conn, folder_id)
}

#[tauri::command]
pub fn cmd_update_channel_media_settings(
    folder_id: i64,
    mode: String,
    auto_match: bool,
    db_pool: State<'_, DbConnection>,
) -> Result<ChannelMediaSettings, String> {
    if !valid_channel_mode(&mode) {
        return Err("Channel media mode must be movies, mixed, or personal.".to_string());
    }
    let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
    require_poster_owner(&conn, folder_id)?;
    let previous = load_channel_settings(&conn, folder_id)?;
    let settings = ChannelMediaSettings {
        channel_id: folder_id,
        mode: mode.clone(),
        auto_match: auto_match && mode != "personal",
        view_sort: previous.view_sort,
    };
    save_channel_settings(&conn, &settings)?;
    Ok(settings)
}

#[tauri::command]
pub fn cmd_get_tmdb_key_status(
    app: AppHandle,
    db_pool: State<'_, DbConnection>,
) -> Result<TmdbKeyStatus, String> {
    let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
    Ok(key_status(&app, &conn))
}

#[tauri::command]
pub fn cmd_set_tmdb_api_key(
    api_key: String,
    app: AppHandle,
    db_pool: State<'_, DbConnection>,
) -> Result<TmdbKeyStatus, String> {
    {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        require_any_poster_owner(&conn)?;
    }
    let api_key = api_key.trim();
    if !valid_tmdb_api_key(api_key) {
        return Err("Enter a valid TMDB API key.".to_string());
    }

    {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        write_stored_tmdb_api_key(&conn, Some(api_key))?;
    }
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
    {
        if let Ok(entry) = tmdb_keyring_entry(&app) {
            let _ = entry.set_password(api_key);
        }
    }

    let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
    Ok(key_status(&app, &conn))
}

#[tauri::command]
pub fn cmd_delete_tmdb_api_key(
    app: AppHandle,
    db_pool: State<'_, DbConnection>,
) -> Result<TmdbKeyStatus, String> {
    {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        require_any_poster_owner(&conn)?;
    }
    {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        write_stored_tmdb_api_key(&conn, None)?;
    }
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
    {
        if let Ok(entry) = tmdb_keyring_entry(&app) {
            match entry.delete_credential() {
                Ok(()) | Err(keyring::Error::NoEntry) => {}
                Err(error) => return Err(format!("Could not remove the TMDB API key: {error}")),
            }
        }
    }
    let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
    Ok(key_status(&app, &conn))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poster_cache_accepts_only_supported_bounded_image_payloads() {
        assert!(valid_artwork_bytes(&[0xFF, 0xD8, 0xFF, 0x00]));
        assert!(valid_artwork_bytes(b"\x89PNG\r\n\x1a\nimage"));
        assert!(!valid_artwork_bytes(b"not an image"));
        assert!(!valid_artwork_bytes(&vec![0xFF; MAX_ARTWORK_BYTES + 1]));
    }

    #[test]
    fn poster_cache_pruning_only_targets_owned_artwork_names() {
        assert!(is_owned_artwork_cache_name(
            "0123456789abcdef0123456789abcdef-poster.jpg"
        ));
        assert!(is_owned_artwork_cache_name(
            "0123456789abcdef0123456789abcdef-posterLarge.jpg"
        ));
        assert!(!is_owned_artwork_cache_name("movie-poster.jpg"));
        assert!(!is_owned_artwork_cache_name(
            "0123456789abcdef0123456789abcdef-user-file.jpg"
        ));
        assert!(!is_owned_artwork_cache_name(
            "0123456789abcdef0123456789abcdef-poster.jpg.tmp"
        ));
    }

    fn sample_file() -> MediaFileRef {
        MediaFileRef {
            client_key: "lf:test".to_string(),
            logical_file_id: Some("test".to_string()),
            stack_id: None,
            folder_id: Some(-100),
            message_id: Some(42),
            name: "Subhalekha 1982.mkv".to_string(),
            size: 1_000,
        }
    }

    fn sample_metadata(media_key: &str) -> MediaMetadata {
        MediaMetadata {
            media_key: media_key.to_string(),
            media_type: "movie".to_string(),
            title: "Subhalekha".to_string(),
            original_title: Some("Subhalekha".to_string()),
            year: Some(1982),
            season: None,
            episode: None,
            overview: Some("A local-only test match.".to_string()),
            poster_path: Some("/poster.jpg".to_string()),
            backdrop_path: Some("/backdrop.jpg".to_string()),
            genres: vec!["Drama".to_string()],
            runtime_minutes: Some(150),
            rating: Some(7.4),
            vote_count: Some(10),
            tmdb_id: Some(123),
            match_state: "auto".to_string(),
            match_confidence: Some(0.96),
            updated_at: now_unix(),
        }
    }

    #[test]
    fn parses_movie_titles_and_years() {
        let cases = [
            ("Subhalekha 1982.mkv", "Subhalekha", Some(1982)),
            ("Goonda.1984.1080p.WEB-DL.x264.mkv", "Goonda", Some(1984)),
            ("Aradhana (1987).mp4", "Aradhana", Some(1987)),
            ("Yamudiki Mogudu 1988", "Yamudiki Mogudu", Some(1988)),
            ("1917 2019 1080p.mkv", "1917", Some(2019)),
            ("1917.mkv", "1917", None),
        ];
        for (name, expected_title, expected_year) in cases {
            let parsed = parse_media_name(name);
            assert_eq!(parsed.title, expected_title, "title for {name}");
            assert_eq!(parsed.year, expected_year, "year for {name}");
            assert!(!parsed.is_tv, "movie detection for {name}");
        }
    }

    #[test]
    fn parses_tv_episodes() {
        let parsed = parse_media_name("The.Show.S02E03.1080p.WEB-DL.mkv");
        assert_eq!(parsed.title, "The Show");
        assert_eq!(parsed.season, Some(2));
        assert_eq!(parsed.episode, Some(3));
        assert!(parsed.is_tv);

        let parsed = parse_media_name("Some Show Season 1 Episode 4.mkv");
        assert_eq!(parsed.title, "Some Show");
        assert_eq!(parsed.season, Some(1));
        assert_eq!(parsed.episode, Some(4));
        assert!(parsed.is_tv);

        let parsed = parse_media_name("Another.Show.1x05.mkv");
        assert_eq!(parsed.title, "Another Show");
        assert_eq!(parsed.season, Some(1));
        assert_eq!(parsed.episode, Some(5));
    }

    #[test]
    fn metadata_roundtrips_and_survives_a_message_id_move() {
        let conn = sqlite::open(":memory:").unwrap();
        crate::db::init_media_metadata_schema(&conn).unwrap();

        let file = sample_file();
        let metadata = sample_metadata("lf:test");
        upsert_metadata(&conn, -100, &file, &metadata).unwrap();

        let found = find_metadata_for_file(&conn, &file).unwrap().unwrap();
        assert_eq!(found.title, "Subhalekha");
        assert_eq!(found.year, Some(1982));
        assert_eq!(found.genres, vec!["Drama"]);

        let mut moved = file.clone();
        moved.message_id = Some(99);
        moved.name = "Renamed Subhalekha.mkv".to_string();
        let found = find_metadata_for_file(&conn, &moved).unwrap().unwrap();
        assert_eq!(found.media_key, "lf:test");
    }

    #[test]
    fn replacing_a_custom_poster_clears_its_image_and_message_references() {
        let conn = sqlite::open(":memory:").unwrap();
        crate::db::init_media_metadata_schema(&conn).unwrap();

        let file = sample_file();
        let metadata = sample_metadata("lf:test");
        upsert_metadata(&conn, -100, &file, &metadata).unwrap();
        conn.execute(
            "INSERT INTO media_metadata_meta(key, value) VALUES
                ('custom-poster:lf:test', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'),
                ('custom-poster-message:lf:test', '42')",
        )
        .unwrap();

        upsert_metadata(&conn, -100, &file, &metadata).unwrap();

        let mut statement = conn
            .prepare("SELECT COUNT(*) FROM media_metadata_meta WHERE key IN (?, ?)")
            .unwrap();
        statement.bind((1, "custom-poster:lf:test")).unwrap();
        statement
            .bind((2, "custom-poster-message:lf:test"))
            .unwrap();
        assert_eq!(statement.next().unwrap(), SqliteState::Row);
        assert_eq!(statement.read::<i64, _>(0).unwrap(), 0);
    }

    #[test]
    fn channel_metadata_reads_complete_rows_in_one_query() {
        let conn = sqlite::open(":memory:").unwrap();
        crate::db::init_media_metadata_schema(&conn).unwrap();

        let file = sample_file();
        let metadata = sample_metadata("lf:test");
        upsert_metadata(&conn, -100, &file, &metadata).unwrap();

        let matches = load_channel_metadata(&conn, -100, 500, 0).unwrap();
        let found = matches
            .iter()
            .find(|item| item.client_key == "lf:test")
            .expect("logical-file alias should be returned");
        assert_eq!(found.metadata.media_key, "lf:test");
        assert_eq!(found.metadata.title, "Subhalekha");
        assert_eq!(found.metadata.year, Some(1982));
        assert_eq!(found.metadata.genres, vec!["Drama"]);
        assert_eq!(found.metadata.rating, Some(7.4));
        assert_eq!(found.metadata.poster_path.as_deref(), Some("/poster.jpg"));
        assert!(load_channel_metadata(&conn, -200, 500, 0)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn channel_metadata_pages_keep_a_stable_order() {
        let conn = sqlite::open(":memory:").unwrap();
        crate::db::init_media_metadata_schema(&conn).unwrap();

        let first = sample_file();
        upsert_metadata(&conn, -100, &first, &sample_metadata("lf:test")).unwrap();
        let second = MediaFileRef {
            client_key: "lf:other".to_string(),
            logical_file_id: Some("other".to_string()),
            message_id: Some(43),
            name: "Other 1983.mkv".to_string(),
            ..sample_file()
        };
        let mut metadata = sample_metadata("lf:other");
        metadata.title = "Other".to_string();
        upsert_metadata(&conn, -100, &second, &metadata).unwrap();

        let all = load_channel_metadata(&conn, -100, 10, 0).unwrap();
        assert!(all.len() >= 2);
        let page = load_channel_metadata(&conn, -100, 1, 1).unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].client_key, all[1].client_key);
        assert!(page[0].metadata.overview.is_none());
    }

    #[test]
    fn stack_alias_takes_priority_over_logical_file() {
        let conn = sqlite::open(":memory:").unwrap();
        crate::db::init_media_metadata_schema(&conn).unwrap();

        let file = MediaFileRef {
            stack_id: Some("stack-1".to_string()),
            ..sample_file()
        };
        let metadata = sample_metadata("stack:stack-1");
        upsert_metadata(&conn, -100, &file, &metadata).unwrap();

        let found = find_metadata_for_file(&conn, &file).unwrap().unwrap();
        assert_eq!(found.media_key, "stack:stack-1");
    }

    #[test]
    fn channel_settings_default_and_personal_disables_auto_match() {
        let conn = sqlite::open(":memory:").unwrap();
        crate::db::init_media_metadata_schema(&conn).unwrap();

        let defaults = load_channel_settings(&conn, -100).unwrap();
        assert_eq!(defaults.mode, "mixed");
        assert!(defaults.auto_match);

        save_channel_settings(
            &conn,
            &ChannelMediaSettings {
                channel_id: -100,
                mode: "movies".to_string(),
                auto_match: true,
                view_sort: "oldest".to_string(),
            },
        )
        .unwrap();
        let saved = load_channel_settings(&conn, -100).unwrap();
        assert_eq!(saved.mode, "movies");
        assert!(saved.auto_match);
    }

    #[test]
    fn channel_view_sort_is_independent_for_each_channel() {
        let conn = sqlite::open(":memory:").unwrap();
        crate::db::init_media_metadata_schema(&conn).unwrap();

        assert_eq!(
            load_channel_settings(&conn, 100).unwrap().view_sort,
            "oldest"
        );
        assert_eq!(
            load_channel_settings(&conn, 200).unwrap().view_sort,
            "oldest"
        );

        save_channel_view_sort(&conn, 100, "newest").unwrap();
        save_channel_view_sort(&conn, 200, "yearDesc").unwrap();

        assert_eq!(
            load_channel_settings(&conn, 100).unwrap().view_sort,
            "newest"
        );
        assert_eq!(
            load_channel_settings(&conn, 200).unwrap().view_sort,
            "yearDesc"
        );

        save_channel_view_sort(&conn, 100, "az").unwrap();
        assert_eq!(load_channel_settings(&conn, 100).unwrap().view_sort, "az");
        assert_eq!(
            load_channel_settings(&conn, 200).unwrap().view_sort,
            "yearDesc"
        );
    }

    #[test]
    fn tmdb_configuration_requires_an_owner_channel() {
        let conn = sqlite::open(":memory:").unwrap();
        conn.execute(
            "CREATE TABLE logical_channels (
                logical_id TEXT PRIMARY KEY,
                backing_channel_id INTEGER NOT NULL,
                name TEXT NOT NULL,
                role TEXT NOT NULL
             )",
        )
        .unwrap();
        assert!(require_any_poster_owner(&conn).is_err());

        conn.execute(
            "INSERT INTO logical_channels (logical_id, backing_channel_id, name, role)
             VALUES ('member-1', -1, 'Joined', 'member')",
        )
        .unwrap();
        assert!(require_any_poster_owner(&conn).is_err());

        conn.execute(
            "INSERT INTO logical_channels (logical_id, backing_channel_id, name, role)
             VALUES ('owner-1', -2, 'Mine', 'owner')",
        )
        .unwrap();
        assert!(require_any_poster_owner(&conn).is_ok());
    }

    #[test]
    fn automatic_matching_requires_a_strong_title_and_year_match() {
        let parsed = parse_media_name("Subhalekha 1982.mkv");
        let exact = TmdbSearchItem {
            title: Some("Subhalekha".to_string()),
            release_date: Some("1982-01-01".to_string()),
            ..Default::default()
        };
        assert!(confidence_for(&exact, &parsed) >= AUTO_MATCH_MIN_CONFIDENCE);

        let no_year = TmdbSearchItem {
            title: Some("Subhalekha".to_string()),
            ..Default::default()
        };
        assert!(confidence_for(&no_year, &parsed) < AUTO_MATCH_MIN_CONFIDENCE);

        let partial_title = TmdbSearchItem {
            title: Some("Subhalekha Returns".to_string()),
            release_date: Some("1982-01-01".to_string()),
            ..Default::default()
        };
        assert!(confidence_for(&partial_title, &parsed) < AUTO_MATCH_MIN_CONFIDENCE);
    }

    #[test]
    fn mixed_mode_only_auto_matches_catalog_like_names() {
        assert!(parse_media_name("Movie 2020.mkv").year.is_some());
        assert!(parse_media_name("Show S01E02.mkv").is_tv);
        assert!(parse_media_name("Holiday clip.mkv").year.is_none());
        assert!(!is_video_name("notes.pdf"));
    }
}
