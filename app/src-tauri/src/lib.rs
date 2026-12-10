#[cfg(desktop)]
mod desktop_autostart;
#[cfg(desktop)]
mod desktop_background;
pub mod models;

/// Test-only scratch root. macOS exposes its temporary directory through the
/// system /var -> /private/var symlink; our deliberately no-follow filesystem
/// operations must never traverse that alias. Resolve only the trusted OS
/// temporary root for synthetic fixtures, not application/user paths.
#[cfg(test)]
pub(crate) fn test_temp_dir() -> std::path::PathBuf {
    let path = std::env::temp_dir();
    #[cfg(target_os = "macos")]
    {
        return path
            .canonicalize()
            .expect("Resolve macOS test temporary root");
    }
    #[cfg(not(target_os = "macos"))]
    path
}

/// Initialize COM in Multi-Threaded Apartment mode on Windows worker threads.
/// Tauri's main thread uses STA (required for WebView2/DragDrop), so any spawned
/// background threads that touch COM APIs (e.g., Actix, Tokio, networking)
/// must explicitly init COM as MTA to avoid OLE_E_WRONGCOMPOBJ / RPC_E_CHANGED_MODE
/// errors during startup and teardown.
#[cfg(target_os = "windows")]
fn init_com_on_worker_thread() {
    extern "system" {
        fn CoInitializeEx(reserved: *const std::ffi::c_void, coinit: u32) -> i32;
    }
    const COINIT_MULTITHREADED: u32 = 0x0;
    // HRESULT codes
    const S_OK: i32 = 0;
    const S_FALSE: i32 = 1;
    const RPC_E_CHANGED_MODE: i32 = -2147417850; // 0x80010106

    let hr = unsafe { CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED) };
    match hr {
        S_OK | S_FALSE => {
            log::info!(
                "COM MTA initialized on worker thread (hr=0x{:x})",
                hr as u32
            );
        }
        RPC_E_CHANGED_MODE => {
            // Thread was already initialized with a different apartment model.
            // This is non-fatal; the existing mode will be used.
            log::warn!(
                "COM already initialized in a different mode on this worker thread (hr=0x{:x})",
                hr as u32
            );
        }
        _ => {
            log::error!(
                "Failed to initialize COM on worker thread (hr=0x{:x})",
                hr as u32
            );
        }
    }
}

pub mod bandwidth;
mod cache_cleanup;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod cache_directory;
pub mod commands;
pub mod socks5_bridge;
pub mod tdlib_fast;
pub mod vpn_optimizer;

use tauri::Manager;

use commands::streaming::StreamConfig;
use commands::TelegramState;
use rand::Rng;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::Mutex;

pub mod api_routes;
pub mod db;
mod download_output;
#[cfg(target_os = "linux")]
mod drive_bulk_export;
pub mod drive_crypto;
pub mod drive_fs_core;
mod drive_health;
#[cfg(target_os = "linux")]
mod drive_integrity_ledger;
mod drive_lookup;
pub mod drive_mount;
mod drive_pending_rescue;
pub mod drive_posix;
#[cfg(target_os = "macos")]
pub mod drive_provider_ipc;
#[cfg(target_os = "linux")]
mod drive_restore;
pub mod drive_storage;
pub mod drive_stream;
#[cfg(target_os = "windows")]
pub mod drive_windows;
pub mod fmp4_remux;
pub mod mp4_utils;
pub mod server;
pub mod share_routes;
pub mod transcode;
pub mod upload_service;

/// Single source of truth for the Actix streaming server port.
/// Referenced in lib.rs (server startup) and exposed to the frontend
/// via cmd_get_stream_info so no component ever hardcodes the port.
pub const STREAM_PORT: u16 = 14201;

