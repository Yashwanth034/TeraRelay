use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::PathBuf;
use tauri::Manager;

const SERVICE_NAME: &str = "io.terarelay.desktop.telegram";
#[cfg(target_os = "linux")]
const QA_KERNEL_SERVICE_NAME: &str = "io.terarelay.desktop.telegram.qa-kernel";
const LEGACY_CONFIG_NAME: &str = "config.json";

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct StoredTelegramApiCredentials {
    pub api_id: i32,
    pub api_hash: String,
}

impl std::fmt::Debug for StoredTelegramApiCredentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StoredTelegramApiCredentials")
            .field("api_id", &self.api_id)
            .field("api_hash", &"[REDACTED]")
            .finish()
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct SecureCredentialStatus {
    pub available: bool,
    pub has_credentials: bool,
    pub built_in: bool,
    pub migrated: bool,
    pub api_id: Option<i32>,
}

fn parse_configured_api_credentials(
    api_id: Option<&str>,
    api_hash: Option<&str>,
) -> Option<StoredTelegramApiCredentials> {
    let api_id = api_id?
        .trim()
        .parse::<i32>()
        .ok()
        .filter(|value| *value > 0)?;
    let api_hash = api_hash?.trim();
    if api_hash.len() != 32 || !api_hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }

    Some(StoredTelegramApiCredentials {
        api_id,
        api_hash: api_hash.to_ascii_lowercase(),
    })
}

fn bundled_api_credentials() -> Option<StoredTelegramApiCredentials> {
    parse_configured_api_credentials(
        option_env!("TERARELAY_TELEGRAM_API_ID"),
        option_env!("TERARELAY_TELEGRAM_API_HASH"),
    )
}

fn select_api_credentials(
    bundled: Option<StoredTelegramApiCredentials>,
    secure: Option<StoredTelegramApiCredentials>,
    legacy: Option<StoredTelegramApiCredentials>,
) -> Option<StoredTelegramApiCredentials> {
    bundled.or(secure).or(legacy)
}

fn app_data_dir(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    app.path()
        .app_data_dir()
        .map_err(|e| format!("Failed to resolve TeraRelay app data: {e}"))
}

fn legacy_config_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    Ok(app_data_dir(app)?.join(LEGACY_CONFIG_NAME))
}

fn parse_legacy_api_id(value: &serde_json::Value) -> Option<i32> {
    value
        .get("api_id")
        .and_then(|value| {
            value
                .as_str()
                .and_then(|value| value.parse::<i32>().ok())
                .or_else(|| value.as_i64().and_then(|value| i32::try_from(value).ok()))
        })
        .filter(|api_id| *api_id > 0)
}

fn parse_legacy_credentials(
    app: &tauri::AppHandle,
) -> Result<Option<StoredTelegramApiCredentials>, String> {
    let path = legacy_config_path(app)?;
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("Failed to read TeraRelay settings: {error}")),
    };
    let value: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("Invalid TeraRelay settings file: {e}"))?;
    let api_id = parse_legacy_api_id(&value);
    let api_hash = value
        .get("api_hash")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty());

    match (api_id, api_hash) {
        (Some(api_id), Some(api_hash)) => Ok(Some(StoredTelegramApiCredentials {
            api_id,
            api_hash: api_hash.to_string(),
        })),
        _ => Ok(None),
    }
}

