use crate::commands::streaming::StreamConfig;
use serde::Serialize;
use std::{
    env,
    ffi::OsStr,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use tauri::State;

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct ExternalVideoPlayer {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug)]
struct PlayerLaunchTarget {
    player: ExternalVideoPlayer,
    executable: PathBuf,
    prefix_args: Vec<String>,
}

impl PlayerLaunchTarget {
    fn direct(id: &'static str, name: &'static str, executable: PathBuf) -> Self {
        Self {
            player: ExternalVideoPlayer {
                id: id.to_string(),
                name: name.to_string(),
            },
            executable,
            prefix_args: Vec::new(),
        }
    }

    #[cfg(target_os = "linux")]
    fn wrapped(
        id: &'static str,
        name: &'static str,
        executable: PathBuf,
        prefix_args: &[&str],
    ) -> Self {
        Self {
            player: ExternalVideoPlayer {
                id: id.to_string(),
                name: name.to_string(),
            },
            executable,
            prefix_args: prefix_args
                .iter()
                .map(|value| (*value).to_string())
                .collect(),
        }
    }

    fn spawn(&self, url: &str) -> Result<(), String> {
        Command::new(&self.executable)
            .args(&self.prefix_args)
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|_| ())
            .map_err(|error| format!("Could not start {}: {error}", self.player.name))
    }
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.is_file()
            && std::fs::metadata(path)
                .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
    }

    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

