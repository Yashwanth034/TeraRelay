//! Linux graphical-session autostart, per-user and explicitly opt-in.
//! No systemd service, privileged write, session export or existing-login mutation.
#[cfg(target_os = "linux")]
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

#[cfg(target_os = "linux")]
const AUTOSTART_ENTRY: &str = "[Desktop Entry]\nType=Application\nName=TeraRelay Drive\nComment=Keep TeraRelay Drive connected after Linux login\nExec=terarelay --background\nTryExec=terarelay\nTerminal=false\nNoDisplay=true\nX-TeraRelay-Managed=true\n";
#[cfg(target_os = "linux")]
const ENTRY_FILENAME: &str = "terarelay-drive.desktop";

#[cfg(target_os = "linux")]
fn entry_path() -> Result<PathBuf, String> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .ok_or("Cannot find the current user's configuration directory")?;
    Ok(config.join("autostart").join(ENTRY_FILENAME))
}

#[cfg(target_os = "linux")]
fn entry_status(path: &Path) -> Result<bool, String> {
    match fs::read_to_string(path) {
        Ok(contents) if contents == AUTOSTART_ENTRY => Ok(true),
        Ok(_) => Err("An existing TeraRelay autostart entry differs from the one managed by this app. It was left untouched.".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("Cannot read TeraRelay startup preference: {error}")),
    }
}

#[cfg(target_os = "linux")]
fn update_entry(path: &Path, enabled: bool) -> Result<bool, String> {
    if enabled {
        if entry_status(path)? {
            return Ok(true);
        }
        let parent = path.parent().ok_or("Invalid startup configuration path")?;
        fs::create_dir_all(parent).map_err(|e| format!("Cannot create startup directory: {e}"))?;
        // create_new does not follow an existing symlink or overwrite another
        // startup entry. Never truncate existing user files.
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|e| format!("Cannot create TeraRelay startup entry: {e}"))?;
        if let Err(error) = file
            .write_all(AUTOSTART_ENTRY.as_bytes())
            .and_then(|_| file.sync_all())
        {
            drop(file);
            let _ = fs::remove_file(path);
            return Err(format!("Cannot save TeraRelay startup entry: {error}"));
        }
        Ok(true)
    } else if entry_status(path)? {
        fs::remove_file(path).map_err(|e| format!("Cannot disable TeraRelay autostart: {e}"))?;
        Ok(false)
    } else {
        Ok(false)
    }
}

#[cfg(any(target_os = "windows", test))]
const WINDOWS_AUTOSTART_MARKER: &str = "rem TeraRelay-Managed-Autostart";

#[cfg(any(target_os = "windows", test))]
pub fn windows_autostart_script(executable: &std::path::Path) -> Result<String, String> {
    let exe = executable
        .to_str()
        .filter(|value| !value.is_empty() && !value.contains('"') && !value.contains('\n'))
        .ok_or("The TeraRelay program path cannot be used in a Windows startup command")?;
    Ok(format!(
        "@echo off\r\n{WINDOWS_AUTOSTART_MARKER}\r\nstart \"\" \"{exe}\" --background\r\n"
    ))
}

#[cfg(target_os = "windows")]
fn windows_autostart_matches(contents: &str, executable: &std::path::Path) -> bool {
    windows_autostart_script(executable)
        .ok()
        .is_some_and(|expected| contents == expected)
}

#[cfg(target_os = "windows")]
fn windows_startup_file() -> Result<std::path::PathBuf, String> {
    let appdata = std::env::var_os("APPDATA")
        .map(std::path::PathBuf::from)
        .ok_or("Cannot find the Windows roaming profile")?;
    Ok(appdata
        .join("Microsoft")
        .join("Windows")
        .join("Start Menu")
        .join("Programs")
        .join("Startup")
        .join("TeraRelay Drive.cmd"))
}

#[cfg(target_os = "windows")]
fn windows_entry_status(
    path: &std::path::Path,
    executable: &std::path::Path,
) -> Result<bool, String> {
    match std::fs::read_to_string(path) {
        Ok(contents) if windows_autostart_matches(&contents, executable) => Ok(true),
        Ok(_) => Err("An existing TeraRelay startup command differs from the one managed by this app. It was left untouched.".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("Cannot read TeraRelay startup preference: {error}")),
    }
}

#[cfg(target_os = "windows")]
fn update_windows_entry(enabled: bool) -> Result<bool, String> {
    let path = windows_startup_file()?;
    let executable = std::env::current_exe()
        .map_err(|error| format!("Cannot find the TeraRelay program: {error}"))?;
    if enabled {
        if windows_entry_status(&path, &executable)? {
            return Ok(true);
        }
        let parent = path.parent().ok_or("Invalid Windows startup path")?;
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("Cannot create the Windows startup folder: {error}"))?;
        let script = windows_autostart_script(&executable)?;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|error| format!("Cannot create TeraRelay startup command: {error}"))?;
        use std::io::Write;
        if let Err(error) = file
            .write_all(script.as_bytes())
            .and_then(|_| file.sync_all())
        {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(format!("Cannot save TeraRelay startup command: {error}"));
        }
        Ok(true)
    } else if windows_entry_status(&path, &executable)? {
        std::fs::remove_file(&path)
            .map_err(|error| format!("Cannot disable TeraRelay startup: {error}"))?;
        Ok(false)
    } else {
        Ok(false)
    }
}