/// Generate a random 32-character hex token for streaming server auth
fn generate_stream_token() -> String {
    let mut rng = rand::rng();
    let bytes: Vec<u8> = (0..16).map(|_| rng.random()).collect();
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

/// Holds the Actix-web server stop handle so we can shut it down
/// from the RunEvent::Exit handler for graceful Ctrl+C termination.
pub struct ActixServerHandle(pub Arc<std::sync::Mutex<Option<actix_web::dev::ServerHandle>>>);

/// Tracks whether the API server is currently running (for the frontend status dot)
pub struct ApiServerRunning(pub Arc<std::sync::atomic::AtomicBool>);

/// Holds the API server stop handle separately so we can restart it independently
pub struct ApiServerHandle(pub Arc<std::sync::Mutex<Option<actix_web::dev::ServerHandle>>>);

/// Restart (or stop) the API server based on current settings.
/// Called from Tauri commands when the user changes API settings.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn restart_api_server(app: &tauri::AppHandle) {
    // Stop existing API server if running
    let api_handle_arc = app.state::<ApiServerHandle>().0.clone();
    let old_handle = api_handle_arc.lock().ok().and_then(|mut g| g.take());
    if let Some(handle) = old_handle {
        log::info!("Stopping existing API server...");
        drop(handle.stop(true));
        // Give it a moment to release the port
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    let settings = commands::api_settings::load_settings(app);
    let running_flag = app.state::<ApiServerRunning>().0.clone();

    if !settings.enabled {
        running_flag.store(false, std::sync::atomic::Ordering::Relaxed);
        log::info!("API server disabled");
        return;
    }

    // Need TelegramState to share with the API server
    let tg_state = Arc::new(app.state::<TelegramState>().inner().clone());
    let bw_manager = app
        .state::<Arc<bandwidth::BandwidthManager>>()
        .inner()
        .clone();
    let net_config = app
        .state::<Arc<vpn_optimizer::NetworkConfig>>()
        .inner()
        .clone();
    let db_pool = app.state::<db::DbConnection>().inner().clone();
    let api_port = settings.port;
    let key_hash = settings.key_hash.clone();
    let handle_for_thread = api_handle_arc.clone();

    // Resolve cache dirs before the thread spawn since app is a reference
    let preview_dir = app
        .path()
        .app_cache_dir()
        .unwrap_or_default()
        .join("previews");
    let thumbnail_dir = app
        .path()
        .app_data_dir()
        .unwrap_or_default()
        .join("thumbnails");

    std::thread::spawn(move || {
        #[cfg(target_os = "windows")]
        init_com_on_worker_thread();
        let sys = actix_rt::System::new();
        sys.block_on(async move {
            let api_state_data = actix_web::web::Data::new(tg_state);
            let api_state = actix_web::web::Data::new(api_routes::ApiState { key_hash });
            let cache_dirs = actix_web::web::Data::new(api_routes::CacheDirs {
                thumbnail_dir,
                preview_dir,
            });
            let api_bw = actix_web::web::Data::new(bw_manager);
            let api_net = actix_web::web::Data::new(net_config);
            let api_db = actix_web::web::Data::new(db_pool);

            log::info!("Starting REST API server on port {}", api_port);

            match actix_web::HttpServer::new(move || {
                let cors = actix_cors::Cors::default()
                    .allowed_origin_fn(|origin, _req_head| {
                        let origin_bytes = origin.as_bytes();
                        origin_bytes.starts_with(b"tauri://")
                            || origin_bytes.starts_with(b"http://tauri.localhost")
                            || origin_bytes.starts_with(b"https://tauri.localhost")
                            || origin_bytes.starts_with(b"http://localhost")
                            || origin_bytes.starts_with(b"http://127.0.0.1")
                            || origin_bytes.starts_with(b"https://asset.localhost")
                            || origin_bytes.starts_with(b"http://asset.localhost")
                            || origin_bytes == b"null"
                    })
                    .allow_any_method()
                    .allow_any_header();

                actix_web::App::new()
                    .wrap(cors)
                    .app_data(api_state_data.clone())
                    .app_data(api_state.clone())
                    .app_data(cache_dirs.clone())
                    .app_data(api_bw.clone())
                    .app_data(api_net.clone())
                    .app_data(api_db.clone())
                    .configure(api_routes::configure_api)
            })
            .bind(("127.0.0.1", api_port))
            {
                Ok(bound) => {
                    let server = bound.run();
                    *handle_for_thread.lock().unwrap() = Some(server.handle());
                    running_flag.store(true, std::sync::atomic::Ordering::Relaxed);
                    log::info!("REST API server started on http://127.0.0.1:{}", api_port);
                    server.await.ok();
                }
                Err(e) => {
                    running_flag.store(false, std::sync::atomic::Ordering::Relaxed);
                    log::error!("Failed to start API server on port {}: {}", api_port, e);
                }
            }
        });
    });
}

/// Restart (or stop) the API server based on current settings.
/// Called from Tauri commands when the user changes API settings.
#[cfg(any(target_os = "android", target_os = "ios"))]
pub fn restart_api_server(_app: &tauri::AppHandle) {
    log::info!("REST API disabled on mobile.");
}

#[tauri::command]
fn cmd_quit_app(app: tauri::AppHandle) -> Result<(), String> {
    #[cfg(desktop)]
    {
        app.exit(0);
        Ok(())
    }
    #[cfg(not(desktop))]
    {
        let _ = app;
        Err("Use the system app controls on mobile".to_string())
    }
}

#[tauri::command]
fn cmd_open_file_externally(path: String, app_handle: tauri::AppHandle) -> Result<(), String> {
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = (path, app_handle);
        Err(
            "Opening downloaded files externally is not enabled on mobile in this release."
                .to_string(),
        )
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        use tauri_plugin_opener::OpenerExt;
        app_handle
            .opener()
            .open_path(&path, None::<&str>)
            .map_err(|e| e.to_string())
    }
}

/// Gather system diagnostics and environment info for debugging.
/// Returns a formatted string suitable for copying to clipboard.
#[tauri::command]
fn cmd_get_system_diagnostics(app: tauri::AppHandle) -> Result<String, String> {
    let mut lines: Vec<String> = Vec::new();

    lines.push("=== TeraRelay Diagnostics ===".into());
    lines.push(format!("Package: {}", env!("CARGO_PKG_NAME")));
    lines.push(format!("Version: {}", env!("CARGO_PKG_VERSION")));

    // OS info
    lines.push(format!(
        "OS: {} {}",
        std::env::consts::OS,
        std::env::consts::ARCH
    ));

    #[cfg(target_os = "linux")]
    {
        lines.push(format!(
            "XDG_SESSION_TYPE: {}",
            std::env::var("XDG_SESSION_TYPE").unwrap_or_else(|_| "unknown".into())
        ));
        lines.push(format!(
            "XDG_CURRENT_DESKTOP: {}",
            std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_else(|_| "unknown".into())
        ));
        lines.push(format!(
            "WEBKIT_DISABLE_DMABUF_RENDERER: {}",
            std::env::var("WEBKIT_DISABLE_DMABUF_RENDERER").unwrap_or_else(|_| "unset".into())
        ));
    }

    #[cfg(target_os = "macos")]
    {
        lines.push("Package Type: macOS bundle".to_string());
    }

    #[cfg(target_os = "windows")]
    {
        lines.push("Package Type: Windows installer".to_string());
    }

    // App data dir
    if let Ok(dir) = app.path().app_data_dir() {
        lines.push(format!("App Data: {}", dir.display()));
    }

    // Check for FFmpeg
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let which = std::process::Command::new("which")
            .arg("ffmpeg")
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
        lines.push(format!(
            "FFmpeg: {}",
            which.unwrap_or_else(|| "not found".into())
        ));
    }

    lines.push("==================================".into());

    Ok(lines.join("\n"))
}