fn find_program_in_path(program: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    let path = path?;
    for directory in env::split_paths(path) {
        #[cfg(windows)]
        let candidates = {
            let has_extension = Path::new(program).extension().is_some();
            if has_extension {
                vec![directory.join(program)]
            } else {
                let extensions =
                    env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
                extensions
                    .split(';')
                    .map(|extension| directory.join(format!("{program}{extension}")))
                    .collect()
            }
        };

        #[cfg(not(windows))]
        let candidates = vec![directory.join(program)];

        for candidate in candidates {
            if is_executable(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn find_program(program: &str) -> Option<PathBuf> {
    find_program_in_path(program, env::var_os("PATH").as_deref())
}

#[cfg(target_os = "linux")]
fn command_succeeds(executable: &Path, args: &[&str]) -> bool {
    Command::new(executable)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

#[cfg(target_os = "linux")]
fn detect_linux_player(id: &'static str, name: &'static str) -> Option<PlayerLaunchTarget> {
    if let Some(executable) = find_program(id) {
        return Some(PlayerLaunchTarget::direct(id, name, executable));
    }

    let flatpak_id = match id {
        "vlc" => "org.videolan.VLC",
        "mpv" => "io.mpv.Mpv",
        _ => return None,
    };

    if let Some(flatpak) = find_program("flatpak") {
        if command_succeeds(&flatpak, &["info", flatpak_id]) {
            return Some(PlayerLaunchTarget::wrapped(
                id,
                name,
                flatpak,
                &["run", flatpak_id],
            ));
        }
    }

    if let Some(snap) = find_program("snap") {
        if command_succeeds(&snap, &["list", id]) {
            return Some(PlayerLaunchTarget::wrapped(id, name, snap, &["run", id]));
        }
    }

    None
}

#[cfg(target_os = "windows")]
fn detect_windows_player(
    id: &'static str,
    name: &'static str,
    standard_locations: &[PathBuf],
) -> Option<PlayerLaunchTarget> {
    if let Some(executable) = find_program(&format!("{id}.exe")) {
        return Some(PlayerLaunchTarget::direct(id, name, executable));
    }

    standard_locations
        .iter()
        .find(|path| is_executable(path))
        .cloned()
        .map(|path| PlayerLaunchTarget::direct(id, name, path))
}

#[cfg(any(target_os = "windows", test))]
fn mpv_standard_locations(
    local_app_data: Option<&Path>,
    user_profile: Option<&Path>,
    program_files: Option<&Path>,
    program_files_x86: Option<&Path>,
    program_data: Option<&Path>,
    scoop_root: Option<&Path>,
) -> Vec<PathBuf> {
    let mut locations = Vec::new();

    if let Some(root) = local_app_data {
        locations.extend([
            root.join("Programs").join("mpv").join("mpv.exe"),
            root.join("Microsoft")
                .join("WinGet")
                .join("Links")
                .join("mpv.exe"),
        ]);

        let packages = root.join("Microsoft").join("WinGet").join("Packages");
        if let Ok(entries) = std::fs::read_dir(packages) {
            let mut packages: Vec<PathBuf> = entries
                .filter_map(Result::ok)
                .filter_map(|entry| {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    (name.to_ascii_lowercase().contains("mpv")
                        && entry.file_type().is_ok_and(|kind| kind.is_dir()))
                    .then_some(entry.path())
                })
                .collect();
            packages.sort();
            for package in packages {
                locations.extend([
                    package.join("mpv.exe"),
                    package.join("bin").join("mpv.exe"),
                    package.join("current").join("mpv.exe"),
                ]);
            }
        }
    }

    if let Some(root) = user_profile {
        locations.extend([
            root.join("scoop")
                .join("apps")
                .join("mpv")
                .join("current")
                .join("mpv.exe"),
            root.join("scoop").join("shims").join("mpv.exe"),
        ]);
    }
    if let Some(root) = scoop_root {
        locations.extend([
            root.join("apps")
                .join("mpv")
                .join("current")
                .join("mpv.exe"),
            root.join("shims").join("mpv.exe"),
        ]);
    }

    for root in [program_files, program_files_x86].into_iter().flatten() {
        locations.push(root.join("mpv").join("mpv.exe"));
    }
    if let Some(root) = program_data {
        locations.push(root.join("chocolatey").join("bin").join("mpv.exe"));
    }

    locations
}

#[cfg(target_os = "windows")]
fn detect_windows_players() -> Vec<PlayerLaunchTarget> {
    let mut players = Vec::new();
    let program_files = env::var_os("ProgramFiles").map(PathBuf::from);
    let program_files_x86 = env::var_os("ProgramFiles(x86)").map(PathBuf::from);

    let vlc_locations: Vec<PathBuf> = [program_files.as_ref(), program_files_x86.as_ref()]
        .into_iter()
        .flatten()
        .map(|root| root.join("VideoLAN").join("VLC").join("vlc.exe"))
        .collect();
    let mpv_locations = mpv_standard_locations(
        env::var_os("LOCALAPPDATA").as_deref().map(Path::new),
        env::var_os("USERPROFILE").as_deref().map(Path::new),
        program_files.as_deref().map(Path::new),
        program_files_x86.as_deref().map(Path::new),
        env::var_os("ProgramData").as_deref().map(Path::new),
        env::var_os("SCOOP").as_deref().map(Path::new),
    );

    if let Some(player) = detect_windows_player("mpv", "MPV", &mpv_locations) {
        players.push(player);
    }
    if let Some(player) = detect_windows_player("vlc", "VLC", &vlc_locations) {
        players.push(player);
    }
    players
}

#[cfg(target_os = "macos")]
fn detect_macos_player(
    id: &'static str,
    name: &'static str,
    app_bundle: &str,
    executable_name: &str,
) -> Option<PlayerLaunchTarget> {
    if let Some(executable) = find_program(executable_name) {
        return Some(PlayerLaunchTarget::direct(id, name, executable));
    }

    let mut roots = vec![PathBuf::from("/Applications")];
    if let Some(home) = env::var_os("HOME") {
        roots.push(PathBuf::from(home).join("Applications"));
    }
    roots
        .into_iter()
        .map(|root| {
            root.join(app_bundle)
                .join("Contents")
                .join("MacOS")
                .join(executable_name)
        })
        .find(|path| is_executable(path))
        .map(|path| PlayerLaunchTarget::direct(id, name, path))
}

#[cfg(target_os = "macos")]
fn detect_macos_players() -> Vec<PlayerLaunchTarget> {
    [
        detect_macos_player("mpv", "MPV", "mpv.app", "mpv"),
        detect_macos_player("vlc", "VLC", "VLC.app", "VLC"),
    ]
    .into_iter()
    .flatten()
    .collect()
}

fn detect_installed_players() -> Vec<PlayerLaunchTarget> {
    #[cfg(target_os = "linux")]
    {
        return [
            detect_linux_player("mpv", "MPV"),
            detect_linux_player("vlc", "VLC"),
        ]
        .into_iter()
        .flatten()
        .collect();
    }

    #[cfg(target_os = "windows")]
    {
        return detect_windows_players();
    }

    #[cfg(target_os = "macos")]
    {
        return detect_macos_players();
    }

    #[allow(unreachable_code)]
    Vec::new()
}

fn validate_external_folder_id(folder_id: Option<i64>) -> Result<(), String> {
    if folder_id == Some(0) {
        Err("Invalid channel ID.".to_string())
    } else {
        Ok(())
    }
}

fn build_authenticated_stream_url(
    port: u16,
    token: &str,
    folder_id: Option<i64>,
    message_id: i32,
) -> String {
    let folder = folder_id
        .map(|id| id.to_string())
        .unwrap_or_else(|| "home".to_string());
    let encoded_token = urlencoding::encode(token);
    format!(
        "http://127.0.0.1:{port}/stream/{folder}/{message_id}?token={encoded_token}&native=true"
    )
}

fn with_playback_cache_metadata(
    mut url: String,
    folder_id: Option<i64>,
    message_id: i32,
    expected_size: Option<u64>,
    logical_file_id: Option<&str>,
) -> String {
    let Some(expected_size) = expected_size.filter(|size| *size > 0) else {
        return url;
    };
    let message_id_text = message_id.to_string();
    if let Ok(cache_key) = crate::commands::video_cache::stable_cache_key(
        folder_id,
        logical_file_id,
        &message_id_text,
        "",
    ) {
        url.push_str(&format!(
            "&cacheKey={cache_key}&expectedSize={expected_size}"
        ));
    }
    url
}

#[tauri::command]
pub fn cmd_list_external_video_players() -> Vec<ExternalVideoPlayer> {
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        return Vec::new();
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        detect_installed_players()
            .into_iter()
            .map(|target| target.player)
            .collect()
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct OpenWithVideoApp {
    pub id: String,
    pub name: String,
}

#[cfg(target_os = "linux")]
const VIDEO_CONTENT_TYPES: &[&str] = &[
    "video/mp4",
    "video/x-matroska",
    "video/webm",
    "video/x-msvideo",
    "video/mpeg",
    "video/quicktime",
    "video/mp2t",
    "video/ogg",
    "application/ogg",
];

#[cfg(target_os = "linux")]
fn is_primary_video_player_app(id: &str) -> bool {
    let id = id.to_ascii_lowercase();
    id.contains("mpv") || id.contains("vlc")
}

#[cfg(target_os = "linux")]
fn detect_open_with_video_apps() -> Vec<OpenWithVideoApp> {
    use gio::prelude::*;
    use std::collections::BTreeMap;

    let mut apps = BTreeMap::<String, String>::new();
    for content_type in VIDEO_CONTENT_TYPES {
        for app in gio::AppInfo::all_for_type(content_type) {
            if !app.should_show() || !app.supports_uris() {
                continue;
            }
            let Some(id) = app.id() else {
                continue;
            };
            let id = id.to_string();
            if is_primary_video_player_app(&id) {
                continue;
            }
            apps.entry(id).or_insert_with(|| app.name().to_string());
        }
    }

    let mut apps: Vec<OpenWithVideoApp> = apps
        .into_iter()
        .map(|(id, name)| OpenWithVideoApp { id, name })
        .collect();
    apps.sort_by(|left, right| {
        left.name
            .to_lowercase()
            .cmp(&right.name.to_lowercase())
            .then_with(|| left.id.cmp(&right.id))
    });
    apps
}

#[cfg(any(target_os = "windows", test))]
pub fn windows_extra_video_players(
    program_files: Option<&Path>,
    program_files_x86: Option<&Path>,
) -> Vec<OpenWithVideoApp> {
    const PLAYERS: &[(&str, &str, &str)] = &[
        (
            "potplayer",
            "PotPlayer",
            r"DAUM\PotPlayer\PotPlayerMini64.exe",
        ),
        ("mpc-hc", "MPC-HC", r"MPC-HC\mpc-hc64.exe"),
        ("mpc-be", "MPC-BE", r"MPC-BE x64\mpc-be64.exe"),
        ("smplayer", "SMPlayer", r"SMPlayer\smplayer.exe"),
    ];
    let mut apps = Vec::new();
    for (id, name, relative) in PLAYERS {
        for root in [program_files, program_files_x86].into_iter().flatten() {
            let path = relative
                .split(['\\', '/'])
                .fold(root.to_path_buf(), |path, part| path.join(part));
            if path.is_file() {
                apps.push(OpenWithVideoApp {
                    id: format!("{id}|{}", path.display()),
                    name: (*name).to_string(),
                });
                break;
            }
        }
    }
    apps
}

#[cfg(target_os = "windows")]
fn detect_windows_open_with_video_apps() -> Vec<OpenWithVideoApp> {
    windows_extra_video_players(
        std::env::var_os("ProgramFiles").as_deref().map(Path::new),
        std::env::var_os("ProgramFiles(x86)")
            .as_deref()
            .map(Path::new),
    )
}

#[cfg(target_os = "windows")]
fn windows_open_with_executable(app_id: &str) -> Option<PathBuf> {
    detect_windows_open_with_video_apps()
        .into_iter()
        .find(|app| app.id == app_id)
        .and_then(|app| app.id.split_once('|').map(|(_, path)| PathBuf::from(path)))
        .filter(|path| path.is_file())
}

#[tauri::command]
pub fn cmd_list_open_with_video_apps() -> Vec<OpenWithVideoApp> {
    #[cfg(target_os = "linux")]
    {
        detect_open_with_video_apps()
    }

    #[cfg(target_os = "windows")]
    {
        detect_windows_open_with_video_apps()
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    Vec::new()
}

#[tauri::command]
pub fn cmd_open_video_with_app(
    app_id: String,
    message_id: i32,
    folder_id: Option<i64>,
    file_size: Option<u64>,
    logical_file_id: Option<String>,
    stream: State<'_, StreamConfig>,
) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        use gio::prelude::*;

        if message_id <= 0 {
            return Err("Invalid video message ID.".to_string());
        }
        validate_external_folder_id(folder_id)?;

        let app = detect_open_with_video_apps()
            .into_iter()
            .find(|candidate| candidate.id == app_id)
            .ok_or_else(|| "That video player is no longer available.".to_string())?;
        let launcher = VIDEO_CONTENT_TYPES
            .iter()
            .flat_map(|content_type| gio::AppInfo::all_for_type(content_type))
            .find(|candidate| candidate.id().as_deref() == Some(app.id.as_str()))
            .ok_or_else(|| "That video player is no longer available.".to_string())?;

        let url = with_playback_cache_metadata(
            build_authenticated_stream_url(stream.port, &stream.token, folder_id, message_id),
            folder_id,
            message_id,
            file_size,
            logical_file_id.as_deref(),
        );
        launcher
            .launch_uris(&[url.as_str()], None::<&gio::AppLaunchContext>)
            .map_err(|error| format!("Could not open video in {}: {error}", app.name))
    }

    #[cfg(target_os = "windows")]
    {
        if message_id <= 0 {
            return Err("Invalid video message ID.".to_string());
        }
        validate_external_folder_id(folder_id)?;
        let executable = windows_open_with_executable(&app_id)
            .ok_or_else(|| "That video player is no longer available.".to_string())?;
        let url = with_playback_cache_metadata(
            build_authenticated_stream_url(stream.port, &stream.token, folder_id, message_id),
            folder_id,
            message_id,
            file_size,
            logical_file_id.as_deref(),
        );
        Command::new(executable)
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|_| ())
            .map_err(|error| format!("Could not open video in the selected player: {error}"))
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = (
            app_id,
            message_id,
            folder_id,
            file_size,
            logical_file_id,
            stream,
        );
        Err("Choosing another video player is currently supported on desktop.".to_string())
    }
}

#[tauri::command]
pub fn cmd_open_video_in_external_player(
    player_id: String,
    message_id: i32,
    folder_id: Option<i64>,
    file_size: Option<u64>,
    logical_file_id: Option<String>,
    stream: State<'_, StreamConfig>,
) -> Result<(), String> {
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = (
            player_id,
            message_id,
            folder_id,
            file_size,
            logical_file_id,
            stream,
        );
        return Err("External video players are available only on desktop.".to_string());
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        if message_id <= 0 {
            return Err("Invalid video message ID.".to_string());
        }
        validate_external_folder_id(folder_id)?;

        let target = detect_installed_players()
            .into_iter()
            .find(|target| target.player.id == player_id)
            .ok_or_else(|| {
                "That external video player is not installed or no longer available.".to_string()
            })?;

        // Use the app's authenticated IPv4 loopback stream endpoint directly.
        // This preserves Telegram-backed streaming and HTTP Range seeking; it
        // never exports Telegram credentials or writes a second media copy.
        let url = with_playback_cache_metadata(
            build_authenticated_stream_url(stream.port, &stream.token, folder_id, message_id),
            folder_id,
            message_id,
            file_size,
            logical_file_id.as_deref(),
        );
        target.spawn(&url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn primary_players_are_not_repeated_in_open_with_list() {
        assert!(is_primary_video_player_app("mpv.desktop"));
        assert!(is_primary_video_player_app("org.videolan.VLC.desktop"));
        assert!(!is_primary_video_player_app(
            "io.github.celluloid_player.Celluloid.desktop"
        ));
    }

    #[test]
    fn shared_channel_aliases_may_be_negative_but_zero_is_invalid() {
        assert!(validate_external_folder_id(Some(-4_382_729_204_058_477)).is_ok());
        assert!(validate_external_folder_id(None).is_ok());
        assert_eq!(
            validate_external_folder_id(Some(0)),
            Err("Invalid channel ID.".to_string())
        );
    }

    #[test]
    fn windows_open_with_lists_an_installed_player_other_than_vlc_or_mpv() {
        let root = std::env::temp_dir().join(format!("terarelay-open-with-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let player = root
            .join("DAUM")
            .join("PotPlayer")
            .join("PotPlayerMini64.exe");
        std::fs::create_dir_all(player.parent().unwrap()).unwrap();
        std::fs::write(&player, b"player").unwrap();
        let apps = windows_extra_video_players(Some(&root), None);
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].name, "PotPlayer");
        assert!(apps[0].id.starts_with("potplayer|"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn stream_url_uses_ipv4_loopback_auth_and_home_folder() {
        assert_eq!(
            build_authenticated_stream_url(1455, "abc123", None, 42),
            "http://127.0.0.1:1455/stream/home/42?token=abc123&native=true"
        );
    }

    #[test]
    fn stream_url_uses_channel_id_and_encodes_token() {
        assert_eq!(
            build_authenticated_stream_url(18765, "a b&c", Some(9001), 77),
            "http://127.0.0.1:18765/stream/9001/77?token=a%20b%26c&native=true"
        );
    }

    #[test]
    fn external_stream_urls_carry_cache_identity_and_expected_size() {
        let url = with_playback_cache_metadata(
            "http://127.0.0.1:1455/stream/home/42?token=abc".to_string(),
            None,
            42,
            Some(1234),
            None,
        );
        assert_eq!(
            url,
            "http://127.0.0.1:1455/stream/home/42?token=abc&cacheKey=0-42&expectedSize=1234"
        );

        let logical = with_playback_cache_metadata(
            "http://127.0.0.1:1455/stream/-7/42?token=abc".to_string(),
            Some(-7),
            42,
            Some(1234),
            Some("lf:stable-id"),
        );
        assert!(logical.contains("&cacheKey=stable-id&expectedSize=1234"));
        assert_eq!(
            with_playback_cache_metadata(
                "http://127.0.0.1:1455/stream/home/42?token=abc".to_string(),
                None,
                42,
                Some(0),
                None,
            ),
            "http://127.0.0.1:1455/stream/home/42?token=abc"
        );
    }

    #[test]
    fn mpv_discovery_includes_user_winget_scoop_and_both_program_files_roots() {
        let root = std::env::temp_dir().join(format!(
            "terarelay-mpv-paths-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let local = root.join("Local");
        let home = root.join("Home");
        let pf = root.join("ProgramFiles");
        let pf86 = root.join("ProgramFilesX86");
        let data = root.join("ProgramData");
        let scoop = root.join("CustomScoop");
        let winget_package = local
            .join("Microsoft")
            .join("WinGet")
            .join("Packages")
            .join("Shinchiro.MPV_Microsoft.Winget.Source_123");
        std::fs::create_dir_all(&winget_package).unwrap();

        let locations = mpv_standard_locations(
            Some(&local),
            Some(&home),
            Some(&pf),
            Some(&pf86),
            Some(&data),
            Some(&scoop),
        );
        assert!(locations.contains(&local.join("Programs").join("mpv").join("mpv.exe")));
        assert!(locations.contains(
            &local
                .join("Microsoft")
                .join("WinGet")
                .join("Links")
                .join("mpv.exe")
        ));
        assert!(locations.contains(&winget_package.join("mpv.exe")));
        assert!(locations.contains(
            &home
                .join("scoop")
                .join("apps")
                .join("mpv")
                .join("current")
                .join("mpv.exe")
        ));
        assert!(locations.contains(
            &scoop
                .join("apps")
                .join("mpv")
                .join("current")
                .join("mpv.exe")
        ));
        assert!(locations.contains(&pf.join("mpv").join("mpv.exe")));
        assert!(locations.contains(&pf86.join("mpv").join("mpv.exe")));
        assert!(locations.contains(&data.join("chocolatey").join("bin").join("mpv.exe")));

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn path_lookup_returns_only_executable_candidates() {
        let root = std::env::temp_dir().join(format!(
            "terarelay-external-player-path-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();

        let candidate = root.join(if cfg!(windows) { "vlc.exe" } else { "vlc" });
        std::fs::write(&candidate, b"test executable").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&candidate).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&candidate, permissions).unwrap();
        }

        let found = find_program_in_path(
            if cfg!(windows) { "vlc.exe" } else { "vlc" },
            Some(root.as_os_str()),
        );
        assert_eq!(found, Some(candidate.clone()));

        let not_found = find_program_in_path("mpv", Some(root.as_os_str()));
        assert!(not_found.is_none());

        std::fs::remove_dir_all(root).unwrap();
    }
}