/// Initialize the native Telegram runner when started from the login manager.
/// A hidden WebView may have its timers throttled, so Drive must not depend on
/// React executing to reconnect its existing session. This never logs in with
/// new credentials or creates/replaces the saved session.
#[cfg(any(target_os = "linux", target_os = "windows"))]
pub fn start_background_telegram_session(app: &tauri::AppHandle) {
    use tauri::Manager;
    use tauri_plugin_store::StoreExt;

    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        let store = match handle.store("config.json") {
            Ok(store) => store,
            Err(error) => {
                log::warn!("Background Drive: saved settings unavailable: {error}");
                return;
            }
        };
        let api_id = store
            .get("api_id")
            .and_then(|value| {
                value
                    .as_str()
                    .and_then(|id| id.parse::<i32>().ok())
                    .or_else(|| value.as_i64().and_then(|id| i32::try_from(id).ok()))
            })
            .filter(|id| *id > 0);
        let Some(api_id) = api_id else {
            // No previous Telegram login: don't create a session or display
            // the account setup wizard on behalf of the user.
            return;
        };
        let existing_session = handle
            .path()
            .app_data_dir()
            .ok()
            .map(|dir| dir.join("telegram.session"))
            .is_some_and(|path| path.is_file());
        if !existing_session {
            // SqliteSession::open can create a new empty session. Background
            // startup must never do that when no saved login exists.
            log::info!("Background Drive: no existing Telegram session to restore.");
            return;
        }

        for attempt in 0..6 {
            match crate::commands::cmd_restore_saved_telegram_session(
                handle.clone(),
                handle.state::<crate::commands::TelegramState>(),
                api_id,
            )
            .await
            {
                Ok(true) => {
                    log::info!("Background Drive: verified the existing Telegram session.");
                    return;
                }
                Ok(false) => {
                    // An explicit logout removed the session. Do not create
                    // another session or retry a previously logged-out account.
                    log::info!("Background Drive: no saved session to reconnect.");
                    return;
                }
                Err(error) => {
                    log::warn!(
                        "Background Drive: Telegram reconnect attempt {} unavailable: {error}",
                        attempt + 1
                    );
                    if attempt < 5 {
                        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                    }
                }
            }
        }
    });
}

#[tauri::command]
pub fn cmd_desktop_autostart_status() -> Result<bool, String> {
    #[cfg(target_os = "linux")]
    {
        entry_status(&entry_path()?)
    }
    #[cfg(target_os = "windows")]
    {
        let executable = std::env::current_exe()
            .map_err(|error| format!("Cannot find the TeraRelay program: {error}"))?;
        windows_entry_status(&windows_startup_file()?, &executable)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        Err("Login startup preference is currently supported on desktop only".into())
    }
}

#[tauri::command]
pub fn cmd_desktop_autostart_set(enabled: bool) -> Result<bool, String> {
    #[cfg(target_os = "linux")]
    {
        update_entry(&entry_path()?, enabled)
    }
    #[cfg(target_os = "windows")]
    {
        update_windows_entry(enabled)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = enabled;
        Err("Login startup preference is currently supported on desktop only".into())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn opt_in_and_disable_only_touch_owned_entry() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("terarelay-autostart-{unique}"));
        let entry = root.join("autostart").join(ENTRY_FILENAME);

        assert!(!entry_status(&entry).unwrap());
        assert!(update_entry(&entry, true).unwrap());
        assert_eq!(fs::read_to_string(&entry).unwrap(), AUTOSTART_ENTRY);
        assert!(update_entry(&entry, true).unwrap());
        assert!(!update_entry(&entry, false).unwrap());
        assert!(!entry.exists());

        fs::create_dir_all(entry.parent().unwrap()).unwrap();
        fs::write(&entry, "[Desktop Entry]\nHidden=true\n").unwrap();
        assert!(update_entry(&entry, true).is_err());
        assert!(update_entry(&entry, false).is_err());
        assert_eq!(
            fs::read_to_string(&entry).unwrap(),
            "[Desktop Entry]\nHidden=true\n"
        );
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod windows_startup_tests {
    use super::windows_autostart_script;
    use std::path::Path;

    #[test]
    fn windows_sign_in_command_starts_the_drive_hidden_and_rejects_quotes() {
        let script = windows_autostart_script(Path::new(
            r"C:\Users\yash\AppData\Local\TeraRelay\terarelay.exe",
        ))
        .unwrap();
        assert!(script.contains("rem TeraRelay-Managed-Autostart"));
        assert!(script.contains(
            "start \"\" \"C:\\Users\\yash\\AppData\\Local\\TeraRelay\\terarelay.exe\" --background"
        ));
        assert!(windows_autostart_script(Path::new(r#"C:\bad"path\terarelay.exe"#)).is_err());
    }
}