#[cfg(target_os = "android")]
struct AndroidFileLogState {
    file: std::sync::Mutex<std::fs::File>,
}

#[cfg(target_os = "android")]
static ANDROID_FILE_LOG: std::sync::OnceLock<AndroidFileLogState> = std::sync::OnceLock::new();

#[cfg(target_os = "android")]
struct AndroidFileLogger;

#[cfg(target_os = "android")]
impl log::Log for AndroidFileLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Info
    }

    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let Some(state) = ANDROID_FILE_LOG.get() else {
            return;
        };
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or_default();
        let line = format!(
            "{now_ms} {} {}: {}\n",
            record.level(),
            record.target(),
            record.args()
        );
        if let Ok(mut file) = state.file.lock() {
            use std::io::Write as _;
            let _ = file.write_all(line.as_bytes());
        }
    }

    fn flush(&self) {}
}

#[cfg(target_os = "android")]
fn init_android_file_logger(app: &tauri::AppHandle) {
    use tauri::Manager as _;
    let Ok(dir) = app.path().app_data_dir() else {
        return;
    };
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join("terarelay.log");
    let oversize = std::fs::metadata(&path)
        .map(|m| m.len() > 512 * 1024)
        .unwrap_or(false);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true);
    if oversize {
        options.truncate(true);
    } else {
        options.append(true);
    }
    let Ok(file) = options.open(&path) else {
        return;
    };
    let _ = ANDROID_FILE_LOG.set(AndroidFileLogState {
        file: std::sync::Mutex::new(file),
    });
    if log::set_logger(&AndroidFileLogger).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
        log::info!("Android file logger initialized: {}", path.display());
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[cfg(not(target_os = "android"))]
    env_logger::init();

    let stream_token = generate_stream_token();

    // Shared handle for stopping the Actix streaming server during shutdown
    let server_handle: Arc<std::sync::Mutex<Option<actix_web::dev::ServerHandle>>> =
        Arc::new(std::sync::Mutex::new(None));
    let server_handle_for_setup = server_handle.clone();

    let builder = tauri::Builder::default();
    #[cfg(desktop)]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, _, _| {
        desktop_background::show_main_window(app);
    }));
    let builder = builder
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_os::init())
        .plugin(tauri_plugin_store::Builder::default().build())
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_clipboard_manager::init());

    #[cfg(desktop)]
    let builder = builder
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(
            tauri_plugin_window_state::Builder::default()
                .with_state_flags(
                    tauri_plugin_window_state::StateFlags::all()
                        & !tauri_plugin_window_state::StateFlags::VISIBLE,
                )
                .build(),
        );

    let app = builder
        .on_window_event(|window, event| {
            #[cfg(desktop)]
            if window.label() == "main" {
                if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    if let Err(error) = window.hide() {
                        log::error!("Could not hide TeraRelay window: {error}");
                    }
                }
            }
            #[cfg(not(desktop))]
            let _ = (window, event);
        })
        .setup(move |app| {
            #[cfg(target_os = "android")]
            init_android_file_logger(app.handle());
            #[cfg(desktop)]
            if let Err(error) = desktop_background::init(app) {
                // App launcher reopens this instance; the in-app Quit button remains available.
                log::error!("Could not create TeraRelay tray icon: {error}");
            }
            #[cfg(target_os = "linux")]
            if !desktop_background::background_start_requested() {
                // Linux starts with its window hidden to avoid a startup flash.
                // Only an explicit user launch should show/focus the window.
                desktop_background::show_main_window(app.handle());
            }
            app.manage(TelegramState {
                client: Arc::new(Mutex::new(None)),
                session: Arc::new(Mutex::new(None)),
                login_token: Arc::new(Mutex::new(None)),
                password_token: Arc::new(Mutex::new(None)),
                api_id: Arc::new(Mutex::new(None)),
                ephemeral_api_hash: Arc::new(Mutex::new(None)),
                runner_shutdown: Arc::new(std::sync::Mutex::new(None)),
                runner_count: Arc::new(std::sync::atomic::AtomicU32::new(0)),
                peer_cache: Arc::new(tokio::sync::RwLock::new(HashMap::new())),
                cancelled_transfers: Arc::new(tokio::sync::RwLock::new(HashSet::new())),
            });
            app.manage(Arc::new(bandwidth::BandwidthManager::new(app.handle())));
            app.manage(tdlib_fast::TdlibFastState::default());
            // The authenticated loopback stream server serves desktop playback
            // and is also the Android external-player source. It never opens a
            // LAN socket, so mobile playback starts without a full download.
            let stream_listener = server::bind_stream_listener(STREAM_PORT)?;
            let stream_port = stream_listener.local_addr()?.port();
            app.manage(StreamConfig {
                token: stream_token.clone(),
                port: stream_port,
            });
            app.manage(ActixServerHandle(server_handle_for_setup.clone()));
            app.manage(ApiServerHandle(Arc::new(std::sync::Mutex::new(None))));
            app.manage(ApiServerRunning(Arc::new(
                std::sync::atomic::AtomicBool::new(false),
            )));

            // Initialize TranscodeManager for HLS streaming
            let app_data_dir = app.path().app_data_dir().map_err(|e| {
                log::error!("Failed to get app data dir: {}", e);
                e
            })?;
            // Reap only upload-part directories whose owning TeraRelay process
            // is gone. Live processes and unrecognized files are preserved.
            tdlib_fast::cleanup_stale_upload_parts(&app_data_dir);
            let cache_root = app_data_dir.join("streaming");
            // Streaming HLS/source data is temporary by default. A prior
            // process has no active FFmpeg workers: clear its leftovers on
            // start, without touching Telegram sessions or downloads.
            transcode::clean_previous_session_stream_cache(&cache_root);
            fmp4_remux::clean_previous_session_fmp4_cache(&cache_root);
            let startup_fmp4_root = cache_root.join("fmp4");
            let transcode_manager = transcode::TranscodeManager::new(cache_root);
            // Detect FFmpeg only on desktop. Mobile builds do not ship or launch
            // arbitrary FFmpeg sidecar processes.
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            {
                let app_handle = app.handle().clone();
                let ffmpeg_path_arc = transcode_manager.ffmpeg_path.clone();
                tauri::async_runtime::spawn(async move {
                    if let Some(ffmpeg) = transcode::detect_ffmpeg(&app_handle).await {
                        *ffmpeg_path_arc.lock().await = Some(ffmpeg);
                    }
                });
            }
            let transcode_arc = Arc::new(transcode_manager);
            app.manage(transcode_arc.clone());
            let remux_state = fmp4_remux::Fmp4RemuxState::new();
            app.manage(remux_state.clone());
            // Recover stale completed windows and crashed partial sessions
            // on normal startup, even if the user never plays another video.
            // The shared job/active-source locks prevent overlap with playback.
            tauri::async_runtime::spawn(async move {
                remux_state.prune_idle_cache(&startup_fmp4_root).await;
            });
            let loaded_config = vpn_optimizer::load_network_config(app.handle());
            let net_config = Arc::new(vpn_optimizer::NetworkConfig::new_with_config(loaded_config));
            app.manage(net_config.clone());

            // Auto-start SOCKS5 bridge on startup if HTTP/HTTPS proxy is configured
            {
                let start_config = net_config.clone();
                tauri::async_runtime::spawn(async move {
                    let (enabled, is_http_or_https) = {
                        let proxy = start_config.proxy.read().unwrap();
                        (
                            proxy.enabled,
                            proxy.proxy_type == "http" || proxy.proxy_type == "https",
                        )
                    };
                    if enabled && is_http_or_https {
                        if let Err(e) = start_config.start_http_bridge().await {
                            log::error!("Failed to auto-start SOCKS5 bridge on startup: {}", e);
                        }
                    }
                });
            }

            // Initialize SQLite Database
            let db_pool = db::init_db(app.handle()).map_err(|e| {
                log::error!("Failed to initialize SQLite database: {}", e);
                e
            })?;
            {
                let conn = db_pool
                    .lock()
                    .map_err(|_| "Failed to initialize TeraRelay Drive database")?;
                commands::drive_metadata::init_drive_schema(&conn).map_err(|e| {
                    log::error!("Failed to initialize TeraRelay Drive metadata: {}", e);
                    e
                })?;
                drive_storage::init_drive_storage_schema(&conn).map_err(|e| {
                    log::error!(
                        "Failed to initialize TeraRelay Drive storage registry: {}",
                        e
                    );
                    e
                })?;
            }
            app.manage(db_pool.clone());
            app.manage(drive_storage::DriveStorageState::new());

            let drive_cache_root = app.path().app_cache_dir().map_err(|e| {
                log::error!("Failed to resolve TeraRelay Drive cache directory: {}", e);
                e
            })?;
            let drive_state = drive_mount::DriveMountState::new(
                stream_port,
                stream_token.clone(),
                drive_cache_root,
            )
            .map_err(|e| {
                log::error!("Failed to initialize TeraRelay Drive state: {}", e);
                e
            })?;
            app.manage(drive_state);

            // A filesystem must not depend on the React/WebView lifecycle. Mount
            // it from the native application lifecycle so Nemo/other programs
            // can see TeraRelay Drive even while the WebView is reloading. The
            // existing local metadata remains useful while Telegram reconnects.
            // Windows projection talks to Cloud Files for every folder and file.
            // Doing that on this thread keeps the window white and stops VLC
            // from hydrating a Drive file. Linux and macOS stay on this thread.
            #[cfg(target_os = "windows")]
            {
                let app_handle = app.handle().clone();
                if let Err(error) = std::thread::Builder::new()
                    .name("terarelay-windows-drive".to_string())
                    .spawn(move || {
                        let state = app_handle.state::<drive_mount::DriveMountState>();
                        let db_pool = app_handle.state::<db::DbConnection>();
                        let telegram_state = app_handle.state::<commands::TelegramState>();
                        match drive_mount::cmd_drive_mount(
                            app_handle.clone(),
                            state,
                            db_pool,
                            telegram_state,
                        ) {
                            Ok(status) => {
                                log::info!(
                                    "TeraRelay Drive mounted at {:?}",
                                    status.mount_point.as_deref().unwrap_or("<unknown>")
                                );
                            }
                            Err(error) => {
                                log::error!("TeraRelay Drive mount failed: {}", error);
                            }
                        }
                    })
                {
                    log::error!("Could not start the Windows Drive: {error}");
                }
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                match drive_mount::cmd_drive_mount(
                    app.handle().clone(),
                    app.state::<drive_mount::DriveMountState>(),
                    app.state::<db::DbConnection>(),
                    app.state::<commands::TelegramState>(),
                ) {
                    Ok(status) => {
                        log::info!(
                            "TeraRelay Drive mounted at {:?}",
                            status.mount_point.as_deref().unwrap_or("<unknown>")
                        );
                        #[cfg(debug_assertions)]
                        if let Ok(cache_dir) = app.path().app_cache_dir() {
                            let _ = std::fs::remove_file(cache_dir.join("drive-mount-error.txt"));
                        }
                    }
                    Err(error) => {
                        // Keep the main app usable if the platform-native Drive
                        // provider is unavailable on a particular machine. The
                        // Settings/status command can expose the failure and a
                        // later retry remains possible.
                        log::error!("TeraRelay Drive mount failed: {}", error);
                        #[cfg(debug_assertions)]
                        if let Ok(cache_dir) = app.path().app_cache_dir() {
                            let _ = std::fs::write(
                                cache_dir.join("drive-mount-error.txt"),
                                error.as_bytes(),
                            );
                        }
                    }
                }
            }

            #[cfg(target_os = "linux")]
            match drive_mount::start_native_recovery(app.handle()) {
                Ok(monitor) => {
                    app.manage(monitor);
                }
                Err(error) => log::warn!("Native Drive recovery monitor unavailable: {error}"),
            }

            #[cfg(any(target_os = "linux", target_os = "windows"))]
            if desktop_background::background_start_requested() {
                desktop_autostart::start_background_telegram_session(app.handle());
            }
            #[cfg(target_os = "windows")]
            if desktop_background::background_start_requested() {
                if let Some(window) = app.get_webview_window("main") {
                    if let Err(error) = window.hide() {
                        log::warn!("Could not hide the Windows sign-in Drive window: {error}");
                    }
                }
            }

            // Remove only video-cache artifacts from a previous process. Active
            // downloads keep their resume journals until they finish normally.
            {
                let cache_root = app
                    .handle()
                    .path()
                    .app_data_dir()
                    .map(|path| path.join("video-cache"))
                    .unwrap_or_else(|_| std::env::temp_dir().join("terarelay-video-cache"));
                if let Err(error) = std::fs::create_dir_all(&cache_root) {
                    log::warn!("Could not create TeraRelay video cache: {error}");
                } else if let Err(error) =
                    commands::video_cache::cleanup_previous_session_cache_artifacts(&cache_root)
                {
                    log::warn!("Could not clean previous video cache artifacts: {error}");
                }
                if let Err(error) =
                    commands::video_cache::cleanup_app_storage_at_startup(&cache_root)
                {
                    log::warn!("Could not trim replay video cache: {error}");
                }
            }

            // Start Streaming Server on dedicated thread (Actix needs its own runtime).
            // Android external players consume the authenticated loopback URL;
            // iOS does not expose an external-player flow but may still use the
            // same in-app stream source.
            {
                let state = Arc::new(app.state::<TelegramState>().inner().clone());
                let token_for_server = stream_token.clone();
                let handle_for_thread = server_handle_for_setup.clone();
                let db_pool_for_server = db_pool.clone();
                let transcode_for_server = transcode_arc.clone();
                let remux_for_server = app.state::<fmp4_remux::Fmp4RemuxState>().inner().clone();
                let video_cache_root_for_server = app
                    .handle()
                    .path()
                    .app_data_dir()
                    .map(|path| path.join("video-cache"))
                    .unwrap_or_else(|_| std::env::temp_dir().join("terarelay-video-cache"));
                let cache_registry_for_server =
                    Arc::new(server::logical_stream::StreamCacheRegistry::default());
                std::thread::spawn(move || {
                    #[cfg(target_os = "windows")]
                    init_com_on_worker_thread();
                    let sys = actix_rt::System::new();
                    sys.block_on(async move {
                        match server::start_server(
                            state,
                            stream_listener,
                            token_for_server,
                            db_pool_for_server,
                            transcode_for_server,
                            remux_for_server,
                            video_cache_root_for_server,
                            cache_registry_for_server,
                        )
                        .await
                        {
                            Ok(server) => {
                                if let Ok(mut handle) = handle_for_thread.lock() {
                                    *handle = Some(server.handle());
                                }
                                // Now await the server — blocks until stopped
                                server.await.ok();
                            }
                            Err(e) => log::error!("Streaming server failed: {}", e),
                        }
                    });
                });
            }
            // Start API server if enabled in settings
            restart_api_server(app.handle());

            // Small idle cache housekeeping never waits behind an active transfer.
            // Keep desktop background/tray sessions from accumulating old data.
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            {
                let cache_app = app.handle().clone();
                let cache_db = db_pool.clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(20)).await;
                    loop {
                        let cache_state = cache_app.state::<tdlib_fast::TdlibFastState>();
                        if let Err(error) = tdlib_fast::clean_file_cache_if_idle(
                            &cache_app,
                            cache_state.inner(),
                            &cache_db,
                        )
                        .await
                        {
                            log::warn!("Idle cache cleanup skipped: {error}");
                        }
                        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                    }
                });
            }

            // Start VPN keep-alive background task on desktop only.
            // Mobile platforms have strict background execution limits and should
            // not keep an infinite TCP probe loop alive.
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            {
                let ka_config = net_config.clone();
                tauri::async_runtime::spawn(async move {
                    loop {
                        let interval = ka_config.keep_alive_interval_sec();
                        if interval == 0 {
                            // Disabled — check again in 10s
                            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                            continue;
                        }
                        tokio::time::sleep(std::time::Duration::from_secs(interval as u64)).await;
                        // TCP ping to Telegram DC2 (best-effort)
                        let _ = tauri::async_runtime::spawn_blocking(|| {
                            use std::net::TcpStream;
                            let addr: std::net::SocketAddr = match "149.154.167.50:443".parse() {
                                Ok(a) => a,
                                Err(e) => {
                                    log::error!(
                                        "VPN keep-alive: failed to parse DC2 address: {}",
                                        e
                                    );
                                    return;
                                }
                            };
                            let _ = TcpStream::connect_timeout(
                                &addr,
                                std::time::Duration::from_secs(5),
                            );
                        })
                        .await;
                    }
                });
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::cmd_auth_request_code,
            commands::cmd_auth_request_code_ephemeral,
            commands::cmd_auth_request_code_saved,
            commands::cmd_auth_sign_in,
            commands::cmd_auth_check_password,
            commands::cmd_migrate_legacy_api_credentials,
            commands::cmd_secure_credential_status,
            commands::cmd_delete_saved_api_credentials,
            commands::cmd_get_files,
            commands::cmd_get_files_page,
            commands::cmd_get_cached_channel_file_counts,
            commands::cmd_prefetch_channel_listings,
            commands::cmd_get_media_metadata,
            commands::cmd_get_channel_media_metadata,
            commands::cmd_fetch_media_posters,
            commands::cmd_search_tmdb_media,
            commands::cmd_set_media_metadata,
            commands::cmd_set_custom_poster,
            commands::cmd_clear_media_metadata,
            commands::cmd_get_media_artwork,
            commands::cmd_get_channel_media_settings,
            commands::cmd_update_channel_media_settings,
            commands::cmd_poster_sync_status,
            commands::cmd_poster_sync_configure,
            commands::cmd_poster_sync_publish,
            commands::cmd_poster_sync_bootstrap,
            commands::cmd_set_channel_view_sort,
            commands::cmd_poster_sync_disable,
            commands::cmd_get_tmdb_key_status,
            commands::cmd_set_tmdb_api_key,
            commands::cmd_delete_tmdb_api_key,
            commands::cmd_drive_sync_metadata,
            commands::cmd_drive_sync_shared_channel_registry,
            commands::cmd_discover_shared_channels_from_storage,
            commands::cmd_drive_get_snapshot,
            commands::cmd_drive_get_channel_file_paths,
            commands::cmd_drive_delete_empty_channel_folder_tree,
            commands::cmd_drive_prepare_folder_upload,
            commands::cmd_drive_move_uploaded_file_to_directory,
            commands::cmd_drive_namespace_audit,
            commands::cmd_drive_time_capsule_list,
            commands::cmd_drive_time_capsule_capture,
            commands::cmd_drive_time_capsule_compare,
            commands::cmd_drive_portable_manifest_export,
            commands::cmd_drive_portable_manifest_compare,
            commands::cmd_drive_folder_parity,
            commands::cmd_drive_backup_watchlist_list,
            commands::cmd_drive_backup_watchlist_add,
            commands::cmd_drive_backup_watchlist_remove,
            commands::cmd_drive_backup_watchlist_scan,
            commands::cmd_drive_backup_timeline_list,
            commands::cmd_drive_backup_timeline_record,
            commands::cmd_drive_backup_timeline_clear,
            commands::cmd_drive_backup_batch_repair_preview,
            commands::cmd_drive_backup_batch_repair_apply,
            commands::cmd_drive_bulk_preview,
            commands::cmd_drive_bulk_apply,
            commands::cmd_drive_folder_preview,
            commands::cmd_drive_folder_apply,
            commands::cmd_drive_folder_mirror_preview,
            commands::cmd_drive_folder_mirror_apply,
            commands::cmd_drive_folder_tree_trash_runs,
            commands::cmd_drive_folder_tree_trash_preview,
            commands::cmd_drive_folder_tree_trash_apply,
            commands::cmd_drive_folder_tree_restore_preview,
            commands::cmd_drive_folder_tree_restore_apply,
            commands::cmd_drive_tree_receipt_export,
            commands::cmd_drive_tree_receipt_import,
            commands::cmd_drive_complete_copy_preview,
            commands::cmd_drive_complete_copy_apply,
            commands::cmd_drive_file_copy_preview,
            commands::cmd_drive_file_copy_apply,
            commands::cmd_drive_folder_blueprint_preview,
            commands::cmd_drive_folder_blueprint_apply,
            commands::cmd_drive_folder_clone_preview,
            commands::cmd_drive_folder_clone_apply,
            commands::cmd_drive_folder_undo_history,
            commands::cmd_drive_folder_undo_preview,
            commands::cmd_drive_folder_undo_apply,
            commands::cmd_drive_bulk_history,
            commands::cmd_drive_bulk_undo_preview,
            commands::cmd_drive_bulk_undo,
            commands::cmd_drive_smart_views_list,
            commands::cmd_drive_smart_views_save,
            commands::cmd_drive_smart_views_delete,
            commands::cmd_drive_smart_views_preview,
            commands::cmd_drive_collections_list,
            commands::cmd_drive_collections_save,
            commands::cmd_drive_collections_delete,
            commands::cmd_drive_change_review_inspect,
            commands::cmd_drive_change_review_capture,
            drive_health::cmd_drive_health_inspect,
            drive_pending_rescue::cmd_drive_rescue_candidates,
            drive_pending_rescue::cmd_drive_rescue_export,
            drive_pending_rescue::cmd_drive_rescue_restore,
            #[cfg(target_os = "linux")]
            drive_bulk_export::cmd_drive_bulk_export_start,
            #[cfg(target_os = "linux")]
            drive_bulk_export::cmd_drive_bulk_export_status,
            #[cfg(target_os = "linux")]
            drive_bulk_export::cmd_drive_bulk_export_cancel,
            #[cfg(target_os = "linux")]
            drive_integrity_ledger::cmd_drive_integrity_ledger_info,
            #[cfg(target_os = "linux")]
            drive_integrity_ledger::cmd_drive_integrity_ledger_status,
            #[cfg(target_os = "linux")]
            drive_integrity_ledger::cmd_drive_integrity_ledger_start,
            #[cfg(target_os = "linux")]
            drive_integrity_ledger::cmd_drive_integrity_ledger_cancel,
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            drive_mount::safe_mode::cmd_drive_safe_mount_status,
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            drive_mount::safe_mode::cmd_drive_safe_mount_set,
            #[cfg(target_os = "linux")]
            drive_mount::transfer_center::cmd_drive_transfer_snapshot,
            #[cfg(target_os = "linux")]
            drive_mount::transfer_center::cmd_drive_transfer_pause,
            #[cfg(target_os = "linux")]
            drive_mount::transfer_center::cmd_drive_transfer_retry,
            commands::cmd_drive_list_trash,
            commands::cmd_drive_restore_trash_item,
            commands::cmd_drive_batch_trash_preview,
            commands::cmd_drive_batch_trash_apply,
            commands::cmd_drive_batch_restore_preview,
            commands::cmd_drive_batch_restore_apply,
            commands::cmd_drive_finalize_upload,
            drive_crypto::cmd_drive_crypto_status,
            drive_crypto::cmd_drive_crypto_setup,
            drive_crypto::cmd_drive_crypto_unlock,
            drive_crypto::cmd_drive_crypto_change_passphrase,
            drive_crypto::cmd_drive_crypto_lock,
            drive_mount::cmd_drive_status,
            drive_mount::cmd_drive_mount,
            drive_mount::cmd_drive_recover_pending,
            drive_mount::cmd_drive_unmount,
            commands::cmd_qa_feature_a_seed,
            commands::cmd_get_file_stack,
            commands::cmd_create_file_stack,
            commands::cmd_add_file_to_stack,
            commands::cmd_set_file_stack_primary,
            commands::cmd_rename_file_stack,
            commands::cmd_update_file_stack_label,
            commands::cmd_remove_file_from_stack,
            commands::cmd_unstack_file_stack,
            commands::cmd_delete_file_stack_all,
            commands::cmd_move_file_stack,
            commands::cmd_preflight_upload_candidate,
            commands::cmd_upload_file,
            commands::transfers::cmd_load_transfer_queue,
            commands::transfers::cmd_save_transfer_queue,
            commands::initiate_upload,
            tdlib_fast::cmd_fast_transfer_status,
            tdlib_fast::cmd_fast_transfer_prepare_qa_credentials,
            tdlib_fast::cmd_fast_transfer_prepare_saved,
            tdlib_fast::cmd_fast_transfer_prepare_manual_saved,
            tdlib_fast::cmd_fast_transfer_phone,
            tdlib_fast::cmd_fast_transfer_code,
            tdlib_fast::cmd_fast_transfer_password,
            tdlib_fast::cmd_fast_transfer_logout_saved,
            commands::cmd_remote_import_update_engines,
            commands::cmd_remote_import_engine_status,
            commands::cmd_remote_import_analyze,
            commands::cmd_remote_import_acquire,
            commands::cmd_remote_import_cancel,
            commands::cmd_remote_import_cleanup,
            commands::cmd_mobile_check_update,
            commands::cmd_android_download_update,
            commands::cmd_android_can_install_packages,
            commands::cmd_android_open_install_permission,
            commands::cmd_android_install_update,
            #[cfg(target_os = "android")]
            commands::android_video_player::cmd_android_video_cache_path,
            #[cfg(target_os = "android")]
            commands::android_video_player::cmd_prepare_android_video_cache,
            #[cfg(target_os = "android")]
            commands::android_video_player::cmd_cleanup_android_video_cache,
            commands::cmd_upload_from_url,
            cmd_open_file_externally,
            upload_service::cmd_start_foreground_service,
            upload_service::cmd_stop_foreground_service,
            upload_service::cmd_set_upload_foreground,
            upload_service::cmd_set_download_foreground,
            commands::cmd_connect,
            commands::cmd_saved_telegram_session_exists,
            commands::cmd_restore_saved_telegram_session,
            commands::cmd_log,
            commands::cmd_delete_file,
            commands::cmd_download_file,
            commands::cmd_move_files,
            commands::cmd_create_folder,
            commands::shared_channels::cmd_create_shared_folder,
            commands::cmd_delete_folder,
            commands::cmd_rename_folder,
            commands::cmd_rename_file,
            commands::cmd_get_bandwidth,
            commands::cmd_tdlib_transfer_supported,
            commands::cmd_delete_preview_for_message,
            commands::cmd_get_preview,
            commands::cmd_clean_preview_cache,
            commands::cmd_logout,
            commands::cmd_scan_folders,
            commands::cmd_search_global,
            commands::cmd_search_universal,
            commands::cmd_check_connection,
            commands::cmd_telegram_account_tier,
            commands::cmd_is_network_available,
            commands::cmd_test_proxy_traffic,
            commands::cmd_reconnect_with_network_settings,
            commands::cmd_clean_cache,
            commands::cmd_get_thumbnail,
            commands::cmd_get_stream_info,
            commands::cmd_cleanup_app_storage,
            commands::external_video_players::cmd_list_external_video_players,
            commands::external_video_players::cmd_list_open_with_video_apps,
            commands::external_video_players::cmd_open_video_in_external_player,
            commands::external_video_players::cmd_open_video_with_app,
            commands::cmd_cancel_transfer,
            commands::cmd_cleanup_transfer_partials,
            commands::cmd_get_api_settings,
            commands::cmd_update_api_settings,
            commands::cmd_regenerate_api_key,
            commands::cmd_delete_image_thumbnail,
            commands::cmd_list_folder_upload_files,
            commands::cmd_zip_folder,
            commands::cmd_delete_temp_zip,
            commands::cmd_apply_proxy_settings,
            commands::cmd_get_proxy_status,
            commands::cmd_apply_vpn_settings,
            commands::cmd_get_network_config,
            commands::cmd_check_latency,
            commands::cmd_detect_vpn,
            commands::cmd_create_share,
            commands::cmd_list_shares,
            commands::cmd_revoke_share,
            commands::cmd_toggle_folder_visibility,
            commands::cmd_export_folder_invite,
            commands::cmd_export_tera_channel_invite,
            commands::cmd_join_tera_channel,
            commands::cmd_get_logical_channel,
            commands::cmd_get_tera_channel_members,
            cmd_get_system_diagnostics,
            cmd_quit_app,
            #[cfg(desktop)]
            desktop_autostart::cmd_desktop_autostart_status,
            #[cfg(desktop)]
            desktop_autostart::cmd_desktop_autostart_set,
            commands::cmd_get_video_metadata,
            commands::cmd_get_rich_media_metadata,
            commands::cmd_probe_media_tracks,
            commands::cmd_probe_media_audio_header,
            commands::cmd_prepare_subtitle_track,
            commands::cmd_get_video_metadata_batch,
            transcode::cmd_get_transcode_capabilities,
            transcode::cmd_prepare_transcoded_stream,
            transcode::cmd_begin_stream_session,
            transcode::cmd_end_stream_session,
            transcode::cmd_get_transcode_status,
            transcode::cmd_cancel_transcode,
            transcode::cmd_get_master_playlist_info,
            transcode::cmd_get_transcode_cache_info,
            transcode::cmd_clear_streaming_cache,
            transcode::cmd_set_transcode_cache_limit,
            transcode::cmd_get_cached_variants,
            transcode::cmd_get_detailed_transcode_cache,
            transcode::cmd_clear_transcode_cache,
            fmp4_remux::cmd_prepare_fmp4_stream,
            fmp4_remux::cmd_get_fmp4_status,
            fmp4_remux::cmd_cancel_fmp4_stream,
            commands::cmd_list_archive_contents,
            commands::cmd_extract_archive_entry,
            commands::cmd_get_enriched_folders,
            commands::cmd_update_folder_order,
            commands::cmd_create_group,
            commands::cmd_update_group,
            commands::cmd_delete_group,
            commands::cmd_assign_folder_to_group,
            commands::cmd_update_group_order,
            commands::cmd_get_groups,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application");

    app.run(|app_handle, event| {
        if let tauri::RunEvent::Exit = event {
            log::info!("Application exiting — shutting down background services...");
            #[cfg(target_os = "linux")]
            if let Some(monitor) = app_handle.try_state::<drive_mount::NativeDriveRecovery>() {
                monitor.stop();
            }
            commands::remote_import::shutdown_import_processes();

            // Unmount the user-space cloud drive before its local
            // streaming/cache services disappear.
            if let Some(drive_state) = app_handle.try_state::<drive_mount::DriveMountState>() {
                drive_mount::unmount_best_effort(drive_state.inner());
            }

            // 1. Gracefully close TDLib without logging out. Its local
            // authorization database remains reusable on the next app start.
            if let Some(tdlib_state) = app_handle.try_state::<tdlib_fast::TdlibFastState>() {
                log::info!("Closing TDLib worker while preserving authorization...");
                tdlib_fast::shutdown_worker(tdlib_state.inner());
            }

            // 2. Shutdown the grammers network runner
            let shutdown_arc = app_handle.state::<TelegramState>().runner_shutdown.clone();
            let runner_tx = shutdown_arc.lock().ok().and_then(|mut g| g.take());
            if let Some(tx) = runner_tx {
                log::info!("Signaling network runner shutdown...");
                let _ = tx.send(());
            }

            // 2. Stop the Actix streaming server (graceful)
            let server_arc = app_handle.state::<ActixServerHandle>().0.clone();
            let server_handle = server_arc.lock().ok().and_then(|mut g| g.take());
            if let Some(handle) = server_handle {
                log::info!("Stopping Actix streaming server...");
                drop(handle.stop(true));
            }

            // 3. Stop the API server (graceful)
            let api_arc = app_handle.state::<ApiServerHandle>().0.clone();
            let api_handle = api_arc.lock().ok().and_then(|mut g| g.take());
            if let Some(handle) = api_handle {
                log::info!("Stopping API server...");
                drop(handle.stop(true));
            }

            // 4. Stop local SOCKS5 proxy bridge (if running)
            if let Some(net_config) = app_handle.try_state::<Arc<vpn_optimizer::NetworkConfig>>() {
                log::info!("Stopping SOCKS5 bridge...");
                net_config.stop_http_bridge();
            }
        }
    });
}