fn remove_legacy_api_hash(app: &tauri::AppHandle) -> Result<(), String> {
    let path = legacy_config_path(app)?;
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("Failed to read TeraRelay settings: {error}")),
    };
    let mut value: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("Invalid TeraRelay settings file: {e}"))?;
    let Some(object) = value.as_object_mut() else {
        return Err("Invalid TeraRelay settings format".to_string());
    };
    if object.remove("api_hash").is_none() {
        return Ok(());
    }

    let serialized = serde_json::to_vec_pretty(&value)
        .map_err(|e| format!("Failed to serialize TeraRelay settings: {e}"))?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serialized).map_err(|e| format!("Failed to stage TeraRelay settings: {e}"))?;
    fs::rename(&tmp, &path).map_err(|e| format!("Failed to secure TeraRelay settings: {e}"))?;
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
fn profile_key(app: &tauri::AppHandle) -> Result<String, String> {
    let app_data = app_data_dir(app)?;
    let digest = Sha256::digest(app_data.to_string_lossy().as_bytes());
    let suffix = digest[..12]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    Ok(format!("telegram-api-{suffix}"))
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
fn keyring_entry(app: &tauri::AppHandle) -> Result<keyring::Entry, String> {
    keyring::Entry::new(SERVICE_NAME, &profile_key(app)?)
        .map_err(|e| format!("OS credential storage is unavailable: {e}"))
}

#[cfg(target_os = "linux")]
fn qa_kernel_keyring_entry(app: &tauri::AppHandle) -> Result<keyring::Entry, String> {
    let user = format!("{}-qa-kernel", profile_key(app)?);
    let credential =
        keyring::keyutils::KeyutilsCredential::new_with_target(None, QA_KERNEL_SERVICE_NAME, &user)
            .map_err(|e| format!("Linux kernel credential storage is unavailable: {e}"))?;
    Ok(keyring::Entry::new_with_credential(Box::new(credential)))
}

#[cfg(target_os = "linux")]
pub fn save_qa_kernel_api_credentials(
    app: &tauri::AppHandle,
    api_id: i32,
    api_hash: &str,
) -> Result<(), String> {
    if api_id <= 0 || api_hash.trim().is_empty() {
        return Err("Telegram API credentials are incomplete.".to_string());
    }
    let credentials = StoredTelegramApiCredentials {
        api_id,
        api_hash: api_hash.trim().to_string(),
    };
    let encoded = serde_json::to_string(&credentials)
        .map_err(|e| format!("Failed to encode Telegram API credentials: {e}"))?;
    let entry = qa_kernel_keyring_entry(app)?;
    entry
        .set_password(&encoded)
        .map_err(|e| format!("Could not save QA credentials in the Linux kernel keyring: {e}"))?;
    let verified = entry
        .get_password()
        .map_err(|e| format!("Could not verify QA credentials in the Linux kernel keyring: {e}"))?;
    let verified: StoredTelegramApiCredentials = serde_json::from_str(&verified)
        .map_err(|e| format!("Saved QA Telegram API credentials are invalid: {e}"))?;
    if verified != credentials {
        return Err("QA kernel credential verification failed after save.".to_string());
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn save_qa_kernel_api_credentials(
    _app: &tauri::AppHandle,
    _api_id: i32,
    _api_hash: &str,
) -> Result<(), String> {
    Err("QA kernel credential storage is available only on Linux.".to_string())
}

#[cfg(target_os = "linux")]
pub fn load_qa_kernel_api_credentials(
    app: &tauri::AppHandle,
) -> Result<Option<StoredTelegramApiCredentials>, String> {
    let entry = qa_kernel_keyring_entry(app)?;
    match entry.get_password() {
        Ok(raw) => serde_json::from_str::<StoredTelegramApiCredentials>(&raw)
            .map(Some)
            .map_err(|e| format!("Saved QA Telegram API credentials are invalid: {e}")),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(error) => Err(format!(
            "Could not read QA credentials from the Linux kernel keyring: {error}"
        )),
    }
}

#[cfg(not(target_os = "linux"))]
pub fn load_qa_kernel_api_credentials(
    _app: &tauri::AppHandle,
) -> Result<Option<StoredTelegramApiCredentials>, String> {
    Ok(None)
}

#[cfg(target_os = "linux")]
pub fn delete_qa_kernel_api_credentials(app: &tauri::AppHandle) -> Result<(), String> {
    let entry = qa_kernel_keyring_entry(app)?;
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(error) => Err(format!("Could not clear QA kernel credentials: {error}")),
    }
}

#[cfg(not(target_os = "linux"))]
pub fn delete_qa_kernel_api_credentials(_app: &tauri::AppHandle) -> Result<(), String> {
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
pub fn secure_store_available(app: &tauri::AppHandle) -> bool {
    let Ok(entry) = keyring_entry(app) else {
        return false;
    };
    match entry.get_password() {
        Ok(_) | Err(keyring::Error::NoEntry) => true,
        Err(error) => {
            log::warn!("OS credential storage probe unavailable: {error}");
            false
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
pub fn secure_store_available(_app: &tauri::AppHandle) -> bool {
    false
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
fn read_secure(app: &tauri::AppHandle) -> Result<Option<StoredTelegramApiCredentials>, String> {
    let entry = keyring_entry(app)?;
    match entry.get_password() {
        Ok(raw) => serde_json::from_str::<StoredTelegramApiCredentials>(&raw)
            .map(Some)
            .map_err(|e| format!("Saved Telegram API credentials are invalid: {e}")),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(error) => Err(format!("Could not read OS credential storage: {error}")),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
fn read_secure(_app: &tauri::AppHandle) -> Result<Option<StoredTelegramApiCredentials>, String> {
    Ok(None)
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
pub fn save_api_credentials(
    app: &tauri::AppHandle,
    api_id: i32,
    api_hash: &str,
) -> Result<(), String> {
    if api_id <= 0 || api_hash.trim().is_empty() {
        return Err("Telegram API credentials are incomplete.".to_string());
    }
    let credentials = StoredTelegramApiCredentials {
        api_id,
        api_hash: api_hash.trim().to_string(),
    };
    let encoded = serde_json::to_string(&credentials)
        .map_err(|e| format!("Failed to encode Telegram API credentials: {e}"))?;
    let entry = keyring_entry(app)?;
    entry
        .set_password(&encoded)
        .map_err(|e| format!("Could not save Telegram API credentials securely: {e}"))?;

    let verified = read_secure(app)?
        .ok_or_else(|| "Secure credential verification failed after save.".to_string())?;
    if verified != credentials {
        return Err("Secure credential verification failed after save.".to_string());
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
pub fn save_api_credentials(
    _app: &tauri::AppHandle,
    _api_id: i32,
    _api_hash: &str,
) -> Result<(), String> {
    Err("OS credential storage is unavailable on this platform.".to_string())
}

pub fn load_api_credentials(
    app: &tauri::AppHandle,
) -> Result<StoredTelegramApiCredentials, String> {
    if let Some(credentials) = bundled_api_credentials() {
        return Ok(credentials);
    }

    let secure = match read_secure(app) {
        Ok(credentials) => credentials,
        Err(error) => {
            log::warn!("Secure Telegram API credential lookup failed: {error}");
            None
        }
    };
    let legacy = parse_legacy_credentials(app)?;

    select_api_credentials(None, secure, legacy).ok_or_else(|| {
        "TeraRelay application credentials are not configured in this build.".to_string()
    })
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
pub fn delete_api_credentials(app: &tauri::AppHandle) -> Result<(), String> {
    let entry = keyring_entry(app)?;
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(error) => Err(format!(
            "Could not clear saved Telegram API credentials: {error}"
        )),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
pub fn delete_api_credentials(_app: &tauri::AppHandle) -> Result<(), String> {
    Ok(())
}

#[tauri::command]
pub fn cmd_migrate_legacy_api_credentials(
    app_handle: tauri::AppHandle,
) -> Result<SecureCredentialStatus, String> {
    if let Some(credentials) = bundled_api_credentials() {
        if matches!(parse_legacy_credentials(&app_handle), Ok(Some(_))) {
            remove_legacy_api_hash(&app_handle)?;
        }
        return Ok(SecureCredentialStatus {
            available: secure_store_available(&app_handle),
            has_credentials: true,
            built_in: true,
            migrated: false,
            api_id: Some(credentials.api_id),
        });
    }

    let secure_existing = read_secure(&app_handle).ok().flatten();
    if let Some(credentials) = secure_existing {
        if parse_legacy_credentials(&app_handle)?.is_some() {
            remove_legacy_api_hash(&app_handle)?;
        }
        return Ok(SecureCredentialStatus {
            available: secure_store_available(&app_handle),
            has_credentials: true,
            built_in: false,
            migrated: false,
            api_id: Some(credentials.api_id),
        });
    }

    let Some(legacy) = parse_legacy_credentials(&app_handle)? else {
        let bundled = bundled_api_credentials();
        return Ok(SecureCredentialStatus {
            available: secure_store_available(&app_handle),
            has_credentials: bundled.is_some(),
            built_in: bundled.is_some(),
            migrated: false,
            api_id: bundled.map(|credentials| credentials.api_id),
        });
    };

    if !secure_store_available(&app_handle) {
        return Ok(SecureCredentialStatus {
            available: false,
            has_credentials: true,
            built_in: false,
            migrated: false,
            api_id: Some(legacy.api_id),
        });
    }

    save_api_credentials(&app_handle, legacy.api_id, &legacy.api_hash)?;
    let verified = read_secure(&app_handle)?
        .ok_or_else(|| "Secure credential migration could not be verified.".to_string())?;
    if verified != legacy {
        return Err("Secure credential migration could not be verified.".to_string());
    }
    remove_legacy_api_hash(&app_handle)?;

    Ok(SecureCredentialStatus {
        available: true,
        has_credentials: true,
        built_in: false,
        migrated: true,
        api_id: Some(legacy.api_id),
    })
}

#[tauri::command]
pub fn cmd_secure_credential_status(
    app_handle: tauri::AppHandle,
) -> Result<SecureCredentialStatus, String> {
    if let Some(credentials) = bundled_api_credentials() {
        return Ok(SecureCredentialStatus {
            available: secure_store_available(&app_handle),
            has_credentials: true,
            built_in: true,
            migrated: false,
            api_id: Some(credentials.api_id),
        });
    }

    let secure = read_secure(&app_handle).ok().flatten();
    let legacy = parse_legacy_credentials(&app_handle)?;
    let bundled = if secure.is_none() && legacy.is_none() {
        bundled_api_credentials()
    } else {
        None
    };
    let api_id = secure
        .as_ref()
        .map(|credentials| credentials.api_id)
        .or_else(|| legacy.as_ref().map(|credentials| credentials.api_id))
        .or_else(|| bundled.as_ref().map(|credentials| credentials.api_id));

    Ok(SecureCredentialStatus {
        available: secure_store_available(&app_handle),
        has_credentials: secure.is_some() || legacy.is_some() || bundled.is_some(),
        built_in: bundled.is_some(),
        migrated: false,
        api_id,
    })
}

#[tauri::command]
pub fn cmd_delete_saved_api_credentials(app_handle: tauri::AppHandle) -> Result<(), String> {
    delete_api_credentials(&app_handle)
}

#[cfg(test)]
mod tests {
    use super::{
        parse_configured_api_credentials, parse_legacy_api_id, select_api_credentials,
        StoredTelegramApiCredentials,
    };
    use serde_json::json;

    #[test]
    fn bundled_credential_configuration_requires_valid_complete_pair() {
        let credentials = parse_configured_api_credentials(
            Some("123456"),
            Some("0123456789abcdef0123456789ABCDEF"),
        )
        .expect("valid application credentials are accepted");
        assert_eq!(
            credentials,
            StoredTelegramApiCredentials {
                api_id: 123456,
                api_hash: "0123456789abcdef0123456789abcdef".to_string(),
            }
        );

        for (api_id, api_hash) in [
            (None, Some("0123456789abcdef0123456789abcdef")),
            (Some("0"), Some("0123456789abcdef0123456789abcdef")),
            (Some("-2"), Some("0123456789abcdef0123456789abcdef")),
            (Some("not-an-id"), Some("0123456789abcdef0123456789abcdef")),
            (Some("123456"), None),
            (Some("123456"), Some("too-short")),
            (Some("123456"), Some("0123456789abcdef0123456789abcdeg")),
        ] {
            assert!(
                parse_configured_api_credentials(api_id, api_hash).is_none(),
                "invalid pair must be rejected"
            );
        }
    }

    #[test]
    fn credential_debug_output_never_discloses_api_hash() {
        let credentials = StoredTelegramApiCredentials {
            api_id: 123456,
            api_hash: "secret-hash-value".to_string(),
        };
        let output = format!("{credentials:?}");
        assert!(output.contains("123456"));
        assert!(output.contains("[REDACTED]"));
        assert!(!output.contains("secret-hash-value"));
    }

    #[test]
    fn bundled_credentials_are_read_only_from_native_build_environment() {
        assert_eq!(
            super::bundled_api_credentials(),
            parse_configured_api_credentials(
                option_env!("TERARELAY_TELEGRAM_API_ID"),
                option_env!("TERARELAY_TELEGRAM_API_HASH"),
            )
        );
    }

    #[test]
    fn bundled_credentials_take_precedence_over_existing_user_credentials() {
        let bundled = StoredTelegramApiCredentials {
            api_id: 100,
            api_hash: "b".repeat(32),
        };
        let secure = StoredTelegramApiCredentials {
            api_id: 200,
            api_hash: "c".repeat(32),
        };
        let legacy = StoredTelegramApiCredentials {
            api_id: 300,
            api_hash: "d".repeat(32),
        };

        assert_eq!(
            select_api_credentials(
                Some(bundled.clone()),
                Some(secure.clone()),
                Some(legacy.clone()),
            ),
            Some(bundled)
        );
        assert_eq!(
            select_api_credentials(None, Some(secure.clone()), Some(legacy.clone())),
            Some(secure)
        );
        assert_eq!(
            select_api_credentials(None, None, Some(legacy.clone())),
            Some(legacy)
        );
    }

    #[test]
    fn parses_positive_legacy_api_ids_from_strings_and_numbers() {
        assert_eq!(
            parse_legacy_api_id(&json!({ "api_id": "12345" })),
            Some(12345)
        );
        assert_eq!(
            parse_legacy_api_id(&json!({ "api_id": 12345 })),
            Some(12345)
        );
        assert_eq!(
            parse_legacy_api_id(&json!({ "api_id": i32::MAX })),
            Some(i32::MAX)
        );
    }

    #[test]
    fn rejects_nonpositive_and_out_of_range_legacy_api_ids() {
        for value in [
            json!({ "api_id": 0 }),
            json!({ "api_id": -1 }),
            json!({ "api_id": i64::from(i32::MAX) + 1 }),
            json!({ "api_id": i64::from(i32::MIN) - 1 }),
            json!({ "api_id": "2147483648" }),
            json!({ "api_id": "not-a-number" }),
            json!({ "api_id": u64::MAX }),
        ] {
            assert_eq!(
                parse_legacy_api_id(&value),
                None,
                "unexpected API ID: {value}"
            );
        }
    }
}
