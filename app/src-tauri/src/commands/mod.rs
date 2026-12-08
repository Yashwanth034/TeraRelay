use grammers_client::types::{LoginToken, PasswordToken, Peer};
use grammers_client::Client;
use grammers_session::storages::SqliteSession;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::Mutex;

/// Tracks the lifecycle of the Telegram connection
///
/// IMPORTANT: The `runner_shutdown` field is critical for preventing stack overflow.
/// When reconnecting, we MUST shutdown the old runner before spawning a new one.
/// Without this, runner tasks accumulate and exhaust the thread stack.
#[derive(Clone)]
pub struct TelegramState {
    pub client: Arc<Mutex<Option<Client>>>,
    /// The persistent Grammers session backing the active client. Fast upload
    /// lanes snapshot its already-authorized DC key into independent in-memory
    /// sessions, so no second Telegram login is required.
    pub session: Arc<Mutex<Option<Arc<SqliteSession>>>>,
    pub login_token: Arc<Mutex<Option<LoginToken>>>,
    pub password_token: Arc<Mutex<Option<PasswordToken>>>,
    pub api_id: Arc<Mutex<Option<i32>>>,
    /// Process-memory-only API hash used by the explicitly enabled real-E2E QA
    /// login path when the isolated desktop has no OS credential store.
    /// Never persisted; cleared on logout.
    pub ephemeral_api_hash: Arc<Mutex<Option<String>>>,
    /// Send to this channel to request runner shutdown.
    /// Uses std::sync::Mutex (not tokio) so it can be locked from synchronous
    /// contexts like the RunEvent::Exit handler.
    pub runner_shutdown: Arc<std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
    /// Counter for debugging runner lifecycle
    pub runner_count: Arc<std::sync::atomic::AtomicU32>,
    /// Cache of folder_id → Peer to avoid O(N) dialog scanning on every operation.
    /// Populated lazily on first resolve_peer call, eagerly during cmd_scan_folders.
    /// Cleared on logout.
    pub peer_cache: Arc<tokio::sync::RwLock<HashMap<i64, Peer>>>,
    /// Set of transfer IDs that have been cancelled. Checked cooperatively
    /// in upload/download chunk loops. Cleared on logout.
    pub cancelled_transfers: Arc<tokio::sync::RwLock<HashSet<String>>>,
}

pub mod api_settings;
pub mod app_update;
pub mod archive;
pub mod auth;
pub mod drive_backup_batch_repair;
pub mod drive_backup_timeline;
pub mod drive_backup_watchlist;
pub mod drive_batch_restore;
pub mod drive_batch_trash;
pub mod drive_bulk_organizer;
pub mod drive_change_review;
pub mod drive_collections;
pub mod drive_file_copy;
pub mod drive_folder_blueprint;
pub mod drive_folder_clone;
pub mod drive_folder_complete_copy;
pub mod drive_folder_mirror;
pub mod drive_folder_operations;
pub mod drive_folder_parity;
pub mod drive_folder_tree_trash;
pub mod drive_folder_undo;
pub mod drive_metadata;
pub mod drive_namespace_audit;
pub mod drive_portable_manifest;
pub mod drive_smart_views;
pub mod drive_time_capsule;
pub mod drive_tree_receipt;
pub mod external_video_players;
pub mod file_stacks;
pub mod folder_groups;
pub mod fs;
pub mod logical_channels;
pub mod logical_files;
pub mod media_metadata;
pub mod network;
pub mod poster_sync;
pub mod preview;
pub mod qa_feature_a;
pub mod remote_import;
pub mod secure_credentials;
pub mod settings;
pub mod shared_channels;
pub mod sharing;
pub mod streaming;
pub mod transfer_cleanup;
pub mod transfer_engine;
pub mod transfers;
pub mod utils;
pub mod video_cache;
pub mod video_metadata;

pub use api_settings::*;
pub use app_update::*;
pub use archive::*;
pub use auth::*;
pub use drive_backup_batch_repair::*;
pub use drive_backup_timeline::*;
pub use drive_backup_watchlist::*;
pub use drive_batch_restore::*;
pub use drive_batch_trash::*;
pub use drive_bulk_organizer::*;
pub use drive_change_review::*;
pub use drive_collections::*;
pub use drive_file_copy::*;
pub use drive_folder_blueprint::*;
pub use drive_folder_clone::*;
pub use drive_folder_complete_copy::*;
pub use drive_folder_mirror::*;
pub use drive_folder_operations::*;
pub use drive_folder_parity::*;
pub use drive_folder_tree_trash::*;
pub use drive_folder_undo::*;
pub use drive_metadata::*;
pub use drive_namespace_audit::*;
pub use drive_portable_manifest::*;
pub use drive_smart_views::*;
pub use drive_time_capsule::*;
pub use drive_tree_receipt::*;
pub use file_stacks::*;
pub use folder_groups::*;
pub use fs::*;
pub use logical_channels::*;
pub use logical_files::*;
pub use media_metadata::*;
pub use network::*;
pub use poster_sync::*;
pub use preview::*;
pub use qa_feature_a::*;
pub use remote_import::*;
pub use secure_credentials::*;
pub use settings::*;
pub use sharing::*;
pub use streaming::*;
pub use transfer_cleanup::*;
pub use transfer_engine::*;
pub use utils::*;
pub use video_cache::*;
pub use video_metadata::*;
