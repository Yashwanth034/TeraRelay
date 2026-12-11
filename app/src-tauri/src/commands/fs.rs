use crate::bandwidth::BandwidthManager;
use crate::commands::utils::{map_error, resolve_peer, transfer_retry_delay};
use crate::db::DbConnection;
use crate::models::{FileMetadata, FolderMetadata};
use crate::vpn_optimizer::NetworkConfig;
use crate::TelegramState;
use grammers_client::types::{Media, Peer};
use grammers_client::InputMessage;
use grammers_mtproto::{mtp, transport};
use grammers_mtsender::{connect_with_auth, ConnectionParams, Sender, ServerAddr};
use grammers_session::Session;
use grammers_tl_types as tl;
use serde::Serialize;
use sqlite;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use tauri::{AppHandle, Emitter, State};
use tokio::sync::watch;

// One watch channel per transfer id; flipping it to true cancels every
// concurrently running part of that transfer.
static UPLOAD_CANCELLATIONS: OnceLock<Mutex<HashMap<String, watch::Sender<bool>>>> =
    OnceLock::new();

// Prevent rapid channel switching from launching multiple full refreshes for
// the same cached listing. The cache itself is durable in the local SQLite DB.
static CHANNEL_LISTING_REFRESHES: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
static CHANNEL_LISTING_REFRESH_AGAIN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
static CHANNEL_LISTING_ACCOUNT_ID: OnceLock<Mutex<Option<i64>>> = OnceLock::new();
static CHANNEL_PREFETCH_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

fn channel_listing_refreshes() -> &'static Mutex<HashSet<String>> {
    CHANNEL_LISTING_REFRESHES.get_or_init(|| Mutex::new(HashSet::new()))
}

fn channel_listing_refresh_again() -> &'static Mutex<HashSet<String>> {
    CHANNEL_LISTING_REFRESH_AGAIN.get_or_init(|| Mutex::new(HashSet::new()))
}

fn channel_listing_account_id_cache() -> &'static Mutex<Option<i64>> {
    CHANNEL_LISTING_ACCOUNT_ID.get_or_init(|| Mutex::new(None))
}

pub fn clear_channel_listing_account_id() {
    if let Ok(mut account_id) = channel_listing_account_id_cache().lock() {
        *account_id = None;
    }
    if let Ok(mut listings) = channel_listing_memory().lock() {
        listings.clear();
    }
}

async fn get_channel_listing_account_id(client: &grammers_client::Client) -> Result<i64, String> {
    if let Ok(account_id) = channel_listing_account_id_cache().lock() {
        if let Some(account_id) = *account_id {
            return Ok(account_id);
        }
    }

    let account_id = client
        .get_me()
        .await
        .map_err(|error| error.to_string())?
        .raw
        .id();
    if let Ok(mut cached) = channel_listing_account_id_cache().lock() {
        *cached = Some(account_id);
    }
    Ok(account_id)
}

fn get_upload_cancellations() -> &'static Mutex<HashMap<String, watch::Sender<bool>>> {
    UPLOAD_CANCELLATIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

// Filename formats alone do not establish cleanup ownership.
static OWNED_TEMP_OUTPUTS: OnceLock<Mutex<std::collections::HashSet<std::path::PathBuf>>> =
    OnceLock::new();
const MAX_OWNED_TEMP_OUTPUTS: usize = 8192;

fn owned_temp_outputs() -> &'static Mutex<std::collections::HashSet<std::path::PathBuf>> {
    OWNED_TEMP_OUTPUTS.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

fn url_decode(s: &str) -> String {
    let mut result = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(byte) = u8::from_str_radix(hex, 16) {
                    result.push(byte);
                    i += 3;
                    continue;
                }
            }
        }
        result.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&result).into_owned()
}

pub fn clean_file_uri(raw_path: &str) -> String {
    let decoded = url_decode(raw_path);
    decoded
        .strip_prefix("file://")
        .unwrap_or(&decoded)
        .to_string()
}

pub fn clean_android_path(raw_path: &str) -> String {
    // Android URI permissions are granted to the exact Uri returned by the
    // file picker. Decoding `%3A`/`%2F` inside a content URI changes the
    // document id, so ContentResolver no longer sees the grant and rejects
    // openInputStream(). Keep picker content URIs byte-for-byte intact.
    if raw_path.starts_with("content://") {
        log::info!("Preserving Android content URI: {}", raw_path);
        return raw_path.to_string();
    }
    let decoded = url_decode(raw_path);
    log::info!("URL Decoded path: {}", decoded);
    let mut cleaned = decoded;
    if cleaned.starts_with("raw%3/") {
        cleaned = cleaned.replace("raw%3/", "/");
    }
    if cleaned.starts_with("raw://") {
        cleaned = cleaned.replace("raw://", "/");
    } else if cleaned.starts_with("file://") {
        cleaned = cleaned.replace("file://", "");
    } else if cleaned.starts_with("raw:") {
        cleaned = cleaned.replace("raw:", "");
    }
    if !cleaned.starts_with("content://") {
        cleaned = cleaned.replace("//", "/");
    }
    log::info!("Cleaned absolute path: {}", cleaned);
    cleaned
}

#[cfg(target_os = "android")]
fn clear_pending_jni_exception(env: &mut jni::JNIEnv) {
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }
}

#[cfg(target_os = "android")]
fn android_cache_dir(env: &mut jni::JNIEnv, ctx: &jni::objects::JObject) -> Result<String, String> {
    let cache_dir_file = env
        .call_method(ctx, "getCacheDir", "()Ljava/io/File;", &[])
        .map_err(|e| format!("Failed to getCacheDir: {e}"))?
        .l()
        .map_err(|e| format!("Cache dir is not an object: {e}"))?;
    let cache_path_jstr = env
        .call_method(
            &cache_dir_file,
            "getAbsolutePath",
            "()Ljava/lang/String;",
            &[],
        )
        .map_err(|e| format!("Failed to get absolute path of cache: {e}"))?
        .l()
        .map_err(|e| format!("Cache path is not String: {e}"))?;
    let cache_path_jstring: jni::objects::JString = cache_path_jstr.into();
    env.get_string(&cache_path_jstring)
        .map(String::from)
        .map_err(|e| format!("Failed to convert cache path to Rust: {e}"))
}

#[cfg(target_os = "android")]
fn find_stable_upload_cache(cache_dir: &str, transfer_id: &str) -> Option<String> {
    let directory = crate::commands::transfer_cleanup::android_upload_cache_dir(
        std::path::Path::new(cache_dir),
        transfer_id,
    )?;
    for entry in std::fs::read_dir(directory).ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name();
        if name.to_string_lossy().ends_with(".copying") {
            continue;
        }
        let metadata = entry.metadata().ok()?;
        if metadata.is_file() && metadata.len() > 0 {
            return Some(entry.path().to_string_lossy().into_owned());
        }
    }
    None
}

#[cfg(target_os = "android")]
pub fn copy_to_android_cache(raw_path: &str, transfer_id: Option<&str>) -> Result<String, String> {
    log::info!("JNI copy_to_android_cache started for path: {}", raw_path);
    let ctx_obj = ndk_context::android_context();
    let vm = unsafe { jni::JavaVM::from_raw(ctx_obj.vm().cast()) }
        .map_err(|e| format!("Failed to get JavaVM: {}", e))?;
    let mut env = vm
        .attach_current_thread()
        .map_err(|e| format!("Failed to attach thread: {}", e))?;

    let result = (|| -> Result<String, String> {
        let ctx = unsafe { jni::objects::JObject::from_raw(ctx_obj.context().cast()) };

        // A paused upload already owns a complete private copy. Reuse it
        // before touching the picker URI, whose temporary read grant may not
        // survive an app restart.
        if let Some(transfer_id) = transfer_id.filter(|id| !id.trim().is_empty()) {
            if let Ok(cache_path) = android_cache_dir(&mut env, &ctx) {
                if let Some(cached) = find_stable_upload_cache(&cache_path, transfer_id) {
                    log::info!("JNI reusing stable upload cache: {}", cached);
                    return Ok(cached);
                }
            }
        }

        // 1. URL Decode & Clean Path in Rust
        let cleaned = clean_android_path(raw_path);
        log::info!("JNI Cleaned path: {}", cleaned);

        // 2. Parse the selected URI directly through Android's ContentResolver.
        // No custom MainActivity methods are required; this keeps fresh Tauri
        // Android projects reproducible and avoids generated Kotlin patches.

        // 3. Parse URI
        let uri_class = env
            .find_class("android/net/Uri")
            .map_err(|e| format!("Failed to find android/net/Uri: {}", e))?;
        let j_cleaned = env
            .new_string(&cleaned)
            .map_err(|e| format!("Failed to create Java string: {}", e))?;
        let uri_val = env
            .call_static_method(
                &uri_class,
                "parse",
                "(Ljava/lang/String;)Landroid/net/Uri;",
                &[jni::objects::JValue::from(&j_cleaned)],
            )
            .map_err(|e| format!("Failed to parse URI: {}", e))?;

        let uri = uri_val
            .l()
            .map_err(|e| format!("URI result is not an object: {}", e))?;

        if uri.is_null() {
            return Err("Parsed URI is null".to_string());
        }

        // 4. Get ContentResolver
        let content_resolver = env
            .call_method(
                &ctx,
                "getContentResolver",
                "()Landroid/content/ContentResolver;",
                &[],
            )
            .map_err(|e| format!("Failed to get ContentResolver: {}", e))?
            .l()
            .map_err(|e| format!("ContentResolver is not an object: {}", e))?;

        // 5. Take Persistable URI Permission (best-effort, won't throw if it fails)
        if cleaned.starts_with("content://") {
            let intent_class = env
                .find_class("android/content/Intent")
                .map_err(|e| format!("Failed to find android/content/Intent: {}", e))?;
            if let Ok(flag_val) =
                env.get_static_field(&intent_class, "FLAG_GRANT_READ_URI_PERMISSION", "I")
            {
                if let Ok(flag_grant_read) = flag_val.i() {
                    let res = env.call_method(
                        &content_resolver,
                        "takePersistableUriPermission",
                        "(Landroid/net/Uri;I)V",
                        &[
                            jni::objects::JValue::from(&uri),
                            jni::objects::JValue::from(flag_grant_read),
                        ],
                    );
                    // ACTION_GET_CONTENT grants are temporary and not persistable,
                    // so this best-effort call normally throws. Clear it before
                    // using the still-valid temporary grant.
                    if res.is_err() || env.exception_check().unwrap_or(false) {
                        log::warn!("JNI: takePersistableUriPermission unavailable; using temporary picker grant.");
                        clear_pending_jni_exception(&mut env);
                    }
                }
            }
        }

        // 6. Open Input Stream
        let input_stream = env
            .call_method(
                &content_resolver,
                "openInputStream",
                "(Landroid/net/Uri;)Ljava/io/InputStream;",
                &[jni::objects::JValue::from(&uri)],
            )
            .map_err(|e| format!("Failed to openInputStream: {}", e))?
            .l()
            .map_err(|e| format!("InputStream is not an object: {}", e))?;

        if input_stream.is_null() {
            return Err("InputStream is null".to_string());
        }

        // 7. Get Cache Dir
        let cache_dir_file = env
            .call_method(&ctx, "getCacheDir", "()Ljava/io/File;", &[])
            .map_err(|e| format!("Failed to getCacheDir: {}", e))?
            .l()
            .map_err(|e| format!("Cache dir is not an object: {}", e))?;

        let cache_path_jstr = env
            .call_method(
                &cache_dir_file,
                "getAbsolutePath",
                "()Ljava/lang/String;",
                &[],
            )
            .map_err(|e| format!("Failed to get absolute path of cache: {}", e))?
            .l()
            .map_err(|e| format!("Cache path is not String: {}", e))?;

        let cache_path_jstring: jni::objects::JString = cache_path_jstr.into();
        let cache_path: String = env
            .get_string(&cache_path_jstring)
            .map_err(|e| format!("Failed to convert cache path to Rust: {}", e))?
            .into();

        // 8. Get display name or file name
        let mut file_name = "temp_upload".to_string();
        let mut source_size: Option<u64> = None;
        if cleaned.starts_with("content://") {
            let cursor_val = env.call_method(
            &content_resolver,
            "query",
            "(Landroid/net/Uri;[Ljava/lang/String;Ljava/lang/String;[Ljava/lang/String;Ljava/lang/String;)Landroid/database/Cursor;",
            &[
                jni::objects::JValue::from(&uri),
                jni::objects::JValue::from(&jni::objects::JObject::null()),
                jni::objects::JValue::from(&jni::objects::JObject::null()),
                jni::objects::JValue::from(&jni::objects::JObject::null()),
                jni::objects::JValue::from(&jni::objects::JObject::null()),
            ],
        );

            if let Ok(c_res) = cursor_val {
                if let Ok(cursor_obj) = c_res.l() {
                    if !cursor_obj.is_null() {
                        let j_display_name = env
                            .new_string("_display_name")
                            .map_err(|e| format!("Failed to create display name string: {}", e))?;

                        let col_index = env
                            .call_method(
                                &cursor_obj,
                                "getColumnIndex",
                                "(Ljava/lang/String;)I",
                                &[jni::objects::JValue::from(&j_display_name)],
                            )
                            .ok()
                            .and_then(|r| r.i().ok())
                            .unwrap_or(-1);

                        let has_first = env
                            .call_method(&cursor_obj, "moveToFirst", "()Z", &[])
                            .ok()
                            .and_then(|r| r.z().ok())
                            .unwrap_or(false);

                        if has_first {
                            if col_index != -1 {
                                if let Ok(name_val) = env.call_method(
                                    &cursor_obj,
                                    "getString",
                                    "(I)Ljava/lang/String;",
                                    &[jni::objects::JValue::from(col_index)],
                                ) {
                                    if let Ok(name_jstr_obj) = name_val.l() {
                                        if !name_jstr_obj.is_null() {
                                            let name_jstring: jni::objects::JString =
                                                name_jstr_obj.into();
                                            if let Ok(name_rust) =
                                                env.get_string(&name_jstring).map(String::from)
                                            {
                                                file_name = name_rust;
                                            }
                                        }
                                    }
                                }
                            }

                            if let Ok(j_size) = env.new_string("_size") {
                                let size_index = env
                                    .call_method(
                                        &cursor_obj,
                                        "getColumnIndex",
                                        "(Ljava/lang/String;)I",
                                        &[jni::objects::JValue::from(&j_size)],
                                    )
                                    .ok()
                                    .and_then(|result| result.i().ok())
                                    .unwrap_or(-1);
                                if size_index != -1 {
                                    if let Ok(value) = env.call_method(
                                        &cursor_obj,
                                        "getLong",
                                        "(I)J",
                                        &[jni::objects::JValue::from(size_index)],
                                    ) {
                                        if let Ok(size) = value.j() {
                                            if size > 0 {
                                                source_size = Some(size as u64);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        let _ = env.call_method(&cursor_obj, "close", "()V", &[]);
                    }
                }
            }
        } else {
            if let Some(name) = std::path::Path::new(&cleaned).file_name() {
                file_name = name.to_string_lossy().to_string();
            }
        }

        // 9. Create a stable cache file destination. Reusing the same path
        // keeps the upload checkpoint key and source identity unchanged
        // across pause/resume, so already-uploaded Telegram parts are reused.
        let stable_path = transfer_id
            .filter(|id| !id.trim().is_empty())
            .and_then(|id| {
                crate::commands::transfer_cleanup::android_upload_cache_path(
                    std::path::Path::new(&cache_path),
                    id,
                    &file_name,
                )
            });
        let dest_path = stable_path.clone().unwrap_or_else(|| {
            let cache_file_name = format!(
                "upload_{}_{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis(),
                file_name
            );
            std::path::Path::new(&cache_path).join(cache_file_name)
        });
        let dest_path_str = dest_path.to_string_lossy().to_string();

        if stable_path.is_some() {
            if let Some(parent) = dest_path.parent() {
                std::fs::create_dir_all(parent).map_err(|error| {
                    format!("Failed to create stable upload cache directory: {error}")
                })?;
            }
            if let Ok(metadata) = std::fs::metadata(&dest_path) {
                let expected_size = source_size.unwrap_or(metadata.len());
                if metadata.len() > 0 && metadata.len() == expected_size {
                    let _ = env.call_method(&input_stream, "close", "()V", &[]);
                    log::info!("JNI reusing stable upload cache: {}", dest_path_str);
                    return Ok(dest_path_str);
                }
            }
            let _ = std::fs::remove_file(&dest_path);
        }
        let write_path_str = if stable_path.is_some() {
            format!("{dest_path_str}.copying")
        } else {
            dest_path_str.clone()
        };

        // 10. Read InputStream bytes and write to local file in Rust (with retry).
        //    Uses a helper to avoid duplicating the read loop between first attempt and retry.

        // Helper: read all bytes from an InputStream JObject and write them to dest_path.
        // Returns Ok(total_bytes_read) on success, or Err(message) on failure.
        // Closes the stream when done (both on success and on read failure).
        let read_stream_to_file = |env: &mut jni::JNIEnv,
                                   stream: &jni::objects::JObject,
                                   dest_path: &str|
         -> Result<u64, String> {
            let mut out_file = std::fs::File::create(dest_path)
                .map_err(|e| format!("Failed to create destination cache file: {}", e))?;

            const BUFFER_SIZE: i32 = 65536;
            let byte_array = env
                .new_byte_array(BUFFER_SIZE)
                .map_err(|e| format!("Failed to create Java byte array: {}", e))?;

            let mut total_read: u64 = 0;
            loop {
                let bytes_read = match env.call_method(
                    stream,
                    "read",
                    "([B)I",
                    &[jni::objects::JValue::from(&byte_array)],
                ) {
                    Ok(val) => match val.i() {
                        Ok(n) => n,
                        Err(e) => return Err(format!("read result error: {}", e)),
                    },
                    Err(e) => {
                        let _ = env.exception_clear();
                        return Err(format!("Failed to read from InputStream: {}", e));
                    }
                };

                if bytes_read <= 0 {
                    break;
                }

                let java_bytes = env
                    .convert_byte_array(&byte_array)
                    .map_err(|e| format!("Failed to convert Java byte array: {}", e))?;

                use std::io::Write;
                out_file
                    .write_all(&java_bytes[..bytes_read as usize])
                    .map_err(|e| format!("Failed to write bytes to cache file: {}", e))?;
                total_read += bytes_read as u64;
            }

            let _ = env.call_method(stream, "close", "()V", &[]);

            // Validate the written file is non-empty
            match std::fs::metadata(dest_path) {
                Ok(meta) if meta.len() > 0 => Ok(total_read),
                Ok(meta) => Err(format!(
                    "File written is {} bytes (read {} bytes from stream)",
                    meta.len(),
                    total_read
                )),
                Err(e) => Err(format!("Result file missing: {}", e)),
            }
        };

        // First attempt: use the already-opened input_stream
        match read_stream_to_file(&mut env, &input_stream, &write_path_str) {
            Ok(total_read) => {
                log::info!(
                    "JNI InputStream first attempt succeeded: {} ({} bytes)",
                    dest_path_str,
                    total_read
                );
                if stable_path.is_some() {
                    std::fs::rename(&write_path_str, &dest_path)
                        .map_err(|error| format!("Failed to publish upload cache copy: {error}"))?;
                }
                return Ok(dest_path_str);
            }
            Err(err) => {
                let _ = std::fs::remove_file(&write_path_str);
                log::warn!("JNI InputStream first attempt failed: {}. Retrying...", err);
            }
        }

        // Retry: re-open the InputStream and try again
        log::info!("JNI InputStream retry attempt for: {}", dest_path_str);
        let retry_result = env.call_method(
            &content_resolver,
            "openInputStream",
            "(Landroid/net/Uri;)Ljava/io/InputStream;",
            &[jni::objects::JValue::from(&uri)],
        );
        let retry_stream = match retry_result {
            Ok(val) => match val.l() {
                Ok(obj) if !obj.is_null() => obj,
                _ => return Err("Retry: Failed to open InputStream".to_string()),
            },
            Err(e) => {
                let _ = env.exception_clear();
                return Err(format!("Retry: Failed to open InputStream: {}", e));
            }
        };

        match read_stream_to_file(&mut env, &retry_stream, &write_path_str) {
            Ok(total_read) => {
                log::info!(
                    "JNI InputStream retry succeeded: {} ({} bytes)",
                    dest_path_str,
                    total_read
                );
                if stable_path.is_some() {
                    std::fs::rename(&write_path_str, &dest_path)
                        .map_err(|error| format!("Failed to publish upload cache copy: {error}"))?;
                }
                Ok(dest_path_str)
            }
            Err(err) => {
                let _ = std::fs::remove_file(&write_path_str);
                Err(format!("InputStream copy failed after retry: {}", err))
            }
        }
    })();

    clear_pending_jni_exception(&mut env);
    result
}

#[cfg(target_os = "android")]
fn copy_file_to_android_uri(source_path: &str, destination_uri: &str) -> Result<(), String> {
    use std::io::Read;

    let ctx_obj = ndk_context::android_context();
    let vm = unsafe { jni::JavaVM::from_raw(ctx_obj.vm().cast()) }
        .map_err(|e| format!("Failed to get JavaVM: {}", e))?;
    let mut env = vm
        .attach_current_thread()
        .map_err(|e| format!("Failed to attach thread: {}", e))?;

    let result = (|| -> Result<(), String> {
        let ctx = unsafe { jni::objects::JObject::from_raw(ctx_obj.context().cast()) };

        let uri_class = env
            .find_class("android/net/Uri")
            .map_err(|e| format!("Failed to find android/net/Uri: {}", e))?;
        let j_uri = env
            .new_string(destination_uri)
            .map_err(|e| format!("Failed to create destination URI string: {}", e))?;
        let uri = env
            .call_static_method(
                &uri_class,
                "parse",
                "(Ljava/lang/String;)Landroid/net/Uri;",
                &[jni::objects::JValue::from(&j_uri)],
            )
            .map_err(|e| format!("Failed to parse destination URI: {}", e))?
            .l()
            .map_err(|e| format!("Destination URI is not an object: {}", e))?;

        let resolver = env
            .call_method(
                &ctx,
                "getContentResolver",
                "()Landroid/content/ContentResolver;",
                &[],
            )
            .map_err(|e| format!("Failed to get ContentResolver: {}", e))?
            .l()
            .map_err(|e| format!("ContentResolver is not an object: {}", e))?;

        let output_stream = match env.call_method(
            &resolver,
            "openOutputStream",
            "(Landroid/net/Uri;)Ljava/io/OutputStream;",
            &[jni::objects::JValue::from(&uri)],
        ) {
            Ok(value) => value
                .l()
                .map_err(|e| format!("OutputStream is not an object: {}", e))?,
            Err(e) => {
                if env.exception_check().unwrap_or(false) {
                    let _ = env.exception_describe();
                    clear_pending_jni_exception(&mut env);
                }
                return Err(format!("Failed to open destination OutputStream: {}", e));
            }
        };

        if output_stream.is_null() {
            return Err("Android save destination returned a null OutputStream".to_string());
        }

        let mut source = std::fs::File::open(source_path)
            .map_err(|e| format!("Failed to open downloaded cache file: {}", e))?;
        let mut buffer = vec![0u8; 256 * 1024];

        let copy_result = (|| -> Result<(), String> {
            loop {
                let read = source
                    .read(&mut buffer)
                    .map_err(|e| format!("Failed to read downloaded cache file: {}", e))?;
                if read == 0 {
                    break;
                }
                let chunk = env
                    .byte_array_from_slice(&buffer[..read])
                    .map_err(|e| format!("Failed to allocate Android output buffer: {}", e))?;
                env.call_method(
                    &output_stream,
                    "write",
                    "([B)V",
                    &[jni::objects::JValue::from(&chunk)],
                )
                .map_err(|e| format!("Failed to write Android save destination: {}", e))?;
            }

            env.call_method(&output_stream, "flush", "()V", &[])
                .map_err(|e| format!("Failed to flush Android save destination: {}", e))?;
            Ok(())
        })();

        let close_result = env.call_method(&output_stream, "close", "()V", &[]);
        if let Err(e) = close_result {
            if copy_result.is_ok() {
                return Err(format!("Failed to close Android save destination: {}", e));
            }
        }

        copy_result
    })();

    clear_pending_jni_exception(&mut env);
    result
}

#[cfg(not(target_os = "android"))]
pub fn copy_to_android_cache(
    _raw_path: &str,
    _transfer_id: Option<&str>,
) -> Result<String, String> {
    Err("Not supported on this platform".to_string())
}

pub async fn create_folder_inner(
    name: &str,
    client: &grammers_client::Client,
    peer_cache: &Arc<tokio::sync::RwLock<HashMap<i64, Peer>>>,
) -> Result<FolderMetadata, String> {
    log::info!("Creating Telegram Channel: {}", name);

    let result = client
        .invoke(&tl::functions::channels::CreateChannel {
            broadcast: true,
            megagroup: false,
            title: format!("{} [TR]", name),
            about: "TeraRelay Storage Folder\n[terarelay-folder]".to_string(),
            geo_point: None,
            address: None,
            for_import: false,
            forum: false,
            ttl_period: None,
        })
        .await
        .map_err(map_error)?;

    let (chat_id, access_hash) = match &result {
        tl::enums::Updates::Updates(u) => {
            let chat = u.chats.first().ok_or("No chat in updates")?;
            match chat {
                tl::enums::Chat::Channel(c) => {
                    let channel_obj = grammers_client::types::Channel { raw: c.clone() };
                    peer_cache
                        .write()
                        .await
                        .insert(c.id, grammers_client::types::Peer::Channel(channel_obj));
                    (c.id, c.access_hash.unwrap_or(0))
                }
                _ => return Err("Created chat is not a channel".to_string()),
            }
        }
        _ => return Err("Unexpected response (not Updates::Updates)".to_string()),
    };

    let _ = client
        .invoke(&tl::functions::messages::SetHistoryTtl {
            peer: tl::enums::InputPeer::Channel(tl::types::InputPeerChannel {
                channel_id: chat_id,
                access_hash,
            }),
            period: 0,
        })
        .await;
    Ok(FolderMetadata {
        id: chat_id,
        name: name.to_string(),
        parent_id: None,
        username: None,
        is_public: false,
        group_id: None,
        display_order: 0,
        role: Some("owner".to_string()),
    })
}

#[tauri::command]
pub async fn cmd_create_folder(
    name: String,
    state: State<'_, TelegramState>,
    db_pool: State<'_, DbConnection>,
) -> Result<FolderMetadata, String> {
    let client_opt = { state.client.lock().await.clone() };

    let mut folder = if client_opt.is_none() {
        let mock_id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        log::info!("[MOCK] Created folder '{}' with ID {}", name, mock_id);
        FolderMetadata {
            id: mock_id,
            name,
            parent_id: None,
            username: None,
            is_public: false,
            group_id: None,
            display_order: 0,
            role: Some("owner".to_string()),
        }
    } else {
        let client = client_opt.ok_or_else(|| "Client not connected".to_string())?;
        create_folder_inner(&name, &client, &state.peer_cache).await?
    };

    // Save to SQLite
    let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;

    // Calculate new display order
    let mut max_stmt = conn
        .prepare("SELECT MAX(display_order) FROM folder_metadata")
        .map_err(|e: sqlite::Error| e.to_string())?;
    let mut display_order = 0;
    if let sqlite::State::Row = max_stmt.next().map_err(|e: sqlite::Error| e.to_string())? {
        display_order = max_stmt
            .read::<Option<i64>, _>(0)
            .ok()
            .flatten()
            .unwrap_or(0)
            + 1;
    }

    let mut insert_stmt = conn
        .prepare("INSERT INTO folder_metadata (channel_id, name, username, is_public, display_order, group_id) VALUES (?, ?, ?, ?, ?, NULL)")
        .map_err(|e: sqlite::Error| e.to_string())?;
    insert_stmt
        .bind((1, folder.id))
        .map_err(|e: sqlite::Error| e.to_string())?;
    insert_stmt
        .bind((2, folder.name.as_str()))
        .map_err(|e: sqlite::Error| e.to_string())?;
    insert_stmt
        .bind((3, folder.username.as_deref()))
        .map_err(|e: sqlite::Error| e.to_string())?;
    insert_stmt
        .bind((4, if folder.is_public { 1 } else { 0 }))
        .map_err(|e: sqlite::Error| e.to_string())?;
    insert_stmt
        .bind((5, display_order))
        .map_err(|e: sqlite::Error| e.to_string())?;
    insert_stmt
        .next()
        .map_err(|e: sqlite::Error| e.to_string())?;

    // Every user-facing TeraRelay folder now has a durable logical identity
    // separate from its Telegram backing channel ID. Existing commands keep
    // using the backing ID for compatibility while the logical layer is
    // introduced incrementally.
    crate::commands::logical_channels::ensure_logical_channel(
        &conn,
        folder.id,
        &folder.name,
        "owner",
    )?;

    folder.display_order = display_order as i32;
    Ok(folder)
}

pub async fn delete_folder_inner(
    folder_id: i64,
    client: &grammers_client::Client,
    peer_cache: &Arc<tokio::sync::RwLock<HashMap<i64, Peer>>>,
) -> Result<bool, String> {
    log::info!("Deleting owned backing channel: {}", folder_id);

    let peer = resolve_peer(client, Some(folder_id), peer_cache).await?;

    let input_channel = match peer {
        Peer::Channel(c) => {
            let chan = &c.raw;
            tl::enums::InputChannel::Channel(tl::types::InputChannel {
                channel_id: chan.id,
                access_hash: chan.access_hash.ok_or("No access hash for channel")?,
            })
        }
        _ => return Err("Only channels (folders) can be deleted.".to_string()),
    };

    client
        .invoke(&tl::functions::channels::DeleteChannel {
            channel: input_channel,
        })
        .await
        .map_err(|e| format!("Failed to delete channel: {}", e))?;

    Ok(true)
}

async fn leave_member_channel_inner(
    folder_id: i64,
    client: &grammers_client::Client,
    peer_cache: &Arc<tokio::sync::RwLock<HashMap<i64, Peer>>>,
) -> Result<bool, String> {
    log::info!("Leaving joined TeraRelay backing channel: {}", folder_id);
    let peer = resolve_peer(client, Some(folder_id), peer_cache).await?;
    let input_channel = match peer {
        Peer::Channel(c) => tl::enums::InputChannel::Channel(tl::types::InputChannel {
            channel_id: c.raw.id,
            access_hash: c
                .raw
                .access_hash
                .ok_or("No access hash for backing channel")?,
        }),
        _ => return Err("TeraRelay backing storage is not a Telegram channel".to_string()),
    };

    match client
        .invoke(&tl::functions::channels::LeaveChannel {
            channel: input_channel,
        })
        .await
    {
        Ok(_) => Ok(true),
        Err(e) => {
            let message = e.to_string();
            if message.contains("USER_NOT_PARTICIPANT") {
                Ok(true)
            } else {
                Err(format!("Failed to leave TeraRelay channel: {}", e))
            }
        }
    }
}

#[tauri::command]
pub async fn cmd_delete_folder(
    folder_id: i64,
    state: State<'_, TelegramState>,
    db_pool: State<'_, DbConnection>,
) -> Result<bool, String> {
    // A shared channel is NEVER a Telegram channel to delete or leave.
    if folder_id < 0 {
        let record = {
            let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
            crate::commands::shared_channels::record(&conn, folder_id)?
                .filter(|record| record.deleted_at.is_none())
                .ok_or("Shared channel no longer exists")?
        };
        let client =
            state.client.lock().await.clone().ok_or(
                "Telegram must be connected to verify shared-channel contents before removal",
            )?;
        let peer =
            resolve_peer(&client, Some(record.storage_channel_id), &state.peer_cache).await?;
        crate::commands::shared_channels::ensure_remote_channel_empty(
            &client,
            &peer,
            &record.logical_id,
        )
        .await?;
        let storage_channel_id = record.storage_channel_id;
        {
            let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
            crate::commands::logical_channels::require_owner_role(&conn, folder_id)?;
            crate::commands::shared_channels::remove_empty_shared(&conn, folder_id)?;
        }
        if let Err(error) = crate::commands::shared_channels::sync_shared_views_for_storage(
            &client,
            state.inner(),
            db_pool.inner(),
            storage_channel_id,
        )
        .await
        {
            log::warn!("Could not publish reused channel list: {error}");
        }
        return Ok(true);
    }
    let role = {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        // Deleting the real Telegram channel would destroy the storage of
        // *all* dependent TeraRelay channels. Refuse until those are removed.
        let mut dependents = conn
            .prepare(
                "SELECT COUNT(*) FROM shared_channel_views
             WHERE storage_channel_id = ? AND deleted_at IS NULL",
            )
            .map_err(|e: sqlite::Error| e.to_string())?;
        dependents.bind((1, folder_id)).map_err(|e| e.to_string())?;
        let active = if dependents
            .next()
            .map_err(|e: sqlite::Error| e.to_string())?
            == sqlite::State::Row
        {
            dependents.read::<i64, _>(0).map_err(|e| e.to_string())?
        } else {
            0
        };
        if active > 0 {
            return Err(format!(
                "This Telegram channel stores files for {active} other TeraRelay channels. Remove those shared channels first; the real Telegram channel was NOT deleted."
            ));
        }
        crate::commands::logical_channels::role_for_backing_channel(&conn, folder_id)?
    };
    let is_member = role.as_deref() == Some("member");
    let client_opt = { state.client.lock().await.clone() };

    if client_opt.is_none() {
        log::info!(
            "[MOCK] {} folder ID {}",
            if is_member { "Left" } else { "Deleted" },
            folder_id
        );
    } else {
        let client = client_opt.ok_or_else(|| "Client not connected".to_string())?;
        if is_member {
            leave_member_channel_inner(folder_id, &client, &state.peer_cache).await?;
        } else {
            delete_folder_inner(folder_id, &client, &state.peer_cache).await?;
        }
    }

    // Removing a logical channel locally also removes its manifest/index rows
    // through the logical_files foreign-key relationship. Owners delete the
    // backing Telegram channel; members only leave it.
    {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        let mut folder_stmt = conn
            .prepare("DELETE FROM folder_metadata WHERE channel_id = ?")
            .map_err(|e: sqlite::Error| e.to_string())?;
        folder_stmt
            .bind((1, folder_id))
            .map_err(|e: sqlite::Error| e.to_string())?;
        folder_stmt
            .next()
            .map_err(|e: sqlite::Error| e.to_string())?;

        let mut logical_stmt = conn
            .prepare("DELETE FROM logical_channels WHERE backing_channel_id = ?")
            .map_err(|e: sqlite::Error| e.to_string())?;
        logical_stmt
            .bind((1, folder_id))
            .map_err(|e: sqlite::Error| e.to_string())?;
        logical_stmt
            .next()
            .map_err(|e: sqlite::Error| e.to_string())?;
    }

    state.peer_cache.write().await.remove(&folder_id);
    Ok(true)
}

pub async fn rename_folder_inner(
    folder_id: i64,
    new_name: &str,
    client: &grammers_client::Client,
    peer_cache: &Arc<tokio::sync::RwLock<HashMap<i64, Peer>>>,
) -> Result<bool, String> {
    log::info!("Renaming folder/channel: {} to {}", folder_id, new_name);

    let peer = resolve_peer(client, Some(folder_id), peer_cache).await?;

    let input_channel = match peer {
        Peer::Channel(c) => {
            let chan = &c.raw;
            tl::enums::InputChannel::Channel(tl::types::InputChannel {
                channel_id: chan.id,
                access_hash: chan.access_hash.ok_or("No access hash for channel")?,
            })
        }
        _ => return Err("Only channels (folders) can be renamed.".to_string()),
    };

    client
        .invoke(&tl::functions::channels::EditTitle {
            channel: input_channel,
            title: format!("{} [TR]", new_name),
        })
        .await
        .map_err(|e| format!("Failed to rename channel: {}", e))?;

    Ok(true)
}

#[tauri::command]
pub async fn cmd_rename_folder(
    folder_id: i64,
    new_name: String,
    state: State<'_, TelegramState>,
    db_pool: State<'_, DbConnection>,
) -> Result<bool, String> {
    // Rename the TeraRelay logical view only, not its shared Telegram storage.
    if folder_id < 0 {
        let storage_channel_id = {
            let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
            crate::commands::logical_channels::require_owner_role(&conn, folder_id)?;
            crate::commands::shared_channels::rename_shared(&conn, folder_id, &new_name)?;
            crate::commands::shared_channels::record(&conn, folder_id)?
                .map(|record| record.storage_channel_id)
        };
        if let (Some(storage_channel_id), Some(client)) =
            (storage_channel_id, state.client.lock().await.clone())
        {
            if let Err(error) = crate::commands::shared_channels::sync_shared_views_for_storage(
                &client,
                state.inner(),
                db_pool.inner(),
                storage_channel_id,
            )
            .await
            {
                log::warn!("Could not publish reused channel list: {error}");
            }
        }
        return Ok(true);
    }
    {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        crate::commands::logical_channels::require_owner_role(&conn, folder_id)?;
    }

    let client_opt = { state.client.lock().await.clone() };

    if client_opt.is_none() {
        log::info!("[MOCK] Renamed folder ID {} to {}", folder_id, new_name);
    } else {
        let client = client_opt.ok_or_else(|| "Client not connected".to_string())?;
        rename_folder_inner(folder_id, &new_name, &client, &state.peer_cache).await?;
    }

    // Update SQLite
    let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
    let mut stmt = conn
        .prepare("UPDATE folder_metadata SET name = ? WHERE channel_id = ?")
        .map_err(|e: sqlite::Error| e.to_string())?;
    stmt.bind((1, new_name.as_str()))
        .map_err(|e: sqlite::Error| e.to_string())?;
    stmt.bind((2, folder_id))
        .map_err(|e: sqlite::Error| e.to_string())?;
    stmt.next().map_err(|e: sqlite::Error| e.to_string())?;

    let mut logical_stmt = conn
        .prepare("UPDATE logical_channels SET name = ? WHERE backing_channel_id = ?")
        .map_err(|e: sqlite::Error| e.to_string())?;
    logical_stmt
        .bind((1, new_name.as_str()))
        .map_err(|e: sqlite::Error| e.to_string())?;
    logical_stmt
        .bind((2, folder_id))
        .map_err(|e: sqlite::Error| e.to_string())?;
    logical_stmt
        .next()
        .map_err(|e: sqlite::Error| e.to_string())?;

    Ok(true)
}

#[derive(Clone, serde::Serialize)]
struct ProgressPayload {
    id: String,
    percent: u8,
    uploaded_bytes: u64,
    total_bytes: u64,
    speed_bytes_per_sec: u64,
}

#[derive(Clone, serde::Serialize)]
pub struct UploadFileResult {
    pub message: String,
    pub logical_file_id: Option<String>,
}

#[derive(Clone, serde::Serialize)]
pub struct UploadCandidateFile {
    pub logical_file_id: String,
    pub message_id: i64,
    pub name: String,
    pub size: u64,
}

#[derive(Clone, serde::Serialize)]
pub struct UploadPreflightResult {
    pub file_name: String,
    pub size: u64,
    pub source_sha256: String,
    pub source_identity: String,
    pub exact_duplicate: Option<UploadCandidateFile>,
    pub similar_files: Vec<UploadCandidateFile>,
}

fn upload_similarity_key(file_name: &str) -> String {
    let stem = std::path::Path::new(file_name)
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or(file_name)
        .to_ascii_lowercase();
    let normalized = stem
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { ' ' })
        .collect::<String>();
    let technical = [
        "2160p",
        "1080p",
        "720p",
        "480p",
        "4k",
        "uhd",
        "hdr",
        "hdr10",
        "hdr10plus",
        "dv",
        "dolbyvision",
        "bluray",
        "brrip",
        "bdrip",
        "webdl",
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
    ];

    let mut kept = Vec::new();
    for token in normalized.split_whitespace() {
        if technical.contains(&token) {
            break;
        }
        kept.push(token);
    }
    if kept.is_empty() {
        normalized.split_whitespace().collect::<Vec<_>>().join(" ")
    } else {
        kept.join(" ")
    }
}

fn upload_media_kind(file_name: &str) -> &'static str {
    let extension = std::path::Path::new(file_name)
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match extension.as_str() {
        "mp4" | "mkv" | "mov" | "avi" | "webm" | "m4v" => "video",
        "mp3" | "m4a" | "aac" | "flac" | "wav" | "ogg" | "opus" => "audio",
        "jpg" | "jpeg" | "png" | "webp" | "gif" | "bmp" | "heic" => "image",
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "md" => "document",
        "zip" | "7z" | "rar" | "tar" | "gz" => "archive",
        _ => "other",
    }
}

#[tauri::command]
pub async fn cmd_preflight_upload_candidate(
    path: String,
    folder_id: i64,
    db_pool: State<'_, DbConnection>,
) -> Result<UploadPreflightResult, String> {
    let file_name = std::path::Path::new(&path)
        .file_name()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let (source_sha256, source_identity, size) =
        crate::commands::transfers::hash_file_with_identity(&path).await?;

    let logical_channel_id = {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        crate::commands::logical_channels::logical_channel_id_for_backing(&conn, folder_id)?
            .ok_or_else(|| {
                "TeraRelay logical channel metadata is missing. Sync channels and retry."
                    .to_string()
            })?
    };

    let source_key = upload_similarity_key(&file_name);
    let source_kind = upload_media_kind(&file_name);
    let mut exact_duplicate = None;
    let mut similar_files = Vec::new();

    {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        let mut stmt = conn
            .prepare(
                "SELECT file_id, first_message_id, display_name, total_size, whole_sha256
                 FROM logical_files
                 WHERE logical_channel_id = ? AND status = 'complete'
                 ORDER BY created_at DESC",
            )
            .map_err(|e: sqlite::Error| e.to_string())?;
        stmt.bind((1, logical_channel_id.as_str()))
            .map_err(|e: sqlite::Error| e.to_string())?;

        while let sqlite::State::Row = stmt.next().map_err(|e: sqlite::Error| e.to_string())? {
            let logical_file_id = stmt
                .read::<String, _>("file_id")
                .map_err(|e| e.to_string())?;
            let message_id = stmt
                .read::<i64, _>("first_message_id")
                .map_err(|e| e.to_string())?;
            let name = stmt
                .read::<String, _>("display_name")
                .map_err(|e| e.to_string())?;
            let existing_size = stmt
                .read::<i64, _>("total_size")
                .map_err(|e| e.to_string())? as u64;
            let whole_sha256 = stmt
                .read::<Option<String>, _>("whole_sha256")
                .ok()
                .flatten();

            let candidate = UploadCandidateFile {
                logical_file_id,
                message_id,
                name: name.clone(),
                size: existing_size,
            };

            if existing_size == size && whole_sha256.as_deref() == Some(source_sha256.as_str()) {
                if exact_duplicate.is_none() {
                    exact_duplicate = Some(candidate);
                }
                continue;
            }

            // A version suggestion is deliberately weaker than duplicate
            // detection, but still requires both files to have verified,
            // different whole-file hashes. Filename similarity alone is never
            // enough to classify content as a duplicate.
            if whole_sha256.is_some()
                && whole_sha256.as_deref() != Some(source_sha256.as_str())
                && upload_media_kind(&name) == source_kind
                && upload_similarity_key(&name) == source_key
                && !source_key.is_empty()
                && similar_files.len() < 8
            {
                similar_files.push(candidate);
            }
        }
    }

    Ok(UploadPreflightResult {
        file_name,
        size,
        source_sha256,
        source_identity,
        exact_duplicate,
        similar_files,
    })
}

/// Report real acknowledged throughput over a short sliding window.
/// No exponential smoothing or guessed carry-forward: the displayed MB/s is
/// computed only from bytes Telegram has actually acknowledged.
/// File counters include confirmed cached bytes; network rate starts at that
/// baseline so resuming a large file cannot fabricate a throughput spike.
struct DownloadProgress {
    previous: u64,
    window: SpeedWindow,
}

impl DownloadProgress {
    fn new(confirmed: u64) -> Self {
        Self {
            previous: confirmed,
            window: SpeedWindow::new(),
        }
    }

    fn update(&mut self, received: u64, total: u64, seconds: f64) -> (u8, u64) {
        let speed = self
            .window
            .update(received.saturating_sub(self.previous), seconds);
        self.previous = received;
        let percent = if total > 0 {
            ((received as f64 / total as f64) * 100.0).min(99.0) as u8
        } else {
            0
        };
        (percent, speed)
    }
}

struct SpeedWindow {
    total: u64,
    samples: std::collections::VecDeque<(std::time::Instant, u64)>,
}

impl SpeedWindow {
    fn new() -> Self {
        let now = std::time::Instant::now();
        let mut samples = std::collections::VecDeque::new();
        samples.push_back((now, 0));
        Self { total: 0, samples }
    }

    fn update(&mut self, bytes_delta: u64, _seconds: f64) -> u64 {
        self.total = self.total.saturating_add(bytes_delta);
        let now = std::time::Instant::now();
        self.samples.push_back((now, self.total));

        // Average measured traffic across coalesced TDLib reports. File-byte
        // progress remains independent of this presentation window.
        while self.samples.len() > 2 {
            let remove = self
                .samples
                .get(1)
                .map(|(time, _)| now.duration_since(*time).as_secs_f64() > 12.0)
                .unwrap_or(false);
            if remove {
                self.samples.pop_front();
            } else {
                break;
            }
        }

        let Some((old_time, old_total)) = self.samples.front().copied() else {
            return 0;
        };
        let elapsed = now.duration_since(old_time).as_secs_f64();
        if elapsed < 0.20 {
            return 0;
        }
        ((self.total.saturating_sub(old_total)) as f64 / elapsed).round() as u64
    }
}

// ── Split-file support ──────────────────────────────────────────────
// Files larger than this are split into multiple Telegram documents named
// "<name>.tgdpart<NNN>-<TTT>" (caption + document filename).
//
// This is deliberately decimal 2 GB (2,000,000,000 bytes), not 2 GiB.
// Keeping the storage boundary explicit avoids UI/unit ambiguity and stays
// below Telegram's normal per-document upload ceiling with safety headroom.
const SPLIT_PART_SIZE: u64 = 2_000_000_000;
/// Decimal 4 GB fits Telegram's Premium upload-part limit with 512 KiB MTProto
/// chunks. The ordinary 2 GB boundary remains the fail-closed default.
const PREMIUM_SPLIT_PART_SIZE: u64 = 4_000_000_000;

/// Account capability is read from the same authenticated Grammers client as
/// Boost uploads. None means Telegram could not verify the tier, not "Free".
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TelegramAccountTier {
    pub is_premium: Option<bool>,
    pub max_part_size_bytes: u64,
}

fn account_tier_for_verified_flag(is_premium: Option<bool>) -> TelegramAccountTier {
    TelegramAccountTier {
        is_premium,
        max_part_size_bytes: if is_premium == Some(true) {
            PREMIUM_SPLIT_PART_SIZE
        } else {
            SPLIT_PART_SIZE
        },
    }
}

/// Read-only account tier for the dashboard. Does not start a transfer or
/// mutate the Telegram session. TDLib upload authorization remains separately
/// checked against this same account immediately before TDLib uploads.
#[tauri::command]
pub async fn cmd_telegram_account_tier(
    state: State<'_, TelegramState>,
) -> Result<TelegramAccountTier, String> {
    let client = state.client.lock().await.clone();
    let Some(client) = client else {
        return Ok(account_tier_for_verified_flag(None));
    };

    let verified =
        match tokio::time::timeout(std::time::Duration::from_secs(10), client.get_me()).await {
            Ok(Ok(me)) => match me.raw {
                tl::enums::User::User(user) => Some(user.premium),
                tl::enums::User::Empty(_) => None,
            },
            _ => None,
        };
    Ok(account_tier_for_verified_flag(verified))
}

fn upload_part_size_for_account(
    is_premium: bool,
    saved_part_size: Option<u64>,
    configured_part_size: u64,
) -> Result<u64, String> {
    let maximum = if is_premium {
        PREMIUM_SPLIT_PART_SIZE
    } else {
        SPLIT_PART_SIZE
    };
    if let Some(saved) = saved_part_size {
        if saved == 0 || saved > maximum {
            return Err(
                "Saved upload uses a Premium-sized part that this account cannot currently upload. The original checkpoint and remote parts are preserved. Restore Premium access or start a new 2 GB-part upload."
                    .to_string(),
            );
        }
        return Ok(saved);
    }
    // Preserve the small-part developer test override, but never allow an
    // override or an unverified account to exceed Telegram's safe limit.
    if configured_part_size != SPLIT_PART_SIZE {
        Ok(configured_part_size.clamp(1, maximum))
    } else {
        Ok(maximum)
    }
}

const SPLIT_MARKER: &str = ".tgdpart";

pub fn split_part_size() -> u64 {
    // TGD_PART_SIZE env override is for testing split logic with small files
    std::env::var("TGD_PART_SIZE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(SPLIT_PART_SIZE)
}

// Keep logical-document concurrency separate for upload and download.
// grammers already pipelines each large Telegram document internally; running a
// small number of split documents side by side fills idle network time without
// changing the stored file format. Downloads are less flood-sensitive and can
// use a wider lane count.
const UPLOAD_MAX_CONNECTIONS: usize = 16;
const UPLOAD_INITIAL_CONNECTIONS: usize = 8;
const UPLOAD_PART_WORKERS: usize = 16;
const UPLOAD_MIN_PART_WORKERS: usize = 8;
const UPLOAD_MAX_PART_WORKERS: usize = 32;
const UPLOAD_MAIN_SINGLE_WORKERS: usize = 5;
const UPLOAD_MAIN_SINGLE_MIN_WORKERS: usize = 2;
const UPLOAD_MAIN_SINGLE_MAX_WORKERS: usize = 10;
const UPLOAD_ADAPT_BYTES: u64 = 16 * 1024 * 1024;
const DOWNLOAD_PARALLEL_PARTS: usize = 4;

fn upload_connection_limit() -> usize {
    std::env::var("TERARELAY_UPLOAD_CONNECTIONS")
        .or_else(|_| std::env::var("TERARELAY_UPLOAD_LANES"))
        .or_else(|_| std::env::var("TGD_PARALLEL_PARTS"))
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|n: &usize| (1..=UPLOAD_MAX_CONNECTIONS).contains(n))
        .unwrap_or(UPLOAD_MAX_CONNECTIONS)
}

fn upload_pool_plan(
    has_media_endpoint: bool,
    connection_limit: usize,
    tmp_sessions: usize,
) -> (&'static str, usize, usize, bool, usize) {
    let limit = connection_limit.clamp(1, UPLOAD_MAX_CONNECTIONS);
    if has_media_endpoint {
        let initial = UPLOAD_INITIAL_CONNECTIONS.min(limit).max(1);
        ("media-pool", limit, initial, false, UPLOAD_PART_WORKERS)
    } else {
        let allowed_total = tmp_sessions.max(1).min(limit);
        if allowed_total <= 1 {
            ("main-single", 1, 1, true, UPLOAD_MAIN_SINGLE_WORKERS)
        } else {
            let initial = UPLOAD_INITIAL_CONNECTIONS.min(allowed_total).max(1);
            (
                "tmp-session-pool",
                allowed_total,
                initial,
                true,
                UPLOAD_PART_WORKERS,
            )
        }
    }
}

fn adapt_upload_parallelism(
    mode: &str,
    active_lanes: usize,
    workers: usize,
    max_lanes: usize,
    previous_speed: Option<f64>,
    current_speed: f64,
) -> (usize, usize) {
    if current_speed <= 0.0 {
        return (active_lanes, workers);
    }

    if mode == "main-single" {
        let mut next_workers = workers.clamp(
            UPLOAD_MAIN_SINGLE_MIN_WORKERS,
            UPLOAD_MAIN_SINGLE_MAX_WORKERS,
        );
        match previous_speed {
            None => {
                next_workers = (next_workers + 1).min(UPLOAD_MAIN_SINGLE_MAX_WORKERS);
            }
            Some(previous) if current_speed >= previous * 0.97 => {
                next_workers = (next_workers + 1).min(UPLOAD_MAIN_SINGLE_MAX_WORKERS);
            }
            Some(previous) if current_speed < previous * 0.85 => {
                next_workers = next_workers
                    .saturating_sub(1)
                    .max(UPLOAD_MAIN_SINGLE_MIN_WORKERS);
            }
            _ => {}
        }
        return (1, next_workers);
    }

    let mut next_lanes = active_lanes.clamp(1, max_lanes.max(1));
    let mut next_workers = workers.clamp(UPLOAD_MIN_PART_WORKERS, UPLOAD_MAX_PART_WORKERS);
    match previous_speed {
        None => {
            let step = next_lanes.max(2);
            next_workers = (next_workers + step).min(UPLOAD_MAX_PART_WORKERS);
            next_lanes = (next_lanes + 1).min(max_lanes.max(1));
        }
        Some(previous) if current_speed >= previous * 0.97 => {
            let step = next_lanes.max(2);
            next_workers = (next_workers + step).min(UPLOAD_MAX_PART_WORKERS);
            next_lanes = (next_lanes + 1).min(max_lanes.max(1));
        }
        Some(previous) if current_speed < previous * 0.85 => {
            let step = next_lanes.max(2);
            next_workers = next_workers
                .saturating_sub(step)
                .max(UPLOAD_MIN_PART_WORKERS);
            next_lanes = next_lanes.saturating_sub(1).max(1);
        }
        _ => {}
    }
    (next_lanes, next_workers)
}

struct UploadAckStage<'a> {
    previous_speed: &'a mut Option<f64>,
    acknowledged: &'a mut u64,
    started: &'a mut std::time::Instant,
}

fn observe_upload_ack(
    mode: &str,
    max_lanes: usize,
    active_lanes: &mut usize,
    workers: &mut usize,
    stage: UploadAckStage<'_>,
    acknowledged: usize,
) {
    let UploadAckStage {
        previous_speed,
        acknowledged: stage_acknowledged,
        started: stage_started,
    } = stage;
    *stage_acknowledged = stage_acknowledged.saturating_add(acknowledged as u64);
    if *stage_acknowledged < UPLOAD_ADAPT_BYTES {
        return;
    }

    let elapsed = stage_started.elapsed().as_secs_f64().max(0.001);
    let current_speed = *stage_acknowledged as f64 / elapsed;
    let old_lanes = *active_lanes;
    let old_workers = *workers;
    let (next_lanes, next_workers) = adapt_upload_parallelism(
        mode,
        old_lanes,
        old_workers,
        max_lanes,
        *previous_speed,
        current_speed,
    );

    log::info!(
        "Single-file upload tuning: mode={}, stage={:.2} MiB/s, lanes={}->{}, workers={}->{}",
        mode,
        current_speed / (1024.0 * 1024.0),
        old_lanes,
        next_lanes,
        old_workers,
        next_workers
    );

    *active_lanes = next_lanes;
    *workers = next_workers;
    *previous_speed = Some(current_speed);
    *stage_acknowledged = 0;
    *stage_started = std::time::Instant::now();
}

fn download_parallel_parts() -> usize {
    std::env::var("TERARELAY_DOWNLOAD_LANES")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|n: &usize| (1..=8).contains(n))
        .unwrap_or(DOWNLOAD_PARALLEL_PARTS)
}

type RawUploadSender = Sender<transport::Full, mtp::Encrypted>;
type SharedUploadSender = Arc<tokio::sync::Mutex<RawUploadSender>>;

#[derive(Clone)]
enum UploadLane {
    Raw(SharedUploadSender),
    Main {
        client: grammers_client::Client,
        lock: Option<Arc<tokio::sync::Mutex<()>>>,
    },
}

struct UploadLanePool {
    lanes: Vec<UploadLane>,
    mode: &'static str,
    initial_active_lanes: usize,
    worker_window: usize,
}

/// Build low-level MTProto senders from the already-authorized Grammers auth
/// key. It uses one real TCP sender per lane with one in-flight
/// SaveBigFilePart request per sender.
/// No second Telegram login/session is created.
async fn build_upload_lane_pool(
    main_client: &grammers_client::Client,
    state: &TelegramState,
    net_config: &NetworkConfig,
) -> Result<UploadLanePool, String> {
    let source = state
        .session
        .lock()
        .await
        .clone()
        .ok_or_else(|| "Telegram session is not available".to_string())?;
    let api_id = state
        .api_id
        .lock()
        .await
        .ok_or_else(|| "Telegram API ID is not available".to_string())?;

    let home_dc = source.home_dc_id();
    let base_dc = source
        .dc_option(home_dc)
        .ok_or_else(|| format!("Telegram home DC {home_dc} is unavailable"))?;
    let auth_key = base_dc
        .auth_key
        .ok_or_else(|| "Telegram session has no authorization key".to_string())?;

    let config = main_client
        .invoke(&tl::functions::help::GetConfig {})
        .await
        .map_err(map_error)?;
    let tl::enums::Config::Config(config) = config;

    let media_endpoint = config.dc_options.iter().find_map(|entry| {
        let tl::enums::DcOption::Option(option) = entry;
        if option.id != home_dc || !option.media_only || option.cdn || option.ipv6 {
            return None;
        }
        let ip = option.ip_address.parse::<std::net::Ipv4Addr>().ok()?;
        let port = u16::try_from(option.port).ok()?;
        Some(std::net::SocketAddr::V4(std::net::SocketAddrV4::new(
            ip, port,
        )))
    });

    let connection_limit = upload_connection_limit();
    let tmp_sessions = config.tmp_sessions.unwrap_or(1).max(1) as usize;
    let (mode, desired_total, initial_active_lanes, include_main, worker_window) =
        upload_pool_plan(media_endpoint.is_some(), connection_limit, tmp_sessions);
    let params = ConnectionParams::default();

    if mode == "main-single" {
        log::info!(
            "Fast upload sender pool ready: mode=main-single, workers={}",
            worker_window
        );
        return Ok(UploadLanePool {
            lanes: vec![UploadLane::Main {
                client: main_client.clone(),
                lock: None,
            }],
            mode,
            initial_active_lanes,
            worker_window,
        });
    }

    let address = media_endpoint.unwrap_or(std::net::SocketAddr::V4(base_dc.ipv4));

    let mut lanes = Vec::with_capacity(desired_total.max(1));
    if include_main {
        // Telegram's tmp_sessions limit counts the already-connected main
        // session. Reuse it as lane 1 instead of accidentally opening
        // tmp_sessions extra sockets on top of it.
        lanes.push(UploadLane::Main {
            client: main_client.clone(),
            lock: Some(Arc::new(tokio::sync::Mutex::new(()))),
        });
    }

    let raw_needed = desired_total.saturating_sub(lanes.len());
    // Resolve once per pool, not once per transfer lane. An enabled but
    // invalid proxy must never downgrade extra sockets to direct Telegram.
    let proxy_url = match net_config.effective_proxy_url_checked()? {
        Some(proxy) => Some(crate::commands::auth::resolve_telegram_proxy_url(proxy).await?),
        None => None,
    };
    for _ in 0..raw_needed {
        let server = if let Some(proxy) = &proxy_url {
            ServerAddr::Proxied {
                address,
                proxy: proxy.clone(),
            }
        } else {
            ServerAddr::Tcp { address }
        };

        let connect_result = async {
            let mut sender = connect_with_auth(transport::Full::new(), server, auth_key)
                .await
                .map_err(map_error)?;

            let init = tl::functions::InvokeWithLayer {
                layer: tl::LAYER,
                query: tl::functions::InitConnection {
                    api_id,
                    device_model: params.device_model.clone(),
                    system_version: params.system_version.clone(),
                    app_version: params.app_version.clone(),
                    system_lang_code: params.system_lang_code.clone(),
                    lang_pack: "".into(),
                    lang_code: params.lang_code.clone(),
                    proxy: None,
                    params: None,
                    query: tl::functions::help::GetConfig {},
                },
            };
            sender.invoke(&init).await.map_err(map_error)?;
            Ok::<RawUploadSender, String>(sender)
        }
        .await;

        match connect_result {
            Ok(sender) => {
                let logical_lane = lanes.len() + 1;
                log::debug!("Upload sender lane {} connected via {}", logical_lane, mode);
                lanes.push(UploadLane::Raw(Arc::new(tokio::sync::Mutex::new(sender))));
            }
            Err(error) if !lanes.is_empty() => {
                log::warn!(
                    "Upload lane {} could not connect; keeping {} working lane(s): {}",
                    lanes.len() + 1,
                    lanes.len(),
                    error
                );
                break;
            }
            Err(error) => return Err(error),
        }
    }

    if lanes.is_empty() {
        return Err("No Telegram upload lanes could be established".to_string());
    }

    log::info!(
        "Fast upload sender pool ready: mode={}, lanes={}, target={}, endpoint={}",
        mode,
        lanes.len(),
        desired_total,
        address
    );

    Ok(UploadLanePool {
        lanes,
        mode,
        initial_active_lanes: initial_active_lanes.min(desired_total).max(1),
        worker_window,
    })
}

const FAST_UPLOAD_CHUNK: usize = 512 * 1024;
const FAST_UPLOAD_BIG_THRESHOLD: u64 = 10 * 1024 * 1024;

fn telegram_upload_chunk_size(len: u64, mode: &str) -> usize {
    if mode != "main-single" {
        return FAST_UPLOAD_CHUNK;
    }
    if len <= 100 * 1024 * 1024 {
        128 * 1024
    } else if len <= 750 * 1024 * 1024 {
        256 * 1024
    } else {
        FAST_UPLOAD_CHUNK
    }
}

struct UploadPartRetryPolicy {
    max_retries: u32,
    base_ms: u64,
    max_ms: u64,
    respect_flood: bool,
}

async fn save_upload_part_with_retry(
    lane: UploadLane,
    file_id: i64,
    part_index: i32,
    part_count: i32,
    is_big: bool,
    bytes: Vec<u8>,
    retry: UploadPartRetryPolicy,
) -> Result<usize, String> {
    let UploadPartRetryPolicy {
        max_retries,
        base_ms,
        max_ms,
        respect_flood,
    } = retry;
    let byte_len = bytes.len();
    let mut retries_left = max_retries;
    loop {
        let result = if is_big {
            let request = tl::functions::upload::SaveBigFilePart {
                file_id,
                file_part: part_index,
                file_total_parts: part_count,
                bytes: bytes.clone(),
            };
            match &lane {
                UploadLane::Raw(sender) => {
                    let mut locked = sender.lock().await;
                    locked.invoke(&request).await
                }
                UploadLane::Main { client, lock } => {
                    if let Some(lock) = lock {
                        let _guard = lock.lock().await;
                        client.invoke(&request).await
                    } else {
                        client.invoke(&request).await
                    }
                }
            }
        } else {
            let request = tl::functions::upload::SaveFilePart {
                file_id,
                file_part: part_index,
                bytes: bytes.clone(),
            };
            match &lane {
                UploadLane::Raw(sender) => {
                    let mut locked = sender.lock().await;
                    locked.invoke(&request).await
                }
                UploadLane::Main { client, lock } => {
                    if let Some(lock) = lock {
                        let _guard = lock.lock().await;
                        client.invoke(&request).await
                    } else {
                        client.invoke(&request).await
                    }
                }
            }
        };

        let last_err = match result {
            Ok(true) => return Ok(byte_len),
            Ok(false) => "Telegram rejected an upload chunk".to_string(),
            Err(error) => map_error(error),
        };

        let Some(delay) = transfer_retry_delay(
            &last_err,
            respect_flood,
            &mut retries_left,
            max_retries,
            base_ms,
            max_ms,
        ) else {
            return Err(format!(
                "Upload chunk {} failed after {} network attempts: {}",
                part_index,
                max_retries + 1,
                last_err
            ));
        };
        tokio::time::sleep(delay).await;
    }
}
/// Upload one Telegram document through the already-authorized transfer pool.
/// Bytes are added to the progress counter only after Telegram acknowledges the
/// corresponding SaveFilePart/SaveBigFilePart RPC.
#[expect(
    clippy::too_many_arguments,
    reason = "Transfer worker requires explicit range, cancellation, network and progress context"
)]
async fn upload_range_fast(
    pool: &UploadLanePool,
    path: &str,
    offset: u64,
    len: u64,
    doc_name: String,
    bytes_counter: Arc<std::sync::atomic::AtomicU64>,
    mut cancel_rx: watch::Receiver<bool>,
    net_config: &NetworkConfig,
    compute_hash: bool,
) -> Result<(tl::enums::InputFile, Option<String>), String> {
    if pool.lanes.is_empty() {
        return Err("No Telegram upload connections are available".to_string());
    }

    use futures::stream::{FuturesUnordered, StreamExt};
    use sha2::Digest;
    use tokio::io::{AsyncReadExt, AsyncSeekExt};

    let file_id = rand::random::<i64>();
    let is_big = len > FAST_UPLOAD_BIG_THRESHOLD;
    let chunk_size = telegram_upload_chunk_size(len, pool.mode);
    let part_count_u64 = len.div_ceil(chunk_size as u64);
    let part_count = i32::try_from(part_count_u64)
        .map_err(|_| "Telegram document needs too many upload chunks".to_string())?;

    let mut source = tokio::fs::File::open(path)
        .await
        .map_err(|e| format!("Failed to open upload source: {e}"))?;
    source
        .seek(std::io::SeekFrom::Start(offset))
        .await
        .map_err(|e| format!("Failed to seek upload source: {e}"))?;

    let max_retries = net_config.retry_attempts();
    let base_ms = net_config.retry_base_backoff_ms();
    let max_ms = net_config.retry_max_backoff_ms();
    let respect_flood = net_config.should_respect_flood_wait();
    let max_lanes = pool.lanes.len().max(1);
    let mut active_lanes = pool.initial_active_lanes.min(max_lanes).max(1);
    let mut window = pool.worker_window.max(1);
    let mut previous_stage_speed = None;
    let mut stage_acknowledged = 0u64;
    let mut stage_started = std::time::Instant::now();
    let mut inflight = FuturesUnordered::new();
    let mut sha256 = compute_hash.then(sha2::Sha256::new);
    let mut md5 = (!is_big).then(md5::Context::new);
    let mut remaining = len;

    log::info!(
        "Single-file upload start: mode={}, active_lanes={}, available_lanes={}, workers={}, chunk={} KiB",
        pool.mode,
        active_lanes,
        max_lanes,
        window,
        chunk_size / 1024
    );

    for part_index in 0..part_count {
        if *cancel_rx.borrow() {
            return Err("Transfer cancelled".to_string());
        }

        let chunk_len = remaining.min(chunk_size as u64) as usize;
        let mut chunk = vec![0u8; chunk_len];
        source
            .read_exact(&mut chunk)
            .await
            .map_err(|e| format!("Failed reading upload chunk {part_index}: {e}"))?;
        remaining -= chunk_len as u64;

        if let Some(hash) = sha256.as_mut() {
            hash.update(&chunk);
        }
        if let Some(hash) = md5.as_mut() {
            hash.consume(&chunk);
        }

        let lane = pool.lanes[part_index as usize % active_lanes].clone();
        let counter = bytes_counter.clone();
        inflight.push(async move {
            let acknowledged = save_upload_part_with_retry(
                lane,
                file_id,
                part_index,
                part_count,
                is_big,
                chunk,
                UploadPartRetryPolicy {
                    max_retries,
                    base_ms,
                    max_ms,
                    respect_flood,
                },
            )
            .await?;
            counter.fetch_add(acknowledged as u64, std::sync::atomic::Ordering::Relaxed);
            Ok::<usize, String>(acknowledged)
        });

        while inflight.len() >= window {
            tokio::select! {
                result = inflight.next() => {
                    if let Some(result) = result {
                        let acknowledged = result?;
                        observe_upload_ack(
                            pool.mode,
                            max_lanes,
                            &mut active_lanes,
                            &mut window,
                            UploadAckStage {
                                previous_speed: &mut previous_stage_speed,
                                acknowledged: &mut stage_acknowledged,
                                started: &mut stage_started,
                            },
                            acknowledged,
                        );
                    }
                }
                _ = cancel_rx.changed() => {
                    return Err("Transfer cancelled".to_string());
                }
            }
        }
    }

    while !inflight.is_empty() {
        tokio::select! {
            result = inflight.next() => {
                match result {
                    Some(result) => {
                        let acknowledged = result?;
                        observe_upload_ack(
                            pool.mode,
                            max_lanes,
                            &mut active_lanes,
                            &mut window,
                            UploadAckStage {
                                previous_speed: &mut previous_stage_speed,
                                acknowledged: &mut stage_acknowledged,
                                started: &mut stage_started,
                            },
                            acknowledged,
                        );
                    }
                    None => break,
                }
            }
            _ = cancel_rx.changed() => {
                return Err("Transfer cancelled".to_string());
            }
        }
    }

    let hash = sha256.map(|hasher| format!("{:x}", hasher.finalize()));
    let uploaded: tl::enums::InputFile = if is_big {
        tl::types::InputFileBig {
            id: file_id,
            parts: part_count,
            name: doc_name,
        }
        .into()
    } else {
        let checksum = md5
            .map(|ctx| format!("{:x}", ctx.finalize()))
            .unwrap_or_default();
        tl::types::InputFile {
            id: file_id,
            parts: part_count,
            name: doc_name,
            md5_checksum: checksum,
        }
        .into()
    };

    Ok((uploaded, hash))
}

fn checked_upload_part_count(size: u64, part_size: u64) -> Result<u32, String> {
    if part_size == 0 {
        return Err("Upload part size must be positive".to_string());
    }
    u32::try_from(size.div_ceil(part_size).max(1))
        .map_err(|_| "File requires more parts than the supported part-number range".to_string())
}

/// Fetch bounded metadata batches; reconstruction still follows the manifest
/// IDs explicitly rather than relying on Telegram response order.
pub(crate) async fn get_messages_in_batches(
    client: &grammers_client::Client,
    peer: &Peer,
    ids: &[i32],
) -> Result<Vec<Option<grammers_client::types::Message>>, String> {
    let mut messages = Vec::with_capacity(ids.len());
    for batch in ids.chunks(100) {
        messages.extend(
            client
                .get_messages_by_id(peer, batch)
                .await
                .map_err(|e| e.to_string())?,
        );
    }
    Ok(messages)
}

async fn verified_upload_parts(
    client: &grammers_client::Client,
    peer: &Peer,
    path: &str,
    base: &str,
    total: u32,
    part_size: u64,
    journal: &crate::commands::transfers::UploadJournal,
) -> Result<HashMap<u32, (i32, u64, Option<String>)>, String> {
    let checkpoint_ids: Vec<i32> = journal
        .snapshot
        .chunks
        .values()
        .map(|chunk| chunk.message_id as i32)
        .collect();
    let messages = get_messages_in_batches(client, peer, &checkpoint_ids).await?;
    let message_map: HashMap<i32, _> = messages
        .into_iter()
        .flatten()
        .map(|message| (message.id(), message))
        .collect();
    let mut verified = HashMap::new();
    for chunk in journal.snapshot.chunks.values() {
        let Some(message) = message_map.get(&(chunk.message_id as i32)) else {
            continue;
        };
        let Some(Media::Document(document)) = message.media() else {
            continue;
        };
        if document.size() as u64 != chunk.size {
            continue;
        }
        let correct_caption = if total == 1 {
            true
        } else {
            let name = message_display_name(message);
            parse_part_name(&name).is_some_and(|(b, i, t, h)| {
                b == base && i == chunk.index && t == total && h == chunk.sha256.as_deref()
            })
        };
        if correct_caption {
            verified.insert(
                chunk.index,
                (chunk.message_id as i32, chunk.size, chunk.sha256.clone()),
            );
        }
    }
    let reject_legacy_collisions = journal.snapshot.logical_file_id.is_none();
    if total > 1 && (reject_legacy_collisions || verified.len() < total as usize) {
        let discovered = find_parts(client, peer, base, total, reject_legacy_collisions).await?;
        for (index, (id, size, hash)) in discovered {
            let owned = verified.get(&index);
            if !reject_legacy_collisions && owned.is_some() {
                continue;
            }
            let offset = (u64::from(index) - 1) * part_size;
            let expected = part_size.min(journal.snapshot.source.size - offset);
            let own_id = owned.is_some_and(|(own_id, _, _)| *own_id == id);
            if reject_legacy_collisions && (size != expected || (hash.is_none() && !own_id)) {
                return Err("A different or unverified multipart file already uses this filename. Choose another filename before uploading.".to_string());
            }
            if size != expected || (hash.is_none() && !own_id) {
                continue;
            }
            let local_hash = match owned.and_then(|(_, _, hash)| hash.clone()) {
                Some(hash) => Some(hash),
                None if hash.is_some() => {
                    Some(crate::commands::transfers::hash_file_range(path, offset, expected).await?)
                }
                None => None,
            };
            if reject_legacy_collisions {
                legacy_source_part_matches(
                    expected,
                    local_hash.as_deref(),
                    size,
                    hash.as_deref(),
                    own_id,
                )?;
            }
            if hash.is_some() && local_hash.as_deref() == hash.as_deref() {
                verified.entry(index).or_insert((id, size, hash));
            }
        }
    }
    // No remote documents are deleted merely because a different same-name
    // file or an interrupted transfer used the same multipart layout.
    Ok(verified)
}

pub fn split_part_name(base: &str, idx: u32, total: u32) -> String {
    format!("{}{}{:03}-{:03}", base, SPLIT_MARKER, idx, total)
}

/// Part caption, optionally carrying the part's SHA-256 for download-time
/// verification: "<base>.tgdpart<NNN>-<TTT>[#<sha256 hex>]".
pub fn split_part_caption(base: &str, idx: u32, total: u32, hash: Option<&str>) -> String {
    match hash {
        Some(h) => format!("{}#{}", split_part_name(base, idx, total), h),
        None => split_part_name(base, idx, total),
    }
}

/// Parses "<base>.tgdpart<NNN>-<TTT>[#<sha256 hex>]" into (base, idx, total, hash).
/// Strict: canonical decimal numbers padded to at least 3 digits, 1 <= idx
/// <= total; hash, when present, is exactly 64 lowercase hex chars.
pub fn parse_part_name(name: &str) -> Option<(&str, u32, u32, Option<&str>)> {
    let pos = name.rfind(SPLIT_MARKER)?;
    let suffix = &name[pos + SPLIT_MARKER.len()..];
    let (nums, hash) = match suffix.find('#') {
        Some(h_pos) => {
            let h = &suffix[h_pos + 1..];
            if h.len() != 64 || !h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                return None;
            }
            (&suffix[..h_pos], Some(h))
        }
        None => (suffix, None),
    };
    let (idx_text, total_text) = nums.split_once('-')?;
    let parse_number = |text: &str| -> Option<u32> {
        if !(3..=10).contains(&text.len())
            || !text.bytes().all(|b| b.is_ascii_digit())
            || (text.len() > 3 && text.starts_with('0'))
        {
            return None;
        }
        text.parse().ok()
    };
    let idx = parse_number(idx_text)?;
    let total = parse_number(total_text)?;
    if idx == 0 || total == 0 || idx > total || name[..pos].is_empty() {
        return None;
    }
    Some((&name[..pos], idx, total, hash))
}

/// Test-only historical reader used by existing split-range checksum fixtures.
/// The production transfer uses the shared chunk uploader instead.
/// Reads a byte range of a file and adds consumed bytes to a shared counter,
/// so multiple readers (split parts) report cumulative progress. Optionally
/// hashes everything it yields, for the part checksum in the caption.
#[cfg(test)]
struct ProgressReader {
    inner: tokio::io::Take<tokio::io::BufReader<tokio::fs::File>>,
    bytes_read: std::sync::Arc<std::sync::atomic::AtomicU64>,
    hasher: Option<sha2::Sha256>,
}

#[cfg(test)]
impl ProgressReader {
    /// Reader over bytes [offset, offset + len) of the file.
    async fn new_range(
        path: &str,
        offset: u64,
        len: u64,
        counter: std::sync::Arc<std::sync::atomic::AtomicU64>,
        hash: bool,
    ) -> Result<Self, String> {
        let mut file = tokio::fs::File::open(path)
            .await
            .map_err(|e| e.to_string())?;
        if offset > 0 {
            tokio::io::AsyncSeekExt::seek(&mut file, std::io::SeekFrom::Start(offset))
                .await
                .map_err(|e| e.to_string())?;
        }
        Ok(Self {
            inner: tokio::io::AsyncReadExt::take(tokio::io::BufReader::new(file), len),
            bytes_read: counter,
            hasher: hash.then(sha2::Sha256::default),
        })
    }

    /// SHA-256 hex of everything read so far; None when hashing was off.
    fn finalize_hash(&mut self) -> Option<String> {
        use sha2::Digest;
        self.hasher.take().map(|h| format!("{:x}", h.finalize()))
    }
}

#[cfg(test)]
impl tokio::io::AsyncRead for ProgressReader {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let result = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        if let std::task::Poll::Ready(Ok(())) = &result {
            let after = buf.filled().len();
            let delta = (after - before) as u64;
            self.bytes_read
                .fetch_add(delta, std::sync::atomic::Ordering::Relaxed);
            if delta > 0 {
                if let Some(h) = self.hasher.as_mut() {
                    use sha2::Digest;
                    h.update(&buf.filled()[before..after]);
                }
            }
        }
        result
    }
}

/// Delete a partial file with retries (best-effort cleanup)

#[tauri::command]
pub async fn cmd_cancel_transfer(
    transfer_id: String,
    state: State<'_, TelegramState>,
) -> Result<bool, String> {
    log::info!("Cancelling transfer: {}", transfer_id);
    state
        .cancelled_transfers
        .write()
        .await
        .insert(transfer_id.clone());
    if let Some(tx) = get_upload_cancellations()
        .lock()
        .unwrap()
        .remove(&transfer_id)
    {
        let _ = tx.send(true);
    }
    Ok(true)
}

#[cfg_attr(not(any(target_os = "android", target_os = "ios")), allow(unused_mut))]
#[tauri::command]
#[expect(
    clippy::too_many_arguments,
    reason = "Tauri IPC command arguments and injected states are frontend API contracts"
)]
pub async fn cmd_upload_file(
    mut path: String,
    folder_id: Option<i64>,
    transfer_id: Option<String>,
    transfer_engine: Option<String>,
    source_sha256: Option<String>,
    source_identity: Option<String>,
    upload_name: Option<String>,
    folder_upload_root: Option<String>,
    drive_folder_directory_id: Option<String>,
    app_handle: tauri::AppHandle,
    state: State<'_, TelegramState>,
    tdlib_state: State<'_, crate::tdlib_fast::TdlibFastState>,
    db_pool: State<'_, DbConnection>,
    bw_state: State<'_, Arc<BandwidthManager>>,
    net_config: State<'_, std::sync::Arc<NetworkConfig>>,
) -> Result<UploadFileResult, String> {
    let mut temp_cache_path: Option<String> = None;
    let resumable_cache = transfer_id
        .as_deref()
        .is_some_and(|id| !id.trim().is_empty());

    #[cfg(target_os = "ios")]
    {
        // Tauri's iOS file dialog returns file:// URIs. The Telegram transfer
        // layer and std/tokio filesystem APIs require a normal filesystem path.
        path = clean_file_uri(&path);
    }

    // Strict JNI Interception Guard for Android URI Schemes
    #[cfg(target_os = "android")]
    {
        if path.contains("content://") || path.contains("msf:") || path.contains("msf%") {
            match copy_to_android_cache(&path, transfer_id.as_deref()) {
                Ok(cached_path) => {
                    log::info!(
                        "JNI STRICT GUARD: Intercepted raw URI. Overwriting path: {} -> {}",
                        path,
                        cached_path
                    );
                    temp_cache_path = Some(cached_path.clone());
                    path = cached_path;
                }
                Err(err) => {
                    return Err(format!(
                        "JNI STRICT GUARD FAILURE: Failed to copy raw URI {} to android cache: {}",
                        path, err
                    ));
                }
            }
        }
    }

    let result = cmd_upload_file_inner(
        path.clone(),
        folder_id,
        transfer_id,
        transfer_engine,
        source_sha256,
        source_identity,
        upload_name,
        folder_upload_root,
        drive_folder_directory_id,
        app_handle,
        state,
        tdlib_state,
        db_pool,
        bw_state,
        net_config,
    )
    .await;

    if let Some(ref cache_path) = temp_cache_path {
        if result.is_ok() || !resumable_cache {
            if resumable_cache {
                // A stable cache copy lives in its own transfer directory; drop
                // the whole directory so interrupted `.copying` files go too.
                if let Some(parent) = std::path::Path::new(cache_path).parent() {
                    let _ = tokio::fs::remove_dir_all(parent).await;
                }
            } else {
                let _ = tokio::fs::remove_file(cache_path).await;
            }
            log::info!("Removed upload cache file: {}", cache_path);
        } else {
            // Keep the stable source copy for pause/retry. An explicit cancel
            // removes it through cmd_cleanup_transfer_partials.
            log::info!("Keeping upload cache file for resume: {}", cache_path);
        }
    }

    result
}

#[expect(
    clippy::too_many_arguments,
    reason = "Upload worker mirrors the Tauri IPC contract and injected transfer states"
)]
async fn cmd_upload_file_inner(
    path: String,
    folder_id: Option<i64>,
    transfer_id: Option<String>,
    transfer_engine: Option<String>,
    source_sha256: Option<String>,
    source_identity: Option<String>,
    upload_name: Option<String>,
    folder_upload_root: Option<String>,
    drive_folder_directory_id: Option<String>,
    app_handle: tauri::AppHandle,
    state: State<'_, TelegramState>,
    tdlib_state: State<'_, crate::tdlib_fast::TdlibFastState>,
    db_pool: State<'_, DbConnection>,
    bw_state: State<'_, Arc<BandwidthManager>>,
    net_config: State<'_, std::sync::Arc<NetworkConfig>>,
) -> Result<UploadFileResult, String> {
    // Folder uploads pass the exact canonical root returned by the native
    // inventory command. Recheck it for every queued file to stop a moved or
    // symlink-substituted source from escaping the originally selected folder.
    if let Some(expected_root) = folder_upload_root.as_deref() {
        validate_folder_upload_source(&path, expected_root).await?;
    }

    let mut transfer_engine =
        crate::commands::transfer_engine::TransferEngine::parse(transfer_engine.as_deref())?;
    let tdlib_platform_supported = crate::commands::transfer_engine::tdlib_platform_supported();
    // Phones cannot run the desktop C++ engine. Use the parallel Boost path
    // instead of the one-connection fallback, which stays near 0.5 MB/s.
    if transfer_engine.uses_tdlib() && !tdlib_platform_supported {
        transfer_engine = crate::commands::transfer_engine::TransferEngine::Boost;
    }
    let use_tdlib = transfer_engine.uses_tdlib() && tdlib_platform_supported;

    let (logical_channel_id, physical_folder_id) = if let Some(view_channel_id) = folder_id {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        crate::commands::logical_channels::ensure_channel_can_upload(&conn, folder_id)?;
        let physical_id = crate::commands::shared_channels::physical_id(&conn, folder_id)?;
        let logical_id = crate::commands::logical_channels::logical_channel_id_for_backing(
            &conn,
            view_channel_id,
        )?
        .ok_or_else(|| {
            "TeraRelay logical channel metadata is missing. Sync channels and retry.".to_string()
        })?;
        (Some(logical_id), physical_id)
    } else {
        (None, None)
    };
    let logical_file_id = logical_channel_id
        .as_ref()
        .map(|_| crate::commands::logical_files::new_file_id());

    let whole_sha256 = if logical_channel_id.is_some() {
        match (source_sha256, source_identity) {
            (Some(hash), Some(identity))
                if hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
            {
                crate::commands::transfers::verify_serialized_source_identity(&path, &identity)
                    .await?;
                Some(hash.to_ascii_lowercase())
            }
            _ => {
                let (hash, _, _) =
                    crate::commands::transfers::hash_file_with_identity(&path).await?;
                Some(hash)
            }
        }
    } else {
        None
    };

    let size = tokio::fs::metadata(&path)
        .await
        .map_err(|e| e.to_string())?
        .len();
    bw_state.try_reserve_up(size)?;

    let tid = transfer_id.unwrap_or_default();

    let client_opt = { state.client.lock().await.clone() };
    #[cfg(debug_assertions)]
    if client_opt.is_none() {
        log::info!("[MOCK] Uploaded file {} to {:?}", path, folder_id);
        if crate::commands::qa_feature_a::enabled() {
            if let (Some(backing_channel_id), Some(file_id)) =
                (folder_id, logical_file_id.as_deref())
            {
                let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
                crate::commands::qa_feature_a::record_upload(
                    &conn,
                    backing_channel_id,
                    file_id,
                    &path,
                    size,
                    whole_sha256.as_deref(),
                )?;
                bw_state.release_up(size);
                return Ok(UploadFileResult {
                    message: "QA upload successful".to_string(),
                    logical_file_id: Some(file_id.to_string()),
                });
            }
        }
        bw_state.release_up(size);
        return Ok(UploadFileResult {
            message: "Mock upload successful".to_string(),
            logical_file_id: None,
        });
    }
    let client = client_opt.ok_or_else(|| {
        bw_state.release_up(size);
        "Client not connected".to_string()
    })?;

    // Emit start progress
    if !tid.is_empty() {
        let _ = app_handle.emit(
            "upload-progress",
            ProgressPayload {
                id: tid.clone(),
                percent: 0,
                uploaded_bytes: 0,
                total_bytes: size,
                speed_bytes_per_sec: 0,
            },
        );
    }

    let file_name = match upload_name {
        Some(name) => {
            let trimmed = name.trim();
            if trimmed.is_empty()
                || trimmed == "."
                || trimmed == ".."
                || trimmed.contains('/')
                || trimmed.contains('\\')
                || trimmed.contains('\0')
                || trimmed.len() > 255
            {
                bw_state.release_up(size);
                return Err("Upload display name is invalid".to_string());
            }
            trimmed.to_string()
        }
        None => std::path::Path::new(&path)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "file".to_string()),
    };

    let peer = match resolve_peer(&client, folder_id, &state.peer_cache).await {
        Ok(p) => p,
        Err(e) => {
            bw_state.release_up(size);
            return Err(e);
        }
    };

    // Resolve the capability from the *main authenticated Telegram account*
    // for both MTProto Boost and TDLib. TDLib may have a separate authorization;
    // it must never be trusted as the sole proof that this uploader is Premium.
    // An unavailable/unknown result fails closed to the existing 2 GB layout.
    let (account_id, mut is_premium) =
        match tokio::time::timeout(std::time::Duration::from_secs(10), client.get_me()).await {
            Ok(Ok(me)) => match me.raw {
                tl::enums::User::User(user) => (Some(user.id), user.premium),
                tl::enums::User::Empty(user) => (Some(user.id), false),
            },
            _ => {
                log::warn!("Telegram account capability unavailable; using standard upload limits");
                (None, false)
            }
        };

    if use_tdlib {
        match (
            account_id,
            crate::tdlib_fast::tdlib_account_capability(tdlib_state.inner()).await,
        ) {
            (Some(main_id), Some((tdlib_id, tdlib_premium))) if main_id == tdlib_id => {
                is_premium &= tdlib_premium;
            }
            (Some(_), Some(_)) => {
                bw_state.release_up(size);
                return Err("TDLib is signed into a different Telegram account. Reconnect the TDLib transfer engine before uploading.".to_string());
            }
            _ => {
                // TDLib session identity may not have settled yet. Retain the
                // existing small-file behavior until both accounts are verified.
                is_premium = false;
                log::warn!("TDLib Premium capability unknown; using standard upload limits");
            }
        }
    }

    // An interrupted upload keeps its original physical layout even if the
    // user upgrades to Premium in the meantime. A downgrade never silently
    // rewrites or deletes an existing Premium checkpoint.
    let saved_part_size = crate::commands::transfers::UploadJournal::saved_part_size(
        db_pool.inner(),
        &path,
        &tid,
        folder_id,
    )
    .inspect_err(|_| bw_state.release_up(size))?;
    let part_size = upload_part_size_for_account(is_premium, saved_part_size, split_part_size())
        .inspect_err(|_| bw_state.release_up(size))?;
    log::info!(
        "Telegram upload size policy: premium={}, bytes_per_document={}, resumed_layout={}",
        is_premium,
        part_size,
        saved_part_size.is_some(),
    );
    // Multipart numbering and manifest capacity are checked before upload.
    let total_parts =
        checked_upload_part_count(size, part_size).inspect_err(|_| bw_state.release_up(size))?;
    crate::commands::logical_files::ensure_upload_manifest_capacity(
        logical_channel_id.as_deref().unwrap_or("saved-messages"),
        &file_name,
        size,
        total_parts,
    )
    .inspect_err(|_| bw_state.release_up(size))?;

    let mut journal = crate::commands::transfers::UploadJournal::open(
        db_pool.inner().clone(),
        &path,
        &tid,
        folder_id,
        part_size,
        logical_file_id,
        &file_name,
    )
    .await
    .inspect_err(|_| bw_state.release_up(size))?;
    if let Some(account_id) = account_id {
        journal
            .bind_account(account_id)
            .inspect_err(|_| bw_state.release_up(size))?;
    }
    let logical_file_id = journal.snapshot.logical_file_id.clone();
    // Physical multipart names must be unique per logical file when several
    // TeraRelay views share the same Telegram history. Otherwise a same-name
    // upload in another view could accidentally reuse the wrong saved part.
    let physical_part_base = if folder_id.is_some_and(|id| id < 0) {
        logical_file_id
            .as_ref()
            .map(|id| format!("tr-{id}"))
            .ok_or("Shared upload has no stable file identity")?
    } else {
        file_name.clone()
    };
    if journal.snapshot.source.size != size {
        bw_state.release_up(size);
        return Err(
            "Upload source changed since this transfer was saved. Select the file as a new upload."
                .to_string(),
        );
    }

    // Locally journaled parts are tied to this unchanged source. Legacy
    // caption checksums must match the actual local range before reuse.
    let existing_parts = verified_upload_parts(
        &client,
        &peer,
        &path,
        &physical_part_base,
        total_parts,
        part_size,
        &journal,
    )
    .await
    .inspect_err(|_| bw_state.release_up(size))?;
    let (upload_indices, _, done_bytes) =
        parts_to_upload(size, part_size, total_parts, &existing_parts);
    let mut manifest_chunks: std::collections::BTreeMap<
        u32,
        crate::commands::logical_files::ManifestChunkV1,
    > = existing_parts
        .iter()
        .map(|(index, (message_id, chunk_size, hash))| {
            (
                *index,
                crate::commands::logical_files::ManifestChunkV1 {
                    index: *index,
                    message_id: i64::from(*message_id),
                    size: *chunk_size,
                    sha256: hash.clone(),
                },
            )
        })
        .collect();
    journal
        .replace_chunks(manifest_chunks.clone())
        .inspect_err(|_| bw_state.release_up(size))?;
    journal
        .verify_source(&path)
        .await
        .inspect_err(|_| bw_state.release_up(size))?;
    bw_state.release_up(done_bytes);

    // Authoritative file-byte counter shared by every upload chunk. It starts
    // at bytes already verified on Telegram by resume. TDLib progress updates
    // come from getFile/updateFile, never from protocol/network overhead.
    let file_size = size;
    let bytes_counter = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(done_bytes));
    // Separate live network byte counter for throughput only. On Linux TDLib
    // this advances from getNetworkStatistics; fallback transports continue to
    // derive speed from their authoritative file-byte counter.
    let network_counter = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let use_tdlib_network_speed = use_tdlib;

    let cancelled = state.cancelled_transfers.clone();
    let progress_tid = tid.clone();
    let progress_handle = app_handle.clone();
    let progress_counter = bytes_counter.clone();
    let progress_network_counter = network_counter.clone();
    let progress_task = if !tid.is_empty() {
        Some(tokio::spawn(async move {
            let mut last_speed_bytes: u64 = if use_tdlib_network_speed {
                progress_network_counter.load(std::sync::atomic::Ordering::Relaxed)
            } else {
                progress_counter.load(std::sync::atomic::Ordering::Relaxed)
            };
            let mut last_time = std::time::Instant::now();
            let mut speed_window = SpeedWindow::new();
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                let current = progress_counter.load(std::sync::atomic::Ordering::Relaxed);
                let speed_bytes = if use_tdlib_network_speed {
                    progress_network_counter.load(std::sync::atomic::Ordering::Relaxed)
                } else {
                    current
                };
                let now = std::time::Instant::now();
                let dt = now.duration_since(last_time).as_secs_f64();
                let transferred = speed_bytes.saturating_sub(last_speed_bytes);
                let speed = speed_window.update(transferred, dt);
                let percent = if file_size > 0 {
                    ((current as f64 / file_size as f64) * 100.0).min(99.0) as u8
                } else {
                    0
                };

                let _ = progress_handle.emit(
                    "upload-progress",
                    ProgressPayload {
                        id: progress_tid.clone(),
                        percent,
                        uploaded_bytes: current,
                        total_bytes: file_size,
                        speed_bytes_per_sec: speed,
                    },
                );

                last_speed_bytes = speed_bytes;
                last_time = now;

                if current >= file_size {
                    break;
                }
                // Check cancellation
                if cancelled.read().await.contains(&progress_tid) {
                    break;
                }
            }
        }))
    } else {
        None
    };

    // One cancellation channel for the whole transfer; every part task
    // subscribes and cmd_cancel_transfer flips it to true.
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let mut _local_cancel_tx = None;
    if !tid.is_empty() {
        get_upload_cancellations()
            .lock()
            .unwrap()
            .insert(tid.clone(), cancel_tx);
    } else {
        // Keep the sender alive for the whole transfer, otherwise receivers
        // would observe the drop and cancel immediately
        _local_cancel_tx = Some(cancel_tx);
    }

    // Cancel requested before the watch channel was registered
    if state.cancelled_transfers.read().await.contains(&tid) {
        state.cancelled_transfers.write().await.remove(&tid);
        if let Some(t) = progress_task {
            t.abort();
        }
        if !tid.is_empty() {
            get_upload_cancellations().lock().unwrap().remove(&tid);
        }
        bw_state.release_up(size.saturating_sub(done_bytes));
        return Err("Transfer cancelled".to_string());
    }

    // TDLib remains an explicit, isolated choice. TeraRelay Boost never enters
    // this readiness/authorization path.
    if use_tdlib && !crate::tdlib_fast::tdlib_is_ready(tdlib_state.inner()) {
        if let Some(task) = progress_task.as_ref() {
            task.abort();
        }
        if !tid.is_empty() {
            get_upload_cancellations().lock().unwrap().remove(&tid);
        }
        bw_state.release_up(size.saturating_sub(done_bytes));
        return Err("TDLIB_SETUP_REQUIRED".to_string());
    }

    let upload_result: Result<(), String> = if use_tdlib {
        log::info!("Upload transport: {}", transfer_engine.label());

        let destination = match physical_folder_id {
            Some(id) => crate::tdlib_fast::FastDestination::Channel(id),
            None => crate::tdlib_fast::FastDestination::SavedMessages,
        };

        async {
            // Normal files keep the direct TDLib path with no preparation.
            if total_parts == 1 {
                for idx in upload_indices {
                    if *cancel_rx.borrow() {
                        return Err("Transfer cancelled".to_string());
                    }

                    if !tid.is_empty() {
                        let _ = app_handle.emit(
                            "upload-phase",
                            serde_json::json!({"id": tid.clone(), "phase": "uploading"}),
                        );
                    }

                    journal.verify_source(&path).await?;
                    let message_id = crate::tdlib_fast::upload_document(
                        tdlib_state.inner(),
                        destination,
                        path.clone(),
                        String::new(),
                        bytes_counter.clone(),
                        network_counter.clone(),
                        cancel_rx.clone(),
                    )
                    .await?;

                    journal.verify_source(&path).await?;
                    let chunk = crate::commands::logical_files::ManifestChunkV1 {
                        index: idx,
                        message_id,
                        size,
                        sha256: None,
                    };
                    journal.record(chunk.clone())?;
                    manifest_chunks.insert(idx, chunk);
                }
                return Ok(());
            }

            // Large logical files keep exactly one prepared part ahead. The
            // first part is prepared/hashed before upload; while TDLib uploads
            // it, the next part is copied+hashed concurrently. This removes the
            // prepare/upload/prepare gap without changing the split format.
            let expected_source = journal.snapshot.source.clone();
            let prepare_part = |idx: u32| {
                let app_handle = app_handle.clone();
                let source_path = path.clone();
                let logical_name = physical_part_base.clone();
                let expected_source = expected_source.clone();
                async move {
                    crate::commands::transfers::verify_source(&source_path, &expected_source)
                        .await?;
                    let offset = (idx as u64 - 1) * part_size;
                    let len = part_size.min(size - offset);
                    let doc_name = split_part_name(&logical_name, idx, total_parts as u32);
                    let (temp_part, hash) = crate::tdlib_fast::create_split_temp(
                        &app_handle,
                        &source_path,
                        offset,
                        len,
                        &doc_name,
                    )
                    .await?;
                    crate::commands::transfers::verify_source(&source_path, &expected_source)
                        .await?;
                    let caption = format!("{}#{}", doc_name, hash);
                    Ok::<_, String>((idx, len, temp_part, caption, hash))
                }
            };

            let mut indices = upload_indices.into_iter();
            let Some(first_idx) = indices.next() else {
                return Ok(());
            };

            if !tid.is_empty() {
                let _ = app_handle.emit(
                    "upload-phase",
                    serde_json::json!({"id": tid.clone(), "phase": "preparing"}),
                );
            }
            let mut current = prepare_part(first_idx).await?;

            loop {
                let (idx, len, temp_part, caption, hash) = current;

                if *cancel_rx.borrow() {
                    return Err("Transfer cancelled".to_string());
                }

                if !tid.is_empty() {
                    let _ = app_handle.emit(
                        "upload-phase",
                        serde_json::json!({"id": tid.clone(), "phase": "uploading"}),
                    );
                }

                let upload_path = temp_part.path().to_string_lossy().to_string();

                if let Some(next_idx) = indices.next() {
                    let upload_future = crate::tdlib_fast::upload_document(
                        tdlib_state.inner(),
                        destination,
                        upload_path,
                        caption,
                        bytes_counter.clone(),
                        network_counter.clone(),
                        cancel_rx.clone(),
                    );
                    let prepare_future = prepare_part(next_idx);

                    // Premium-sized TDLib files are staged locally. Never
                    // prepare two 4 GB parts concurrently: that doubles peak
                    // disk consumption and risks ENOSPC on smaller drives.
                    let (upload_result, next_result) = if len > SPLIT_PART_SIZE {
                        let uploaded = upload_future.await;
                        let succeeded = uploaded.is_ok();
                        drop(temp_part);
                        let next = if succeeded {
                            prepare_future.await
                        } else {
                            Err("Upload stopped before preparing the next part".to_string())
                        };
                        (uploaded, next)
                    } else {
                        let results = tokio::join!(upload_future, prepare_future);
                        drop(temp_part);
                        results
                    };

                    let message_id = match upload_result {
                        Ok(message_id) => message_id,
                        Err(error) => return Err(error),
                    };

                    let chunk = crate::commands::logical_files::ManifestChunkV1 {
                        index: idx,
                        message_id,
                        size: len,
                        sha256: Some(hash),
                    };
                    journal.record(chunk.clone())?;
                    manifest_chunks.insert(idx, chunk);
                    current = next_result?;
                    continue;
                }

                let result = crate::tdlib_fast::upload_document(
                    tdlib_state.inner(),
                    destination,
                    upload_path,
                    caption,
                    bytes_counter.clone(),
                    network_counter.clone(),
                    cancel_rx.clone(),
                )
                .await;

                drop(temp_part);

                let message_id = result?;
                let chunk = crate::commands::logical_files::ManifestChunkV1 {
                    index: idx,
                    message_id,
                    size: len,
                    sha256: Some(hash),
                };
                journal.record(chunk.clone())?;
                manifest_chunks.insert(idx, chunk);
                break;
            }

            Ok(())
        }
        .await
    } else {
        // TeraRelay Boost deliberately reuses the existing authorized Grammers
        // session and adaptive multi-lane MTProto uploader. Legacy platforms
        // without TDLib support also continue to use this same proven path.
        let lane_pool = match build_upload_lane_pool(&client, &state, &net_config).await {
            Ok(pool) => pool,
            Err(error) => {
                log::warn!(
                    "Extra MTProto upload lanes unavailable; using the existing Telegram session: {}",
                    error
                );
                UploadLanePool {
                    lanes: vec![UploadLane::Main {
                        client: client.clone(),
                        lock: None,
                    }],
                    mode: "main-single",
                    initial_active_lanes: 1,
                    worker_window: UPLOAD_MAIN_SINGLE_WORKERS,
                }
            }
        };
        log::info!(
            "Upload transport: TeraRelay Boost, mode={}, active_lanes={}, available_lanes={}, worker_window={}",
            lane_pool.mode,
            lane_pool
                .initial_active_lanes
                .min(lane_pool.lanes.len())
                .max(1),
            lane_pool.lanes.len(),
            lane_pool.worker_window
        );

        async {
            for idx in upload_indices {
                if *cancel_rx.borrow() {
                    return Err("Transfer cancelled".to_string());
                }

                let offset = (idx as u64 - 1) * part_size;
                let len = part_size.min(size - offset);
                let (doc_name, base_caption) = if total_parts == 1 {
                    (file_name.clone(), String::new())
                } else {
                    let part_name = split_part_name(&physical_part_base, idx, total_parts as u32);
                    (part_name.clone(), part_name)
                };

                let send_name = doc_name.clone();
                let (uploaded_file, hash) = upload_range_fast(
                    &lane_pool,
                    &path,
                    offset,
                    len,
                    doc_name,
                    bytes_counter.clone(),
                    cancel_rx.clone(),
                    &net_config,
                    total_parts > 1,
                )
                .await?;

                let chunk_hash = hash.clone();
                let caption = match hash.as_deref() {
                    Some(hash) if !base_caption.is_empty() => {
                        format!("{}#{}", base_caption, hash)
                    }
                    _ => base_caption,
                };

                let message_id = send_uploaded_part(
                    &client,
                    &net_config,
                    uploaded_file,
                    send_name,
                    caption,
                    &peer,
                    cancel_rx.clone(),
                )
                .await?;
                journal.verify_source(&path).await?;
                let chunk = crate::commands::logical_files::ManifestChunkV1 {
                    index: idx,
                    message_id,
                    size: len,
                    sha256: chunk_hash,
                };
                journal.record(chunk.clone())?;
                manifest_chunks.insert(idx, chunk);
            }
            Ok(())
        }
        .await
    };

    // Stop progress reporter and drop the cancellation entry
    if let Some(t) = progress_task {
        t.abort();
    }
    if !tid.is_empty() {
        get_upload_cancellations().lock().unwrap().remove(&tid);
    }

    if let Err(err) = upload_result {
        log::error!(
            "Upload failed: path={}, folder_id={:?}, transport={}, error={}",
            path,
            folder_id,
            transfer_engine.label(),
            err
        );
        if err == "Transfer cancelled" {
            state.cancelled_transfers.write().await.remove(&tid);
        }
        // Uploaded parts are intentionally kept: re-uploading the same file
        // resumes from them instead of starting over
        bw_state.release_up(size.saturating_sub(done_bytes));
        return Err(err);
    }

    journal
        .verify_source(&path)
        .await
        .inspect_err(|_| bw_state.release_up(size.saturating_sub(done_bytes)))?;
    let mut published_manifest_id = None;

    // TeraRelay channels publish one small hidden manifest after all physical
    // Telegram documents are present. The manifest is the cross-device source
    // of truth for the logical filename, size, chunk order, IDs and checksums.
    if let (Some(logical_channel_id), Some(file_id)) =
        (logical_channel_id.as_ref(), logical_file_id.as_ref())
    {
        if manifest_chunks.len() != total_parts as usize {
            return Err(format!(
                "Upload data completed but the logical manifest is incomplete: expected {} chunks, recorded {}. Retry the upload; existing chunks will be reused.",
                total_parts,
                manifest_chunks.len()
            ));
        }

        let chunks: Vec<_> = manifest_chunks.into_values().collect();
        let mut manifest = crate::commands::logical_files::LogicalFileManifestV1 {
            schema_version: crate::commands::logical_files::MANIFEST_SCHEMA_VERSION,
            file_id: file_id.clone(),
            logical_channel_id: logical_channel_id.clone(),
            original_name: file_name.clone(),
            total_size: size,
            mime_type: mime_guess::from_path(&file_name)
                .first()
                .map(|mime| mime.essence_str().to_string()),
            created_at: journal
                .snapshot
                .created_at
                .unwrap_or_else(|| chrono::Utc::now().timestamp()),
            whole_sha256: whole_sha256.clone(),
            chunks,
        };

        // A crash after publication but before queue removal must recover the
        // same logical file rather than publish a second logical file ID.
        let existing_manifest = if journal.resumed {
            matching_upload_manifest(
                &client,
                &peer,
                &manifest,
                journal.snapshot.manifest_message_id,
            )
            .await?
        } else {
            None
        };
        published_manifest_id = Some(match existing_manifest {
            Some((id, originally_created)) => {
                // A pre-upgrade checkpoint may have lacked a creation time.
                // An already-published Telegram manifest is authoritative:
                // retaining its timestamp avoids changing file creation
                // metadata on a post-crash local publication retry.
                manifest.created_at = originally_created;
                id
            },
            None => upload_logical_manifest_document(
                &client, &app_handle, &manifest, &peer,
            ).await.map_err(|error| {
                format!(
                    "File data is stored, but TeraRelay could not publish its logical manifest: {error}. Retry the upload to recover without re-uploading valid chunks."
                )
            })?,
        });

        // Persist the Telegram-accepted manifest ID before indexing locally:
        // retry and exact owned-message cleanup must not lose a successful
        // remote publication when the following SQLite operation fails.
        journal.record_manifest_message_id(
            published_manifest_id.ok_or("Accepted manifest ID missing")?,
        )?;

        // Publish the ordinary upload into the mounted Drive immediately.
        // The manifest and its Drive directory entry share one SQLite
        // savepoint; a partial local publication must not be acknowledged.
        let visible_entry = {
            let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
            if let Some(directory_id) = drive_folder_directory_id.as_deref() {
                crate::commands::drive_metadata::publish_completed_upload_to_drive_in_directory(
                    &conn,
                    &manifest,
                    directory_id,
                )
            } else {
                crate::commands::drive_metadata::publish_completed_upload_to_drive(&conn, &manifest)
            }
        }
        .map_err(|error| format!(
            "Telegram accepted the uploaded file, but local Drive indexing failed: {error}. Retry to recover the upload without losing its remote chunks."
        ))?;
        // Kernel notifications are emitted after the DB lock is released.
        if let Some((parent, name, new_folder_name, entry_id)) = visible_entry {
            if let Some(folder_name) = new_folder_name {
                crate::commands::drive_metadata::notify_native_drive_entry_changed(
                    &app_handle,
                    None,
                    &folder_name,
                    None,
                );
            }
            crate::commands::drive_metadata::notify_native_drive_entry_changed(
                &app_handle,
                Some(&parent),
                &name,
                Some(&entry_id),
            );
        }
    }

    journal.complete(published_manifest_id)?;

    // Bandwidth was already reserved by try_reserve_up at start
    if !tid.is_empty() {
        let _ = app_handle.emit(
            "upload-progress",
            ProgressPayload {
                id: tid,
                percent: 100,
                uploaded_bytes: size,
                total_bytes: size,
                speed_bytes_per_sec: 0,
            },
        );
    }
    Ok(UploadFileResult {
        message: "File uploaded successfully".to_string(),
        logical_file_id,
    })
}

fn message_id_from_update(update: &tl::enums::Update, random_id: i64) -> Option<i32> {
    match update {
        tl::enums::Update::MessageId(value) if value.random_id == random_id => Some(value.id),
        tl::enums::Update::NewMessage(value) => Some(value.message.id()),
        tl::enums::Update::NewChannelMessage(value) => Some(value.message.id()),
        _ => None,
    }
}

fn sent_message_id(updates: &tl::enums::Updates, random_id: i64) -> Option<i32> {
    match updates {
        tl::enums::Updates::UpdateShortSentMessage(value) => Some(value.id),
        tl::enums::Updates::UpdateShortMessage(value) => Some(value.id),
        tl::enums::Updates::UpdateShortChatMessage(value) => Some(value.id),
        tl::enums::Updates::UpdateShort(value) => message_id_from_update(&value.update, random_id),
        tl::enums::Updates::Combined(value) => value
            .updates
            .iter()
            .find_map(|update| match update {
                tl::enums::Update::MessageId(id) if id.random_id == random_id => Some(id.id),
                _ => None,
            })
            .or_else(|| {
                value
                    .updates
                    .iter()
                    .find_map(|update| message_id_from_update(update, random_id))
            }),
        tl::enums::Updates::Updates(value) => value
            .updates
            .iter()
            .find_map(|update| match update {
                tl::enums::Update::MessageId(id) if id.random_id == random_id => Some(id.id),
                _ => None,
            })
            .or_else(|| {
                value
                    .updates
                    .iter()
                    .find_map(|update| message_id_from_update(update, random_id))
            }),
        tl::enums::Updates::TooLong => None,
    }
}

/// Sends a previously uploaded raw Telegram file as a document and returns the
/// exact Telegram message ID assigned to that storage object.
async fn send_uploaded_part(
    client: &grammers_client::Client,
    net_config: &NetworkConfig,
    uploaded_file: tl::enums::InputFile,
    file_name: String,
    caption: String,
    peer: &Peer,
    mut cancel_rx: watch::Receiver<bool>,
) -> Result<i64, String> {
    let input_peer = match peer {
        Peer::User(u) => {
            let (id, access_hash) = match &u.raw {
                tl::enums::User::User(user) => (user.id, user.access_hash.unwrap_or(0)),
                tl::enums::User::Empty(user) => (user.id, 0),
            };
            tl::enums::InputPeer::User(tl::types::InputPeerUser {
                user_id: id,
                access_hash,
            })
        }
        Peer::Channel(channel) => tl::enums::InputPeer::Channel(tl::types::InputPeerChannel {
            channel_id: channel.raw.id,
            access_hash: channel
                .raw
                .access_hash
                .ok_or_else(|| "No access hash for Telegram channel".to_string())?,
        }),
        _ => return Err("Unsupported Telegram upload destination".to_string()),
    };

    let mime_type = mime_guess::from_path(&file_name)
        .first()
        .map(|mime| mime.essence_str().to_string())
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let media: tl::enums::InputMedia = tl::types::InputMediaUploadedDocument {
        nosound_video: false,
        force_file: true,
        spoiler: false,
        file: uploaded_file,
        thumb: None,
        mime_type,
        attributes: vec![tl::types::DocumentAttributeFilename {
            file_name: file_name.clone(),
        }
        .into()],
        stickers: None,
        video_cover: None,
        video_timestamp: None,
        ttl_seconds: None,
    }
    .into();

    let max_retries = net_config.retry_attempts();
    let base_ms = net_config.retry_base_backoff_ms();
    let max_ms = net_config.retry_max_backoff_ms();
    let respect_flood = net_config.should_respect_flood_wait();
    let random_id = rand::random::<i64>();
    let mut retries_left = max_retries;

    loop {
        let request = tl::functions::messages::SendMedia {
            silent: false,
            background: false,
            clear_draft: false,
            noforwards: false,
            update_stickersets_order: false,
            invert_media: false,
            allow_paid_floodskip: false,
            peer: input_peer.clone(),
            reply_to: None,
            media: media.clone(),
            message: caption.clone(),
            random_id,
            reply_markup: None,
            entities: None,
            schedule_date: None,
            schedule_repeat_period: None,
            send_as: None,
            quick_reply_shortcut: None,
            effect: None,
            allow_paid_stars: None,
            suggested_post: None,
        };

        match client.invoke(&request).await {
            Ok(updates) => {
                if let Some(message_id) = sent_message_id(&updates, random_id) {
                    return Ok(message_id as i64);
                }

                // A successful send must never be retried merely because a rare
                // Updates shape omitted updateMessageID. Resolve the just-sent
                // object from the latest messages instead, preventing duplicates.
                let expected_caption = caption.as_str();
                let expected_name = file_name.as_str();
                let mut recent = client.iter_messages(peer).limit(12);
                while let Some(message) = recent.next().await.map_err(|e| e.to_string())? {
                    let display = message_display_name(&message);
                    let matches = if expected_caption.is_empty() {
                        match message.media() {
                            Some(Media::Document(document)) => document.name() == expected_name,
                            _ => false,
                        }
                    } else {
                        display == expected_caption
                    };
                    if matches {
                        return Ok(message.id() as i64);
                    }
                }
                return Err(
                    "Telegram accepted the document but TeraRelay could not resolve its message ID"
                        .to_string(),
                );
            }
            Err(e) => {
                let err = map_error(e);
                let Some(delay) = transfer_retry_delay(
                    &err,
                    respect_flood,
                    &mut retries_left,
                    max_retries,
                    base_ms,
                    max_ms,
                ) else {
                    return Err(format!(
                        "Upload send failed after {} network attempts: {}",
                        max_retries + 1,
                        err
                    ));
                };
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {},
                    _ = cancel_rx.changed() => return Err("Transfer cancelled".to_string()),
                }
                if *cancel_rx.borrow() {
                    return Err("Transfer cancelled".to_string());
                }
            }
        }
    }
}

async fn find_logical_manifest_message_ids(
    client: &grammers_client::Client,
    peer: &Peer,
    file_id: &str,
) -> Result<Vec<i32>, String> {
    let mut ids = Vec::new();
    let mut messages = client.iter_messages(peer);
    while let Some(message) = messages.next().await.map_err(|e| e.to_string())? {
        let Some(Media::Document(document)) = message.media() else {
            continue;
        };
        if crate::commands::logical_files::manifest_file_id(document.name(), message.text())
            .as_deref()
            == Some(file_id)
        {
            ids.push(message.id());
        }
    }
    Ok(ids)
}

async fn matching_upload_manifest(
    client: &grammers_client::Client,
    peer: &Peer,
    manifest: &crate::commands::logical_files::LogicalFileManifestV1,
    known_message_id: Option<i64>,
) -> Result<Option<(i64, i64)>, String> {
    let ids = match known_message_id {
        Some(id) => {
            vec![i32::try_from(id).map_err(|_| "Invalid saved manifest message ID".to_string())?]
        }
        None => find_logical_manifest_message_ids(client, peer, &manifest.file_id).await?,
    };
    let messages = get_messages_in_batches(client, peer, &ids).await?;
    for message in messages.into_iter().flatten() {
        let Some(media @ Media::Document(_)) = message.media() else {
            continue;
        };
        let mut existing = crate::commands::logical_files::download_manifest(
            client,
            &media,
            Some(&manifest.file_id),
            Some(&manifest.logical_channel_id),
        )
        .await?;
        // Retry time is not file identity. All data, order and checksum fields
        // must still agree before an already-published manifest is accepted.
        let originally_created = existing.created_at;
        existing.created_at = manifest.created_at;
        if &existing == manifest {
            return Ok(Some((i64::from(message.id()), originally_created)));
        }
    }
    Ok(None)
}

async fn recover_logical_move_destination(
    client: &grammers_client::Client,
    peer: &Peer,
    source: &crate::commands::logical_files::LogicalFileManifestV1,
    target_channel_id: &str,
) -> Result<Option<crate::commands::logical_files::LogicalFileManifestV1>, String> {
    let Some(manifest_id) = find_logical_manifest_message_ids(client, peer, &source.file_id)
        .await?
        .into_iter()
        .max()
    else {
        return Ok(None);
    };
    let message = get_messages_in_batches(client, peer, &[manifest_id])
        .await?
        .into_iter()
        .flatten()
        .next()
        .ok_or("The existing destination manifest disappeared. Refresh and retry the move.")?;
    let media = message
        .media()
        .ok_or("The existing destination manifest is missing its document")?;
    let destination = crate::commands::logical_files::download_manifest(
        client,
        &media,
        Some(&source.file_id),
        Some(target_channel_id),
    )
    .await?;
    if !source.matches_move_destination(&destination, target_channel_id) {
        return Err("The destination already contains a conflicting file manifest. The source was preserved.".into());
    }

    let ids: Vec<i32> = destination
        .chunks
        .iter()
        .map(|chunk| chunk.message_id as i32)
        .collect();
    let sizes: HashMap<i32, u64> = get_messages_in_batches(client, peer, &ids)
        .await?
        .into_iter()
        .flatten()
        .filter_map(|message| match message.media() {
            Some(Media::Document(document)) => Some((message.id(), document.size() as u64)),
            _ => None,
        })
        .collect();
    if destination
        .chunks
        .iter()
        .any(|chunk| sizes.get(&(chunk.message_id as i32)) != Some(&chunk.size))
    {
        return Err("The existing destination is incomplete. The source was preserved.".into());
    }
    Ok(Some(destination))
}

async fn upload_logical_manifest_document(
    client: &grammers_client::Client,
    app_handle: &tauri::AppHandle,
    manifest: &crate::commands::logical_files::LogicalFileManifestV1,
    peer: &Peer,
) -> Result<i64, String> {
    let (temp_path, manifest_size) =
        crate::commands::logical_files::write_manifest_temp(app_handle, manifest).await?;
    let file_name = crate::commands::logical_files::manifest_file_name(&manifest.file_id);
    let caption = crate::commands::logical_files::manifest_caption(&manifest.file_id);

    let result = async {
        let mut file = tokio::fs::File::open(&temp_path)
            .await
            .map_err(|e| format!("Failed to open staged TeraRelay manifest: {e}"))?;
        let uploaded = client
            .upload_stream(&mut file, manifest_size as usize, file_name)
            .await
            .map_err(map_error)?;
        let message = InputMessage::new().text(caption).file(uploaded);
        let sent = client
            .send_message(peer, message)
            .await
            .map_err(map_error)?;
        Ok(sent.id() as i64)
    }
    .await;

    let _ = tokio::fs::remove_file(&temp_path).await;
    result
}

/// Display name of a message: caption if set (rename mechanism), else the
/// document's filename attribute. Mirrors the listing logic in cmd_get_files.
fn message_display_name(msg: &grammers_client::types::Message) -> String {
    let caption = msg.text();
    if !caption.is_empty() {
        return caption.to_string();
    }
    match msg.media() {
        Some(Media::Document(d)) => d.name().to_string(),
        _ => String::new(),
    }
}

/// Scans the chat for part messages matching (base, total).
/// Returns part index -> (message id, document size, optional SHA-256).
/// Same O(n) cost as the folder listing.
fn legacy_source_part_matches(
    expected_size: u64,
    expected_hash: Option<&str>,
    actual_size: u64,
    actual_hash: Option<&str>,
    owned: bool,
) -> Result<(), String> {
    let hash_agrees = match (expected_hash, actual_hash) {
        (Some(a), Some(b)) => a == b,
        (_, None) => owned,
        _ => false,
    };
    if expected_size == actual_size && hash_agrees {
        Ok(())
    } else {
        Err("A different or unverified multipart file already uses this filename. Choose another filename before uploading.".to_string())
    }
}

fn insert_part_candidate(
    found: &mut HashMap<u32, (i32, u64, Option<String>)>,
    index: u32,
    candidate: (i32, u64, Option<String>),
    reject_conflicts: bool,
) -> Result<(), String> {
    if let Some(existing) = found.get(&index) {
        let same_data = existing.1 == candidate.1
            && match (&existing.2, &candidate.2) {
                (Some(a), Some(b)) => a == b,
                _ => false,
            };
        if reject_conflicts && existing.0 != candidate.0 && !same_data {
            return Err(format!(
                "Multipart part {index} has conflicting versions with the same filename. Cannot safely combine these parts; use the original logical file or upload with a different filename."
            ));
        }
    } else {
        found.insert(index, candidate);
    }
    Ok(())
}

async fn find_parts(
    client: &grammers_client::Client,
    peer: &Peer,
    base: &str,
    total: u32,
    reject_conflicts: bool,
) -> Result<HashMap<u32, (i32, u64, Option<String>)>, String> {
    let mut found: HashMap<u32, (i32, u64, Option<String>)> = HashMap::new();
    let mut msgs = client.iter_messages(peer);
    while let Some(m) = msgs.next().await.map_err(|e| e.to_string())? {
        let doc_size = match m.media() {
            Some(Media::Document(d)) => d.size() as u64,
            _ => continue,
        };
        if let Some((b, i, t, hash)) = parse_part_name(&message_display_name(&m)) {
            if b == base && t == total {
                insert_part_candidate(
                    &mut found,
                    i,
                    (m.id(), doc_size, hash.map(str::to_string)),
                    reject_conflicts,
                )?;
                // Explicit manifest uploads can select the newest candidates.
                // Legacy reconstruction must scan older duplicates as well.
                if !reject_conflicts && found.len() == total as usize {
                    break;
                }
            }
        }
    }
    Ok(found)
}

/// Decides which parts still need uploading given what already exists on
/// Telegram (upload resume). A part is reusable when its size matches the
/// expected size exactly; wrong-size parts are deleted and re-uploaded.
/// Returns (part indices to upload, message ids to delete, bytes already done).
/// ponytail: same name + same part layout => same file; a remote part can't
/// be re-hashed without downloading it, so size is the resume criterion.
fn parts_to_upload(
    size: u64,
    part_size: u64,
    total: u32,
    existing: &HashMap<u32, (i32, u64, Option<String>)>,
) -> (Vec<u32>, Vec<i32>, u64) {
    let mut to_upload = Vec::new();
    let mut to_delete = Vec::new();
    let mut done_bytes: u64 = 0;
    for idx in 1..=total {
        let expected = part_size.min(size - (idx as u64 - 1) * part_size);
        match existing.get(&idx) {
            Some((_, sz, _)) if *sz == expected => done_bytes += expected,
            Some((id, _, _)) => {
                to_delete.push(*id);
                to_upload.push(idx);
            }
            None => to_upload.push(idx),
        }
    }
    (to_upload, to_delete, done_bytes)
}

/// Resolves a message id to the ordered message ids making up the file:
/// [message_id] for regular files, all sibling ".tgdpart" messages (sorted by
/// part index) for split files. With require_complete, errors if a part is
/// missing; otherwise returns whatever parts exist (used by delete).
fn ordered_part_ids(
    base: &str,
    total: u32,
    found: &HashMap<u32, (i32, u64, Option<String>)>,
    require_complete: bool,
) -> Result<Vec<i32>, String> {
    // Allocate and iterate only actual messages, never an untrusted caption's
    // declared total (which can now contain more than three digits).
    let mut parts: Vec<_> = found.iter().collect();
    parts.sort_unstable_by_key(|(index, _)| **index);
    if require_complete {
        for (position, (index, _)) in parts.iter().enumerate() {
            let expected = position as u64 + 1;
            if u64::from(**index) != expected {
                return Err(format!(
                    "Split file '{}': part {}/{} is missing",
                    base, expected, total
                ));
            }
        }
        if parts.len() as u64 != u64::from(total) {
            return Err(format!(
                "Split file '{}': part {}/{} is missing",
                base,
                parts.len() as u64 + 1,
                total
            ));
        }
    }
    Ok(parts.into_iter().map(|(_, (id, _, _))| *id).collect())
}

/// Resolve legacy multipart media through Telegram's server-side caption
/// search before falling back to a linear history walk. Every accepted result
/// still passes the exact part-name, count, order, and collision checks used by
/// the legacy resolver; incomplete search results are never served.
async fn find_parts_for_streaming(
    client: &grammers_client::Client,
    peer: &Peer,
    base: &str,
    total: u32,
) -> Result<Option<Vec<i32>>, String> {
    if base.trim().chars().count() < 3 {
        return Ok(None);
    }

    let mut found: HashMap<u32, (i32, u64, Option<String>)> = HashMap::new();
    let mut messages = client
        .search_messages(peer)
        .query(base)
        .filter(tl::enums::MessagesFilter::InputMessagesFilterDocument);

    loop {
        let message = match messages.next().await {
            Ok(Some(message)) => message,
            Ok(None) => break,
            Err(error) => {
                log::debug!(
                    "Telegram caption search unavailable for multipart playback; falling back to history scan: {error}"
                );
                return Ok(None);
            }
        };
        let size = match message.media() {
            Some(Media::Document(document)) => u64::try_from(document.size())
                .map_err(|_| "Invalid Telegram document size".to_string())?,
            _ => continue,
        };
        if let Some((candidate_base, index, candidate_total, hash)) =
            parse_part_name(&message_display_name(&message))
        {
            if candidate_base == base && candidate_total == total {
                insert_part_candidate(
                    &mut found,
                    index,
                    (message.id(), size, hash.map(str::to_string)),
                    true,
                )?;
            }
        }
    }

    if found.len() != total as usize {
        return Ok(None);
    }

    match ordered_part_ids(base, total, &found, true) {
        Ok(ids) => Ok(Some(ids)),
        Err(error) => Err(error),
    }
}

pub(crate) async fn resolve_parts(
    client: &grammers_client::Client,
    peer: &Peer,
    message_id: i32,
    require_complete: bool,
) -> Result<Vec<i32>, String> {
    let messages = client
        .get_messages_by_id(peer, &[message_id])
        .await
        .map_err(|e| e.to_string())?;
    let msg = messages
        .into_iter()
        .flatten()
        .next()
        .ok_or_else(|| "Message not found".to_string())?;
    let name = message_display_name(&msg);
    let (base, _, total, _) = match parse_part_name(&name) {
        Some(p) => p,
        None => return Ok(vec![message_id]),
    };

    if require_complete {
        if let Some(ids) = find_parts_for_streaming(client, peer, base, total).await? {
            return Ok(ids);
        }
    }

    let found = find_parts(client, peer, base, total, true).await?;
    ordered_part_ids(base, total, &found, require_complete)
}

#[tauri::command]
#[expect(
    clippy::too_many_arguments,
    reason = "Tauri IPC command arguments and injected states are frontend API contracts"
)]
pub async fn initiate_upload(
    path: String,
    folder_id: Option<i64>,
    transfer_id: Option<String>,
    transfer_engine: Option<String>,
    app_handle: tauri::AppHandle,
    state: State<'_, TelegramState>,
    tdlib_state: State<'_, crate::tdlib_fast::TdlibFastState>,
    db_pool: State<'_, DbConnection>,
    bw_state: State<'_, Arc<BandwidthManager>>,
    net_config: State<'_, std::sync::Arc<NetworkConfig>>,
) -> Result<UploadFileResult, String> {
    crate::upload_service::start_foreground_service();
    cmd_upload_file(
        path,
        folder_id,
        transfer_id,
        transfer_engine,
        None,
        None,
        None,
        None,
        None,
        app_handle,
        state,
        tdlib_state,
        db_pool,
        bw_state,
        net_config,
    )
    .await
}

#[tauri::command]
pub async fn cmd_rename_file(
    message_id: i32,
    folder_id: Option<i64>,
    new_name: String,
    app_handle: tauri::AppHandle,
    state: State<'_, TelegramState>,
    db_pool: State<'_, DbConnection>,
) -> Result<bool, String> {
    let logical_manifest = {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        crate::commands::logical_channels::ensure_channel_can_upload(&conn, folder_id)?;
        if let Some(backing_channel_id) = folder_id {
            match crate::commands::logical_channels::logical_channel_id_for_backing(
                &conn,
                backing_channel_id,
            )? {
                Some(logical_channel_id) => {
                    crate::commands::logical_files::cached_manifest_for_first_message(
                        &conn,
                        &logical_channel_id,
                        message_id as i64,
                    )?
                }
                None => None,
            }
        } else {
            None
        }
    };

    // A shared view must never rename or delete a message owned by another
    // view, even if a caller supplies a valid physical Telegram message ID.
    if folder_id.is_some_and(|id| id < 0) && logical_manifest.is_none() {
        return Err("This file does not belong to the selected shared TeraRelay channel. Refresh and retry.".into());
    }

    let client_opt = { state.client.lock().await.clone() };
    #[cfg(debug_assertions)]
    if client_opt.is_none() {
        log::info!("[MOCK] Renamed message {} to {}", message_id, new_name);
        if crate::commands::qa_feature_a::enabled() {
            if let Some(backing_channel_id) = folder_id {
                let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
                crate::commands::qa_feature_a::rename_file(
                    &conn,
                    backing_channel_id,
                    message_id,
                    &new_name,
                )?;
            }
        }
        return Ok(true);
    }
    let client = client_opt.ok_or_else(|| "Client not connected".to_string())?;

    let peer = resolve_peer(&client, folder_id, &state.peer_cache).await?;

    if let Some(mut manifest) = logical_manifest {
        let old_manifest_ids =
            find_logical_manifest_message_ids(&client, &peer, &manifest.file_id).await?;
        manifest.original_name = new_name;

        let new_manifest_message_id =
            upload_logical_manifest_document(&client, &app_handle, &manifest, &peer).await?;

        let stale_manifest_ids: Vec<i32> = old_manifest_ids
            .into_iter()
            .filter(|id| *id != new_manifest_message_id as i32)
            .collect();
        if !stale_manifest_ids.is_empty() {
            if let Err(error) = client.delete_messages(&peer, &stale_manifest_ids).await {
                // The newest manifest is authoritative and listing ignores older
                // duplicates after seeing it, so cleanup failure is recoverable.
                log::warn!(
                    "Logical rename published the new manifest but could not remove {} stale manifest(s): {}",
                    stale_manifest_ids.len(),
                    error
                );
            }
        }

        let persist_result = {
            let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
            crate::commands::logical_files::persist_manifest(&conn, &manifest)
        };
        if let Err(error) = persist_result {
            log::warn!(
                "Logical rename succeeded remotely but local manifest cache update failed: {}",
                error
            );
        }
        return Ok(true);
    }

    // Verify the message exists before attempting to edit it.
    // This avoids a cryptic MESSAGE_ID_INVALID RPC error when the message
    // was moved (forwarded → new ID) or deleted since the file list was loaded.
    let messages = client
        .get_messages_by_id(&peer, &[message_id])
        .await
        .map_err(|e| format!("Failed to fetch message for rename: {}", e))?;
    let msg = match messages.iter().flatten().next() {
        Some(m) => m,
        None => return Err(format!(
            "Message {} not found in folder {:?}. The file may have been moved or deleted. Please refresh the folder.",
            message_id, folder_id
        )),
    };

    // Split files: rewrite every part's caption, preserving the part suffix
    // and its checksum
    let edits: Vec<(i32, String)> = if parse_part_name(&message_display_name(msg)).is_some() {
        let ids = resolve_parts(&client, &peer, message_id, true).await?;
        let part_msgs = client
            .get_messages_by_id(&peer, &ids)
            .await
            .map_err(|e| e.to_string())?;
        let mut edits = Vec::with_capacity(ids.len());
        for m in part_msgs.iter().flatten() {
            let name = message_display_name(m);
            let (_, idx, total, hash) = parse_part_name(&name).ok_or_else(|| {
                "A part of this file lost its name. Please refresh the folder.".to_string()
            })?;
            edits.push((m.id(), split_part_caption(&new_name, idx, total, hash)));
        }
        edits
    } else {
        vec![(message_id, new_name)]
    };

    let input_peer = match &peer {
        Peer::User(u) => {
            let (id, access_hash) = match &u.raw {
                tl::enums::User::User(usr) => (usr.id, usr.access_hash.unwrap_or(0)),
                tl::enums::User::Empty(usr) => (usr.id, 0),
            };
            tl::enums::InputPeer::User(tl::types::InputPeerUser {
                user_id: id,
                access_hash,
            })
        }
        Peer::Channel(c) => tl::enums::InputPeer::Channel(tl::types::InputPeerChannel {
            channel_id: c.raw.id,
            access_hash: c.raw.access_hash.ok_or("No access hash for channel")?,
        }),
        _ => return Err("Unsupported peer type".to_string()),
    };

    for (id, caption) in edits {
        client
            .invoke(&tl::functions::messages::EditMessage {
                peer: input_peer.clone(),
                id,
                no_webpage: false,
                invert_media: false,
                message: Some(caption),
                media: None,
                reply_markup: None,
                entities: None,
                schedule_date: None,
                quick_reply_shortcut_id: None,
                schedule_repeat_period: None,
            })
            .await
            .map_err(|e| format!("Failed to rename file: {}", e))?;
    }

    Ok(true)
}

#[tauri::command]
pub async fn cmd_delete_file(
    message_id: i32,
    folder_id: Option<i64>,
    state: State<'_, TelegramState>,
    db_pool: State<'_, DbConnection>,
) -> Result<bool, String> {
    if crate::commands::qa_feature_a::enabled() {
        if let Some(backing_channel_id) = folder_id {
            let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
            crate::commands::qa_feature_a::delete_file(&conn, backing_channel_id, message_id)?;
            return Ok(true);
        }
    }
    delete_file_inner(message_id, folder_id, state.inner(), db_pool.inner()).await
}

pub(crate) async fn delete_file_inner(
    message_id: i32,
    folder_id: Option<i64>,
    state: &TelegramState,
    db_pool: &DbConnection,
) -> Result<bool, String> {
    let logical_manifest = {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        crate::commands::logical_channels::ensure_channel_can_upload(&conn, folder_id)?;
        if let Some(backing_channel_id) = folder_id {
            match crate::commands::logical_channels::logical_channel_id_for_backing(
                &conn,
                backing_channel_id,
            )? {
                Some(logical_channel_id) => {
                    crate::commands::logical_files::cached_manifest_for_first_message(
                        &conn,
                        &logical_channel_id,
                        message_id as i64,
                    )?
                }
                None => None,
            }
        } else {
            None
        }
    };

    // A shared view must never rename or delete a message owned by another
    // view, even if a caller supplies a valid physical Telegram message ID.
    if folder_id.is_some_and(|id| id < 0) && logical_manifest.is_none() {
        return Err("This file does not belong to the selected shared TeraRelay channel. Refresh and retry.".into());
    }

    let client_opt = { state.client.lock().await.clone() };
    #[cfg(debug_assertions)]
    if client_opt.is_none() {
        log::info!(
            "[MOCK] Deleted message {} from folder {:?}",
            message_id,
            folder_id
        );
        if crate::commands::qa_feature_a::enabled() {
            if let Some(backing_channel_id) = folder_id {
                let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
                crate::commands::qa_feature_a::delete_file(&conn, backing_channel_id, message_id)?;
            }
        }
        return Ok(true);
    }
    let client = client_opt.ok_or_else(|| "Client not connected".to_string())?;

    let peer = resolve_peer(&client, folder_id, &state.peer_cache).await?;

    if let Some(manifest) = logical_manifest {
        let mut delete_ids: Vec<i32> = manifest
            .chunks
            .iter()
            .map(|chunk| chunk.message_id as i32)
            .collect();
        delete_ids
            .extend(find_logical_manifest_message_ids(&client, &peer, &manifest.file_id).await?);
        delete_ids.sort_unstable();
        delete_ids.dedup();

        if !delete_ids.is_empty() {
            client
                .delete_messages(&peer, &delete_ids)
                .await
                .map_err(|e| format!("Failed to delete logical file storage: {e}"))?;
        }

        let cache_result = {
            let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
            crate::commands::logical_files::delete_cached_file(&conn, &manifest.file_id)
        };
        if let Err(error) = cache_result {
            // Remote state is authoritative; a future channel refresh will drop
            // the stale local row because no manifest is present remotely.
            log::warn!(
                "Logical file deleted remotely but local cache cleanup failed: {}",
                error
            );
        }
        return Ok(true);
    }

    // Verify the message exists before attempting to delete it.
    // This avoids a cryptic MESSAGE_ID_INVALID RPC error when the message
    // was already moved or deleted since the file list was loaded.
    let messages = client
        .get_messages_by_id(&peer, &[message_id])
        .await
        .map_err(|e| format!("Failed to fetch message for delete: {}", e))?;
    if messages.iter().flatten().next().is_none() {
        return Err(format!(
            "Message {} not found in folder {:?}. The file may have already been moved or deleted. Please refresh the folder.",
            message_id, folder_id
        ));
    }

    // Split files: delete every part (tolerating already-missing ones)
    let part_ids = resolve_parts(&client, &peer, message_id, false).await?;
    client
        .delete_messages(&peer, &part_ids)
        .await
        .map_err(|e| e.to_string())?;
    Ok(true)
}

fn download_throttle_delay(
    received: u64,
    confirmed: u64,
    elapsed: f64,
    limit: u64,
) -> std::time::Duration {
    if limit == 0 {
        return std::time::Duration::ZERO;
    }
    let network_bytes = received.saturating_sub(confirmed);
    let seconds = (network_bytes as f64 / limit as f64 - elapsed.max(0.001)).clamp(0.0, 5.0);
    std::time::Duration::from_secs_f64(seconds)
}

/// An error stops new work, but in-flight workers unwind before output reuse.
async fn drain_download_tasks<S, F, Fut>(
    stream: S,
    limit: usize,
    mut operation: F,
) -> Result<(), String>
where
    S: futures::Stream,
    F: FnMut(S::Item) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    use futures::StreamExt;
    let failure = std::sync::Mutex::new(None);
    stream
        .for_each_concurrent(limit, |item| {
            let task = operation(item);
            let failure = &failure;
            async move {
                if failure.lock().unwrap().is_some() {
                    return;
                }
                if let Err(error) = task.await {
                    let mut first = failure.lock().unwrap();
                    if first.is_none() {
                        *first = Some(error);
                    }
                }
            }
        })
        .await;
    match failure.into_inner().unwrap() {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Best-effort durable checkpoint for fully written bytes when a part stops
/// early (pause, cancel, or error). The bytes are already on disk, so keeping
/// them lets the next attempt continue from the pause point instead of rewinding
/// to the previous 16 MiB batch boundary.
async fn confirm_partial_progress(
    output: &crate::download_output::DownloadOutput,
    region_start: u64,
    unconfirmed_start: u64,
    written: u64,
) {
    if written > unconfirmed_start {
        let _ = output
            .confirm_region(
                region_start + unconfirmed_start,
                written - unconfirmed_start,
            )
            .await;
    }
}

/// Downloads one part into its byte region [region_start, region_start + expected_len)
/// of the destination file, with per-chunk cancellation, retry and throttling.
#[expect(
    clippy::too_many_arguments,
    reason = "Split-part worker carries explicit byte region, integrity and cancellation context"
)]
async fn download_part_to_region(
    client: &grammers_client::Client,
    media: &Media,
    save_path: &str,
    region_start: u64,
    expected_len: u64,
    expected_hash: Option<&str>,
    part_no: usize,
    part_count: usize,
    counter: &std::sync::Arc<std::sync::atomic::AtomicU64>,
    cancelled: &std::sync::Arc<tokio::sync::RwLock<std::collections::HashSet<String>>>,
    tid: &str,
    net_config: &NetworkConfig,
    started: std::time::Instant,
    confirmed: u64,
    output: &crate::download_output::DownloadOutput,
) -> Result<(), String> {
    const CONFIRM_BATCH_BYTES: u64 = CONFIRM_BATCH_CHUNKS * (BOOST_DOWNLOAD_CHUNK_SIZE as u64);

    // Resume from the longest durable prefix of this part. Confirmed regions are
    // an in-order prefix because a batch is committed only after every chunk in
    // it is written. Starting at chunk zero again re-downloaded an entire 2 GB
    // part when the user paused a few percent into it.
    let mut written: u64 = 0;
    let mut skip_chunks: u64 = 0;
    while written < expected_len {
        let len = (expected_len - written).min(BOOST_DOWNLOAD_CHUNK_SIZE as u64);
        if !output.is_region_confirmed(region_start + written, len) {
            break;
        }
        skip_chunks += 1;
        written += len;
    }
    let skip_chunks = i32::try_from(skip_chunks)
        .map_err(|_| "Download part chunk offset overflow".to_string())?;

    let mut download_iter = client
        .iter_download(media)
        .chunk_size(BOOST_DOWNLOAD_CHUNK_SIZE)
        .skip_chunks(skip_chunks);
    let mut retry_budget = net_config.retry_attempts();
    let mut unconfirmed_start = written;

    while let Some(chunk) = download_iter.next().await.transpose() {
        if cancelled.read().await.contains(tid) {
            confirm_partial_progress(output, region_start, unconfirmed_start, written).await;
            return Err("Transfer cancelled".to_string());
        }
        let bytes = match chunk {
            Ok(b) => {
                retry_budget = net_config.retry_attempts();
                b
            }
            Err(e) => {
                let err = map_error(&e);
                if let Some(delay) = transfer_retry_delay(
                    &err,
                    net_config.should_respect_flood_wait(),
                    &mut retry_budget,
                    net_config.retry_attempts(),
                    net_config.retry_base_backoff_ms(),
                    net_config.retry_max_backoff_ms(),
                ) {
                    if let Err(error) = wait_for_transfer_retry(delay, cancelled, tid).await {
                        confirm_partial_progress(output, region_start, unconfirmed_start, written)
                            .await;
                        return Err(error);
                    }
                    continue;
                }
                return Err(format!("Download chunk error: {err}"));
            }
        };
        output.write_region(region_start + written, &bytes).await?;
        written += bytes.len() as u64;
        let total_so_far = counter
            .fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed)
            + bytes.len() as u64;

        // Commit a durable checkpoint every 16 MiB so pause/resume loses at
        // most the batch that was in flight.
        if written - unconfirmed_start >= CONFIRM_BATCH_BYTES {
            output
                .confirm_region(
                    region_start + unconfirmed_start,
                    written - unconfirmed_start,
                )
                .await?;
            unconfirmed_start = written;
        }

        let delay = download_throttle_delay(
            total_so_far,
            confirmed,
            started.elapsed().as_secs_f64(),
            net_config.download_limit_bytes_per_sec(),
        );
        if !delay.is_zero() {
            if let Err(error) = wait_for_transfer_retry(delay, cancelled, tid).await {
                confirm_partial_progress(output, region_start, unconfirmed_start, written).await;
                return Err(error);
            }
        }
    }

    if expected_len > 0 && written != expected_len {
        confirm_partial_progress(output, region_start, unconfirmed_start, written).await;
        return Err(format!(
            "Incomplete download of part {}/{}: expected {} bytes, received {} bytes",
            part_no, part_count, expected_len, written
        ));
    }
    if written > unconfirmed_start {
        output
            .confirm_region(
                region_start + unconfirmed_start,
                written - unconfirmed_start,
            )
            .await?;
    }

    // The journal proves the already-confirmed prefix is intact, and the fresh
    // suffix was just written. Hash the assembled part from disk once so the
    // manifest checksum still covers every byte after a resumed download.
    if let Some(expected) = expected_hash {
        let actual =
            crate::commands::transfers::hash_file_range(save_path, region_start, expected_len)
                .await?;
        if actual != expected {
            return Err(format!(
                "Corrupted part {}/{}: checksum mismatch (the stored data does not match what was uploaded)",
                part_no, part_count
            ));
        }
    }

    Ok(())
}

/// Downloads all parts of a split file concurrently into a preallocated
/// destination file. Progress and speed are reported by a single 250ms task
/// reading the shared byte counter, so they stay accurate regardless of how
/// the parts interleave. Returns the total bytes downloaded.
#[expect(
    clippy::too_many_arguments,
    reason = "Parallel transfer orchestration keeps explicit progress and cancellation context"
)]
async fn download_parts_parallel(
    client: &grammers_client::Client,
    cancelled: &std::sync::Arc<tokio::sync::RwLock<std::collections::HashSet<String>>>,
    net_config: &NetworkConfig,
    app_handle: &tauri::AppHandle,
    tid: &str,
    save_path: &str,
    parts: &[(Media, Option<u64>, Option<String>)],
    total_size: u64,
    output: &crate::download_output::DownloadOutput,
) -> Result<u64, String> {
    // Byte regions per part; every split part is a document with a known size
    let mut jobs: Vec<(usize, &Media, u64, u64, Option<&str>)> = Vec::with_capacity(parts.len());
    let mut region_start: u64 = 0;
    for (i, (media, expected, hash)) in parts.iter().enumerate() {
        let len = expected.ok_or_else(|| "Split part without a known size".to_string())?;
        jobs.push((i, media, region_start, len, hash.as_deref()));
        region_start += len;
    }

    // Preallocate so each part can write straight into its region
    let file = tokio::fs::OpenOptions::new()
        .write(true)
        .open(save_path)
        .await
        .map_err(|e| e.to_string())?;
    file.set_len(total_size).await.map_err(|e| e.to_string())?;
    drop(file);

    let confirmed = output.confirmed_bytes();
    let counter = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(confirmed));
    let started = std::time::Instant::now();

    let emitter = if !tid.is_empty() {
        let emit_counter = counter.clone();
        let emit_tid = tid.to_string();
        let emit_handle = app_handle.clone();
        Some(tokio::spawn(async move {
            let mut progress =
                DownloadProgress::new(emit_counter.load(std::sync::atomic::Ordering::Relaxed));
            let mut last_time = std::time::Instant::now();
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                let current = emit_counter.load(std::sync::atomic::Ordering::Relaxed);
                let now = std::time::Instant::now();
                let dt = now.duration_since(last_time).as_secs_f64();
                let (percent, speed) = progress.update(current, total_size, dt);
                let _ = emit_handle.emit(
                    "download-progress",
                    ProgressPayload {
                        id: emit_tid.clone(),
                        percent,
                        uploaded_bytes: current,
                        total_bytes: total_size,
                        speed_bytes_per_sec: speed,
                    },
                );
                last_time = now;
                if current >= total_size {
                    break;
                }
            }
        }))
    } else {
        None
    };

    let part_count = parts.len();
    let result = drain_download_tasks(
        futures::stream::iter(jobs),
        download_parallel_parts(),
        |(i, media, start, len, hash)| {
            let counter = counter.clone();
            let cancelled = cancelled.clone();
            async move {
                if output.is_region_confirmed(start, len) {
                    return Ok(());
                }
                download_part_to_region(
                    client,
                    media,
                    save_path,
                    start,
                    len,
                    hash,
                    i + 1,
                    part_count,
                    &counter,
                    &cancelled,
                    tid,
                    net_config,
                    started,
                    confirmed,
                    output,
                )
                .await
            }
        },
    )
    .await;

    if let Some(t) = emitter {
        t.abort();
    }
    result?;

    Ok(counter.load(std::sync::atomic::Ordering::Relaxed))
}

const BOOST_DOWNLOAD_CHUNK_SIZE: i32 = 512 * 1024;
const BOOST_DOWNLOAD_WORKERS: usize = 4;
// Keep raw upload.getFile responses below the pinned Grammers MTProto inner-message
// ceiling after rpc_result/upload.file framing. With precise=false Telegram also
// requires the 1 MiB download window to be evenly divisible by limit, so 512 KiB
// is the largest valid value below this Grammers decoder ceiling.
const BOOST_RAW_DOWNLOAD_CHUNK_SIZE: i32 = 512 * 1024;
const BOOST_DOWNLOAD_INITIAL_LANES: usize = 4;
const BOOST_DOWNLOAD_MAX_LANES: usize = 8;
const BOOST_DOWNLOAD_ADAPT_CHUNKS: u64 = 32;
const CONFIRM_BATCH_CHUNKS: u64 = 32;

fn boost_download_workers() -> usize {
    std::env::var("TERARELAY_BOOST_DOWNLOAD_WORKERS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| (1..=BOOST_DOWNLOAD_MAX_LANES).contains(value))
        .unwrap_or(BOOST_DOWNLOAD_WORKERS)
}

fn boost_transport_label(raw_lanes: bool) -> &'static str {
    if raw_lanes {
        "boost-raw"
    } else {
        "boost-shared"
    }
}

const BOOST_DOWNLOAD_CONNECT_ATTEMPTS: usize = 3;
const BOOST_DOWNLOAD_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);
const BOOST_DOWNLOAD_CONNECT_RETRY_DELAY: std::time::Duration =
    std::time::Duration::from_millis(400);
const BOOST_DOWNLOAD_POOL_DEADLINE: std::time::Duration = std::time::Duration::from_secs(25);

fn boost_connect_retry_delay(error: &str) -> std::time::Duration {
    error
        .strip_prefix("FLOOD_WAIT_")
        .and_then(|seconds| seconds.parse::<u64>().ok())
        .map(|seconds| std::time::Duration::from_secs(seconds.clamp(1, 10)))
        .unwrap_or(BOOST_DOWNLOAD_CONNECT_RETRY_DELAY)
}

fn boost_download_connection_limit() -> usize {
    std::env::var("TERARELAY_BOOST_DOWNLOAD_CONNECTIONS")
        .or_else(|_| std::env::var("TERARELAY_BOOST_DOWNLOAD_LANES"))
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| (1..=BOOST_DOWNLOAD_MAX_LANES).contains(value))
        .unwrap_or(BOOST_DOWNLOAD_MAX_LANES)
}

type SharedDownloadSender = SharedUploadSender;

struct DownloadLanePool {
    lanes: Vec<SharedDownloadSender>,
    dc_id: i32,
    endpoint: std::net::SocketAddr,
}

fn boost_document_location(media: &Media) -> Result<(i32, tl::enums::InputFileLocation), String> {
    let Media::Document(document) = media else {
        return Err("TeraRelay Boost raw lanes require a Telegram document".to_string());
    };
    let Some(tl::enums::Document::Document(raw)) = document.raw.document.as_ref() else {
        return Err("Telegram document metadata is unavailable".to_string());
    };
    Ok((
        raw.dc_id,
        tl::types::InputDocumentFileLocation {
            id: raw.id,
            access_hash: raw.access_hash,
            file_reference: raw.file_reference.clone(),
            thumb_size: String::new(),
        }
        .into(),
    ))
}

async fn ensure_transfer_dc_authorized(
    main_client: &grammers_client::Client,
    state: &TelegramState,
    dc_id: i32,
) -> Result<(), String> {
    let source = state
        .session
        .lock()
        .await
        .clone()
        .ok_or_else(|| "Telegram session is not available".to_string())?;
    if source
        .dc_option(dc_id)
        .and_then(|option| option.auth_key)
        .is_some()
    {
        return Ok(());
    }

    if dc_id == source.home_dc_id() {
        return Err(format!("Telegram home DC {dc_id} has no authorization key"));
    }

    // This is Telegram's normal cross-DC authorization copy. It uses the
    // already logged-in account and never starts a phone/code/QR/2FA flow.
    let exported = main_client
        .invoke(&tl::functions::auth::ExportAuthorization { dc_id })
        .await
        .map_err(map_error)?;
    let tl::enums::auth::ExportedAuthorization::Authorization(exported) = exported;
    main_client
        .invoke_in_dc(
            dc_id,
            &tl::functions::auth::ImportAuthorization {
                id: exported.id,
                bytes: exported.bytes,
            },
        )
        .await
        .map_err(map_error)?;

    let refreshed = state
        .session
        .lock()
        .await
        .clone()
        .ok_or_else(|| "Telegram session disappeared while authorizing media DC".to_string())?;
    if refreshed
        .dc_option(dc_id)
        .and_then(|option| option.auth_key)
        .is_none()
    {
        return Err(format!(
            "Telegram media DC {dc_id} was authorized but its transfer key was not persisted"
        ));
    }
    Ok(())
}

async fn connect_boost_download_lane(
    lane_index: usize,
    endpoint: std::net::SocketAddr,
    proxy_url: Option<String>,
    auth_key: [u8; 256],
    api_id: i32,
    params: &ConnectionParams,
    pool_deadline: tokio::time::Instant,
) -> Result<RawUploadSender, String> {
    let mut last_error = String::new();
    for attempt in 1..=BOOST_DOWNLOAD_CONNECT_ATTEMPTS {
        if tokio::time::Instant::now() >= pool_deadline {
            break;
        }
        let proxy = proxy_url.clone();
        let device_model = params.device_model.clone();
        let system_version = params.system_version.clone();
        let app_version = params.app_version.clone();
        let system_lang_code = params.system_lang_code.clone();
        let lang_code = params.lang_code.clone();
        let result = tokio::time::timeout(BOOST_DOWNLOAD_CONNECT_TIMEOUT, async move {
            let server = if let Some(proxy) = proxy {
                ServerAddr::Proxied {
                    address: endpoint,
                    proxy,
                }
            } else {
                ServerAddr::Tcp { address: endpoint }
            };
            let mut sender = connect_with_auth(transport::Full::new(), server, auth_key)
                .await
                .map_err(map_error)?;
            let init = tl::functions::InvokeWithLayer {
                layer: tl::LAYER,
                query: tl::functions::InitConnection {
                    api_id,
                    device_model,
                    system_version,
                    app_version,
                    system_lang_code,
                    lang_pack: "".into(),
                    lang_code,
                    proxy: None,
                    params: None,
                    query: tl::functions::help::GetConfig {},
                },
            };
            sender.invoke(&init).await.map_err(map_error)?;
            Ok::<RawUploadSender, String>(sender)
        })
        .await;

        match result {
            Ok(Ok(sender)) => return Ok(sender),
            Ok(Err(error)) => {
                last_error = error.clone();
                log::warn!(
                    "TeraRelay Boost download lane {} attempt {}/{} failed: {}",
                    lane_index + 1,
                    attempt,
                    BOOST_DOWNLOAD_CONNECT_ATTEMPTS,
                    error
                );
            }
            Err(_) => {
                last_error = format!(
                    "connection timed out after {}s",
                    BOOST_DOWNLOAD_CONNECT_TIMEOUT.as_secs()
                );
                log::warn!(
                    "TeraRelay Boost download lane {} attempt {}/{} timed out",
                    lane_index + 1,
                    attempt,
                    BOOST_DOWNLOAD_CONNECT_ATTEMPTS
                );
            }
        }

        if attempt < BOOST_DOWNLOAD_CONNECT_ATTEMPTS {
            tokio::time::sleep(boost_connect_retry_delay(&last_error)).await;
        }
    }

    if last_error.is_empty() {
        Err("connection deadline reached before the lane could connect".to_string())
    } else {
        Err(last_error)
    }
}

async fn build_download_lane_pool(
    main_client: &grammers_client::Client,
    state: &TelegramState,
    media: &Media,
    net_config: &NetworkConfig,
) -> Result<(DownloadLanePool, tl::enums::InputFileLocation), String> {
    let (dc_id, location) = boost_document_location(media)?;
    ensure_transfer_dc_authorized(main_client, state, dc_id).await?;

    let source = state
        .session
        .lock()
        .await
        .clone()
        .ok_or_else(|| "Telegram session is not available".to_string())?;
    let api_id = state
        .api_id
        .lock()
        .await
        .ok_or_else(|| "Telegram API ID is not available".to_string())?;
    let dc = source
        .dc_option(dc_id)
        .ok_or_else(|| format!("Telegram media DC {dc_id} is unavailable in the session"))?;
    let auth_key = dc
        .auth_key
        .ok_or_else(|| format!("Telegram media DC {dc_id} has no authorization key"))?;

    let config = main_client
        .invoke(&tl::functions::help::GetConfig {})
        .await
        .map_err(map_error)?;
    let tl::enums::Config::Config(config) = config;

    let endpoint = config
        .dc_options
        .iter()
        .find_map(|entry| {
            let tl::enums::DcOption::Option(option) = entry;
            if option.id != dc_id || !option.media_only || option.cdn || option.ipv6 {
                return None;
            }
            let ip = option.ip_address.parse::<std::net::Ipv4Addr>().ok()?;
            let port = u16::try_from(option.port).ok()?;
            Some(std::net::SocketAddr::V4(std::net::SocketAddrV4::new(
                ip, port,
            )))
        })
        .or_else(|| {
            config.dc_options.iter().find_map(|entry| {
                let tl::enums::DcOption::Option(option) = entry;
                if option.id != dc_id || option.cdn || option.ipv6 {
                    return None;
                }
                let ip = option.ip_address.parse::<std::net::Ipv4Addr>().ok()?;
                let port = u16::try_from(option.port).ok()?;
                Some(std::net::SocketAddr::V4(std::net::SocketAddrV4::new(
                    ip, port,
                )))
            })
        })
        .unwrap_or(std::net::SocketAddr::V4(dc.ipv4));

    let desired = boost_download_connection_limit();
    let params = ConnectionParams::default();
    let mut lanes = Vec::with_capacity(desired);
    // Every boosted lane must obey the same mandatory proxy as the main
    // Telegram connection. Resolve its host through the OS just once.
    let proxy_url = match net_config.effective_proxy_url_checked()? {
        Some(proxy) => Some(crate::commands::auth::resolve_telegram_proxy_url(proxy).await?),
        None => None,
    };

    // Telegram occasionally drops a TCP handshake to a media DC, and the
    // account session may already occupy one connection. Give every lane its
    // own retry budget so one transient failure cannot collapse the whole pool
    // to the single-connection fallback.
    let pool_deadline = tokio::time::Instant::now() + BOOST_DOWNLOAD_POOL_DEADLINE;
    let lane_results = futures::future::join_all((0..desired).map(|lane_index| {
        connect_boost_download_lane(
            lane_index,
            endpoint,
            proxy_url.clone(),
            auth_key,
            api_id,
            &params,
            pool_deadline,
        )
    }))
    .await;

    let mut last_error = String::new();
    for (lane_index, lane_result) in lane_results.into_iter().enumerate() {
        match lane_result {
            Ok(sender) => lanes.push(Arc::new(tokio::sync::Mutex::new(sender))),
            Err(error) => {
                last_error = error.clone();
                log::warn!(
                    "TeraRelay Boost download lane {} could not connect; keeping {} working lane(s): {}",
                    lane_index + 1,
                    lanes.len(),
                    error
                );
            }
        }
    }

    if lanes.is_empty() {
        return Err(if last_error.is_empty() {
            "No TeraRelay Boost download lanes could be established".to_string()
        } else {
            format!("No TeraRelay Boost download lanes could be established: {last_error}")
        });
    }
    if lanes.len() < desired {
        log::warn!(
            "TeraRelay Boost download pool is partial: {}/{} lanes connected",
            lanes.len(),
            desired
        );
    }

    log::info!(
        "TeraRelay Boost download pool ready: dc={}, lanes={}, endpoint={}",
        dc_id,
        lanes.len(),
        endpoint
    );

    Ok((
        DownloadLanePool {
            lanes,
            dc_id,
            endpoint,
        },
        location,
    ))
}

fn adapt_download_lanes(
    active_lanes: usize,
    max_lanes: usize,
    previous_speed: Option<f64>,
    current_speed: f64,
) -> usize {
    if current_speed <= 0.0 {
        return active_lanes;
    }
    let mut next = active_lanes.clamp(1, max_lanes.max(1));
    match previous_speed {
        None => next = (next + 1).min(max_lanes.max(1)),
        Some(previous) if current_speed >= previous * 0.97 => {
            next = (next + 1).min(max_lanes.max(1))
        }
        Some(previous) if current_speed < previous * 0.85 => next = next.saturating_sub(1).max(1),
        _ => {}
    }
    next
}

async fn wait_for_transfer_retry(
    delay: std::time::Duration,
    cancelled: &Arc<tokio::sync::RwLock<std::collections::HashSet<String>>>,
    tid: &str,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + delay;
    loop {
        if cancelled.read().await.contains(tid) {
            return Err("Transfer cancelled".to_string());
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        tokio::time::sleep(remaining.min(std::time::Duration::from_millis(100))).await;
    }
}

async fn download_boost_chunk_raw(
    sender: SharedDownloadSender,
    location: tl::enums::InputFileLocation,
    offset: u64,
    expected_len: usize,
    net_config: &NetworkConfig,
    cancelled: &Arc<tokio::sync::RwLock<std::collections::HashSet<String>>>,
    tid: &str,
) -> Result<Vec<u8>, String> {
    let mut retries_left = net_config.retry_attempts();

    loop {
        let request = tl::functions::upload::GetFile {
            precise: false,
            cdn_supported: false,
            location: location.clone(),
            offset: i64::try_from(offset)
                .map_err(|_| "Boost download offset is out of range".to_string())?,
            limit: BOOST_RAW_DOWNLOAD_CHUNK_SIZE,
        };

        let result = {
            let mut locked = sender.lock().await;
            locked.invoke(&request).await
        };

        match result {
            Ok(tl::enums::upload::File::File(file)) => {
                if file.bytes.len() != expected_len {
                    return Err(format!(
                        "Incomplete TeraRelay Boost raw chunk at {}: expected {} bytes, received {}",
                        offset,
                        expected_len,
                        file.bytes.len()
                    ));
                }
                return Ok(file.bytes);
            }
            Ok(tl::enums::upload::File::CdnRedirect(_)) => {
                return Err("Telegram unexpectedly redirected a non-CDN Boost request".to_string());
            }
            Err(error) => {
                let mapped = map_error(error);
                if mapped.contains("FILE_REFERENCE") {
                    return Err(mapped);
                }
                let Some(delay) = transfer_retry_delay(
                    &mapped,
                    net_config.should_respect_flood_wait(),
                    &mut retries_left,
                    net_config.retry_attempts(),
                    net_config.retry_base_backoff_ms(),
                    net_config.retry_max_backoff_ms(),
                ) else {
                    return Err(mapped);
                };
                wait_for_transfer_retry(delay, cancelled, tid).await?;
            }
        }
    }
}

/// Existing high-level Grammers parallel downloader retained as a reliability
/// fallback when dedicated Boost lanes cannot be established.
#[expect(
    clippy::too_many_arguments,
    reason = "Legacy shared-client fallback preserves transfer and retry call contracts"
)]
async fn download_single_document_boost_shared_client(
    client: &grammers_client::Client,
    media: &Media,
    save_path: &str,
    expected_len: u64,
    expected_hash: Option<&str>,
    cancelled: &std::sync::Arc<tokio::sync::RwLock<std::collections::HashSet<String>>>,
    net_config: &NetworkConfig,
    app_handle: &tauri::AppHandle,
    tid: &str,
    output: &crate::download_output::DownloadOutput,
) -> Result<u64, String> {
    if expected_len == 0 {
        return Err("TeraRelay Boost requires a known document size".to_string());
    }

    let file = tokio::fs::OpenOptions::new()
        .write(true)
        .open(save_path)
        .await
        .map_err(|e| e.to_string())?;
    file.set_len(expected_len)
        .await
        .map_err(|e| e.to_string())?;
    drop(file);

    let chunk_size = BOOST_DOWNLOAD_CHUNK_SIZE as u64;
    let chunk_count = expected_len.div_ceil(chunk_size);
    let workers = boost_download_workers()
        .min(chunk_count.max(1) as usize)
        .max(1);
    let confirmed = output.confirmed_bytes();
    let counter = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(confirmed));
    let started = std::time::Instant::now();

    log::info!(
        "Download transport: TeraRelay Boost {}, single-document parallel, workers={}, chunks={}, bytes={}",
        boost_transport_label(false),
        workers,
        chunk_count,
        expected_len
    );

    let emitter = if !tid.is_empty() {
        let emit_counter = counter.clone();
        let emit_tid = tid.to_string();
        let emit_handle = app_handle.clone();
        Some(tokio::spawn(async move {
            let mut progress =
                DownloadProgress::new(emit_counter.load(std::sync::atomic::Ordering::Relaxed));
            let mut last_time = std::time::Instant::now();
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                let current = emit_counter.load(std::sync::atomic::Ordering::Relaxed);
                let now = std::time::Instant::now();
                let dt = now.duration_since(last_time).as_secs_f64();
                let (percent, speed) = progress.update(current, expected_len, dt);
                let _ = emit_handle.emit(
                    "download-progress",
                    ProgressPayload {
                        id: emit_tid.clone(),
                        percent,
                        uploaded_bytes: current,
                        total_bytes: expected_len,
                        speed_bytes_per_sec: speed,
                    },
                );
                last_time = now;
                if current >= expected_len {
                    break;
                }
            }
        }))
    } else {
        None
    };

    let result = drain_download_tasks(
        futures::stream::iter((0..chunk_count).step_by(CONFIRM_BATCH_CHUNKS as usize)),
        workers,
        |block_start| {
            let counter = counter.clone();
            async move {
                if cancelled.read().await.contains(tid) {
                    return Err("Transfer cancelled".to_string());
                }

                let block_end = (block_start + CONFIRM_BATCH_CHUNKS).min(chunk_count);
                let region_offset = block_start * chunk_size;
                let region_len =
                    (expected_len - region_offset).min(CONFIRM_BATCH_CHUNKS * chunk_size);
                if output.is_region_confirmed(region_offset, region_len) {
                    return Ok(());
                }
                let (network_tx, mut network_rx) = tokio::sync::mpsc::unbounded_channel::<u64>();
                let mut completed = BTreeMap::new();
                for chunk_index in block_start..block_end {
                    let offset = chunk_index * chunk_size;
                    let expected_chunk_len = (expected_len - offset).min(chunk_size) as usize;
                    let skip = i32::try_from(chunk_index)
                        .map_err(|_| "Boost download chunk index overflow".to_string())?;
                    let mut retries_left = net_config.retry_attempts();

                    let bytes = loop {
                        if cancelled.read().await.contains(tid) {
                            return Err("Transfer cancelled".to_string());
                        }

                        let mut download = client
                            .iter_download(media)
                            .chunk_size(BOOST_DOWNLOAD_CHUNK_SIZE)
                            .skip_chunks(skip);

                        match download.next().await {
                            Ok(Some(bytes)) => break bytes,
                            Ok(None) => {
                                return Err(format!(
                                    "TeraRelay Boost returned no data for chunk {}",
                                    chunk_index + 1
                                ));
                            }
                            Err(error) => {
                                let mapped = map_error(error);
                                let Some(delay) = transfer_retry_delay(
                                    &mapped,
                                    net_config.should_respect_flood_wait(),
                                    &mut retries_left,
                                    net_config.retry_attempts(),
                                    net_config.retry_base_backoff_ms(),
                                    net_config.retry_max_backoff_ms(),
                                ) else {
                                    return Err(format!(
                                        "TeraRelay Boost chunk {} failed: {}",
                                        chunk_index + 1,
                                        mapped
                                    ));
                                };
                                wait_for_transfer_retry(delay, cancelled, tid).await?;
                            }
                        }
                    };

                    if bytes.len() != expected_chunk_len {
                        return Err(format!(
                            "Incomplete TeraRelay Boost chunk {}: expected {} bytes, received {}",
                            chunk_index + 1,
                            expected_chunk_len,
                            bytes.len()
                        ));
                    }

                    let observed = network_tx.send(bytes.len() as u64);
                    observed
                        .map_err(|_| "Boost download observation channel closed".to_string())?;
                    completed.insert(chunk_index, bytes);
                }
                drop(network_tx);
                let mut observation_bytes = 0u64;
                while let Some(network_bytes) = network_rx.recv().await {
                    observation_bytes = observation_bytes.saturating_add(network_bytes);
                }
                let total_so_far = counter
                    .fetch_add(observation_bytes, std::sync::atomic::Ordering::Relaxed)
                    + observation_bytes;
                let delay = download_throttle_delay(
                    total_so_far,
                    confirmed,
                    started.elapsed().as_secs_f64(),
                    net_config.download_limit_bytes_per_sec(),
                );
                if !delay.is_zero() {
                    wait_for_transfer_retry(delay, cancelled, tid).await?;
                }

                let first = block_start;
                let mut buf = Vec::new();
                let mut next = block_start;
                while next < block_end {
                    let Some(chunk) = completed.remove(&next) else {
                        return Err(format!(
                            "TeraRelay Boost lost chunk {} before staging",
                            next + 1
                        ));
                    };
                    buf.extend_from_slice(&chunk);
                    next += 1;
                }
                let len = buf.len() as u64;
                output.write_region(first * chunk_size, &buf).await?;
                output.confirm_region(first * chunk_size, len).await?;
                Ok(())
            }
        },
    )
    .await;

    if let Some(task) = emitter {
        task.abort();
    }
    result?;

    let downloaded = counter.load(std::sync::atomic::Ordering::Relaxed);
    if downloaded != expected_len {
        return Err(format!(
            "TeraRelay Boost reconstructed {} bytes but expected {} bytes",
            downloaded, expected_len
        ));
    }

    if let Some(expected) = expected_hash {
        let actual =
            crate::commands::transfers::hash_file_range(save_path, 0, expected_len).await?;
        if actual != expected {
            return Err(
                "TeraRelay Boost checksum verification failed for the downloaded document"
                    .to_string(),
            );
        }
    }

    let output = tokio::fs::OpenOptions::new()
        .write(true)
        .open(save_path)
        .await
        .map_err(|e| e.to_string())?;
    output.sync_all().await.map_err(|e| e.to_string())?;

    Ok(downloaded)
}

/// TeraRelay Boost V2: dedicated file-transfer sessions on the document's
/// Telegram media DC. The already-authorized account session is reused; no
/// interactive login or TDLib state is involved.
#[expect(
    clippy::too_many_arguments,
    reason = "Dedicated Telegram media-DC transfer contract keeps session and integrity context"
)]
async fn download_single_document_boost(
    client: &grammers_client::Client,
    state: &TelegramState,
    media: &Media,
    save_path: &str,
    expected_len: u64,
    expected_hash: Option<&str>,
    cancelled: &std::sync::Arc<tokio::sync::RwLock<std::collections::HashSet<String>>>,
    net_config: &NetworkConfig,
    app_handle: &tauri::AppHandle,
    tid: &str,
    output: &crate::download_output::DownloadOutput,
    peer: &Peer,
    message_id: i32,
) -> Result<u64, String> {
    if expected_len == 0 {
        return Err("TeraRelay Boost requires a known document size".to_string());
    }

    let (pool, mut location) = match build_download_lane_pool(client, state, media, net_config)
        .await
    {
        Ok(value) => value,
        Err(error) => {
            log::warn!(
                "Dedicated TeraRelay Boost download lanes unavailable; falling back to the shared Grammers client: {}",
                error
            );
            return download_single_document_boost_shared_client(
                client,
                media,
                save_path,
                expected_len,
                expected_hash,
                cancelled,
                net_config,
                app_handle,
                tid,
                output,
            )
            .await;
        }
    };

    let file = tokio::fs::OpenOptions::new()
        .write(true)
        .open(save_path)
        .await
        .map_err(|e| e.to_string())?;
    file.set_len(expected_len)
        .await
        .map_err(|e| e.to_string())?;
    drop(file);

    let chunk_size = BOOST_RAW_DOWNLOAD_CHUNK_SIZE as u64;
    let chunk_count = expected_len.div_ceil(chunk_size);
    let max_lanes = pool.lanes.len().max(1);
    let mut active_lanes = BOOST_DOWNLOAD_INITIAL_LANES
        .min(max_lanes)
        .min(chunk_count.max(1) as usize)
        .max(1);
    let confirmed = output.confirmed_bytes();
    let counter = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(confirmed));
    let started = std::time::Instant::now();
    let mut previous_stage_speed: Option<f64> = None;
    let mut next_chunk = 0u64;
    let mut reference_refreshes = 0;

    log::info!(
        "Download transport: TeraRelay Boost V2 {}, dc={}, endpoint={}, lanes={}/{}, chunk={} KiB, bytes={}",
        boost_transport_label(true),
        pool.dc_id,
        pool.endpoint,
        active_lanes,
        max_lanes,
        BOOST_RAW_DOWNLOAD_CHUNK_SIZE / 1024,
        expected_len
    );

    let emitter = if !tid.is_empty() {
        let emit_counter = counter.clone();
        let emit_tid = tid.to_string();
        let emit_handle = app_handle.clone();
        Some(tokio::spawn(async move {
            let mut progress =
                DownloadProgress::new(emit_counter.load(std::sync::atomic::Ordering::Relaxed));
            let mut last_time = std::time::Instant::now();
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                let current = emit_counter.load(std::sync::atomic::Ordering::Relaxed);
                let now = std::time::Instant::now();
                let dt = now.duration_since(last_time).as_secs_f64();
                let (percent, speed) = progress.update(current, expected_len, dt);
                let _ = emit_handle.emit(
                    "download-progress",
                    ProgressPayload {
                        id: emit_tid.clone(),
                        percent,
                        uploaded_bytes: current,
                        total_bytes: expected_len,
                        speed_bytes_per_sec: speed,
                    },
                );
                last_time = now;
                if current >= expected_len {
                    break;
                }
            }
        }))
    } else {
        None
    };

    let result: Result<(), String> = async {
        while next_chunk < chunk_count {
            if cancelled.read().await.contains(tid) {
                return Err("Transfer cancelled".to_string());
            }

            let stage_end = (next_chunk + BOOST_DOWNLOAD_ADAPT_CHUNKS).min(chunk_count);
            let region_offset = next_chunk * chunk_size;
            let region_len = (expected_len - region_offset).min(BOOST_DOWNLOAD_ADAPT_CHUNKS * chunk_size);
            if output.is_region_confirmed(region_offset, region_len) {
                next_chunk = stage_end;
                continue;
            }
            let stage_started = std::time::Instant::now();
            let before = counter.load(std::sync::atomic::Ordering::Relaxed);
            let lanes_for_stage = active_lanes;

            let stage_result = drain_download_tasks(futures::stream::iter(next_chunk..stage_end), lanes_for_stage, |chunk_index| {
                    let sender =
                        pool.lanes[(chunk_index as usize) % lanes_for_stage].clone();
                    let location = location.clone();
                    let counter = counter.clone();
                    async move {
                        if cancelled.read().await.contains(tid) {
                            return Err("Transfer cancelled".to_string());
                        }

                        let offset = chunk_index * chunk_size;
                        let expected_chunk_len =
                            (expected_len - offset).min(chunk_size) as usize;
                        let bytes = download_boost_chunk_raw(
                            sender,
                            location,
                            offset,
                            expected_chunk_len,
                            net_config,
                            cancelled,
                            tid,
                        )
                        .await?;

                        output.write_region(offset, &bytes).await?;

                        let total_so_far = counter
                            .fetch_add(
                                bytes.len() as u64,
                                std::sync::atomic::Ordering::Relaxed,
                            )
                            + bytes.len() as u64;

                        let delay = download_throttle_delay(total_so_far, confirmed, started.elapsed().as_secs_f64(), net_config.download_limit_bytes_per_sec());
                        if !delay.is_zero() { wait_for_transfer_retry(delay, cancelled, tid).await?; }

                        Ok(())
                    }
                })
                .await;
            if let Err(error) = stage_result {
                if error.contains("FILE_REFERENCE") && reference_refreshes < 2 {
                    let fresh = client.get_messages_by_id(peer, &[message_id])
                        .await.map_err(map_error)?
                        .into_iter().flatten().next()
                        .and_then(|message| message.media())
                        .ok_or_else(|| "Telegram document disappeared while refreshing its reference".to_string())?;
                    let stable = |media: &Media| {
                        let Media::Document(document) = media else { return None; };
                        let Some(tl::enums::Document::Document(raw)) = document.raw.document.as_ref() else { return None; };
                        Some((raw.id, raw.dc_id, document.size() as u64))
                    };
                    if stable(&fresh) != stable(media) {
                        return Err("Telegram document changed while downloading. Select it as a new download.".to_string());
                    }
                    location = boost_document_location(&fresh)?.1;
                    reference_refreshes += 1;
                    counter.store(before, std::sync::atomic::Ordering::Relaxed);
                    continue;
                }
                return Err(error);
            }

            output.confirm_region(region_offset, region_len).await?;
            let after = counter.load(std::sync::atomic::Ordering::Relaxed);
            let stage_bytes = after.saturating_sub(before);
            let stage_seconds = stage_started.elapsed().as_secs_f64().max(0.001);
            let stage_speed = stage_bytes as f64 / stage_seconds;
            let old_lanes = active_lanes;
            active_lanes = adapt_download_lanes(
                old_lanes,
                max_lanes.min(chunk_count as usize).max(1),
                previous_stage_speed,
                stage_speed,
            );
            log::info!(
                "TeraRelay Boost download tuning: stage={:.2} MiB/s, lanes={}->{}, downloaded={}/{} MiB",
                stage_speed / (1024.0 * 1024.0),
                old_lanes,
                active_lanes,
                after / (1024 * 1024),
                expected_len.div_ceil(1024 * 1024)
            );
            previous_stage_speed = Some(stage_speed);
            next_chunk = stage_end;
        }
        Ok(())
    }
    .await;

    if let Some(task) = emitter {
        task.abort();
    }
    result?;

    let downloaded = counter.load(std::sync::atomic::Ordering::Relaxed);
    if downloaded != expected_len {
        return Err(format!(
            "TeraRelay Boost reconstructed {} bytes but expected {} bytes",
            downloaded, expected_len
        ));
    }

    if let Some(expected) = expected_hash {
        let actual =
            crate::commands::transfers::hash_file_range(save_path, 0, expected_len).await?;
        if actual != expected {
            return Err(
                "TeraRelay Boost checksum verification failed for the downloaded document"
                    .to_string(),
            );
        }
    }

    let output = tokio::fs::OpenOptions::new()
        .write(true)
        .open(save_path)
        .await
        .map_err(|e| e.to_string())?;
    output.sync_all().await.map_err(|e| e.to_string())?;

    let elapsed = started.elapsed().as_secs_f64().max(0.001);
    log::info!(
        "TeraRelay Boost V2 measured download: {:.2} MiB/s average over {:.2}s",
        downloaded as f64 / elapsed / (1024.0 * 1024.0),
        elapsed
    );

    Ok(downloaded)
}

#[derive(Debug, serde::Deserialize)]
pub struct DownloadFileRequest {
    message_id: i32,
    save_path: String,
    folder_id: Option<i64>,
    transfer_id: Option<String>,
    transfer_engine: Option<String>,
    #[serde(default)]
    no_overwrite: bool,
}

#[tauri::command]
pub async fn cmd_download_file(
    req: DownloadFileRequest,
    app_handle: tauri::AppHandle,
    state: State<'_, TelegramState>,
    tdlib_state: State<'_, crate::tdlib_fast::TdlibFastState>,
    db_pool: State<'_, DbConnection>,
    bw_state: State<'_, Arc<BandwidthManager>>,
    net_config: State<'_, std::sync::Arc<NetworkConfig>>,
) -> Result<String, String> {
    let explicit_transfer_engine = req.transfer_engine.is_some();
    let mut transfer_engine =
        crate::commands::transfer_engine::TransferEngine::parse(req.transfer_engine.as_deref())?;
    let tdlib_platform_supported = crate::commands::transfer_engine::tdlib_platform_supported();
    if transfer_engine.uses_tdlib() && !tdlib_platform_supported {
        transfer_engine = crate::commands::transfer_engine::TransferEngine::Boost;
    }
    let use_tdlib = transfer_engine.uses_tdlib() && tdlib_platform_supported;

    let tid = req.transfer_id.unwrap_or_default();
    let save_path = req.save_path;
    let folder_id = req.folder_id;
    let message_id = req.message_id;
    // The displayed shared channel has its own file identity, but TDLib's
    // destination must always be the physical Telegram peer.
    let physical_folder_id = {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        crate::commands::shared_channels::physical_id(&conn, folder_id)?
    };

    #[cfg(target_os = "android")]
    let (actual_save_path, android_output_uri) = {
        use tauri::Manager;

        let normalized = clean_android_path(&save_path);
        if normalized.starts_with("content://") {
            let cache_dir = app_handle
                .path()
                .app_cache_dir()
                .map_err(|e| format!("Failed to get cache dir: {}", e))?;
            std::fs::create_dir_all(&cache_dir)
                .map_err(|e| format!("Failed to create Android cache dir: {}", e))?;

            // A stable cache name is what lets pause/resume find the same
            // resume journal and confirmed byte regions after a retry. Only
            // legacy callers without a transfer ID fall back to a unique name.
            let cache_path = if let Some(stable) =
                crate::commands::transfer_cleanup::android_download_cache_path(&cache_dir, &tid)
            {
                stable.to_string_lossy().to_string()
            } else {
                let nonce = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis();
                cache_dir
                    .join(format!("download_{}_{}.part", message_id, nonce))
                    .to_string_lossy()
                    .to_string()
            };

            log::info!(
                "Android download: using save-dialog URI with temporary cache '{}'",
                cache_path
            );
            (cache_path, Some(normalized))
        } else {
            let direct_path = clean_file_uri(&normalized);
            if !std::path::Path::new(&direct_path).is_absolute() {
                return Err(
                    "Android save destination was not an absolute path or content URI".to_string(),
                );
            }
            (direct_path, None)
        }
    };

    #[cfg(target_os = "ios")]
    let actual_save_path = clean_file_uri(&save_path);

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let actual_save_path = save_path.clone();

    if req.no_overwrite {
        match tokio::fs::symlink_metadata(&actual_save_path).await {
            Ok(_) => return Err(crate::download_output::DESTINATION_EXISTS.to_string()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("Cannot inspect download destination: {error}")),
        }
    }

    let client_opt = { state.client.lock().await.clone() };
    #[cfg(debug_assertions)]
    if client_opt.is_none() {
        log::info!(
            "[MOCK] Downloaded message {} from {:?} to {}",
            message_id,
            folder_id,
            actual_save_path
        );
        let mut output =
            crate::download_output::DownloadOutput::create(&actual_save_path, &tid).await?;
        tokio::fs::write(output.path(), b"Mock Content")
            .await
            .map_err(|error| error.to_string())?;
        output.publish(req.no_overwrite).await?;
        return Ok("Download successful".to_string());
    }
    let client = client_opt.ok_or_else(|| "Client not connected".to_string())?;

    let peer = resolve_peer(&client, folder_id, &state.peer_cache).await?;

    // Manifest-first resolution: for TeraRelay channels the local cache was
    // rebuilt from the remote manifest during listing, so the visible entry's
    // ID resolves to the exact ordered Telegram chunk IDs. Legacy files fall
    // back to the existing .tgdpart resolver unchanged.
    let logical_manifest = if let Some(backing_channel_id) = folder_id {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        match crate::commands::logical_channels::logical_channel_id_for_backing(
            &conn,
            backing_channel_id,
        )? {
            Some(logical_channel_id) => {
                crate::commands::logical_files::cached_manifest_for_first_message(
                    &conn,
                    &logical_channel_id,
                    message_id as i64,
                )?
            }
            None => None,
        }
    } else {
        None
    };

    if folder_id.is_some_and(|id| id < 0) && logical_manifest.is_none() {
        return Err("This file does not belong to the selected shared TeraRelay channel. Refresh and retry.".into());
    }

    let part_ids: Vec<i32> = if let Some(manifest) = logical_manifest.as_ref() {
        manifest
            .chunks
            .iter()
            .map(|chunk| chunk.message_id as i32)
            .collect()
    } else {
        resolve_parts(&client, &peer, message_id, true).await?
    };
    let messages = get_messages_in_batches(&client, &peer, &part_ids).await?;

    // Telegram normally returns requested messages in order, but logical file
    // reconstruction must not depend on that implementation detail. Reorder
    // explicitly by the manifest/legacy part ID sequence.
    let mut message_map: HashMap<i32, _> = messages
        .into_iter()
        .flatten()
        .map(|message| (message.id(), message))
        .collect();
    let mut part_msgs = Vec::with_capacity(part_ids.len());
    for part_id in &part_ids {
        let message = message_map.remove(part_id).ok_or_else(|| {
            format!(
                "Stored chunk message {} is missing. Refresh the TeraRelay channel and retry.",
                part_id
            )
        })?;
        part_msgs.push(message);
    }
    if part_msgs.is_empty() {
        return Err("Message not found".to_string());
    }

    // Media + expected size + checksum per chunk. Manifest-backed files use
    // manifest metadata as the source of truth; legacy files retain the old
    // caption-based checksum behavior.
    let mut parts: Vec<(Media, Option<u64>, Option<String>)> = Vec::with_capacity(part_msgs.len());
    let mut total_size: u64 = 0;
    let mut expected_total: Option<u64> = Some(0);
    for (index, message) in part_msgs.iter().enumerate() {
        let media = message
            .media()
            .ok_or_else(|| "No media in stored chunk message".to_string())?;
        let telegram_size = match &media {
            Media::Document(document) => Some(document.size() as u64),
            _ => None,
        };

        let (part_expected, part_hash) = if let Some(manifest) = logical_manifest.as_ref() {
            let chunk = manifest
                .chunks
                .get(index)
                .ok_or_else(|| "Logical manifest chunk order is incomplete".to_string())?;
            let actual_size = telegram_size.ok_or_else(|| {
                format!(
                    "Logical chunk {} is no longer a Telegram document",
                    chunk.index
                )
            })?;
            if actual_size != chunk.size {
                return Err(format!(
                    "Logical chunk {}/{} size mismatch: manifest says {} bytes, Telegram has {} bytes",
                    chunk.index,
                    manifest.chunks.len(),
                    chunk.size,
                    actual_size
                ));
            }
            (Some(chunk.size), chunk.sha256.clone())
        } else {
            let hash = parse_part_name(&message_display_name(message))
                .and_then(|(_, _, _, hash)| hash.map(String::from));
            (telegram_size, hash)
        };

        total_size = total_size
            .checked_add(part_expected.unwrap_or(match &media {
                Media::Photo(_) => 1024 * 1024,
                _ => 0,
            }))
            .ok_or_else(|| "Download file size overflow".to_string())?;
        expected_total = match (expected_total, part_expected) {
            (Some(acc), Some(size)) => Some(
                acc.checked_add(size)
                    .ok_or_else(|| "Download file size overflow".to_string())?,
            ),
            _ => None,
        };
        parts.push((media, part_expected, part_hash));
    }
    let expected_file_size = logical_manifest
        .as_ref()
        .map(|manifest| manifest.total_size)
        .or(expected_total);

    bw_state.try_reserve_down(total_size)?;

    // Bind durable data to stable Telegram document IDs and sizes. File
    // references rotate, so they deliberately stay out of the resume identity.
    let remote_identity = if !use_tdlib {
        parts
            .iter()
            .map(|(media, size, hash)| {
                let Media::Document(document) = media else {
                    return None;
                };
                let Some(tl::enums::Document::Document(raw)) = document.raw.document.as_ref()
                else {
                    return None;
                };
                let size = size.filter(|size| *size > 0)?;
                Some((raw.id, raw.dc_id, size, hash.clone()))
            })
            .collect::<Option<Vec<_>>>()
    } else {
        None
    };
    let output_result = if let Some(documents) = remote_identity {
        let identity =
            serde_json::to_string(&(folder_id, &part_ids, documents)).map_err(|e| e.to_string())?;
        crate::download_output::DownloadOutput::create_resumable(&actual_save_path, &tid, identity)
            .await
    } else {
        crate::download_output::DownloadOutput::create(&actual_save_path, &tid).await
    };
    let mut output = output_result.inspect_err(|_| bw_state.release_down(total_size))?;
    let staged_save_path = output.path().to_string();

    let confirmed_bytes = output.confirmed_bytes().min(total_size);

    // Emit start
    if !tid.is_empty() {
        let _ = app_handle.emit(
            "download-progress",
            ProgressPayload {
                id: tid.clone(),
                percent: if total_size > 0 {
                    ((confirmed_bytes as f64 / total_size as f64) * 100.0).min(99.0) as u8
                } else {
                    0
                },
                uploaded_bytes: confirmed_bytes,
                total_bytes: total_size,
                speed_bytes_per_sec: 0,
            },
        );
    }

    let tdlib_capable = parts.iter().all(|(media, expected, _)| {
        matches!(media, Media::Document(_)) && expected.unwrap_or(0) > 0
    });
    if explicit_transfer_engine && use_tdlib && !tdlib_capable {
        bw_state.release_down(total_size);
        return Err(
            "TDLib / C++ cannot handle this media shape. Choose TeraRelay Boost.".to_string(),
        );
    }
    let tdlib_download = use_tdlib && tdlib_capable;
    let mut tdlib_average_bytes_per_sec: Option<u64> = None;
    let mut tdlib_network_seconds: Option<f64> = None;

    let tdlib_downloaded = if tdlib_download {
        if !crate::tdlib_fast::tdlib_is_ready(tdlib_state.inner()) {
            bw_state.release_down(total_size);
            return Err("TDLIB_SETUP_REQUIRED".to_string());
        }

        let chunks = part_ids
            .iter()
            .zip(parts.iter())
            .map(|(message_id, (_, expected, sha256))| {
                Ok(crate::tdlib_fast::FastDownloadChunk {
                    message_id: i64::from(*message_id),
                    size: expected.ok_or_else(|| {
                        "TDLib download requires a known Telegram document size".to_string()
                    })?,
                    sha256: sha256.clone(),
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        let destination = match physical_folder_id {
            Some(id) => crate::tdlib_fast::FastDestination::Channel(id),
            None => crate::tdlib_fast::FastDestination::SavedMessages,
        };

        let counter = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let network_counter = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let emitter = if !tid.is_empty() {
            let emit_counter = counter.clone();
            let emit_network_counter = network_counter.clone();
            let emit_tid = tid.clone();
            let emit_handle = app_handle.clone();
            Some(tokio::spawn(async move {
                let mut last_speed_bytes = 0u64;
                let mut last_time = std::time::Instant::now();
                let mut speed_smoother = SpeedWindow::new();
                loop {
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                    let current = emit_counter.load(std::sync::atomic::Ordering::Relaxed);
                    let speed_bytes =
                        emit_network_counter.load(std::sync::atomic::Ordering::Relaxed);
                    let now = std::time::Instant::now();
                    let dt = now.duration_since(last_time).as_secs_f64();
                    let speed =
                        speed_smoother.update(speed_bytes.saturating_sub(last_speed_bytes), dt);
                    let percent = if total_size > 0 {
                        ((current as f64 / total_size as f64) * 100.0).min(99.0) as u8
                    } else {
                        0
                    };
                    let _ = emit_handle.emit(
                        "download-progress",
                        ProgressPayload {
                            id: emit_tid.clone(),
                            percent,
                            uploaded_bytes: current,
                            total_bytes: total_size,
                            speed_bytes_per_sec: speed,
                        },
                    );
                    last_speed_bytes = speed_bytes;
                    last_time = now;
                    if current >= total_size {
                        break;
                    }
                }
            }))
        } else {
            None
        };

        let (cancel_tx, cancel_rx) = watch::channel(false);
        if !tid.is_empty() {
            get_upload_cancellations()
                .lock()
                .unwrap()
                .insert(tid.clone(), cancel_tx.clone());
        }
        if !tid.is_empty() && state.cancelled_transfers.read().await.contains(&tid) {
            state.cancelled_transfers.write().await.remove(&tid);
            get_upload_cancellations().lock().unwrap().remove(&tid);
            if let Some(task) = emitter {
                task.abort();
            }
            bw_state.release_down(total_size);
            return Err("Transfer cancelled".to_string());
        }

        log::info!(
            "Download transport: TDLib/C++ native, chunks={}, bytes={}",
            chunks.len(),
            total_size
        );
        let result = crate::tdlib_fast::download_documents(
            tdlib_state.inner(),
            destination,
            staged_save_path.clone(),
            chunks,
            crate::tdlib_fast::FastDownloadCounters {
                acknowledged: counter,
                network: network_counter,
            },
            cancel_rx,
            false,
        )
        .await;

        if !tid.is_empty() {
            get_upload_cancellations().lock().unwrap().remove(&tid);
            state.cancelled_transfers.write().await.remove(&tid);
        }
        if let Some(task) = emitter {
            task.abort();
        }

        match result {
            Ok(outcome) => {
                tdlib_average_bytes_per_sec = Some(outcome.average_bytes_per_sec);
                tdlib_network_seconds = Some(outcome.network_seconds);
                Some(outcome.bytes_downloaded)
            }
            Err(error) => {
                bw_state.release_down(total_size);
                return Err(error);
            }
        }
    } else {
        None
    };

    let downloaded: u64 = if let Some(downloaded) = tdlib_downloaded {
        downloaded
    } else if matches!(
        transfer_engine,
        crate::commands::transfer_engine::TransferEngine::Boost
    ) && parts.len() == 1
        && matches!(parts[0].0, Media::Document(_))
        && parts[0].1.unwrap_or(0) > 0
    {
        let (media, expected, hash) = &parts[0];
        match download_single_document_boost(
            &client,
            state.inner(),
            media,
            &staged_save_path,
            expected.unwrap_or(0),
            hash.as_deref(),
            &state.cancelled_transfers,
            &net_config,
            &app_handle,
            &tid,
            &output,
            &peer,
            part_ids[0],
        )
        .await
        {
            Ok(downloaded) => downloaded,
            Err(error) => {
                if error == "Transfer cancelled" {
                    state.cancelled_transfers.write().await.remove(&tid);
                }
                bw_state.release_down(total_size);
                return Err(error);
            }
        }
    } else if parts.len() > 1 {
        if matches!(
            transfer_engine,
            crate::commands::transfer_engine::TransferEngine::Boost
        ) {
            log::info!(
                "Download transport: TeraRelay Boost, logical multipart parallel, parts={}, bytes={}",
                parts.len(),
                total_size
            );
        }
        // Split file fallback: download parts concurrently into a preallocated file.
        match download_parts_parallel(
            &client,
            &state.cancelled_transfers,
            &net_config,
            &app_handle,
            &tid,
            &staged_save_path,
            &parts,
            total_size,
            &output,
        )
        .await
        {
            Ok(d) => d,
            Err(e) => {
                if e == "Transfer cancelled" {
                    state.cancelled_transfers.write().await.remove(&tid);
                }
                bw_state.release_down(total_size);
                return Err(e);
            }
        }
    } else {
        // Single document/photo: stream sequentially with inline progress
        // (photos have no exact expected size, so no preallocation here)
        let (media, part_expected, _) = &parts[0];
        let mut file = tokio::fs::File::create(&staged_save_path)
            .await
            .map_err(|e| {
                bw_state.release_down(total_size);
                e.to_string()
            })?;
        let mut downloaded: u64 = 0;
        let mut last_emit_time = std::time::Instant::now();
        let mut last_emit_bytes: u64 = 0;
        let mut speed_smoother = SpeedWindow::new();
        let mut chunk_retry_budget = net_config.retry_attempts();

        let mut download_iter = client.iter_download(media);

        while let Some(chunk) = download_iter.next().await.transpose() {
            // Check cancellation
            if state.cancelled_transfers.read().await.contains(&tid) {
                state.cancelled_transfers.write().await.remove(&tid);
                drop(file);
                bw_state.release_down(total_size);
                return Err("Transfer cancelled".to_string());
            }

            let bytes = match chunk {
                Ok(b) => {
                    chunk_retry_budget = net_config.retry_attempts(); // reset on success
                    b
                }
                Err(e) => {
                    let err = map_error(&e);
                    if let Some(delay) = transfer_retry_delay(
                        &err,
                        net_config.should_respect_flood_wait(),
                        &mut chunk_retry_budget,
                        net_config.retry_attempts(),
                        net_config.retry_base_backoff_ms(),
                        net_config.retry_max_backoff_ms(),
                    ) {
                        if let Err(error) =
                            wait_for_transfer_retry(delay, &state.cancelled_transfers, &tid).await
                        {
                            let _ = tokio::io::AsyncWriteExt::flush(&mut file).await;
                            state.cancelled_transfers.write().await.remove(&tid);
                            bw_state.release_down(total_size);
                            return Err(error);
                        }
                        continue;
                    }
                    drop(file);
                    bw_state.release_down(total_size);
                    return Err(format!("Download chunk error: {}", err));
                }
            };
            tokio::io::AsyncWriteExt::write_all(&mut file, &bytes)
                .await
                .map_err(|e| e.to_string())?;
            downloaded += bytes.len() as u64;

            // Time-based progress emission (every 250ms)
            if !tid.is_empty() {
                let now = std::time::Instant::now();
                let dt = now.duration_since(last_emit_time).as_secs_f64();
                if dt >= 0.25 || downloaded >= total_size {
                    let speed =
                        speed_smoother.update(downloaded.saturating_sub(last_emit_bytes), dt);
                    let percent = if total_size > 0 {
                        ((downloaded as f64 / total_size as f64) * 100.0).min(100.0) as u8
                    } else {
                        0
                    };
                    let _ = app_handle.emit(
                        "download-progress",
                        ProgressPayload {
                            id: tid.clone(),
                            percent,
                            uploaded_bytes: downloaded,
                            total_bytes: total_size,
                            speed_bytes_per_sec: speed,
                        },
                    );
                    last_emit_time = now;
                    last_emit_bytes = downloaded;
                }
            }

            // Bandwidth throttle: if download limit is set, sleep to maintain rate
            let dl_limit = net_config.download_limit_bytes_per_sec();
            if dl_limit > 0 {
                let elapsed = last_emit_time.elapsed().as_secs_f64().max(0.001);
                let current_rate = (downloaded - last_emit_bytes) as f64 / elapsed;
                if current_rate > dl_limit as f64 {
                    let sleep_ms =
                        ((current_rate / dl_limit as f64 - 1.0) * elapsed * 1000.0) as u64;
                    if sleep_ms > 0 && sleep_ms < 5000 {
                        tokio::time::sleep(std::time::Duration::from_millis(sleep_ms)).await;
                    }
                }
            }
        }

        if let Some(expected) = part_expected {
            if *expected > 0 && downloaded != *expected {
                drop(file);
                bw_state.release_down(total_size);
                return Err(format!(
                    "Incomplete download before saving: expected {} bytes, received {} bytes",
                    expected, downloaded
                ));
            }
        }

        // Explicitly flush, sync, and close the file before JNI/MediaStore copies it.
        if let Err(e) = tokio::io::AsyncWriteExt::flush(&mut file).await {
            drop(file);
            bw_state.release_down(total_size);
            return Err(format!("Failed to flush downloaded file: {}", e));
        }
        if let Err(e) = file.sync_all().await {
            drop(file);
            bw_state.release_down(total_size);
            return Err(format!("Failed to sync downloaded file: {}", e));
        }
        drop(file);
        downloaded
    };

    let actual_written = tokio::fs::metadata(&staged_save_path)
        .await
        .map_err(|e| format!("Downloaded file missing before save: {}", e))?
        .len();
    if actual_written == 0 {
        bw_state.release_down(total_size);
        return Err("Downloaded file was empty before saving".to_string());
    }
    if actual_written != downloaded {
        bw_state.release_down(total_size);
        return Err(format!(
            "Downloaded file size mismatch before saving: streamed {} bytes, file has {} bytes",
            downloaded, actual_written
        ));
    }
    if let Some(expected) = expected_file_size {
        if expected > 0 && downloaded != expected {
            bw_state.release_down(total_size);
            return Err(format!(
                "Incomplete download before saving: expected {} bytes, received {} bytes",
                expected, downloaded
            ));
        }
    }
    output
        .publish(req.no_overwrite)
        .await
        .inspect_err(|_| bw_state.release_down(total_size))?;

    log::info!(
        "Download completed to cache path {} ({} bytes)",
        actual_save_path,
        actual_written
    );
    if let (Some(average), Some(seconds)) = (tdlib_average_bytes_per_sec, tdlib_network_seconds) {
        log::info!(
            "TDLib measured download: {:.2} MiB/s average over {:.2}s",
            average as f64 / (1024.0 * 1024.0),
            seconds
        );
    }

    // Emit completion
    if !tid.is_empty() {
        let _ = app_handle.emit(
            "download-progress",
            ProgressPayload {
                id: tid,
                percent: 100,
                uploaded_bytes: downloaded,
                total_bytes: total_size,
                speed_bytes_per_sec: tdlib_average_bytes_per_sec.unwrap_or(0),
            },
        );
    }

    #[cfg(target_os = "android")]
    {
        if let Some(destination_uri) = android_output_uri.as_deref() {
            if let Err(e) = copy_file_to_android_uri(&actual_save_path, destination_uri) {
                // Preserve the cache copy on failure so the downloaded bytes are not lost.
                log::error!(
                    "Android save-dialog write failed; cache preserved at '{}': {}",
                    actual_save_path,
                    e
                );
                bw_state.release_down(total_size);
                return Err(format!("Failed to save downloaded file: {}", e));
            }

            let _ = tokio::fs::remove_file(&actual_save_path).await;
            log::info!(
                "Android save-dialog write completed and cache was cleaned: {}",
                actual_save_path
            );
        }
    }

    Ok("Download successful".to_string())
}

#[tauri::command]
pub async fn cmd_move_files(
    message_ids: Vec<i32>,
    source_folder_id: Option<i64>,
    target_folder_id: Option<i64>,
    app_handle: tauri::AppHandle,
    state: State<'_, TelegramState>,
    db_pool: State<'_, DbConnection>,
) -> Result<bool, String> {
    move_files_inner(
        message_ids,
        source_folder_id,
        target_folder_id,
        app_handle,
        state.inner(),
        db_pool.inner(),
    )
    .await
}

async fn remove_cross_channel_move_source(
    client: &grammers_client::Client,
    peer: &Peer,
    ids: &[i32],
) -> Result<(), String> {
    let Err(error) = client.delete_messages(peer, ids).await else {
        return Ok(());
    };
    // Telegram can remove the source before the response is lost. Only a
    // complete lookup confirming that every message is gone resolves that error.
    match get_messages_in_batches(client, peer, ids).await {
        Ok(messages) if messages.len() == ids.len() && messages.iter().all(Option::is_none) => {
            Ok(())
        }
        _ => Err(error.to_string()),
    }
}

pub(crate) async fn move_files_inner(
    message_ids: Vec<i32>,
    source_folder_id: Option<i64>,
    target_folder_id: Option<i64>,
    app_handle: tauri::AppHandle,
    state: &TelegramState,
    db_pool: &DbConnection,
) -> Result<bool, String> {
    let (source_logical_channel_id, target_logical_channel_id, same_physical_storage) = {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        let source_storage =
            crate::commands::shared_channels::physical_id(&conn, source_folder_id)?;
        let target_storage =
            crate::commands::shared_channels::physical_id(&conn, target_folder_id)?;
        crate::commands::logical_channels::ensure_channel_can_upload(&conn, source_folder_id)?;
        crate::commands::logical_channels::ensure_channel_can_upload(&conn, target_folder_id)?;

        let source = match source_folder_id {
            Some(backing_channel_id) => {
                crate::commands::logical_channels::logical_channel_id_for_backing(
                    &conn,
                    backing_channel_id,
                )?
            }
            None => None,
        };
        let target = match target_folder_id {
            Some(backing_channel_id) => {
                crate::commands::logical_channels::logical_channel_id_for_backing(
                    &conn,
                    backing_channel_id,
                )?
            }
            None => None,
        };
        (
            source,
            target,
            source_storage.is_some() && source_storage == target_storage,
        )
    };

    if source_folder_id == target_folder_id {
        return Ok(true);
    }

    // Do not let two requests in this app forward the same source before
    // either has published its destination manifest.
    static MOVE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _move = MOVE_LOCK.lock().await;
    let client_opt = { state.client.lock().await.clone() };
    #[cfg(debug_assertions)]
    if client_opt.is_none() {
        log::info!(
            "[MOCK] Moved msgs {:?} from {:?} to {:?}",
            message_ids,
            source_folder_id,
            target_folder_id
        );
        if crate::commands::qa_feature_a::enabled() {
            if let (Some(source_id), Some(target_id)) = (source_folder_id, target_folder_id) {
                let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
                crate::commands::qa_feature_a::move_files(
                    &conn,
                    source_id,
                    target_id,
                    &message_ids,
                )?;
            }
        }
        return Ok(true);
    }
    let client = client_opt.ok_or_else(|| "Client not connected".to_string())?;

    let source_peer = resolve_peer(&client, source_folder_id, &state.peer_cache).await?;
    let target_peer = resolve_peer(&client, target_folder_id, &state.peer_cache).await?;

    // Separate manifest-backed logical files from legacy Telegram messages.
    // The visible ID of a logical file is its first chunk message ID.
    let mut logical_manifests = Vec::new();
    let mut manifest_seed_ids = std::collections::HashSet::new();
    let mut seen_file_ids = std::collections::HashSet::new();
    if let Some(source_logical_channel_id) = source_logical_channel_id.as_deref() {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        for message_id in &message_ids {
            if let Some(manifest) =
                crate::commands::logical_files::cached_manifest_for_first_message(
                    &conn,
                    source_logical_channel_id,
                    *message_id as i64,
                )?
            {
                manifest_seed_ids.insert(*message_id);
                if seen_file_ids.insert(manifest.file_id.clone()) {
                    logical_manifests.push(manifest);
                }
            }
        }
    }

    let involves_shared_channel =
        source_folder_id.is_some_and(|id| id < 0) || target_folder_id.is_some_and(|id| id < 0);
    if involves_shared_channel && manifest_seed_ids.len() != message_ids.len() {
        return Err("Only verified manifest-backed files may be moved into or out of shared-storage channels. Refresh the source channel and retry.".into());
    }

    if same_physical_storage {
        // Reclassifying a file between two TeraRelay views of the SAME Telegram
        // peer must never forward/delete the physical chunks. Publish only a
        // new ownership manifest. The newest manifest wins across both views.
        let target_logical = target_logical_channel_id
            .as_deref()
            .ok_or("Shared storage move requires a logical target channel")?;
        if logical_manifests.len() != message_ids.len() {
            return Err(
                "Only manifest-backed files can move between channels sharing one storage".into(),
            );
        }
        for mut manifest in logical_manifests {
            let old_logical_id = manifest.logical_channel_id.clone();
            let old_control_ids =
                find_logical_manifest_message_ids(&client, &source_peer, &manifest.file_id).await?;
            manifest.logical_channel_id = target_logical.to_string();
            let newest_id =
                upload_logical_manifest_document(&client, &app_handle, &manifest, &target_peer)
                    .await?;
            let stale: Vec<_> = old_control_ids
                .into_iter()
                .filter(|id| i64::from(*id) != newest_id)
                .collect();
            if !stale.is_empty() {
                if let Err(error) = client.delete_messages(&source_peer, &stale).await {
                    log::warn!("Shared-channel move left older control documents: {error}. Newer ownership manifest remains authoritative.");
                }
            }
            // Telegram has accepted the new owner. Update the logical cache
            // and its default native Drive folder as one SQLite savepoint.
            let changed_drive_entry = {
                let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
                conn.execute("SAVEPOINT shared_view_move")
                    .map_err(|e: sqlite::Error| e.to_string())?;
                let result = (|| {
                    crate::commands::logical_files::persist_manifest(&conn, &manifest)?;
                    crate::commands::drive_metadata::reflect_shared_channel_move_in_drive(
                        &conn,
                        &manifest.file_id,
                        &old_logical_id,
                        target_logical,
                    )
                })();
                crate::drive_posix::finish_savepoint(&conn, "shared_view_move", result).map_err(
                    |error| {
                        format!(
                        "File moved on Telegram, but its local Drive index needs refresh: {error}"
                    )
                    },
                )?
            };
            if let Some((old_parent, old_name, new_parent, new_name, entry_id)) =
                changed_drive_entry
            {
                crate::commands::drive_metadata::notify_native_drive_entry_changed(
                    &app_handle,
                    Some(&old_parent),
                    &old_name,
                    Some(&entry_id),
                );
                crate::commands::drive_metadata::notify_native_drive_entry_changed(
                    &app_handle,
                    Some(&new_parent),
                    &new_name,
                    Some(&entry_id),
                );
            }
        }
        return Ok(true);
    }

    let mut legacy_message_ids: Vec<i32> = message_ids
        .into_iter()
        .filter(|id| !manifest_seed_ids.contains(id))
        .collect();
    let mut source_manifest_cleanup_ids = Vec::new();

    if let Some(target_logical_channel_id) = target_logical_channel_id.as_deref() {
        // Logical channel -> logical channel: forward only the physical chunks,
        // then publish a target manifest containing the NEW Telegram message IDs.
        for source_manifest in logical_manifests {
            let old_logical_id = source_manifest.logical_channel_id.clone();
            let source_manifest_ids =
                find_logical_manifest_message_ids(&client, &source_peer, &source_manifest.file_id)
                    .await?;
            let recovered = recover_logical_move_destination(
                &client,
                &target_peer,
                &source_manifest,
                target_logical_channel_id,
            )
            .await?;
            if let Some(source_manifest_id) = source_manifest_ids.iter().copied().max() {
                if matching_upload_manifest(
                    &client,
                    &source_peer,
                    &source_manifest,
                    Some(i64::from(source_manifest_id)),
                )
                .await?
                .is_none()
                {
                    return Err(
                        "The source file changed during the move. Refresh and retry.".into(),
                    );
                }
            } else if recovered.is_none() {
                return Err(
                    "The source manifest is missing. Refresh before retrying the move.".into(),
                );
            }

            let source_chunk_ids: Vec<i32> = source_manifest
                .chunks
                .iter()
                .map(|chunk| chunk.message_id as i32)
                .collect();
            let manifest = if let Some(destination) = recovered {
                destination
            } else {
                let forwarded = client
                    .forward_messages(&target_peer, &source_chunk_ids, &source_peer)
                    .await
                    .map_err(|e| format!("Forward logical file failed: {e}"))?;
                let target_chunk_ids: Vec<_> = forwarded
                    .iter()
                    .flatten()
                    .map(|message| message.id())
                    .collect();
                let complete = forwarded.len() == source_manifest.chunks.len()
                    && forwarded.iter().zip(&source_manifest.chunks).all(|(message, chunk)| {
                        matches!(
                            message.as_ref().and_then(|message| message.media()),
                            Some(Media::Document(document)) if document.size() as u64 == chunk.size
                        )
                    });
                if !complete {
                    if !target_chunk_ids.is_empty() {
                        let _ = client
                            .delete_messages(&target_peer, &target_chunk_ids)
                            .await;
                    }
                    return Err("Telegram did not forward every expected file chunk. The source was preserved.".into());
                }

                let mut manifest = source_manifest;
                manifest.logical_channel_id = target_logical_channel_id.to_string();
                for (chunk, id) in manifest.chunks.iter_mut().zip(target_chunk_ids) {
                    chunk.message_id = i64::from(id);
                }
                if let Err(error) =
                    upload_logical_manifest_document(&client, &app_handle, &manifest, &target_peer)
                        .await
                {
                    // A failed response may follow a successful publish. Keep
                    // the chunks and confirm the exact manifest before deleting the source.
                    if !matches!(
                        matching_upload_manifest(&client, &target_peer, &manifest, None).await,
                        Ok(Some(_))
                    ) {
                        return Err(format!(
                            "Could not verify publication of the destination manifest. The source was preserved: {error}"
                        ));
                    }
                }
                manifest
            };

            let mut source_delete_ids = source_chunk_ids;
            source_delete_ids.extend(source_manifest_ids);
            source_delete_ids.sort_unstable();
            source_delete_ids.dedup();

            remove_cross_channel_move_source(&client, &source_peer, &source_delete_ids)
                .await
                .map_err(|error| {
                    format!(
                        "The destination copy is safe, but source removal could not be confirmed. Retry the move to finish cleanup: {error}"
                    )
                })?;

            let persist_result = {
                let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
                if involves_shared_channel {
                    conn.execute("SAVEPOINT cross_storage_shared_move")
                        .map_err(|e: sqlite::Error| e.to_string())?;
                    let result = (|| {
                        crate::commands::logical_files::persist_manifest(&conn, &manifest)?;
                        crate::commands::drive_metadata::reflect_shared_channel_move_in_drive(
                            &conn,
                            &manifest.file_id,
                            &old_logical_id,
                            target_logical_channel_id,
                        )
                    })();
                    crate::drive_posix::finish_savepoint(&conn, "cross_storage_shared_move", result)
                } else {
                    crate::commands::logical_files::persist_manifest(&conn, &manifest).map(|_| None)
                }
            };
            match persist_result {
                Ok(Some((old_parent, old_name, new_parent, new_name, entry_id))) => {
                    crate::commands::drive_metadata::notify_native_drive_entry_changed(
                        &app_handle, Some(&old_parent), &old_name, Some(&entry_id),
                    );
                    crate::commands::drive_metadata::notify_native_drive_entry_changed(
                        &app_handle, Some(&new_parent), &new_name, Some(&entry_id),
                    );
                }
                Ok(None) => {}
                Err(error) => log::warn!(
                    "Logical move completed remotely but local target/Drive cache update failed: {}",
                    error
                ),
            }
        }
    } else {
        // Moving out of a TeraRelay channel intentionally degrades to the
        // existing legacy representation: forward the physical chunks only and
        // remove the source manifest so it cannot reference deleted messages.
        for manifest in logical_manifests {
            legacy_message_ids.extend(manifest.chunks.iter().map(|chunk| chunk.message_id as i32));
            source_manifest_cleanup_ids.extend(
                find_logical_manifest_message_ids(&client, &source_peer, &manifest.file_id).await?,
            );
        }
    }

    if legacy_message_ids.is_empty() {
        return Ok(true);
    }

    // Legacy split files: expand each selected id to all its .tgdpart siblings.
    legacy_message_ids.sort_unstable();
    legacy_message_ids.dedup();
    let seed_msgs = client
        .get_messages_by_id(&source_peer, &legacy_message_ids)
        .await
        .map_err(|e| e.to_string())?;
    let seeds: Vec<(String, u32)> = seed_msgs
        .iter()
        .flatten()
        .filter_map(|message| {
            parse_part_name(&message_display_name(message))
                .map(|(base, _, total, _)| (base.to_string(), total))
        })
        .collect();
    if !seeds.is_empty() {
        let mut messages = client.iter_messages(&source_peer);
        while let Some(message) = messages.next().await.map_err(|e| e.to_string())? {
            if let Some((base, _, total, _)) = parse_part_name(&message_display_name(&message)) {
                if seeds
                    .iter()
                    .any(|(seed_base, seed_total)| *seed_base == base && *seed_total == total)
                    && !legacy_message_ids.contains(&message.id())
                {
                    legacy_message_ids.push(message.id());
                }
            }
        }
    }
    legacy_message_ids.sort_unstable();
    legacy_message_ids.dedup();

    let forwarded = client
        .forward_messages(&target_peer, &legacy_message_ids, &source_peer)
        .await
        .map_err(|e| format!("Forward failed: {e}"))?;
    let target_forwarded_ids: Vec<i32> = forwarded
        .into_iter()
        .flatten()
        .map(|message| message.id())
        .collect();
    if target_forwarded_ids.len() != legacy_message_ids.len() {
        if !target_forwarded_ids.is_empty() {
            let _ = client
                .delete_messages(&target_peer, &target_forwarded_ids)
                .await;
        }
        return Err(
            "Telegram did not forward every selected file; the target copy was rolled back."
                .to_string(),
        );
    }

    let mut source_delete_ids = legacy_message_ids;
    source_delete_ids.extend(source_manifest_cleanup_ids);
    source_delete_ids.sort_unstable();
    source_delete_ids.dedup();

    remove_cross_channel_move_source(&client, &source_peer, &source_delete_ids)
        .await
        .map_err(|error| {
            format!(
                "The destination copy is safe, but source removal could not be confirmed. Check both locations before retrying: {error}"
            )
        })?;

    Ok(true)
}

// A metadata key can have several Telegram messages after a rename/move.
// Try those versions newest first; other keys need not wait for this one.
async fn resolve_channel_manifest_groups<K, C, V, Download, DownloadFuture>(
    groups: impl IntoIterator<Item = (K, Vec<(i64, C)>)>,
    download: Download,
) -> Vec<(i64, V)>
where
    K: Clone,
    Download: Fn(K, C) -> DownloadFuture,
    DownloadFuture: std::future::Future<Output = Option<V>>,
{
    use futures::stream::{self, StreamExt};

    let download = &download;
    let mut resolved: Vec<_> = stream::iter(groups)
        .map(|(key, candidates)| async move {
            for (message_id, candidate) in candidates {
                if let Some(manifest) = download(key.clone(), candidate).await {
                    return Some((message_id, manifest));
                }
            }
            None
        })
        .buffer_unordered(8)
        .filter_map(std::future::ready)
        .collect()
        .await;
    // Stack collapse used Telegram history order; keep it even though the
    // download of a later candidate can finish first.
    resolved.sort_unstable_by_key(|(message_id, _)| std::cmp::Reverse(*message_id));
    resolved
}

#[cfg(test)]
#[tokio::test]
async fn channel_manifest_downloads_overlap_without_selecting_an_older_valid_version() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let (release, wait) = tokio::sync::oneshot::channel();
    let fast_started = AtomicBool::new(false);
    let slow_candidates = vec![
        (12, (Some(wait), None)),
        (10, (None, Some("latest valid"))),
        (9, (None, Some("stale"))),
    ];
    let fast_candidates = vec![(11, (None, Some("independent")))];
    let groups = [("slow", slow_candidates), ("fast", fast_candidates)];
    let mut resolution = std::pin::pin!(resolve_channel_manifest_groups(
        groups,
        |key, (wait, value)| {
            let fast_started = &fast_started;
            async move {
                if key == "fast" {
                    fast_started.store(true, Ordering::SeqCst);
                }
                if let Some(wait) = wait {
                    wait.await.unwrap();
                }
                value
            }
        },
    ));

    assert!(futures::poll!(resolution.as_mut()).is_pending());
    assert!(fast_started.load(Ordering::SeqCst));
    release.send(()).unwrap();
    assert_eq!(
        resolution.await,
        [(11, "independent"), (10, "latest valid")]
    );
}

#[cfg(test)]
#[test]
fn channel_file_listing_cache_round_trips_without_cross_channel_leaks() {
    let conn = sqlite::open(":memory:").unwrap();
    conn.execute(
        "CREATE TABLE channel_file_listing_cache (
            folder_key TEXT PRIMARY KEY NOT NULL,
            files_json TEXT NOT NULL,
            updated_at_ms INTEGER NOT NULL
        )",
    )
    .unwrap();
    let db: DbConnection = Arc::new(Mutex::new(conn));
    let file = FileMetadata {
        id: 7,
        folder_id: Some(42),
        name: "episode.mp4".to_string(),
        size: 1234,
        mime_type: Some("video/mp4".to_string()),
        file_ext: Some("mp4".to_string()),
        created_at: "2026-11-08".to_string(),
        icon_type: "file".to_string(),
        is_split: false,
        logical_file_id: Some("logical-file-7".to_string()),
        stack_id: None,
        stack_name: None,
        stack_version_count: 0,
        stack_label: None,
    };

    write_cached_channel_listing(&db, 1001, None, std::slice::from_ref(&file)).unwrap();
    let channel_file = FileMetadata {
        folder_id: Some(42),
        ..file.clone()
    };
    write_cached_channel_listing(&db, 1001, Some(42), &[channel_file]).unwrap();

    let other_account_file = FileMetadata {
        name: "private-account-file.mp4".to_string(),
        ..file.clone()
    };
    write_cached_channel_listing(&db, 2002, Some(42), &[other_account_file]).unwrap();

    assert_eq!(
        read_cached_channel_listing(&db, 1001, None).unwrap()[0].name,
        "episode.mp4"
    );
    assert_eq!(
        read_cached_channel_listing(&db, 1001, Some(42)).unwrap()[0].folder_id,
        Some(42)
    );
    assert_eq!(
        read_cached_channel_listing(&db, 2002, Some(42)).unwrap()[0].name,
        "private-account-file.mp4"
    );
    assert!(read_cached_channel_listing(&db, 1001, Some(43)).is_none());
    assert!(read_cached_channel_listing(&db, 2002, None).is_none());
}

#[cfg(test)]
#[test]
fn paged_channel_listing_survives_past_the_single_document_cache() {
    clear_channel_listing_account_id();
    let conn = sqlite::open(":memory:").unwrap();
    conn.execute(
        "CREATE TABLE channel_file_listing_cache (
            folder_key TEXT PRIMARY KEY NOT NULL,
            files_json TEXT NOT NULL,
            updated_at_ms INTEGER NOT NULL
        )",
    )
    .unwrap();
    let db: DbConnection = Arc::new(Mutex::new(conn));
    let files: Vec<FileMetadata> = (0..900)
        .map(|id| FileMetadata {
            id,
            folder_id: Some(9),
            name: format!("file-{id}.mp4"),
            size: 10,
            mime_type: None,
            file_ext: Some("mp4".to_string()),
            created_at: "2026-12-03".to_string(),
            icon_type: "file".to_string(),
            is_split: false,
            logical_file_id: None,
            stack_id: None,
            stack_name: None,
            stack_version_count: 0,
            stack_label: None,
        })
        .collect();
    let key = channel_listing_cache_key(4242, Some(9));
    {
        let conn = db.lock().unwrap();
        write_paged_channel_listing(&conn, &key, &files).unwrap();
    }
    let read = read_cached_channel_listing(&db, 4242, Some(9)).unwrap();
    assert_eq!(read.len(), 900);
    assert_eq!(read[0].name, "file-0.mp4");
    assert_eq!(read[899].name, "file-899.mp4");
}

#[derive(Clone, Serialize)]
struct ChannelFilesUpdated {
    folder_id: Option<i64>,
    files: Vec<FileMetadata>,
    file_count: usize,
    paged: bool,
}

#[derive(Clone, Serialize)]
pub struct FileListingPage {
    files: Vec<FileMetadata>,
    offset: usize,
    total: usize,
}

const MAX_CACHED_CHANNEL_LISTING_BYTES: usize = 16 * 1024 * 1024;
const FILE_LISTING_PAGE_FILES: usize = 400;
const FILE_LISTING_EVENT_MAX_FILES: usize = 1_500;

fn channel_listing_memory() -> &'static Mutex<HashMap<String, Arc<Vec<FileMetadata>>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Arc<Vec<FileMetadata>>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn remember_channel_listing(key: &str, files: Vec<FileMetadata>) -> Arc<Vec<FileMetadata>> {
    let stored = Arc::new(files);
    if let Ok(mut cache) = channel_listing_memory().lock() {
        cache.insert(key.to_string(), stored.clone());
    }
    stored
}

fn cached_channel_listing_memory(key: &str) -> Option<Arc<Vec<FileMetadata>>> {
    channel_listing_memory()
        .lock()
        .ok()
        .and_then(|cache| cache.get(key).cloned())
}

fn listing_update(folder_id: Option<i64>, files: Vec<FileMetadata>) -> ChannelFilesUpdated {
    let file_count = files.len();
    if file_count <= FILE_LISTING_EVENT_MAX_FILES {
        ChannelFilesUpdated {
            folder_id,
            files,
            file_count,
            paged: false,
        }
    } else {
        ChannelFilesUpdated {
            folder_id,
            files: Vec::new(),
            file_count,
            paged: true,
        }
    }
}

fn channel_listing_cache_key(account_id: i64, folder_id: Option<i64>) -> String {
    let folder =
        folder_id.map_or_else(|| "personal-vault".to_string(), |id| format!("folder:{id}"));
    format!("account:{account_id}:{folder}")
}

fn listing_page_key(base: &str, index: usize) -> String {
    format!("{base}#page#{index}")
}

fn listing_manifest_key(base: &str) -> String {
    format!("{base}#manifest")
}

fn read_listing_json(conn: &sqlite::Connection, key: &str) -> Option<String> {
    let mut stmt = conn
        .prepare("SELECT files_json FROM channel_file_listing_cache WHERE folder_key = ?1")
        .ok()?;
    stmt.bind((1, key)).ok()?;
    if stmt.next().ok()? != sqlite::State::Row {
        return None;
    }
    stmt.read::<String, _>(0).ok()
}

fn upsert_listing_json(conn: &sqlite::Connection, key: &str, json: &str) -> Result<(), String> {
    let mut stmt = conn
        .prepare(
            "INSERT INTO channel_file_listing_cache (folder_key, files_json, updated_at_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(folder_key) DO UPDATE SET
                 files_json = excluded.files_json,
                 updated_at_ms = excluded.updated_at_ms",
        )
        .map_err(|error| error.to_string())?;
    stmt.bind((1, key)).map_err(|error| error.to_string())?;
    stmt.bind((2, json)).map_err(|error| error.to_string())?;
    stmt.bind((3, chrono::Utc::now().timestamp_millis()))
        .map_err(|error| error.to_string())?;
    stmt.next().map_err(|error| error.to_string())?;
    Ok(())
}

fn delete_listing_key(conn: &sqlite::Connection, key: &str) -> Result<(), String> {
    let mut stmt = conn
        .prepare("DELETE FROM channel_file_listing_cache WHERE folder_key = ?1")
        .map_err(|error| error.to_string())?;
    stmt.bind((1, key)).map_err(|error| error.to_string())?;
    stmt.next().map_err(|error| error.to_string())?;
    Ok(())
}

fn delete_paged_channel_listing(conn: &sqlite::Connection, key: &str) -> Result<(), String> {
    let manifest_key = listing_manifest_key(key);
    let pages = read_listing_json(conn, &manifest_key)
        .and_then(|json| serde_json::from_str::<serde_json::Value>(&json).ok())
        .and_then(|manifest| manifest.get("pages")?.as_u64())
        .unwrap_or(0) as usize;
    for index in 0..pages {
        delete_listing_key(conn, &listing_page_key(key, index))?;
    }
    delete_listing_key(conn, &manifest_key)
}

fn write_paged_channel_listing(
    conn: &sqlite::Connection,
    key: &str,
    files: &[FileMetadata],
) -> Result<(), String> {
    delete_paged_channel_listing(conn, key)?;
    delete_listing_key(conn, key)?;
    let page_count = files.len().div_ceil(FILE_LISTING_PAGE_FILES).max(1);
    for (index, chunk) in files.chunks(FILE_LISTING_PAGE_FILES).enumerate() {
        let page_json = serde_json::to_string(chunk).map_err(|error| error.to_string())?;
        upsert_listing_json(conn, &listing_page_key(key, index), &page_json)?;
    }
    let manifest = format!("{{\"pages\":{page_count},\"count\":{}}}", files.len());
    upsert_listing_json(conn, &listing_manifest_key(key), &manifest)
}

fn read_paged_channel_listing(conn: &sqlite::Connection, key: &str) -> Option<Vec<FileMetadata>> {
    let manifest = read_listing_json(conn, &listing_manifest_key(key))?;
    let manifest: serde_json::Value = serde_json::from_str(&manifest).ok()?;
    let pages = manifest.get("pages")?.as_u64()? as usize;
    let mut files = Vec::new();
    for index in 0..pages {
        let page_json = read_listing_json(conn, &listing_page_key(key, index))?;
        let mut page: Vec<FileMetadata> = serde_json::from_str(&page_json).ok()?;
        files.append(&mut page);
    }
    Some(files)
}

fn read_cached_channel_listing(
    db_pool: &DbConnection,
    account_id: i64,
    folder_id: Option<i64>,
) -> Option<Vec<FileMetadata>> {
    let key = channel_listing_cache_key(account_id, folder_id);
    if let Some(hit) = cached_channel_listing_memory(&key) {
        return Some((*hit).clone());
    }
    let conn = db_pool.lock().ok()?;
    if let Some(json) = read_listing_json(&conn, &key) {
        let files = serde_json::from_str(&json).ok()?;
        let _ = remember_channel_listing(&key, files);
        return cached_channel_listing_memory(&key).map(|hit| (*hit).clone());
    }
    let files = read_paged_channel_listing(&conn, &key)?;
    let _ = remember_channel_listing(&key, files);
    cached_channel_listing_memory(&key).map(|hit| (*hit).clone())
}

fn write_cached_channel_listing(
    db_pool: &DbConnection,
    account_id: i64,
    folder_id: Option<i64>,
    files: &[FileMetadata],
) -> Result<(), String> {
    let json = serde_json::to_string(files).map_err(|error| error.to_string())?;
    let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
    let key = channel_listing_cache_key(account_id, folder_id);
    let _ = remember_channel_listing(&key, files.to_vec());
    if json.len() > MAX_CACHED_CHANNEL_LISTING_BYTES {
        return write_paged_channel_listing(&conn, &key, files);
    }
    delete_paged_channel_listing(&conn, &key)?;
    upsert_listing_json(&conn, &key, &json)
}

fn queue_cached_channel_listing_refresh(
    app: AppHandle,
    account_id: i64,
    folder_id: Option<i64>,
    client: grammers_client::Client,
    active_client: Arc<tokio::sync::Mutex<Option<grammers_client::Client>>>,
    peer_cache: Arc<tokio::sync::RwLock<HashMap<i64, Peer>>>,
    db_pool: DbConnection,
) {
    let cache_key = channel_listing_cache_key(account_id, folder_id);
    {
        let Ok(mut active) = channel_listing_refreshes().lock() else {
            return;
        };
        if !active.insert(cache_key.clone()) {
            // An upload can finish while the open-channel refresh is still
            // reading Telegram. Run one more pass so the new file is published.
            if let Ok(mut again) = channel_listing_refresh_again().lock() {
                again.insert(cache_key);
            }
            return;
        }
    }

    tauri::async_runtime::spawn(async move {
        loop {
            match get_files_from_telegram(
                folder_id,
                client.clone(),
                peer_cache.clone(),
                db_pool.clone(),
            )
            .await
            {
                Ok(files) => {
                    // A refresh can outlive logout/account switching. Never publish
                    // results from an old Telegram identity into the new session.
                    let current_client = active_client.lock().await.clone();
                    let active_account_id = match current_client {
                        Some(current) => current.get_me().await.ok().map(|user| user.raw.id()),
                        None => None,
                    };
                    if active_account_id == Some(account_id) {
                        if let Err(error) =
                            write_cached_channel_listing(&db_pool, account_id, folder_id, &files)
                        {
                            log::warn!(
                                "Could not update cached file listing for {folder_id:?}: {error}"
                            );
                        }
                        let _ = app.emit("files-updated", listing_update(folder_id, files));
                    } else {
                        log::debug!("Discarded stale channel listing refresh for {folder_id:?} after account change");
                    }
                }
                Err(error) => {
                    log::warn!("Background file-list refresh failed for {folder_id:?}: {error}");
                }
            }

            let run_again = channel_listing_refresh_again()
                .lock()
                .map(|mut again| again.remove(&cache_key))
                .unwrap_or(false);
            if !run_again {
                break;
            }
        }

        if let Ok(mut active) = channel_listing_refreshes().lock() {
            active.remove(&cache_key);
        }
    });
}

/// Fetch only the Telegram media types the channel listing can display.
/// Searching documents/photos avoids paginating through text-only history and
/// lets both independent media indexes progress concurrently.
async fn collect_channel_media_messages(
    client: &grammers_client::Client,
    peer: &grammers_client::types::Peer,
    filter: tl::enums::MessagesFilter,
) -> Result<Vec<grammers_client::types::Message>, String> {
    let mut messages = client.search_messages(peer).filter(filter);
    let mut collected = Vec::new();
    while let Some(message) = messages.next().await.map_err(|error| error.to_string())? {
        collected.push(message);
    }
    Ok(collected)
}

#[tauri::command]
pub async fn cmd_get_files(
    folder_id: Option<i64>,
    app: AppHandle,
    state: State<'_, TelegramState>,
    db_pool: State<'_, DbConnection>,
) -> Result<Vec<FileMetadata>, String> {
    let client_opt = { state.client.lock().await.clone() };
    #[cfg(debug_assertions)]
    if client_opt.is_none() {
        log::info!("[MOCK] Returning mock files for folder {:?}", folder_id);
        if crate::commands::qa_feature_a::enabled() {
            if let Some(backing_channel_id) = folder_id {
                let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
                return crate::commands::qa_feature_a::list_files(&conn, backing_channel_id);
            }
        }
        return Ok(Vec::new()); // No mock files for now
    }

    let client = client_opt.ok_or_else(|| "Client not connected".to_string())?;
    let account_id = get_channel_listing_account_id(&client).await?;
    let peer_cache = state.peer_cache.clone();
    let active_client = state.client.clone();
    let db_pool = db_pool.inner().clone();

    // A previously opened channel renders from its durable account-scoped
    // listing immediately. Reconciliation continues in the background.
    if let Some(cached) = read_cached_channel_listing(&db_pool, account_id, folder_id) {
        queue_cached_channel_listing_refresh(
            app,
            account_id,
            folder_id,
            client,
            active_client,
            peer_cache,
            db_pool,
        );
        return Ok(cached);
    }

    let files = get_files_from_telegram(folder_id, client, peer_cache, db_pool.clone()).await?;
    if let Err(error) = write_cached_channel_listing(&db_pool, account_id, folder_id, &files) {
        log::warn!("Could not persist file listing for {folder_id:?}: {error}");
    }
    Ok(files)
}

/// One page of a channel listing. The UI walks `offset` until `files` is
/// shorter than the page so a large channel never crosses the webview in one
/// message.
#[tauri::command]
pub async fn cmd_get_files_page(
    folder_id: Option<i64>,
    offset: u32,
    limit: u32,
    app: AppHandle,
    state: State<'_, TelegramState>,
    db_pool: State<'_, DbConnection>,
) -> Result<FileListingPage, String> {
    let limit = usize::try_from(limit)
        .unwrap_or(FILE_LISTING_PAGE_FILES)
        .clamp(1, 500);
    let offset = usize::try_from(offset).unwrap_or(0);
    let client_opt = { state.client.lock().await.clone() };
    let account_id = match client_opt.as_ref() {
        Some(client) => get_channel_listing_account_id(client).await.ok(),
        None => None,
    };
    let stored = account_id.and_then(|account_id| {
        cached_channel_listing_memory(&channel_listing_cache_key(account_id, folder_id))
    });
    let stored = if let Some(stored) = stored {
        // Same as cmd_get_files: show the list we have, then reload from
        // Telegram so a file that just finished uploading appears.
        if offset == 0 {
            if let (Some(client), Some(account_id)) = (client_opt.clone(), account_id) {
                queue_cached_channel_listing_refresh(
                    app.clone(),
                    account_id,
                    folder_id,
                    client,
                    state.client.clone(),
                    state.peer_cache.clone(),
                    db_pool.inner().clone(),
                );
            }
        }
        stored
    } else {
        let files = cmd_get_files(folder_id, app, state, db_pool).await?;
        match account_id {
            Some(account_id) => {
                remember_channel_listing(&channel_listing_cache_key(account_id, folder_id), files)
            }
            None => Arc::new(files),
        }
    };
    let total = stored.len();
    let files = stored.iter().skip(offset).take(limit).cloned().collect();
    Ok(FileListingPage {
        files,
        offset,
        total,
    })
}

/// File counts already materialized in the durable per-account listing cache.
/// Used to show channel contents immediately and to open a populated channel
/// on a fresh device instead of an empty Personal Vault.
#[tauri::command]
pub async fn cmd_get_cached_channel_file_counts(
    folder_ids: Vec<i64>,
    state: State<'_, TelegramState>,
    db_pool: State<'_, DbConnection>,
) -> Result<HashMap<i64, usize>, String> {
    let client_opt = { state.client.lock().await.clone() };
    let Some(client) = client_opt else {
        return Ok(HashMap::new());
    };
    let account_id = get_channel_listing_account_id(&client).await?;
    let mut counts = HashMap::new();
    for folder_id in folder_ids {
        let count = read_cached_channel_listing(&db_pool, account_id, Some(folder_id))
            .map(|files| files.len())
            .unwrap_or(0);
        counts.insert(folder_id, count);
    }
    Ok(counts)
}

/// Warm the durable listing cache for every channel after a sync. Channels
/// that already have files are skipped; empty/unreconciled channels are
/// fetched sequentially in the background so switching to them is instant.
#[tauri::command]
pub async fn cmd_prefetch_channel_listings(
    folder_ids: Vec<i64>,
    app: AppHandle,
    state: State<'_, TelegramState>,
    db_pool: State<'_, DbConnection>,
) -> Result<usize, String> {
    if CHANNEL_PREFETCH_IN_FLIGHT
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return Ok(0);
    }

    let result = async {
        let client_opt = { state.client.lock().await.clone() };
        #[cfg(debug_assertions)]
        if client_opt.is_none() {
            return Ok(0);
        }
        let client = client_opt.ok_or_else(|| "Client not connected".to_string())?;
        let account_id = get_channel_listing_account_id(&client).await?;
        let peer_cache = state.peer_cache.clone();
        let active_client = state.client.clone();
        let db_pool = db_pool.inner().clone();
        let mut refreshed = 0usize;

        for folder_id in folder_ids {
            if read_cached_channel_listing(&db_pool, account_id, Some(folder_id))
                .is_some_and(|files| !files.is_empty())
            {
                continue;
            }

            let current_client = active_client.lock().await.clone();
            let current_account_id = match current_client {
                Some(current) => current.get_me().await.ok().map(|user| user.raw.id()),
                None => None,
            };
            if current_account_id != Some(account_id) {
                break;
            }

            match get_files_from_telegram(
                Some(folder_id),
                client.clone(),
                peer_cache.clone(),
                db_pool.clone(),
            )
            .await
            {
                Ok(files) => {
                    if let Err(error) =
                        write_cached_channel_listing(&db_pool, account_id, Some(folder_id), &files)
                    {
                        log::warn!("Could not persist prefetched listing for {folder_id}: {error}");
                    }
                    let _ = app.emit("files-updated", listing_update(Some(folder_id), files));
                    refreshed += 1;
                }
                Err(error) => {
                    log::warn!("Background prefetch failed for channel {folder_id}: {error}")
                }
            }
        }
        Ok(refreshed)
    }
    .await;

    CHANNEL_PREFETCH_IN_FLIGHT.store(false, Ordering::Release);
    result
}

/// Rebuild shared-channel views from verified manifests found in channels this
/// account already owns. The remote Drive registry is the primary source, but
/// a new device can also reconstruct views that were created locally and never
/// published because the cloud Drive index had a namespace collision.
#[tauri::command]
pub async fn cmd_discover_shared_channels_from_storage(
    state: State<'_, TelegramState>,
    db_pool: State<'_, DbConnection>,
) -> Result<usize, String> {
    // Manifest discovery walks thousands of documents over the same Telegram
    // session a video player is streaming from. Defer it while playback runs;
    // the next connection/refresh retries it.
    if crate::server::playback_active() {
        log::info!("Shared-channel discovery deferred while video playback is active");
        return Ok(0);
    }
    let client_opt = { state.client.lock().await.clone() };
    #[cfg(debug_assertions)]
    if client_opt.is_none() {
        return Ok(0);
    }
    let client = client_opt.ok_or_else(|| "Client not connected".to_string())?;

    // Channel names live in the Drive directory index, not in file manifests.
    // Parse the registry snapshot without applying its Drive folder tree.
    let names: HashMap<String, String> = {
        let peer = resolve_peer(&client, None, &state.peer_cache).await?;
        let manifests =
            crate::commands::drive_metadata::find_registry_manifests(&client, &peer).await?;
        let mut names = HashMap::new();
        for manifest in manifests {
            for directory in manifest.directories {
                if let Some(logical_id) = directory.backing_logical_channel_id {
                    names.entry(logical_id).or_insert(directory.name);
                }
            }
        }
        log::info!(
            "Shared-channel discovery has {} registry name(s)",
            names.len()
        );
        names
    };

    let storages: Vec<(i64, String)> = {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        let mut stmt = conn
            .prepare(
                "SELECT backing_channel_id, logical_id FROM logical_channels
                 WHERE role != 'drive_storage' AND backing_channel_id > 0",
            )
            .map_err(|error: sqlite::Error| error.to_string())?;
        let mut storages = Vec::new();
        while let sqlite::State::Row = stmt.next().map_err(|error| error.to_string())? {
            storages.push((
                stmt.read::<i64, _>(0).map_err(|error| error.to_string())?,
                stmt.read::<String, _>(1)
                    .map_err(|error| error.to_string())?,
            ));
        }
        storages
    };

    #[derive(Default)]
    struct Discovered {
        created_at: i64,
        manifests: Vec<crate::commands::logical_files::LogicalFileManifestV1>,
    }

    let mut created = 0usize;
    for (storage_id, own_logical_id) in storages {
        let peer = match resolve_peer(&client, Some(storage_id), &state.peer_cache).await {
            Ok(peer) => peer,
            Err(error) => {
                log::warn!("Shared-channel discovery skipped storage {storage_id}: {error}");
                continue;
            }
        };
        let messages = match collect_channel_media_messages(
            &client,
            &peer,
            tl::enums::MessagesFilter::InputMessagesFilterDocument,
        )
        .await
        {
            Ok(messages) => messages,
            Err(error) => {
                log::warn!("Shared-channel discovery could not scan storage {storage_id}: {error}");
                continue;
            }
        };

        log::info!(
            "Shared-channel discovery scanning {} document(s) in storage {storage_id}",
            messages.len()
        );
        let mut discovered: HashMap<String, Discovered> = HashMap::new();
        for message in messages {
            let Some(Media::Document(document)) = message.media() else {
                continue;
            };
            let Some(file_id) =
                crate::commands::logical_files::manifest_file_id(document.name(), message.text())
            else {
                continue;
            };
            let manifest = match crate::commands::logical_files::download_manifest(
                &client,
                &Media::Document(document),
                Some(&file_id),
                None,
            )
            .await
            {
                Ok(manifest) => manifest,
                Err(error) => {
                    log::warn!("Ignoring invalid shared-channel manifest {file_id}: {error}");
                    continue;
                }
            };
            if manifest.logical_channel_id == own_logical_id {
                continue;
            }
            let entry = discovered
                .entry(manifest.logical_channel_id.clone())
                .or_default();
            if entry.created_at == 0 {
                entry.created_at = manifest.created_at;
            } else {
                entry.created_at = entry.created_at.min(manifest.created_at);
            }
            entry.manifests.push(manifest);
        }

        for (logical_id, found) in discovered {
            let Some(name) = names.get(&logical_id).cloned() else {
                log::warn!(
                    "Shared-channel discovery found manifests for {logical_id} but no registry name"
                );
                continue;
            };
            let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
            let mut known = conn
                .prepare("SELECT 1 FROM logical_channels WHERE logical_id = ?")
                .map_err(|error: sqlite::Error| error.to_string())?;
            known
                .bind((1, logical_id.as_str()))
                .map_err(|error| error.to_string())?;
            if known.next().map_err(|error| error.to_string())? == sqlite::State::Row {
                continue;
            }
            drop(known);

            let mut channel_id = 0;
            for _ in 0..32 {
                let candidate = -((rand::random::<u64>() & ((1_u64 << 52) - 1)) as i64);
                if candidate == 0 {
                    continue;
                }
                let mut exists = conn
                    .prepare("SELECT 1 FROM shared_channel_views WHERE channel_id = ?")
                    .map_err(|error: sqlite::Error| error.to_string())?;
                exists
                    .bind((1, candidate))
                    .map_err(|error| error.to_string())?;
                let taken = exists.next().map_err(|error| error.to_string())? == sqlite::State::Row;
                drop(exists);
                if !taken {
                    channel_id = candidate;
                    break;
                }
            }
            if channel_id == 0 {
                return Err("Could not allocate a shared-channel identity".to_string());
            }

            let record = crate::commands::shared_channels::SharedChannelRecord {
                channel_id,
                logical_id: logical_id.clone(),
                storage_channel_id: storage_id,
                name,
                created_at: found.created_at,
                updated_at: found.created_at,
                deleted_at: None,
            };
            crate::commands::shared_channels::apply_record(&conn, &record)?;
            for manifest in &found.manifests {
                crate::commands::logical_files::persist_manifest(&conn, manifest)?;
            }
            created += 1;
        }
    }

    {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        crate::commands::shared_channels::refresh_aliases(&conn)?;
    }
    Ok(created)
}

async fn get_files_from_telegram(
    folder_id: Option<i64>,
    client: grammers_client::Client,
    peer_cache: Arc<tokio::sync::RwLock<HashMap<i64, Peer>>>,
    db_pool: DbConnection,
) -> Result<Vec<FileMetadata>, String> {
    let mut files = Vec::new();

    let (logical_channel_id, physical_folder_id, is_shared_view) = {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        let logical = match folder_id {
            Some(id) => {
                crate::commands::logical_channels::logical_channel_id_for_backing(&conn, id)?
            }
            None => None,
        };
        let physical = crate::commands::shared_channels::physical_id(&conn, folder_id)?;
        (logical, physical, folder_id.is_some_and(|id| id < 0))
    };
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    enum ManifestKind {
        File,
        Stack,
    }
    enum ChannelManifest {
        File(crate::commands::logical_files::LogicalFileManifestV1),
        Stack(crate::commands::file_stacks::FileStackManifestV1),
    }
    let mut manifest_groups: HashMap<(ManifestKind, String), Vec<(i64, Media)>> = HashMap::new();
    let mut foreign_chunk_message_ids = std::collections::HashSet::new();
    let mut active_remote_manifest_ids = std::collections::HashSet::new();
    let mut stack_manifests = Vec::new();

    let peer = resolve_peer(&client, physical_folder_id, &peer_cache).await?;

    // Part messages of split files, keyed by (base name, total parts):
    // (idx, message id, part size, mime, created_at)
    type MultipartPartGroup = Vec<(u32, i64, u64, Option<String>, String)>;
    let mut part_groups: HashMap<(String, u32), MultipartPartGroup> = HashMap::new();

    // The previous implementation paginated every channel message,
    // including plain text that can never appear in this file listing.
    // Telegram's filtered searches fetch document and photo messages only.
    let (mut document_messages, photo_messages) = tokio::try_join!(
        collect_channel_media_messages(
            &client,
            &peer,
            tl::enums::MessagesFilter::InputMessagesFilterDocument,
        ),
        collect_channel_media_messages(
            &client,
            &peer,
            tl::enums::MessagesFilter::InputMessagesFilterPhotos,
        ),
    )?;
    document_messages.extend(photo_messages);
    document_messages.sort_unstable_by_key(|message| std::cmp::Reverse(message.id()));

    for msg in document_messages {
        if let Some(media) = msg.media() {
            // TeraRelay Drive keeps its global virtual-directory index in a
            // hidden Saved Messages control document. Hide it everywhere,
            // including root listings where there is no logical channel ID.
            if let Media::Document(document) = &media {
                if crate::commands::drive_metadata::is_drive_manifest_document(
                    document.name(),
                    msg.text(),
                ) || crate::drive_stream::is_drive_data_document(document.name(), msg.text())
                    || crate::commands::poster_sync::is_poster_sync_document(
                        document.name(),
                        msg.text(),
                    )
                    || crate::commands::shared_channels::is_shared_views_document(
                        document.name(),
                        msg.text(),
                    )
                {
                    continue;
                }
            }

            // Hidden manifests rebuild the local logical index. Collect them
            // by identity in Telegram's newest-first order so the downloads
            // can run concurrently without trusting older copies.
            if let (Some(_), Media::Document(document)) = (logical_channel_id.as_ref(), &media) {
                let name = document.name();
                let key = crate::commands::file_stacks::stack_manifest_id(name, msg.text())
                    .map(|id| (ManifestKind::Stack, id))
                    .or_else(|| {
                        crate::commands::logical_files::manifest_file_id(name, msg.text())
                            .map(|id| (ManifestKind::File, id))
                    });
                if let Some(key) = key {
                    manifest_groups
                        .entry(key)
                        .or_default()
                        .push((i64::from(msg.id()), media));
                    continue;
                }
            }

            let (name, size, mime, ext) = match media {
                Media::Document(d) => {
                    let doc_name = d.name().to_string();
                    // Prefer the message caption (set by rename via EditMessage) over the
                    // document's built-in filename attribute, so renames persist across refreshes.
                    let caption = msg.text();
                    let display_name = if caption.is_empty() {
                        doc_name.clone()
                    } else {
                        caption.to_string()
                    };
                    if let Some((base, idx, total, _)) = parse_part_name(&display_name) {
                        part_groups
                            .entry((base.to_string(), total))
                            .or_default()
                            .push((
                                idx,
                                msg.id() as i64,
                                d.size() as u64,
                                d.mime_type().map(|s| s.to_string()),
                                msg.date().to_string(),
                            ));
                        continue;
                    }
                    let s = d.size();
                    let m = d.mime_type().map(|s| s.to_string());
                    // Extension always from the original document name for correct file-type icon
                    let e = std::path::Path::new(&doc_name)
                        .extension()
                        .map(|os| os.to_str().unwrap_or("").to_string());
                    (display_name, s, m, e)
                }
                Media::Photo(_) => (
                    "Photo.jpg".to_string(),
                    0,
                    Some("image/jpeg".into()),
                    Some("jpg".into()),
                ),
                _ => ("Unknown".to_string(), 0, None, None),
            };
            files.push(FileMetadata {
                id: msg.id() as i64,
                folder_id,
                name,
                size: size as u64,
                mime_type: mime,
                file_ext: ext,
                created_at: msg.date().to_string(),
                icon_type: "file".into(),
                is_split: false,
                logical_file_id: None,
                stack_id: None,
                stack_name: None,
                stack_version_count: 0,
                stack_label: None,
            });
        }
    }

    if let Some(logical_channel_id) = logical_channel_id.as_deref() {
        let client = &client;
        let resolved = resolve_channel_manifest_groups(
            manifest_groups,
            |(kind, id), media| async move {
                let result = match kind {
                    ManifestKind::File => crate::commands::logical_files::download_manifest(
                        client,
                        &media,
                        Some(&id),
                        None,
                    )
                    .await
                    .map(ChannelManifest::File),
                    ManifestKind::Stack => crate::commands::file_stacks::download_stack_manifest(
                        client,
                        &media,
                        Some(&id),
                        Some(logical_channel_id),
                    )
                    .await
                    .map(ChannelManifest::Stack),
                };
                match result {
                    Ok(manifest) => Some(manifest),
                    Err(error) => {
                        log::warn!(
                            "Ignoring invalid TeraRelay {kind:?} metadata {id} in channel {folder_id:?}: {error}"
                        );
                        None
                    }
                }
            },
        )
        .await;

        for (_, manifest) in resolved {
            match manifest {
                ChannelManifest::Stack(manifest) => stack_manifests.push(manifest),
                ChannelManifest::File(manifest) => {
                    // The newest valid file manifest wins across all views
                    // sharing this peer; an older copy cannot resurrect a move.
                    if manifest.logical_channel_id != logical_channel_id {
                        foreign_chunk_message_ids
                            .extend(manifest.chunks.iter().map(|chunk| chunk.message_id));
                        continue;
                    }
                    let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
                    match crate::commands::logical_files::persist_manifest(&conn, &manifest) {
                        Ok(()) => {
                            if let Err(error) =
                                crate::commands::drive_metadata::ensure_imported_layout_for_file(
                                    &conn,
                                    &manifest.file_id,
                                )
                            {
                                log::warn!(
                                    "Could not reconcile folder placement for {}: {error}",
                                    manifest.file_id,
                                );
                            }
                            active_remote_manifest_ids.insert(manifest.file_id);
                        }
                        Err(error) => log::warn!(
                            "Ignoring TeraRelay manifest {} because local indexing failed: {error}",
                            manifest.file_id,
                        ),
                    }
                }
            }
        }
    }

    // Collapse each part group into a single entry, id = part 1's message id.
    // Incomplete groups (interrupted upload) are still shown; download reports
    // the exact missing part.
    for ((base, _total), mut parts) in part_groups {
        parts.sort_by_key(|p| p.0);
        let total_size: u64 = parts.iter().map(|p| p.2).sum();
        let first = &parts[0];
        let ext = std::path::Path::new(&base)
            .extension()
            .map(|os| os.to_str().unwrap_or("").to_string());
        files.push(FileMetadata {
            id: first.1,
            folder_id,
            name: base,
            size: total_size,
            mime_type: first.3.clone(),
            file_ext: ext,
            created_at: first.4.clone(),
            icon_type: "file".into(),
            is_split: true,
            logical_file_id: None,
            stack_id: None,
            stack_name: None,
            stack_version_count: 0,
            stack_label: None,
        });
    }

    // A shared TeraRelay channel never displays physical messages that were
    // not claimed by its own verified logical-file manifests.
    if is_shared_view {
        files.clear();
    } else {
        files.retain(|file| !foreign_chunk_message_ids.contains(&file.id));
    }

    // Manifest-first channels replace physical Telegram documents with one
    // cached logical entry. Every referenced chunk (including legacy-named
    // chunks) is removed from the fallback list. Files without a manifest stay
    // visible through the legacy path for backward compatibility.
    if let (Some(logical_channel_id), Some(backing_channel_id)) =
        (logical_channel_id.as_deref(), folder_id)
    {
        let (manifest_files, manifest_chunk_ids) = {
            let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
            let manifest_files = crate::commands::logical_files::cached_file_metadata(
                &conn,
                logical_channel_id,
                &active_remote_manifest_ids,
                backing_channel_id,
            )?;
            let manifest_chunk_ids = crate::commands::logical_files::cached_chunk_message_ids(
                &conn,
                logical_channel_id,
                &active_remote_manifest_ids,
            )?;
            (manifest_files, manifest_chunk_ids)
        };

        files.retain(|file| !manifest_chunk_ids.contains(&file.id));
        files.extend(
            manifest_files
                .into_iter()
                .filter(|file| !crate::drive_stream::is_drive_backing_logical_name(&file.name)),
        );
    }

    // iter_messages yields newest first (descending message id); keep that
    // order with collapsed entries positioned by their first part.
    files.sort_by_key(|file| std::cmp::Reverse(file.id));

    // Collapse version stacks only after logical-file manifests have rebuilt
    // stable file identities. The stack anchor preserves chronological position
    // even when the user changes which version is primary.
    if logical_channel_id.is_some() && !stack_manifests.is_empty() {
        files = crate::commands::file_stacks::collapse_files(files, &stack_manifests);
    }

    Ok(files)
}

/// Extract FileMetadata entries from a list of Telegram messages returned by SearchGlobal.
fn extract_search_files(msgs: &[tl::enums::Message]) -> Vec<FileMetadata> {
    let mut files = Vec::new();
    for msg in msgs {
        if let tl::enums::Message::Message(m) = msg {
            if let Some(tl::enums::MessageMedia::Document(d)) = &m.media {
                if let Some(tl::enums::Document::Document(doc)) = &d.document {
                    let doc_name = doc
                        .attributes
                        .iter()
                        .find_map(|a| match a {
                            tl::enums::DocumentAttribute::Filename(f) => Some(f.file_name.clone()),
                            _ => None,
                        })
                        .unwrap_or("Unknown".to_string());

                    // TeraRelay manifest documents are hidden storage metadata,
                    // never user-visible global-search results.
                    if crate::commands::logical_files::manifest_file_id(&doc_name, &m.message)
                        .is_some()
                        || crate::commands::file_stacks::stack_manifest_id(&doc_name, &m.message)
                            .is_some()
                        || crate::commands::drive_metadata::is_drive_manifest_document(
                            &doc_name, &m.message,
                        )
                        || crate::drive_stream::is_drive_data_document(&doc_name, &m.message)
                        || crate::commands::poster_sync::is_poster_sync_document(
                            &doc_name, &m.message,
                        )
                        || crate::commands::shared_channels::is_shared_views_document(
                            &doc_name, &m.message,
                        )
                    {
                        continue;
                    }

                    // Prefer the message caption over the built-in document filename
                    let name = if m.message.is_empty() {
                        doc_name.clone()
                    } else {
                        m.message.clone()
                    };
                    // Split files: represent the whole file by its first part, hide the rest.
                    // (Size shown is part 1's size only; the folder listing has the full sum.)
                    let (name, is_split) = match parse_part_name(&name) {
                        Some((base, 1, _, _)) => (base.to_string(), true),
                        Some(_) => continue,
                        None => (name, false),
                    };
                    let size = doc.size as u64;
                    let mime = doc.mime_type.clone();
                    let ext_source = if is_split { &name } else { &doc_name };
                    let ext = std::path::Path::new(ext_source)
                        .extension()
                        .map(|os| os.to_str().unwrap_or("").to_string());
                    let folder_id = match &m.peer_id {
                        tl::enums::Peer::Channel(c) => Some(c.channel_id),
                        tl::enums::Peer::User(u) => Some(u.user_id),
                        tl::enums::Peer::Chat(c) => Some(c.chat_id),
                    };
                    files.push(FileMetadata {
                        id: m.id as i64,
                        folder_id,
                        name,
                        size,
                        mime_type: Some(mime),
                        file_ext: ext,
                        created_at: m.date.to_string(),
                        icon_type: "file".into(),
                        is_split,
                        logical_file_id: None,
                        stack_id: None,
                        stack_name: None,
                        stack_version_count: 0,
                        stack_label: None,
                    });
                }
            }
        }
    }
    files
}

#[tauri::command]
pub async fn cmd_search_global(
    query: String,
    state: State<'_, TelegramState>,
) -> Result<Vec<FileMetadata>, String> {
    let client_opt = { state.client.lock().await.clone() };
    #[cfg(debug_assertions)]
    if client_opt.is_none() {
        return Ok(Vec::new());
    }
    let client = client_opt.ok_or_else(|| "Client not connected".to_string())?;

    log::info!("Searching global for: {}", query);

    let result = client
        .invoke(&tl::functions::messages::SearchGlobal {
            q: query,
            filter: tl::enums::MessagesFilter::InputMessagesFilterDocument,
            min_date: 0,
            max_date: 0,
            offset_rate: 0,
            offset_peer: tl::enums::InputPeer::Empty,
            offset_id: 0,
            limit: 50,
            folder_id: None,
            broadcasts_only: false,
            groups_only: false,
            users_only: false,
        })
        .await
        .map_err(map_error)?;

    let files = match result {
        tl::enums::messages::Messages::Messages(msgs) => extract_search_files(&msgs.messages),
        tl::enums::messages::Messages::Slice(msgs) => extract_search_files(&msgs.messages),
        _ => Vec::new(),
    };

    Ok(files)
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UniversalSearchResult {
    kind: String,
    file: Option<FileMetadata>,
    folder_id: Option<String>,
    folder_name: Option<String>,
    channel_id: Option<i64>,
    channel_name: String,
    folder_path: Option<String>,
    source: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UniversalSearchResponse {
    results: Vec<UniversalSearchResult>,
    live_failed: bool,
    live_error: Option<String>,
}

fn universal_search_matches(
    file: &FileMetadata,
    folder_path: Option<&str>,
    channel_name: &str,
    query: &str,
) -> bool {
    let needle = query.trim().to_lowercase();
    if needle.len() < 3 {
        return false;
    }
    [
        file.name.as_str(),
        file.stack_name.as_deref().unwrap_or(""),
        folder_path.unwrap_or(""),
        channel_name,
    ]
    .iter()
    .any(|value| value.to_lowercase().contains(&needle))
}

/// Parse a `channel_file_listing_cache` key. `Some(None)` is Personal Vault;
/// a malformed key yields `None` so stale or arbitrary entries are ignored.
fn parse_universal_search_cache_key(key: &str) -> Option<Option<i64>> {
    let mut parts = key.split(':');
    if parts.next()? != "account" {
        return None;
    }
    let account_id = parts.next()?;
    if account_id.is_empty() || account_id.parse::<i64>().is_err() {
        return None;
    }
    match parts.next()? {
        "personal-vault" if parts.next().is_none() => Some(None),
        "folder" => {
            let folder_id = parts.next()?;
            if parts.next().is_some() {
                return None;
            }
            folder_id.parse::<i64>().ok().map(Some)
        }
        _ => None,
    }
}

fn universal_search_result_channel_id(
    listing_folder_id: Option<i64>,
    file_folder_id: Option<i64>,
    use_listing_scope: bool,
) -> Option<i64> {
    if use_listing_scope {
        listing_folder_id
    } else {
        file_folder_id
    }
}

type UniversalSearchChannelMetadata = (HashMap<i64, String>, HashMap<String, String>, HashSet<i64>);

fn universal_search_channel_metadata(
    conn: &sqlite::Connection,
) -> Result<UniversalSearchChannelMetadata, String> {
    let mut channel_names = HashMap::new();
    let mut known_folders = HashSet::new();
    let mut stmt = conn
        .prepare(
            "SELECT fm.channel_id, COALESCE(lc.name, fm.name) AS name
             FROM folder_metadata fm
             LEFT JOIN logical_channels lc ON lc.backing_channel_id = fm.channel_id",
        )
        .map_err(|error| error.to_string())?;
    while stmt.next().map_err(|error| error.to_string())? == sqlite::State::Row {
        let channel_id = stmt
            .read::<i64, _>("channel_id")
            .map_err(|error| error.to_string())?;
        let name = stmt
            .read::<String, _>("name")
            .map_err(|error| error.to_string())?;
        channel_names.insert(channel_id, name);
        known_folders.insert(channel_id);
    }
    drop(stmt);

    let mut stmt = conn
        .prepare("SELECT backing_channel_id, name FROM logical_channels")
        .map_err(|error| error.to_string())?;
    while stmt.next().map_err(|error| error.to_string())? == sqlite::State::Row {
        let channel_id = stmt
            .read::<i64, _>("backing_channel_id")
            .map_err(|error| error.to_string())?;
        let name = stmt
            .read::<String, _>("name")
            .map_err(|error| error.to_string())?;
        known_folders.insert(channel_id);
        channel_names.entry(channel_id).or_insert(name);
    }
    drop(stmt);

    let mut paths = HashMap::new();
    for channel_id in known_folders.iter().copied() {
        let Some(logical_id) =
            crate::commands::logical_channels::logical_channel_id_for_backing(conn, channel_id)?
        else {
            continue;
        };
        let channel_paths =
            crate::commands::drive_metadata::drive_channel_file_paths(conn, &logical_id)?;
        for (file_id, path) in channel_paths.file_paths {
            paths.insert(file_id, path);
        }
    }
    Ok((channel_names, paths, known_folders))
}

fn universal_search_cached_results(
    db_pool: &DbConnection,
    account_id: Option<i64>,
    query: &str,
) -> Result<Vec<UniversalSearchResult>, String> {
    let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
    let (channel_names, paths, known_folders) = universal_search_channel_metadata(&conn)?;
    let prefix = account_id.map(|id| format!("account:{id}:"));
    let mut stmt = conn
        .prepare("SELECT folder_key, files_json FROM channel_file_listing_cache")
        .map_err(|error| error.to_string())?;
    let mut results = Vec::new();

    while stmt.next().map_err(|error| error.to_string())? == sqlite::State::Row {
        let key = stmt
            .read::<String, _>("folder_key")
            .map_err(|error| error.to_string())?;
        if prefix
            .as_ref()
            .is_some_and(|prefix| !key.starts_with(prefix))
        {
            continue;
        }
        let key_folder = match parse_universal_search_cache_key(&key) {
            Some(folder_id) => folder_id,
            None => continue,
        };
        if key_folder.is_some_and(|id| !known_folders.contains(&id)) {
            continue;
        }
        let json = stmt
            .read::<String, _>("files_json")
            .map_err(|error| error.to_string())?;
        let Ok(files) = serde_json::from_str::<Vec<FileMetadata>>(&json) else {
            continue;
        };
        for file in files {
            // A folder that is no longer in the TeraRelay registry must never
            // leak into results, even if a stale cache entry still mentions it.
            if file
                .folder_id
                .is_some_and(|id| !known_folders.contains(&id))
            {
                continue;
            }
            // Windows shared-channel listings are cached under their negative
            // view ID, while each Telegram file still carries the positive
            // physical storage-channel ID. Locate must return the selected
            // listing scope so the UI reopens the same shared view.
            let channel_id = universal_search_result_channel_id(
                key_folder,
                file.folder_id,
                cfg!(target_os = "windows"),
            );
            let channel_name = match channel_id {
                Some(id) => channel_names
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| "TeraRelay folder".to_string()),
                None => "Personal Vault".to_string(),
            };
            let folder_path = file
                .logical_file_id
                .as_deref()
                .and_then(|id| paths.get(id).cloned())
                .or_else(|| paths.get(&file.id.to_string()).cloned());
            if universal_search_matches(&file, folder_path.as_deref(), &channel_name, query) {
                results.push(UniversalSearchResult {
                    kind: "file".to_string(),
                    file: Some(file),
                    folder_id: None,
                    folder_name: None,
                    channel_id,
                    channel_name: channel_name.clone(),
                    folder_path,
                    source: "cache",
                });
            }
        }
    }

    // Also match folder names (so searching "Game of Thrones" shows the folder,
    // not random files inside it). Best-effort: skip if drive tables are absent.
    if let Ok(mut folder_stmt) = conn.prepare(
        "SELECT d.id, d.name, d.parent_id, d.backing_logical_channel_id, lc.name AS channel_name, lc.backing_channel_id
         FROM drive_directories d
         LEFT JOIN logical_channels lc ON lc.logical_id = d.backing_logical_channel_id
         WHERE d.trashed_at IS NULL",
    ) {
        type DirRow = (String, Option<String>, Option<String>, Option<String>, Option<i64>);
        let mut dirs: HashMap<String, DirRow> = HashMap::new();
        while folder_stmt.next().unwrap_or(sqlite::State::Done) == sqlite::State::Row {
            let id = match folder_stmt.read::<String, _>("id") { Ok(v) => v, Err(_) => continue };
            let name = match folder_stmt.read::<String, _>("name") { Ok(v) => v, Err(_) => continue };
            let parent_id = folder_stmt.read::<Option<String>, _>("parent_id").ok().flatten();
            let backing_logical = folder_stmt.read::<Option<String>, _>("backing_logical_channel_id").ok().flatten();
            let ch_name = folder_stmt.read::<Option<String>, _>("channel_name").ok().flatten();
            let backing_channel_id = folder_stmt.read::<Option<i64>, _>("backing_channel_id").ok().flatten();
            dirs.insert(id, (name, parent_id, backing_logical.or(ch_name), None, backing_channel_id));
        }
        drop(folder_stmt);
        let dir_names: HashMap<String, String> = dirs.iter().map(|(id,(name,_,_,_,_))| (id.clone(), name.clone())).collect();
        let dir_parents: HashMap<String, Option<String>> = dirs.iter().map(|(id,(_,p,_,_,_))| (id.clone(), p.clone())).collect();
        let mut dir_paths: HashMap<String, String> = HashMap::new();
        for id in dir_names.keys() {
            let mut parts: Vec<String> = Vec::new();
            let mut cur = Some(id.clone());
            let mut guard = 0;
            while let Some(c) = cur {
                if guard > 64 { break; }
                guard += 1;
                if let Some(n) = dir_names.get(&c) { parts.push(n.clone()); }
                cur = dir_parents.get(&c).cloned().flatten();
            }
            parts.reverse();
            dir_paths.insert(id.clone(), parts.join(" / "));
        }
        let needle = query.trim().to_lowercase();
        for (id, (name, _parent, _logical, _x, backing_channel_id)) in &dirs {
            let path = dir_paths.get(id).cloned();
            let name_match = name.to_lowercase().contains(&needle);
            let path_match = path.as_deref().unwrap_or("").to_lowercase().contains(&needle);
            if !name_match && !path_match { continue; }
            let channel_id = *backing_channel_id;
            if channel_id.is_some_and(|cid| !known_folders.contains(&cid)) && channel_id.is_some() {
                continue;
            }
            let channel_name = channel_id
                .and_then(|cid| channel_names.get(&cid).cloned())
                .unwrap_or_else(|| "TeraRelay folder".to_string());
            results.push(UniversalSearchResult {
                kind: "folder".to_string(),
                file: None,
                folder_id: Some(id.clone()),
                folder_name: Some(name.clone()),
                channel_id,
                channel_name,
                folder_path: path,
                source: "cache",
            });
        }
    }

    Ok(results)
}

fn universal_search_dedupe(results: Vec<UniversalSearchResult>) -> Vec<UniversalSearchResult> {
    let mut seen = HashSet::new();
    let mut deduped = Vec::new();
    for result in results {
        let channel = result.channel_id.unwrap_or_default();
        if result.kind == "folder" {
            let Some(folder_id) = result.folder_id.clone() else {
                continue;
            };
            let key = format!("folder:{channel}:{folder_id}");
            if !seen.insert(key) {
                continue;
            }
            deduped.push(result);
            continue;
        }
        let Some(file) = result.file.as_ref() else {
            continue;
        };
        let logical_id = file.logical_file_id.clone();
        let identity = logical_id.clone().unwrap_or_else(|| file.id.to_string());
        let id_key = format!("id:{channel}:{identity}");
        // A cached copy carries a stable logical ID while the same Telegram
        // message from live search only has its message ID. Only a result
        // without a logical ID checks the content key, so distinct cached files
        // that happen to share a name/size are never collapsed.
        let content_key = format!("content:{channel}:{}:{}", file.name, file.size);
        if seen.contains(&id_key) || (logical_id.is_none() && seen.contains(&content_key)) {
            continue;
        }
        seen.insert(id_key);
        seen.insert(content_key);
        deduped.push(result);
    }
    deduped
}

fn universal_search_finalize(results: Vec<UniversalSearchResult>) -> Vec<UniversalSearchResult> {
    let mut results = universal_search_dedupe(results);
    results.truncate(100);
    results
}

/// Universal search is deliberately cache-only: Telegram global search would
/// surface arbitrary chats and files that are not part of this TeraRelay
/// library. There is no live failure state because no live search is attempted.
fn universal_search_response(
    db_pool: &DbConnection,
    account_id: Option<i64>,
    query: &str,
) -> Result<UniversalSearchResponse, String> {
    let query = query.trim();
    if query.len() < 3 {
        return Ok(UniversalSearchResponse {
            results: Vec::new(),
            live_failed: false,
            live_error: None,
        });
    }
    match universal_search_cached_results(db_pool, account_id, query) {
        Ok(results) => Ok(UniversalSearchResponse {
            results: universal_search_finalize(results),
            live_failed: false,
            live_error: None,
        }),
        Err(error) => {
            log::warn!("Universal cached search failed: {error}");
            Ok(UniversalSearchResponse {
                results: Vec::new(),
                live_failed: false,
                live_error: None,
            })
        }
    }
}

#[tauri::command]
pub async fn cmd_search_universal(
    query: String,
    state: State<'_, TelegramState>,
    db_pool: State<'_, DbConnection>,
) -> Result<UniversalSearchResponse, String> {
    let query = query.trim().to_string();
    if query.len() < 3 {
        return Ok(UniversalSearchResponse {
            results: Vec::new(),
            live_failed: false,
            live_error: None,
        });
    }

    let client_opt = { state.client.lock().await.clone() };
    let account_id = match client_opt.as_ref() {
        Some(client) => get_channel_listing_account_id(client).await.ok(),
        None => channel_listing_account_id_cache()
            .lock()
            .ok()
            .and_then(|cached| *cached),
    };

    universal_search_response(&db_pool, account_id, &query)
}

/// Read cloud file manifests before assigning a new local logical-channel ID.
/// Restrict new-device bootstrap to bounded history and validate downloaded
/// manifests, never trusting a filename or channel title as identity proof.
async fn recover_channel_manifests(
    client: &grammers_client::Client,
    peer: &Peer,
    max_messages: usize,
    shared_logical_ids: &std::collections::HashSet<String>,
) -> Result<
    (
        Option<String>,
        Vec<crate::commands::logical_files::LogicalFileManifestV1>,
    ),
    String,
> {
    let mut logical_id: Option<String> = None;
    let mut manifests = Vec::new();
    // Manifests are documents. Telegram's filtered document search skips all
    // text-only history, which makes fresh-device recovery fast enough to run
    // during a normal channel sync instead of stalling the app for minutes.
    let mut messages = collect_channel_media_messages(
        client,
        peer,
        tl::enums::MessagesFilter::InputMessagesFilterDocument,
    )
    .await?;
    if messages.len() > max_messages {
        return Err(format!(
            "Channel recovery exceeded {max_messages} Telegram documents. Existing storage is unchanged; retry recovery with a larger history window."
        ));
    }
    let mut seen = std::collections::HashSet::new();
    for message in messages.drain(..) {
        let Some(Media::Document(document)) = message.media() else {
            continue;
        };
        let Some(file_id) =
            crate::commands::logical_files::manifest_file_id(document.name(), message.text())
        else {
            continue;
        };
        if seen.contains(&file_id) {
            continue;
        }
        let media = Media::Document(document);
        match crate::commands::logical_files::download_manifest(
            client,
            &media,
            Some(&file_id),
            None,
        )
        .await
        {
            Ok(manifest) => {
                // The shared backing Telegram channel contains multiple
                // verified TeraRelay logical identities. Each shared view has
                // its own registry entry; never adopt its ID as the physical
                // dedicated channel's identity during fresh-device recovery.
                if shared_logical_ids.contains(&manifest.logical_channel_id) {
                    seen.insert(file_id);
                    continue;
                }
                if logical_id
                    .as_ref()
                    .is_some_and(|id| id != &manifest.logical_channel_id)
                {
                    return Err("Channel contains conflicting verified TeraRelay logical identities; refusing unsafe automatic recovery".into());
                }
                // A corrupt newer copy must not hide a valid older manifest.
                seen.insert(file_id);
                logical_id = Some(manifest.logical_channel_id.clone());
                manifests.push(manifest);
            }
            Err(error) => {
                log::warn!(
                    "Ignoring corrupt channel recovery manifest {}: {}",
                    file_id,
                    error
                );
            }
        }
    }
    Ok((logical_id, manifests))
}

async fn channel_has_recent_terarelay_manifest(
    client: &grammers_client::Client,
    peer: &Peer,
) -> Result<bool, String> {
    let mut messages = client.iter_messages(peer).limit(64);
    while let Some(message) = messages.next().await.map_err(|e| e.to_string())? {
        let Some(Media::Document(document)) = message.media() else {
            continue;
        };
        let Some(file_id) =
            crate::commands::logical_files::manifest_file_id(document.name(), message.text())
        else {
            continue;
        };
        let media = Media::Document(document);
        if crate::commands::logical_files::download_manifest(client, &media, Some(&file_id), None)
            .await
            .is_ok()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

// The backing Telegram title is not the stable TeraRelay identity. Users may
// rename a channel in Telegram (removing [TR]) without deleting its storage.
fn is_tera_channel_for_scan(title: &str, known_backing: bool) -> bool {
    let lower = title.to_lowercase();
    known_backing || lower.contains("[tr]") || lower.contains("[td]")
}

#[cfg(test)]
mod channel_title_discovery_tests {
    use super::*;

    #[test]
    fn existing_channel_is_not_lost_after_external_telegram_rename() {
        assert!(is_tera_channel_for_scan("Movie Collection", true));
        assert!(is_tera_channel_for_scan("Movie Collection [TR]", false));
        assert!(is_tera_channel_for_scan("Movie Collection [TD]", false));
        assert!(!is_tera_channel_for_scan("Unrelated channel", false));
    }
}

#[tauri::command]
pub async fn cmd_scan_folders(
    state: State<'_, TelegramState>,
    db_pool: State<'_, DbConnection>,
) -> Result<Vec<FolderMetadata>, String> {
    let client_opt = { state.client.lock().await.clone() };
    #[cfg(debug_assertions)]
    if client_opt.is_none() {
        // If not connected, return whatever is already in the database
        return crate::commands::folder_groups::cmd_get_enriched_folders(db_pool).await;
    }
    let client = client_opt.ok_or_else(|| "Client not connected".to_string())?;

    // Keep a snapshot of known backing IDs outside the Telegram network loop.
    // An external title edit must not hide an existing TeraRelay channel just
    // because its [TR] marker is no longer present in Telegram's title.
    let (known_backing_ids, recovery_needed_ids, shared_ids_by_storage) = {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        let mut shared_ids_by_storage: std::collections::HashMap<
            i64,
            std::collections::HashSet<String>,
        > = std::collections::HashMap::new();
        for view in crate::commands::shared_channels::records(&conn)? {
            // Include deleted views: old control documents still exist, and
            // must never be mistaken for the physical channel identity.
            shared_ids_by_storage
                .entry(view.storage_channel_id)
                .or_default()
                .insert(view.logical_id);
        }
        let mut statement = conn
            .prepare(
                "SELECT c.backing_channel_id,
                        EXISTS(SELECT 1 FROM logical_files f WHERE f.logical_channel_id = c.logical_id)
                 FROM logical_channels c WHERE c.role != 'drive_storage'",
            )
            .map_err(|error: sqlite::Error| error.to_string())?;
        let mut ids = std::collections::HashSet::new();
        let mut recovery_needed = std::collections::HashSet::new();
        while let sqlite::State::Row = statement.next().map_err(|error| error.to_string())? {
            let id = statement
                .read::<i64, _>(0)
                .map_err(|error| error.to_string())?;
            let has_files = statement
                .read::<i64, _>(1)
                .map_err(|error| error.to_string())?
                != 0;
            ids.insert(id);
            if !has_files {
                recovery_needed.insert(id);
            }
        }
        (ids, recovery_needed, shared_ids_by_storage)
    };

    let mut recovered_channels: Vec<(
        i64,
        String,
        String,
        String,
        Vec<crate::commands::logical_files::LogicalFileManifestV1>,
    )> = Vec::new();
    let mut folders = Vec::new();
    let mut dialogs = client.iter_dialogs();
    let mut discovered = HashMap::new();

    log::info!("Starting Folder Scan...");

    while let Some(dialog) = dialogs.next().await.map_err(|e| e.to_string())? {
        // Populate peer cache for every dialog we encounter (free priming)
        match &dialog.peer {
            Peer::Channel(c) => {
                let id = c.raw.id;
                discovered.insert(id, dialog.peer.clone());

                let name = c.raw.title.clone();
                let access_hash = c.raw.access_hash.unwrap_or(0);

                log::debug!("[SCAN] Processing Channel: '{}' (ID: {})", name, id);

                // Strategy 1: Title
                let is_tera_folder =
                    is_tera_channel_for_scan(&name, known_backing_ids.contains(&id));
                if is_tera_folder {
                    log::info!(" -> MATCH via Title: {}", name);
                    let display_name = name
                        .replace(" [TR]", "")
                        .replace(" [tr]", "")
                        .replace("[TR]", "")
                        .replace("[tr]", "")
                        .replace(" [TD]", "")
                        .replace(" [td]", "")
                        .replace("[TD]", "")
                        .replace("[td]", "")
                        .trim()
                        .to_string();
                    let username = c.raw.username.clone();
                    let is_public = username.is_some();
                    folders.push(FolderMetadata {
                        id,
                        name: display_name.clone(),
                        parent_id: None,
                        username,
                        is_public,
                        group_id: None,
                        display_order: 0,
                        role: Some(if c.raw.creator { "owner" } else { "member" }.to_string()),
                    });
                    if !known_backing_ids.contains(&id) || recovery_needed_ids.contains(&id) {
                        match recover_channel_manifests(
                            &client,
                            &dialog.peer,
                            50_000,
                            &shared_ids_by_storage.get(&id).cloned().unwrap_or_default(),
                        )
                        .await
                        {
                            Ok((Some(logical_id), manifests)) => recovered_channels.push((
                                id,
                                logical_id,
                                display_name,
                                if c.raw.creator { "owner" } else { "member" }.to_string(),
                                manifests,
                            )),
                            Ok((None, _)) => {}
                            Err(error) => log::warn!("Channel {} recovery deferred: {}", id, error),
                        }
                    }
                    continue;
                }

                // Strategy 2: About (Only if we are the creator to avoid rate limits on third-party channels)
                if c.raw.creator {
                    let input_chan = tl::enums::InputChannel::Channel(tl::types::InputChannel {
                        channel_id: c.raw.id,
                        access_hash,
                    });

                    match client
                        .invoke(&tl::functions::channels::GetFullChannel {
                            channel: input_chan,
                        })
                        .await
                    {
                        Ok(tl::enums::messages::ChatFull::Full(f)) => {
                            if let tl::enums::ChatFull::Full(cf) = f.full_chat {
                                if cf.about.contains("[terarelay-folder]") {
                                    log::info!(" -> MATCH via About: {}", name);
                                    let username = c.raw.username.clone();
                                    let is_public = username.is_some();
                                    folders.push(FolderMetadata {
                                        id,
                                        name: name.clone(),
                                        parent_id: None,
                                        username,
                                        is_public,
                                        group_id: None,
                                        display_order: 0,
                                        role: Some("owner".to_string()),
                                    });
                                }
                            }
                        }
                        Err(e) => log::warn!(" -> Failed to get full info: {}", e),
                    }
                }
                // A channel with a renamed title and description can still be
                // identified by a valid remote file manifest. Never classify
                // arbitrary channel media as TeraRelay without validation.
                if c.raw.creator && !folders.iter().any(|folder| folder.id == id) {
                    match channel_has_recent_terarelay_manifest(&client, &dialog.peer).await {
                        Ok(true) => {
                            folders.push(FolderMetadata {
                                id,
                                name: name.clone(),
                                parent_id: None,
                                username: c.raw.username.clone(),
                                is_public: c.raw.username.is_some(),
                                group_id: None,
                                display_order: 0,
                                role: Some("owner".into()),
                            });
                        }
                        Ok(false) => {}
                        Err(error) => {
                            log::warn!("Renamed channel {} discovery deferred: {}", id, error)
                        }
                    }
                }
                if folders.iter().any(|folder| folder.id == id)
                    && (!known_backing_ids.contains(&id) || recovery_needed_ids.contains(&id))
                {
                    match recover_channel_manifests(
                        &client,
                        &dialog.peer,
                        50_000,
                        &shared_ids_by_storage.get(&id).cloned().unwrap_or_default(),
                    )
                    .await
                    {
                        Ok((Some(logical_id), manifests)) => recovered_channels.push((
                            id,
                            logical_id,
                            name.clone(),
                            "owner".to_string(),
                            manifests,
                        )),
                        Ok((None, _)) => {}
                        Err(error) => log::warn!("Channel {} recovery deferred: {}", id, error),
                    }
                }
            }
            Peer::User(u) => {
                discovered.insert(u.raw.id(), dialog.peer.clone());
                log::debug!("[SCAN] Cached User Peer: {}", u.raw.id());
            }
            peer => {
                log::debug!("[SCAN] Skipped Peer: {:?}", peer);
            }
        }
    }

    {
        let mut cache = state.peer_cache.write().await;
        cache.extend(discovered);
    }

    let cache_len = state.peer_cache.read().await.len();
    log::info!(
        "Scan complete. Found {} folders. Peer cache size: {}.",
        folders.len(),
        cache_len
    );

    let discovered_channels: std::collections::HashSet<i64> = folders
        .iter()
        .filter(|folder| folder.id > 0)
        .map(|folder| folder.id)
        .collect();
    for storage_id in &discovered_channels {
        if let Err(error) = crate::commands::shared_channels::sync_shared_views_for_storage(
            &client,
            state.inner(),
            db_pool.inner(),
            *storage_id,
        )
        .await
        {
            log::warn!("Shared list sync skipped for {storage_id}: {error}");
        }
    }

    // Bootstrap the verified remote IDs *before* the normal folder enrichment
    // creates any local placeholder IDs. Use one savepoint per channel so a
    // malformed manifest cannot partially replace valid local metadata.
    let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
    for (backing_id, logical_id, name, role, manifests) in recovered_channels {
        conn.execute("SAVEPOINT channel_recovery")
            .map_err(|e: sqlite::Error| e.to_string())?;
        let adopted = (|| -> Result<(), String> {
            crate::commands::logical_channels::adopt_verified_channel_id(
                &conn,
                backing_id,
                &logical_id,
                &name,
                &role,
            )?;
            for manifest in &manifests {
                crate::commands::logical_files::persist_manifest(&conn, manifest)?;
            }
            Ok(())
        })();
        match adopted {
            Ok(()) => conn
                .execute("RELEASE SAVEPOINT channel_recovery")
                .map_err(|e: sqlite::Error| e.to_string())?,
            Err(error) => {
                let _ = conn.execute("ROLLBACK TO SAVEPOINT channel_recovery");
                let _ = conn.execute("RELEASE SAVEPOINT channel_recovery");
                log::warn!(
                    "Channel {} recovery preserved existing data: {}",
                    backing_id,
                    error
                );
            }
        }
    }
    // Add first-class shared-storage channels when their backing Telegram
    // channel was seen in this scan, regardless of whether this account is the
    // creator or a member. A shared view can be backed by a channel that the
    // local account joined, and hiding it there made channels disappear after
    // signing in on a second device.
    for view in crate::commands::shared_channels::records(&conn)? {
        if view.deleted_at.is_none() && discovered_channels.contains(&view.storage_channel_id) {
            folders.push(FolderMetadata {
                id: view.channel_id,
                parent_id: None,
                name: view.name,
                username: None,
                is_public: false,
                group_id: None,
                display_order: 0,
                role: crate::commands::logical_channels::role_for_backing_channel(
                    &conn,
                    view.channel_id,
                )
                .ok()
                .flatten()
                .or(Some("member".to_string())),
            });
        }
    }
    crate::commands::shared_channels::refresh_aliases(&conn)?;
    let enriched = crate::commands::folder_groups::get_enriched_folders_internal(&conn, folders)?;
    Ok(enriched)
}

/// A bounded, symlink-safe snapshot of the regular files in a selected upload folder.
/// Paths are absolute local sources; relative_path is the original Drive path below the folder.
#[derive(Debug, Clone, Serialize)]
pub struct FolderUploadFile {
    pub path: String,
    pub relative_path: String,
    pub name: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct FolderUploadManifest {
    pub folder_name: String,
    /// Canonical selected root used to reject source-path substitutions at upload time.
    pub source_root: String,
    pub files: Vec<FolderUploadFile>,
    /// All nested directories, including empty ones, relative to the selected root.
    pub directories: Vec<String>,
    pub total_size: u64,
}

const MAX_FOLDER_UPLOAD_FILES: usize = 10_000;
const MAX_FOLDER_UPLOAD_DIRECTORIES: usize = 2_000;
const MAX_FOLDER_UPLOAD_ENTRIES: usize = MAX_FOLDER_UPLOAD_FILES + MAX_FOLDER_UPLOAD_DIRECTORIES;

fn folder_upload_relative_path(
    root: &std::path::Path,
    path: &std::path::Path,
) -> Result<String, String> {
    path.strip_prefix(root)
        .map_err(|_| {
            format!(
                "Folder entry escaped the selected directory: {}",
                path.display()
            )
        })?
        .components()
        .map(|component| {
            component
                .as_os_str()
                .to_str()
                .filter(|part| {
                    !part.is_empty()
                        && *part != "."
                        && *part != ".."
                        && !part.contains('/')
                        && !part.contains('\\')
                })
                .map(str::to_string)
                .ok_or_else(|| {
                    format!(
                        "Folder contains an unsupported path name: {}",
                        path.display()
                    )
                })
        })
        .collect::<Result<Vec<_>, _>>()
        .map(|parts| parts.join("/"))
}

#[tauri::command]
pub async fn cmd_list_folder_upload_files(
    folder_path: String,
) -> Result<FolderUploadManifest, String> {
    tokio::task::spawn_blocking(move || list_folder_upload_files_blocking(folder_path))
        .await
        .map_err(|error| format!("Folder inspection task failed: {error}"))?
}

fn list_folder_upload_files_blocking(folder_path: String) -> Result<FolderUploadManifest, String> {
    let source = std::path::Path::new(&folder_path)
        .canonicalize()
        .map_err(|error| format!("Could not open selected folder: {error}"))?;
    if !source.is_dir() {
        return Err("The selected upload source is not a folder".to_string());
    }
    let source_root = source
        .to_str()
        .ok_or_else(|| "The selected folder path is not valid UTF-8".to_string())?
        .to_string();
    let folder_name = source
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.trim().is_empty())
        .ok_or_else(|| "The selected folder has no supported name".to_string())?
        .to_string();

    let mut files = Vec::new();
    let mut directories = Vec::new();
    let mut total_size = 0u64;
    let mut entries_seen = 0usize;
    for entry in walkdir::WalkDir::new(&source)
        .min_depth(1)
        .follow_links(false)
        .sort_by_file_name()
    {
        let entry = entry.map_err(|error| {
            format!("Could not safely inspect the selected folder. No files were queued: {error}")
        })?;
        entries_seen = entries_seen.saturating_add(1);
        if entries_seen > MAX_FOLDER_UPLOAD_ENTRIES {
            return Err(format!("Folder contains more than {MAX_FOLDER_UPLOAD_ENTRIES} entries; split it into smaller uploads"));
        }
        let kind = entry.file_type();
        if kind.is_symlink() {
            return Err(format!(
                "Folder contains a symbolic link ({}). Remove links and retry so files outside the selected folder are never uploaded accidentally.",
                entry.path().display()
            ));
        }
        let relative_path = folder_upload_relative_path(&source, entry.path())?;
        if kind.is_dir() {
            if directories.len() >= MAX_FOLDER_UPLOAD_DIRECTORIES {
                return Err(format!(
                    "Folder contains more than {MAX_FOLDER_UPLOAD_DIRECTORIES} subfolders"
                ));
            }
            directories.push(relative_path);
            continue;
        }
        if !kind.is_file() {
            return Err(format!(
                "Folder contains an unsupported special file: {}",
                entry.path().display()
            ));
        }
        if files.len() >= MAX_FOLDER_UPLOAD_FILES {
            return Err(format!(
                "Folder contains more than {MAX_FOLDER_UPLOAD_FILES} files"
            ));
        }
        let canonical_file = entry.path().canonicalize().map_err(|error| {
            format!(
                "Could not resolve folder file {}: {error}",
                entry.path().display()
            )
        })?;
        if !canonical_file.starts_with(&source) {
            return Err(format!(
                "Folder file escaped the selected directory: {}",
                entry.path().display()
            ));
        }
        let metadata =
            std::fs::symlink_metadata(entry.path()).map_err(|error| error.to_string())?;
        if !metadata.file_type().is_file() {
            return Err(format!(
                "Folder file changed while being inspected: {}",
                entry.path().display()
            ));
        }
        let name = entry
            .file_name()
            .to_str()
            .filter(|name| {
                !name.is_empty()
                    && *name != "."
                    && *name != ".."
                    && !name.contains('/')
                    && !name.contains('\\')
            })
            .ok_or_else(|| {
                format!(
                    "Folder contains an unsupported file name: {}",
                    entry.path().display()
                )
            })?
            .to_string();
        total_size = total_size
            .checked_add(metadata.len())
            .ok_or_else(|| "The selected folder is too large to calculate safely".to_string())?;
        let source_path = canonical_file.to_str().ok_or_else(|| {
            format!(
                "Folder path is not valid UTF-8: {}",
                canonical_file.display()
            )
        })?;
        files.push(FolderUploadFile {
            path: source_path.to_string(),
            relative_path,
            name,
            size: metadata.len(),
        });
    }

    Ok(FolderUploadManifest {
        folder_name,
        source_root,
        files,
        directories,
        total_size,
    })
}

/// Revalidate the source selected during folder enumeration immediately before
/// upload. A changed folder root, symlink substitution, or path redirected outside
/// that root must never turn a folder upload into an arbitrary local-file upload.
async fn validate_folder_upload_source(path: &str, expected_root: &str) -> Result<(), String> {
    let root_input = std::path::Path::new(expected_root);
    let root = tokio::fs::canonicalize(root_input)
        .await
        .map_err(|error| format!("Selected folder is no longer available: {error}"))?;
    if root != root_input {
        return Err(
            "Selected folder path changed after it was inspected. Select the folder again."
                .to_string(),
        );
    }

    let source_input = std::path::Path::new(path);
    let metadata = tokio::fs::symlink_metadata(source_input)
        .await
        .map_err(|error| format!("Selected folder file is no longer available: {error}"))?;
    if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
        return Err("A selected folder file was replaced by a symbolic link or non-file. Select the folder again.".to_string());
    }
    let source = tokio::fs::canonicalize(source_input)
        .await
        .map_err(|error| format!("Cannot resolve selected folder file: {error}"))?;
    if source != source_input || !source.starts_with(&root) || source == root {
        return Err(
            "A selected folder file moved outside the original folder. Select the folder again."
                .to_string(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod folder_upload_manifest_tests {
    use super::{list_folder_upload_files_blocking, validate_folder_upload_source};

    fn test_root(label: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "terarelay-folder-upload-{label}-{:032x}",
            rand::random::<u128>()
        ))
    }

    #[test]
    fn folder_inventory_preserves_nested_paths_and_empty_directories() {
        let root = test_root("nested");
        std::fs::create_dir_all(root.join("Season 01")).unwrap();
        std::fs::create_dir_all(root.join("Extras/Empty")).unwrap();
        std::fs::write(root.join("Season 01/Episode 01.mkv"), b"episode").unwrap();
        std::fs::write(root.join("poster.jpg"), b"poster").unwrap();

        let manifest = list_folder_upload_files_blocking(root.to_string_lossy().into()).unwrap();
        assert_eq!(
            manifest.folder_name,
            root.file_name().unwrap().to_string_lossy()
        );
        assert_eq!(manifest.files.len(), 2);
        assert_eq!(manifest.total_size, 13);
        assert!(manifest.files.iter().any(|file| {
            file.relative_path == "Season 01/Episode 01.mkv" && file.name == "Episode 01.mkv"
        }));
        assert!(manifest
            .files
            .iter()
            .any(|file| { file.relative_path == "poster.jpg" && file.name == "poster.jpg" }));
        assert!(manifest.directories.contains(&"Season 01".to_string()));
        assert!(manifest.directories.contains(&"Extras".to_string()));
        assert!(manifest.directories.contains(&"Extras/Empty".to_string()));

        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn folder_inventory_rejects_symlinks_before_queueing_any_files() {
        use std::os::unix::fs::symlink;

        let root = test_root("symlink");
        let outside = test_root("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), b"outside").unwrap();
        symlink(outside.join("secret.txt"), root.join("escape.txt")).unwrap();

        let error = list_folder_upload_files_blocking(root.to_string_lossy().into()).unwrap_err();
        assert!(error.contains("symbolic link"));

        std::fs::remove_dir_all(root).unwrap();
        std::fs::remove_dir_all(outside).unwrap();
    }

    #[tokio::test]
    async fn folder_upload_revalidates_root_and_rejects_outside_or_symlinked_files() {
        let root = test_root("source-validation");
        let outside = test_root("source-validation-outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let inside_file = root.join("episode.mkv");
        let outside_file = outside.join("outside.mkv");
        std::fs::write(&inside_file, b"episode").unwrap();
        std::fs::write(&outside_file, b"outside").unwrap();

        let root_path = root.canonicalize().unwrap().to_string_lossy().into_owned();
        let inside_path = inside_file
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let outside_path = outside_file
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();

        validate_folder_upload_source(&inside_path, &root_path)
            .await
            .unwrap();

        let outside_error = validate_folder_upload_source(&outside_path, &root_path)
            .await
            .unwrap_err();
        assert!(outside_error.contains("moved outside"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let linked_file = root.join("linked-episode.mkv");
            symlink(&outside_file, &linked_file).unwrap();
            let linked_path = linked_file.to_string_lossy().into_owned();
            let symlink_error = validate_folder_upload_source(&linked_path, &root_path)
                .await
                .unwrap_err();
            assert!(symlink_error.contains("symbolic link"));
        }

        std::fs::remove_dir_all(root).unwrap();
        std::fs::remove_dir_all(outside).unwrap();
    }
}

/// Zip a folder's contents into a temp file and return the path.
/// The resulting zip preserves the relative directory structure.
#[tauri::command]
pub async fn cmd_zip_folder(folder_path: String) -> Result<String, String> {
    let folder_path = if cfg!(target_os = "android") {
        clean_android_path(&folder_path)
    } else {
        folder_path
    };

    let src = std::path::Path::new(&folder_path)
        .canonicalize()
        .map_err(|e| format!("Invalid folder path: {}", e))?;
    if !src.is_dir() {
        return Err(format!("'{}' is not a directory", folder_path));
    }

    let folder_name = src
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "folder".to_string());

    let zip_dir =
        std::env::temp_dir().join(format!("terarelay-zip-{:032x}", rand::random::<u128>()));
    std::fs::create_dir(&zip_dir)
        .map_err(|e| format!("Failed to create archive directory: {e}"))?;
    let zip_path = zip_dir.join(format!("{}.zip", folder_name));
    let src_owned = src.clone();
    let out_path = zip_path.clone();
    let archive_dir = zip_dir.clone();

    // Run blocking I/O on a dedicated thread so we don't stall the async runtime
    let archive_result = tokio::task::spawn_blocking(move || {
        let file = std::fs::File::create(&out_path)
            .map_err(|e| format!("Failed to create zip file: {}", e))?;
        let mut zip_writer = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .large_file(true);

        for entry in walkdir::WalkDir::new(&src_owned)
            .into_iter()
            .filter_entry(|entry| entry.path() != archive_dir)
        {
            let entry = entry.map_err(|e| {
                #[cfg(target_os = "linux")]
                if e.io_error().and_then(std::io::Error::raw_os_error) == Some(libc::ENOTCONN) {
                    let path = e.path().map(|p| p.display().to_string()).unwrap_or_default();
                    return format!(
                        "Cannot read disconnected filesystem '{}'. Reconnect or unmount that filesystem, then retry the folder upload. No files were skipped. ({e})",
                        path
                    );
                }
                format!("Failed to read folder entry: {e}. No files were skipped.")
            })?;
            let path = entry.path();
            if path == src_owned {
                continue;
            }
            let relative = path
                .strip_prefix(&src_owned)
                .map_err(|e| format!("Invalid archive entry '{}': {e}", path.display()))?;
            // ZIP names use forward slashes even when the source is on Windows.
            // Reject unrepresentable names rather than silently merging distinct paths.
            let name = relative
                .components()
                .map(|part| {
                    part.as_os_str().to_str().ok_or_else(|| {
                        format!("Cannot archive non-UTF-8 entry '{}'", path.display())
                    })
                })
                .collect::<Result<Vec<_>, _>>()?
                .join("/");
            let kind = entry.file_type();

            if kind.is_symlink() {
                // Store the link itself; never read outside the selected folder or
                // traverse directory links. Dangling links are valid archive entries.
                let target = std::fs::read_link(path)
                    .map_err(|e| format!("Failed to read link '{}': {e}", name))?;
                let target = target.to_str().ok_or_else(|| {
                    format!("Cannot archive non-UTF-8 link target '{}'", name)
                })?;
                #[cfg(target_os = "windows")]
                let target = target.replace('\\', "/");
                zip_writer
                    .add_symlink(&name, target, options)
                    .map_err(|e| format!("Failed to add link '{}': {e}", name))?;
            } else if kind.is_file() {
                let mut open = std::fs::OpenOptions::new();
                open.read(true);
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    open.custom_flags(libc::O_NOFOLLOW);
                }
                #[cfg(target_os = "windows")]
                {
                    use std::os::windows::fs::OpenOptionsExt;
                    // FILE_FLAG_OPEN_REPARSE_POINT: do not follow a replaced link.
                    open.custom_flags(0x00200000);
                }
                let mut f = open
                    .open(path)
                    .map_err(|e| format!("Failed to open '{}': {}", name, e))?;
                if !f.metadata().map_err(|e| format!("Failed to inspect '{}': {e}", name))?.is_file() {
                    return Err(format!("Archive entry '{}' changed during upload", name));
                }
                zip_writer
                    .start_file(&name, options)
                    .map_err(|e| format!("Failed to add '{}': {}", name, e))?;
                std::io::copy(&mut f, &mut zip_writer)
                    .map_err(|e| format!("Failed to write '{}': {}", name, e))?;
            } else if kind.is_dir() {
                let dir_name = format!("{name}/");
                zip_writer
                    .add_directory(&dir_name, options)
                    .map_err(|e| format!("Failed to add dir '{}': {}", dir_name, e))?;
            } else {
                return Err(format!(
                    "Unsupported folder entry '{}': only files, directories, and symbolic links can be archived",
                    name
                ));
            }
        }

        zip_writer
            .finish()
            .map_err(|e| format!("Failed to finalize zip: {}", e))?;
        let size = std::fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
        Ok::<(String, u64), String>((out_path.to_string_lossy().to_string(), size))
    })
    .await;
    let (zip_path_str, zip_size) = match archive_result {
        Ok(Ok(archive)) => archive,
        result => {
            // Only remove the output owned by this archive attempt.
            let _ = std::fs::remove_file(&zip_path);
            let _ = std::fs::remove_dir(&zip_dir);
            return Err(match result {
                Ok(Err(error)) => error,
                Err(error) => format!("Zip task panicked: {}", error),
                Ok(Ok(_)) => unreachable!(),
            });
        }
    };

    if let Err(error) = register_temporary_output(&zip_path) {
        // Never return an output the application cannot clean up.
        let _ = std::fs::remove_file(&zip_path);
        let _ = std::fs::remove_dir(&zip_dir);
        return Err(error);
    }
    log::info!(
        "Zipped '{}' -> '{}' ({} bytes)",
        folder_name,
        zip_path_str,
        zip_size
    );

    Ok(zip_path_str)
}

/// Validate both temporary-output formats used by the callers of
/// cmd_delete_temp_zip. Merely being inside the system temp directory is not
/// proof that a file belongs to TeraRelay, and must not grant delete authority.
/// Folder uploads produce <temp>/terarelay-zip-<32 hex>/<name>.zip; archive
/// previews produce <temp>/archive_extract_<current pid>_<nonce>_<name>.
fn permitted_temporary_cleanup_parent(
    path: &std::path::Path,
    temp_root: &std::path::Path,
) -> Result<Option<std::path::PathBuf>, String> {
    let name = path
        .file_name()
        .and_then(|part| part.to_str())
        .ok_or_else(|| "Invalid temporary output filename".to_string())?;
    let parent = path
        .parent()
        .ok_or_else(|| "Temporary output has no parent directory".to_string())?
        .canonicalize()
        .map_err(|e| format!("Invalid temporary output directory: {e}"))?;

    if parent == temp_root {
        let prefix = format!("archive_extract_{}_", std::process::id());
        let valid = name
            .strip_prefix(&prefix)
            .and_then(|remaining| remaining.split_once('_'))
            .is_some_and(|(nonce, entry_name)| {
                !entry_name.is_empty() && nonce.parse::<u64>().is_ok()
            });
        return if valid {
            Ok(None)
        } else {
            Err("Refusing to delete an unrelated temporary file".to_string())
        };
    }

    let valid_archive_parent = parent
        .parent()
        .is_some_and(|grandparent| grandparent == temp_root)
        && parent
            .file_name()
            .and_then(|part| part.to_str())
            .and_then(|part| part.strip_prefix("terarelay-zip-"))
            .is_some_and(|nonce| {
                nonce.len() == 32 && nonce.bytes().all(|ch| ch.is_ascii_hexdigit())
            });

    if valid_archive_parent && path.extension().is_some_and(|ext| ext == "zip") {
        return Ok(Some(parent));
    }

    Err("Refusing to delete an unrelated temporary file".to_string())
}

/// Register an output already created by one of the two known producers.
/// Cleanup refuses lookalike paths that were not created by this process.
pub(crate) fn register_temporary_output(path: &std::path::Path) -> Result<(), String> {
    let tmp = std::env::temp_dir()
        .canonicalize()
        .map_err(|e| format!("Could not resolve temp directory: {e}"))?;
    let valid_parent = permitted_temporary_cleanup_parent(path, &tmp)?;
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| format!("Cannot inspect temporary output: {e}"))?;
    if !meta.file_type().is_file() {
        return Err("Refusing to register a symlink or non-file output".to_string());
    }
    let canonical = path
        .canonicalize()
        .map_err(|e| format!("Cannot resolve temporary output: {e}"))?;
    if canonical.parent() != Some(valid_parent.as_deref().unwrap_or(&tmp)) {
        return Err(
            "Refusing to register a temporary output outside its owner directory".to_string(),
        );
    }
    let mut registered = owned_temp_outputs()
        .lock()
        .map_err(|_| "Temporary output ownership store is unavailable".to_string())?;
    registered.retain(|known| known.is_file());
    if registered.len() >= MAX_OWNED_TEMP_OUTPUTS && !registered.contains(&canonical) {
        return Err("Too many pending temporary outputs".to_string());
    }
    registered.insert(canonical);
    Ok(())
}

/// Delete only a TeraRelay-owned folder-upload ZIP or extracted archive entry.
#[tauri::command]
pub async fn cmd_delete_temp_zip(path: String) -> Result<(), String> {
    let path_clone = path.clone();
    tokio::task::spawn_blocking(move || {
        let p = std::path::Path::new(&path_clone);
        if !p.exists() {
            return Ok(());
        }
        let tmp = std::env::temp_dir()
            .canonicalize()
            .map_err(|e| format!("Could not resolve temp directory: {e}"))?;
        let owned_zip_parent = permitted_temporary_cleanup_parent(p, &tmp)?;
        let metadata = std::fs::symlink_metadata(p)
            .map_err(|e| format!("Failed to inspect temporary output: {e}"))?;
        if !metadata.file_type().is_file() {
            return Err("Refusing to delete a symlink or non-file temporary output".to_string());
        }
        let canonical_p = p
            .canonicalize()
            .map_err(|e| format!("Invalid temporary output path: {e}"))?;
        let actual_parent = canonical_p
            .parent()
            .ok_or_else(|| "Temporary output has no resolved parent".to_string())?;
        if actual_parent != owned_zip_parent.as_deref().unwrap_or(&tmp) {
            return Err(
                "Refusing to delete temporary output outside its owner directory".to_string(),
            );
        }

        let mut registered = owned_temp_outputs()
            .lock()
            .map_err(|_| "Temporary output ownership store is unavailable".to_string())?;
        if !registered.contains(&canonical_p) {
            return Err("Refusing to delete an unregistered temporary output".to_string());
        }
        std::fs::remove_file(&canonical_p).map_err(|e| e.to_string())?;
        registered.remove(&canonical_p);
        if let Some(parent) = owned_zip_parent {
            let _ = std::fs::remove_dir(parent);
        }
        log::info!("Cleaned up TeraRelay temporary output: {}", path_clone);
        Ok(())
    })
    .await
    .map_err(|e| format!("Task panicked: {e}"))?
}

#[cfg(test)]
mod focused_transfer_tests {
    use super::*;
    use std::collections::VecDeque;
    use std::io::Read;
    use std::time::{Duration, Instant};

    #[test]
    fn resumed_terabyte_cache_does_not_consume_the_network_throttle_budget() {
        let cached = 1_000_000_000_000;
        assert_eq!(
            download_throttle_delay(cached + 1_048_576, cached, 1.0, 1_048_576),
            Duration::ZERO
        );
        assert_eq!(
            download_throttle_delay(cached + 1_048_576, cached, 0.5, 1_048_576),
            Duration::from_millis(500)
        );
        assert_eq!(
            download_throttle_delay(cached, cached, 0.001, 1),
            Duration::ZERO
        );
    }

    #[tokio::test]
    async fn failed_download_drains_its_pending_sibling_before_returning() {
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let failed = std::sync::Arc::new(tokio::sync::Notify::new());
        let writes = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let trigger = release.clone();
        let failure_signal = failed.clone();
        let count = writes.clone();
        let mut operation = tokio::spawn(async move {
            drain_download_tasks(futures::stream::iter([0, 1]), 2, |index| {
                let release = release.clone();
                let entered = entered.clone();
                let failed = failed.clone();
                let writes = writes.clone();
                async move {
                    if index == 0 {
                        entered.notified().await;
                        failed.notify_one();
                        return Err("first worker failed".to_string());
                    }
                    entered.notify_one();
                    release.notified().await;
                    writes.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    Ok(())
                }
            })
            .await
        });
        failure_signal.notified().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut operation)
                .await
                .is_err(),
            "Returned before the pending sibling unwound"
        );
        assert_eq!(count.load(std::sync::atomic::Ordering::Relaxed), 0);
        trigger.notify_one();
        assert_eq!(operation.await.unwrap().unwrap_err(), "first worker failed");
        assert_eq!(count.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[test]
    fn resumed_terabyte_cache_is_not_counted_as_new_network_traffic() {
        let cached = 1_000_000_000_000;
        let new_bytes = 1024 * 1024;
        let mut progress = DownloadProgress::new(cached);
        progress.window.samples.front_mut().unwrap().0 -= Duration::from_secs(1);
        let (percent, speed) = progress.update(cached + new_bytes, 10_000_000_000_000, 1.0);
        assert_eq!(percent, 10);
        assert!(speed > 900_000 && speed <= new_bytes);
        assert_eq!(progress.window.total, new_bytes);
    }

    #[test]
    fn bursty_network_updates_keep_a_measured_average_between_reports() {
        let now = Instant::now();
        let bytes = 32 * 1024 * 1024;
        let samples: VecDeque<_> = (0..=48)
            .map(|tick| {
                (
                    now - Duration::from_millis((48 - tick) * 250),
                    if tick < 8 { 0 } else { bytes },
                )
            })
            .collect();
        let mut window = SpeedWindow {
            total: bytes,
            samples,
        };
        let speed = window.update(0, 0.25);
        assert!(
            speed > 2 * 1024 * 1024 && speed < 4 * 1024 * 1024,
            "Coalesced reporting gap produced {speed} B/s instead of the measured average"
        );
    }

    #[test]
    fn measured_average_eventually_reaches_zero_after_a_real_stall() {
        let now = Instant::now();
        let bytes = 32 * 1024 * 1024;
        let samples: VecDeque<_> = (0..=80)
            .map(|tick| {
                (
                    now - Duration::from_millis((80 - tick) * 250),
                    if tick < 8 { 0 } else { bytes },
                )
            })
            .collect();
        let mut window = SpeedWindow {
            total: bytes,
            samples,
        };
        assert_eq!(window.update(0, 0.25), 0);
    }

    struct Fixture {
        root: std::path::PathBuf,
        archives: Vec<std::path::PathBuf>,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            for path in &self.archives {
                let _ = std::fs::remove_file(path);
                if let Some(parent) = path.parent() {
                    let _ = std::fs::remove_dir(parent);
                }
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[tokio::test]
    async fn temporary_cleanup_preserves_unrelated_temp_files_and_cleans_own_outputs() {
        let fixture = Fixture {
            root: std::env::temp_dir().join(format!(
                "terarelay-cleanup-qa-{:016x}",
                rand::random::<u64>()
            )),
            archives: Vec::new(),
        };
        std::fs::create_dir_all(&fixture.root).unwrap();
        let unrelated = fixture.root.join("unrelated.zip");
        std::fs::write(&unrelated, b"unrelated user temp data").unwrap();
        assert!(cmd_delete_temp_zip(unrelated.to_string_lossy().into())
            .await
            .is_err());
        assert_eq!(
            std::fs::read(&unrelated).unwrap(),
            b"unrelated user temp data",
            "Deleting an unrelated temp file would be irreversible data loss"
        );

        // A directory with a lookalike but invalid ZIP owner ID is not enough.
        let lookalike = fixture.root.join("terarelay-zip-not-random");
        std::fs::create_dir(&lookalike).unwrap();
        let lookalike_file = lookalike.join("unowned.zip");
        std::fs::write(&lookalike_file, b"unowned archive").unwrap();
        assert!(cmd_delete_temp_zip(lookalike_file.to_string_lossy().into())
            .await
            .is_err());
        assert_eq!(std::fs::read(&lookalike_file).unwrap(), b"unowned archive");

        // The real folder-upload producer must still be able to clean its own ZIP.
        let source = fixture.root.join("upload-folder");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("data.txt"), b"folder archive fixture").unwrap();
        let zip = cmd_zip_folder(source.to_string_lossy().into())
            .await
            .unwrap();
        let zip_path = std::path::Path::new(&zip);
        assert!(zip_path.is_file());
        let owned_parent = zip_path.parent().unwrap().to_path_buf();
        cmd_delete_temp_zip(zip).await.unwrap();
        assert!(
            !owned_parent.exists(),
            "Owned ZIP and its directory must be removed"
        );

        // The archive viewer writes a single temporary file directly in temp.
        let extracted = std::env::temp_dir().join(format!(
            "archive_extract_{}_{}_fixture.txt",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::write(&extracted, b"archive extraction fixture").unwrap();
        assert!(
            cmd_delete_temp_zip(extracted.to_string_lossy().into())
                .await
                .is_err(),
            "A matching filename alone must not authorize deletion"
        );
        assert_eq!(
            std::fs::read(&extracted).unwrap(),
            b"archive extraction fixture"
        );
        register_temporary_output(&extracted).unwrap();
        cmd_delete_temp_zip(extracted.to_string_lossy().into())
            .await
            .unwrap();
        assert!(!extracted.exists(), "Owned extracted entry must be removed");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn temporary_cleanup_rejects_symlink_even_inside_owned_zip_directory() {
        let fixture = Fixture {
            root: std::env::temp_dir().join(format!(
                "terarelay-cleanup-symlink-qa-{:016x}",
                rand::random::<u64>()
            )),
            archives: Vec::new(),
        };
        std::fs::create_dir_all(&fixture.root).unwrap();
        let target = fixture.root.join("valuable.txt");
        std::fs::write(&target, b"preserve").unwrap();
        let fake_owned_dir =
            std::env::temp_dir().join(format!("terarelay-zip-{:032x}", rand::random::<u128>()));
        std::fs::create_dir(&fake_owned_dir).unwrap();
        let link = fake_owned_dir.join("other.zip");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(register_temporary_output(&link).is_err());
        assert!(cmd_delete_temp_zip(link.to_string_lossy().into())
            .await
            .is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"preserve");
        std::fs::remove_file(&link).unwrap();
        std::fs::remove_dir(&fake_owned_dir).unwrap();
    }

    #[tokio::test]
    async fn folder_archives_reserve_zip64_and_preserve_large_entry_contents() {
        use std::io::{Seek, SeekFrom, Write};
        let mut fixture = Fixture {
            root: std::env::temp_dir()
                .join(format!("terarelay-zip64-qa-{}", rand::random::<u64>())),
            archives: Vec::new(),
        };
        std::fs::create_dir_all(&fixture.root).unwrap();
        // The normal suite verifies the ZIP64 wire format with a small file.
        // A targeted run can exercise the real 4 GiB boundary with a sparse source.
        let size = std::env::var("TERA_QA_ZIP64_BYTES")
            .ok()
            .map(|value| value.parse::<u64>().unwrap())
            .unwrap_or(1024);
        let first = b"zip64-first";
        let last = b"zip64-last";
        assert!(size > (first.len() + last.len()) as u64);
        let mut source = std::fs::File::create(fixture.root.join("large.bin")).unwrap();
        source.set_len(size).unwrap();
        source.write_all(first).unwrap();
        source.seek(SeekFrom::End(-(last.len() as i64))).unwrap();
        source.write_all(last).unwrap();
        drop(source);
        let path = cmd_zip_folder(fixture.root.to_string_lossy().into())
            .await
            .unwrap();
        fixture.archives.push(path.clone().into());
        let encoded = std::fs::read(&path).unwrap();
        assert_eq!(&encoded[..4], b"PK\x03\x04");
        assert_eq!(
            u32::from_le_bytes(encoded[18..22].try_into().unwrap()),
            u32::MAX,
            "Folder archive lacks the ZIP64 compressed-size reservation"
        );
        assert_eq!(
            u32::from_le_bytes(encoded[22..26].try_into().unwrap()),
            u32::MAX,
            "Folder archive lacks the ZIP64 uncompressed-size reservation"
        );
        let mut archive = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
        let mut entry = archive.by_name("large.bin").unwrap();
        assert_eq!(entry.size(), size);
        let mut prefix = vec![0; first.len()];
        entry.read_exact(&mut prefix).unwrap();
        assert_eq!(prefix, first);
        let middle = size - (first.len() + last.len()) as u64;
        assert_eq!(
            std::io::copy(&mut (&mut entry).take(middle), &mut std::io::sink()).unwrap(),
            middle
        );
        let mut suffix = vec![0; last.len()];
        entry.read_exact(&mut suffix).unwrap();
        assert_eq!(suffix, last);
        assert_eq!(entry.read(&mut [0]).unwrap(), 0);
        println!("PASS actual folder ZIP64 round trip: {size} bytes");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn folder_archives_preserve_links_without_reading_their_targets() {
        let mut fixture = Fixture {
            root: std::env::temp_dir()
                .join(format!("terarelay-links-qa-{}", rand::random::<u64>())),
            archives: Vec::new(),
        };
        let selected = fixture.root.join("selected");
        std::fs::create_dir_all(selected.join("empty")).unwrap();
        std::fs::write(fixture.root.join("outside.txt"), b"outside contents").unwrap();
        std::fs::write(selected.join("data.txt"), b"selected contents").unwrap();
        std::os::unix::fs::symlink("../outside.txt", selected.join("outside-link")).unwrap();
        std::os::unix::fs::symlink("missing", selected.join("dangling-link")).unwrap();
        std::os::unix::fs::symlink(".", selected.join("directory-link")).unwrap();
        let path = cmd_zip_folder(selected.to_string_lossy().into())
            .await
            .unwrap();
        fixture.archives.push(path.clone().into());
        let mut archive = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
        let mut names: Vec<String> = archive
            .file_names()
            .map(|name| name.expect("valid ZIP entry name").into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "dangling-link",
                "data.txt",
                "directory-link",
                "empty/",
                "outside-link"
            ]
        );
        for (name, target) in [
            ("outside-link", "../outside.txt"),
            ("dangling-link", "missing"),
            ("directory-link", "."),
        ] {
            let mut entry = archive.by_name(name).unwrap();
            assert_eq!(entry.unix_mode().unwrap() & 0o170000, 0o120000);
            let mut contents = String::new();
            entry.read_to_string(&mut contents).unwrap();
            assert_eq!(contents, target);
        }
        let mut contents = String::new();
        archive
            .by_name("data.txt")
            .unwrap()
            .read_to_string(&mut contents)
            .unwrap();
        assert_eq!(contents, "selected contents");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn folder_archives_reject_special_entries_without_leaving_partial_archives() {
        use std::os::unix::ffi::OsStrExt;
        let mut fixture = Fixture {
            root: std::env::temp_dir()
                .join(format!("terarelay-special-qa-{}", rand::random::<u64>())),
            archives: Vec::new(),
        };
        std::fs::create_dir_all(&fixture.root).unwrap();
        std::fs::write(fixture.root.join("normal.txt"), b"keep me").unwrap();
        let fifo = fixture.root.join("pipe");
        let encoded = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(encoded.as_ptr(), 0o600) }, 0);
        let result = cmd_zip_folder(fixture.root.to_string_lossy().into()).await;
        if let Ok(path) = &result {
            fixture.archives.push(path.clone().into());
        }
        let error = result.expect_err("A FIFO must not silently disappear from the archive");
        assert!(error.contains("pipe") && error.contains("Unsupported"));
        assert_eq!(
            std::fs::read(fixture.root.join("normal.txt")).unwrap(),
            b"keep me"
        );
        let zip_name = format!(
            "{}.zip",
            fixture.root.file_name().unwrap().to_str().unwrap()
        );
        for entry in std::fs::read_dir(std::env::temp_dir()).unwrap().flatten() {
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with("terarelay-zip-")
            {
                assert!(
                    !entry.path().join(&zip_name).exists(),
                    "Partial archive was left behind"
                );
            }
        }
    }

    #[tokio::test]
    async fn folder_uploads_with_the_same_name_keep_independent_archives() {
        let name = format!("terarelay-folder-qa-{}", rand::random::<u64>());
        let mut fixture = Fixture {
            root: std::env::temp_dir().join(format!("{name}-root")),
            archives: Vec::new(),
        };
        let first = fixture.root.join("one").join(&name);
        let second = fixture.root.join("two").join(&name);
        std::fs::create_dir_all(first.join("nested")).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(first.join("nested/data.txt"), b"first folder").unwrap();
        std::fs::write(second.join("other.txt"), b"second folder").unwrap();
        let first_zip = cmd_zip_folder(first.to_string_lossy().into())
            .await
            .unwrap();
        fixture.archives.push(first_zip.clone().into());
        let second_zip = cmd_zip_folder(second.to_string_lossy().into())
            .await
            .unwrap();
        fixture.archives.push(second_zip.clone().into());
        assert_ne!(
            first_zip, second_zip,
            "Second folder overwrote an archive queued for upload"
        );
        let mut archive = zip::ZipArchive::new(std::fs::File::open(first_zip).unwrap()).unwrap();
        let mut contents = String::new();
        archive
            .by_name("nested/data.txt")
            .unwrap()
            .read_to_string(&mut contents)
            .unwrap();
        assert_eq!(contents, "first folder");
    }
}

/// Toggle a folder (channel) between private and public.
/// When making public, a username is generated from the channel title.
/// When making private, the username is removed.
#[tauri::command]
pub async fn cmd_toggle_folder_visibility(
    folder_id: i64,
    make_public: bool,
    desired_username: Option<String>,
    state: State<'_, TelegramState>,
    db_pool: State<'_, DbConnection>,
) -> Result<FolderMetadata, String> {
    if folder_id < 0 {
        return Err("Shared-storage channels cannot change visibility of their Telegram backing. Change the dedicated storage channel instead.".into());
    }
    {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        crate::commands::logical_channels::require_owner_role(&conn, folder_id)?;
    }

    let client_opt = { state.client.lock().await.clone() };

    let mut folder = if client_opt.is_none() {
        log::info!(
            "[MOCK] Toggle visibility for folder {}. Public: {}",
            folder_id,
            make_public
        );
        FolderMetadata {
            id: folder_id,
            name: "Mock Folder".to_string(),
            parent_id: None,
            username: if make_public { desired_username } else { None },
            is_public: make_public,
            group_id: None,
            display_order: 0,
            role: None,
        }
    } else {
        let client = client_opt.ok_or_else(|| "Client not connected".to_string())?;

        let peer = resolve_peer(&client, Some(folder_id), &state.peer_cache).await?;
        let (channel_id, access_hash) = match &peer {
            Peer::Channel(c) => (
                c.raw.id,
                c.raw.access_hash.ok_or("No access hash for channel")?,
            ),
            _ => return Err("Only channels (folders) can be toggled.".to_string()),
        };

        let input_channel = tl::enums::InputChannel::Channel(tl::types::InputChannel {
            channel_id,
            access_hash,
        });

        // Extract channel name from the resolved peer for the return value
        let channel_name = match &peer {
            Peer::Channel(c) => c
                .raw
                .title
                .replace(" [TR]", "")
                .replace(" [tr]", "")
                .replace(" [TD]", "")
                .replace(" [td]", "")
                .trim()
                .to_string(),
            _ => "Folder".to_string(),
        };

        if make_public {
            // Generate a username from the desired_username or channel title.
            // If desired_username is provided AND non-empty, use it directly;
            // otherwise auto-generate from the channel title.
            let username = if let Some(ref u) = desired_username {
                if !u.is_empty() {
                    Some(u.clone())
                } else {
                    None // empty string → fall through to auto-generation below
                }
            } else {
                None
            };

            let username = match username {
                Some(given) => {
                    // User-provided username: check availability first
                    let available = client
                        .invoke(&tl::functions::channels::CheckUsername {
                            channel: tl::enums::InputChannel::Channel(tl::types::InputChannel {
                                channel_id,
                                access_hash,
                            }),
                            username: given.clone(),
                        })
                        .await
                        .map_err(|e| {
                            format!("Failed to check username availability: {}", map_error(e))
                        })?;
                    if !available {
                        return Err(format!(
                            "Username '{}' is not available. Try a different one.",
                            given
                        ));
                    }
                    given
                }
                None => {
                    // Auto-generate username from channel title
                    // channel_name already has [TD] stripped above
                    let mut base = channel_name
                        .clone()
                        .to_lowercase()
                        .chars()
                        .filter(|c| c.is_alphanumeric() || *c == '_')
                        .take(30)
                        .collect::<String>();
                    if base.len() < 5 {
                        let suffix: String = (0..6)
                            .map(|_| char::from(b'a' + (rand::random::<u8>() % 26)))
                            .collect();
                        base = format!("{}_{}", base, suffix);
                    }
                    // Try to find an available username
                    let mut candidate = base.clone();
                    for attempt in 1..=10 {
                        match client
                            .invoke(&tl::functions::channels::CheckUsername {
                                channel: tl::enums::InputChannel::Channel(
                                    tl::types::InputChannel {
                                        channel_id,
                                        access_hash,
                                    },
                                ),
                                username: candidate.clone(),
                            })
                            .await
                        {
                            Ok(true) => break,
                            _ => {
                                candidate = format!("{}{}", base, attempt);
                                if attempt == 10 {
                                    return Err(
                                        "Could not find an available username after 10 attempts"
                                            .to_string(),
                                    );
                                }
                            }
                        }
                    }
                    candidate
                }
            };

            log::info!("Setting channel {} username to '{}'", channel_id, username);
            client
                .invoke(&tl::functions::channels::UpdateUsername {
                    channel: input_channel,
                    username: username.clone(),
                })
                .await
                .map_err(|e| format!("Failed to set username: {}", map_error(e)))?;

            FolderMetadata {
                id: channel_id,
                name: channel_name,
                parent_id: None,
                username: Some(username),
                is_public: true,
                group_id: None,
                display_order: 0,
                role: None,
            }
        } else {
            // Make private: remove username
            log::info!("Removing username from channel {}", channel_id);
            client
                .invoke(&tl::functions::channels::UpdateUsername {
                    channel: input_channel,
                    username: String::new(),
                })
                .await
                .map_err(|e| format!("Failed to remove username: {}", map_error(e)))?;

            FolderMetadata {
                id: channel_id,
                name: channel_name,
                parent_id: None,
                username: None,
                is_public: false,
                group_id: None,
                display_order: 0,
                role: None,
            }
        }
    };

    // Update SQLite cache
    let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
    let mut stmt = conn
        .prepare("UPDATE folder_metadata SET username = ?, is_public = ? WHERE channel_id = ?")
        .map_err(|e: sqlite::Error| e.to_string())?;
    stmt.bind((1, folder.username.as_deref()))
        .map_err(|e: sqlite::Error| e.to_string())?;
    stmt.bind((2, if folder.is_public { 1 } else { 0 }))
        .map_err(|e: sqlite::Error| e.to_string())?;
    stmt.bind((3, folder.id))
        .map_err(|e: sqlite::Error| e.to_string())?;
    stmt.next().map_err(|e: sqlite::Error| e.to_string())?;

    // Retrieve group_id and display_order from DB to ensure they are returned correctly
    let mut fm_stmt = conn
        .prepare("SELECT group_id, display_order FROM folder_metadata WHERE channel_id = ?")
        .map_err(|e: sqlite::Error| e.to_string())?;
    fm_stmt
        .bind((1, folder.id))
        .map_err(|e: sqlite::Error| e.to_string())?;
    if let sqlite::State::Row = fm_stmt.next().map_err(|e: sqlite::Error| e.to_string())? {
        folder.group_id = fm_stmt
            .read::<Option<i64>, _>("group_id")
            .ok()
            .flatten()
            .map(|id| id as i32);
        folder.display_order = fm_stmt
            .read::<i64, _>("display_order")
            .map_err(|e: sqlite::Error| e.to_string())? as i32;
    }

    Ok(folder)
}

/// Export a Telegram invite link for a folder (channel).
/// For public channels, returns the t.me/username link directly.
/// For private channels, exports a hash-based invite link via the API.
#[derive(Debug, Serialize)]
pub struct FolderInviteInfo {
    pub link: String,
    pub is_public: bool,
    pub username: Option<String>,
}

#[tauri::command]
pub async fn cmd_export_folder_invite(
    folder_id: i64,
    state: State<'_, TelegramState>,
    db_pool: State<'_, DbConnection>,
) -> Result<FolderInviteInfo, String> {
    if folder_id < 0 {
        return Err("Shared-storage channels have no independent Telegram invite. Invite members to the dedicated backing channel instead.".into());
    }
    {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        crate::commands::logical_channels::require_owner_role(&conn, folder_id)?;
    }

    let client_opt = { state.client.lock().await.clone() };

    #[cfg(debug_assertions)]
    if client_opt.is_none() {
        log::info!("[MOCK] Export invite for folder {}", folder_id);
        return Ok(FolderInviteInfo {
            link: "https://t.me/joinchat/mock-invite-hash".to_string(),
            is_public: false,
            username: None,
        });
    }
    let client = client_opt.ok_or_else(|| "Client not connected".to_string())?;

    let peer = resolve_peer(&client, Some(folder_id), &state.peer_cache).await?;
    let (channel_id, access_hash) = match &peer {
        Peer::Channel(c) => (
            c.raw.id,
            c.raw.access_hash.ok_or("No access hash for channel")?,
        ),
        _ => return Err("Only channels (folders) can have invite links.".to_string()),
    };

    // Check if channel already has a public username (use the resolved peer directly)
    let username: Option<String> = match &peer {
        Peer::Channel(c) => c.raw.username.clone(),
        _ => None,
    };

    if let Some(ref uname) = username {
        // Public channel: return the t.me/username link
        Ok(FolderInviteInfo {
            link: format!("https://t.me/{}", uname),
            is_public: true,
            username: Some(uname.clone()),
        })
    } else {
        // Private channel: export an invite link
        let result = client
            .invoke(&tl::functions::messages::ExportChatInvite {
                peer: tl::enums::InputPeer::Channel(tl::types::InputPeerChannel {
                    channel_id,
                    access_hash,
                }),
                legacy_revoke_permanent: false,
                request_needed: false,
                expire_date: None,
                usage_limit: None,
                title: None,
                subscription_pricing: None,
            })
            .await
            .map_err(|e| format!("Failed to export invite: {}", map_error(e)))?;

        let link = match result {
            tl::enums::ExportedChatInvite::ChatInviteExported(c) => c.link,
            tl::enums::ExportedChatInvite::ChatInvitePublicJoinRequests => {
                return Err("Public join request channels do not have a custom private invite link. Share the public username directly instead.".to_string());
            }
        };

        Ok(FolderInviteInfo {
            link,
            is_public: false,
            username: None,
        })
    }
}

#[derive(Clone, serde::Serialize)]
struct RemoteProgressPayload {
    id: String,
    phase: &'static str,
    percent: u8,
    speed: u64,
    uploaded_bytes: u64,
    total_bytes: u64,
}

/// A resumed HTTP response must describe exactly the missing suffix of the
/// original object. A 206 alone is not proof of offset/length alignment.
fn remote_upload_status_allowed(status: reqwest::StatusCode, resume_requested: bool) -> bool {
    if resume_requested {
        status == reqwest::StatusCode::OK || status == reqwest::StatusCode::PARTIAL_CONTENT
    } else {
        status == reqwest::StatusCode::OK
    }
}

fn remote_upload_content_range_matches(header: Option<&str>, start: u64, total: u64) -> bool {
    let Some(spec) = header.and_then(|value| value.strip_prefix("bytes ")) else {
        return false;
    };
    let Some((range, length)) = spec.split_once('/') else {
        return false;
    };
    let Some((first, last)) = range.split_once('-') else {
        return false;
    };
    match (
        first.parse::<u64>(),
        last.parse::<u64>(),
        length.parse::<u64>(),
    ) {
        (Ok(first), Ok(last), Ok(length)) => {
            first == start && last >= first && last < length && length == total
        }
        _ => false,
    }
}

/// Stage URL imports in an application-owned private directory. The transfer
/// ID alone must never be interpolated into a system temporary path: a caller
/// could otherwise inject path separators, or a local symlink could turn
/// File::create into a write to an unrelated file. The URL is included in the
/// hashed key so changing an import's source cannot reuse a different URL's
/// partially downloaded bytes.
fn remote_upload_private_staging_path(
    cache_root: &std::path::Path,
    transfer_id: &str,
    url: &str,
    strong_etag: Option<&str>,
) -> Result<std::path::PathBuf, String> {
    use sha2::Digest;
    if transfer_id.is_empty()
        || transfer_id.len() > 128
        || !transfer_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err("Remote upload transfer ID is invalid".into());
    }
    std::fs::create_dir_all(cache_root)
        .map_err(|e| format!("Cannot prepare remote upload cache root: {e}"))?;
    let private = cache_root.join("remote-upload-staging");
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        if let Err(error) = std::fs::DirBuilder::new().mode(0o700).create(&private) {
            if error.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(format!(
                    "Cannot create private remote upload staging: {error}"
                ));
            }
        }
    }
    #[cfg(not(unix))]
    if let Err(error) = std::fs::create_dir(&private) {
        if error.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(format!("Cannot create remote upload staging: {error}"));
        }
    }
    let metadata = std::fs::symlink_metadata(&private)
        .map_err(|e| format!("Cannot verify remote upload staging: {e}"))?;
    if !metadata.file_type().is_dir() {
        return Err("Remote upload staging is not a private directory".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err("Remote upload staging directory has unsafe permissions".into());
        }
    }
    let identity =
        serde_json::to_vec(&(transfer_id, url, strong_etag)).map_err(|e| e.to_string())?;
    let digest = sha2::Sha256::digest(identity);
    Ok(private.join(format!("{digest:x}.part")))
}

/// Never reuse, overwrite, or delete an untrusted filesystem object when
/// resuming an interrupted HTTP import. Existing staging content must be one
/// ordinary private regular file, never a symlink or a hardlinked alias.
fn checked_remote_upload_stage(
    path: &std::path::Path,
) -> Result<Option<std::fs::Metadata>, String> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("Cannot inspect remote upload stage: {e}")),
    };
    if !metadata.file_type().is_file() {
        return Err("Remote upload staging path is not a regular private file".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if metadata.nlink() != 1 || metadata.permissions().mode() & 0o077 != 0 {
            return Err("Remote upload staging file has unsafe links or permissions".into());
        }
    }
    Ok(Some(metadata))
}

async fn open_remote_upload_stage(
    path: &std::path::Path,
    existing: bool,
    truncate: bool,
    append: bool,
) -> Result<tokio::fs::File, String> {
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true).write(true);
    if !existing {
        options.create_new(true);
    }
    #[cfg(unix)]
    {
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options
        .open(path)
        .await
        .map_err(|e| format!("Cannot open private remote upload stage: {e}"))?;
    let opened = file.metadata().await.map_err(|e| e.to_string())?;
    if !opened.is_file() {
        return Err("Remote upload stage is not a regular file".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if opened.nlink() != 1 || opened.permissions().mode() & 0o077 != 0 {
            return Err("Remote upload stage became unsafe while opening".into());
        }
    }
    if truncate {
        file.set_len(0)
            .await
            .map_err(|e| format!("Cannot clear private remote upload stage: {e}"))?;
    }
    if append {
        use tokio::io::AsyncSeekExt;
        file.seek(std::io::SeekFrom::End(0))
            .await
            .map_err(|e| format!("Cannot seek resumed remote upload stage: {e}"))?;
    }
    Ok(file)
}

#[cfg(test)]
mod remote_upload_staging_tests {
    use super::{
        checked_remote_upload_stage, open_remote_upload_stage, remote_upload_content_range_matches,
        remote_upload_private_staging_path, remote_upload_status_allowed,
    };
    use std::path::PathBuf;

    fn scratch() -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "terarelay-url-stage-qa-{}-{}",
            std::process::id(),
            rand::random::<u64>(),
        ));
        std::fs::create_dir(&root).unwrap();
        root
    }

    #[test]
    fn url_import_uses_normal_recoverable_upload_not_an_independent_raw_send() {
        let source = include_str!("fs.rs");
        let url_command = source
            .rsplit_once("\npub async fn cmd_upload_from_url(")
            .unwrap()
            .1
            .split_once("\n#[cfg(test)]\nmod split_tests")
            .unwrap()
            .0;
        assert_eq!(url_command.matches("cmd_upload_file_inner(").count(), 1);
        assert!(!url_command.contains(".upload_stream("));
        assert!(!url_command.contains(".send_message("));
        assert!(url_command.contains("Some(transfer_id.clone())"));
        assert!(url_command.contains("Some(file_name)"));
        assert!(url_command.contains("Some(\"boost\".to_string())"));
        assert!(url_command.contains("checked_remote_upload_stage(&temp_file_path)"));
    }

    #[test]
    fn remote_import_staging_rejects_untrusted_ids_and_isolates_remote_versions() {
        let root = scratch();
        for id in [
            "",
            "../escape",
            "sub/path",
            "file.name",
            "a\\b",
            "a".repeat(129).as_str(),
        ] {
            assert!(
                remote_upload_private_staging_path(&root, id, "https://example.org/a", None)
                    .is_err()
            );
        }
        let first = remote_upload_private_staging_path(
            &root,
            "transfer-42",
            "https://example.org/a",
            Some("\"etag-A\""),
        )
        .unwrap();
        let retry = remote_upload_private_staging_path(
            &root,
            "transfer-42",
            "https://example.org/a",
            Some("\"etag-A\""),
        )
        .unwrap();
        let new_version = remote_upload_private_staging_path(
            &root,
            "transfer-42",
            "https://example.org/a",
            Some("\"etag-B\""),
        )
        .unwrap();
        let new_source = remote_upload_private_staging_path(
            &root,
            "transfer-42",
            "https://example.org/b",
            Some("\"etag-A\""),
        )
        .unwrap();
        assert_eq!(first, retry);
        assert_ne!(first, new_version);
        assert_ne!(first, new_source);
        assert!(first.starts_with(root.join("remote-upload-staging")));
        assert!(!first.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_import_content_range_requires_exact_suffix_and_total() {
        use reqwest::StatusCode;
        assert!(remote_upload_status_allowed(StatusCode::OK, false));
        assert!(remote_upload_status_allowed(StatusCode::OK, true));
        assert!(remote_upload_status_allowed(
            StatusCode::PARTIAL_CONTENT,
            true
        ));
        for status in [
            StatusCode::PARTIAL_CONTENT,
            StatusCode::NO_CONTENT,
            StatusCode::RANGE_NOT_SATISFIABLE,
            StatusCode::FORBIDDEN,
            StatusCode::INTERNAL_SERVER_ERROR,
        ] {
            assert!(!remote_upload_status_allowed(status, false));
        }
        assert!(!remote_upload_status_allowed(
            StatusCode::RANGE_NOT_SATISFIABLE,
            true
        ));
        assert!(!remote_upload_status_allowed(
            StatusCode::INTERNAL_SERVER_ERROR,
            true
        ));
        assert!(remote_upload_content_range_matches(
            Some("bytes 5-9/10"),
            5,
            10
        ));
        for header in [
            None,
            Some("bytes 4-9/10"),
            Some("bytes 5-10/11"),
            Some("bytes 5-9/11"),
            Some("bytes 5-4/10"),
            Some("bytes 5-10/10"),
            Some("bytes */10"),
            Some("bytes 5-9/*"),
            Some("items 5-9/10"),
        ] {
            assert!(!remote_upload_content_range_matches(header, 5, 10));
        }
    }

    #[tokio::test]
    async fn remote_import_existing_stage_is_exclusive_private_and_never_follows_symlinks() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let root = scratch();
        let path = remote_upload_private_staging_path(
            &root,
            "transfer-99",
            "https://example.org/file",
            Some("\"etag\""),
        )
        .unwrap();
        assert!(checked_remote_upload_stage(&path).unwrap().is_none());
        let mut first = open_remote_upload_stage(&path, false, false, false)
            .await
            .unwrap();
        first.write_all(b"begin").await.unwrap();
        first.flush().await.unwrap();
        drop(first);
        assert!(checked_remote_upload_stage(&path).unwrap().is_some());
        assert!(open_remote_upload_stage(&path, false, false, false)
            .await
            .is_err());

        let mut resumed = open_remote_upload_stage(&path, true, false, true)
            .await
            .unwrap();
        resumed.write_all(b"-end").await.unwrap();
        resumed.flush().await.unwrap();
        drop(resumed);
        assert_eq!(std::fs::read(&path).unwrap(), b"begin-end");
        let mut overwrite = open_remote_upload_stage(&path, true, true, false)
            .await
            .unwrap();
        overwrite.write_all(b"safe").await.unwrap();
        overwrite.flush().await.unwrap();
        drop(overwrite);
        assert_eq!(std::fs::read(&path).unwrap(), b"safe");

        let mut read_only = open_remote_upload_stage(&path, true, false, false)
            .await
            .unwrap();
        let mut bytes = Vec::new();
        read_only.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes, b"safe");
        drop(read_only);

        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, PermissionsExt};
            let outside = root.join("unrelated-file");
            std::fs::write(&outside, b"must never change").unwrap();
            std::fs::remove_file(&path).unwrap();
            symlink(&outside, &path).unwrap();
            assert!(checked_remote_upload_stage(&path).is_err());
            assert!(open_remote_upload_stage(&path, true, true, false)
                .await
                .is_err());
            assert_eq!(std::fs::read(&outside).unwrap(), b"must never change");
            std::fs::remove_file(&path).unwrap();
            std::fs::hard_link(&outside, &path).unwrap();
            assert!(checked_remote_upload_stage(&path).is_err());
            assert!(open_remote_upload_stage(&path, true, true, false)
                .await
                .is_err());
            std::fs::remove_file(&path).unwrap();
            std::fs::write(&path, b"too public").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(checked_remote_upload_stage(&path).is_err());
            std::fs::remove_file(&path).unwrap();

            let staging = root.join("remote-upload-staging");
            std::fs::remove_dir(&staging).unwrap();
            symlink(&outside, &staging).unwrap();
            assert!(remote_upload_private_staging_path(
                &root,
                "transfer-99",
                "https://example.org/file",
                None
            )
            .is_err());
            assert_eq!(std::fs::read(&outside).unwrap(), b"must never change");
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tauri::command]
#[expect(
    clippy::too_many_arguments,
    reason = "Tauri remote-import IPC parameters and injected states define the command API"
)]
pub async fn cmd_upload_from_url(
    url: String,
    folder_id: Option<i64>,
    transfer_id: String,
    app_handle: tauri::AppHandle,
    state: State<'_, TelegramState>,
    tdlib_state: State<'_, crate::tdlib_fast::TdlibFastState>,
    db_pool: State<'_, DbConnection>,
    bw_state: State<'_, Arc<BandwidthManager>>,
    net_config: State<'_, std::sync::Arc<NetworkConfig>>,
) -> Result<String, String> {
    {
        let conn = db_pool.lock().map_err(|_| "DB poisoned".to_string())?;
        crate::commands::logical_channels::ensure_channel_can_upload(&conn, folder_id)?;
    }
    use tauri::Manager;
    let cache_root = app_handle
        .path()
        .app_cache_dir()
        .map_err(|e| format!("Cannot locate private remote upload cache: {e}"))?;

    let mut client_builder = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::limited(10));

    if net_config.is_proxy_active() {
        if let Some(proxy_addr) = net_config.proxy_addr() {
            let proxy_obj = {
                let proxy_cfg = net_config.proxy.read().unwrap();
                if !proxy_cfg.username.is_empty() {
                    let encoded_user = urlencoding::encode(&proxy_cfg.username);
                    let encoded_pass = urlencoding::encode(&proxy_cfg.password);
                    format!("socks5://{}:{}@{}", encoded_user, encoded_pass, proxy_addr)
                } else {
                    format!("socks5://{}", proxy_addr)
                }
            };
            if let Ok(p) = reqwest::Proxy::all(&proxy_obj) {
                client_builder = client_builder.proxy(p);
            }
        }
    }

    let client = client_builder.build().map_err(|e| e.to_string())?;

    let res = client.get(&url).send().await.map_err(|e| e.to_string())?;
    res.error_for_status_ref()
        .map_err(|e| format!("Remote URL rejected the download: {e}"))?;
    if !remote_upload_status_allowed(res.status(), false) {
        return Err(format!(
            "Remote URL returned unexpected HTTP status {}",
            res.status()
        ));
    }
    let headers = res.headers();
    let strong_etag = headers
        .get(reqwest::header::ETAG)
        .and_then(|header| header.to_str().ok())
        .filter(|etag| {
            etag.len() >= 2
                && etag.len() <= 512
                && etag.starts_with('"')
                && etag.ends_with('"')
                && etag.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
        })
        .map(str::to_owned);
    let temp_file_path = remote_upload_private_staging_path(
        &cache_root,
        &transfer_id,
        &url,
        strong_etag.as_deref(),
    )?;
    let temp_dir = temp_file_path
        .parent()
        .ok_or("Remote upload stage has no parent")?
        .to_path_buf();

    // Reject HTML pages — they're download gateways, not actual files
    if let Some(ct) = headers.get(reqwest::header::CONTENT_TYPE) {
        let ct_str = ct.to_str().unwrap_or_default().to_lowercase();
        if ct_str.contains("text/html") {
            return Err("URL returned an HTML page, not a downloadable file. The server may require a direct download link or authentication.".to_string());
        }
    }

    // Prefer Content-Disposition filename over URL path extraction
    let server_filename: Option<String> = headers
        .get(reqwest::header::CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .and_then(|header_value| {
            // Parse RFC 6266/5987 Content-Disposition: attachment; filename="..." or filename*=UTF-8''...
            // Look for filename* first (RFC 5987), then filename
            if let Some(encoded) = header_value
                .split(';')
                .map(|p| p.trim())
                .find(|p| p.starts_with("filename*="))
                .and_then(|p| p.strip_prefix("filename*="))
            {
                // filename*=UTF-8''percent%20encoded
                if let Some((_charset, value)) = encoded.split_once('\'') {
                    let value = value.split('\'').next_back().unwrap_or(value);
                    urlencoding::decode(value)
                        .ok()
                        .filter(|s| !s.is_empty())
                        .map(|s| s.into_owned())
                } else {
                    None
                }
            } else {
                header_value
                    .split(';')
                    .map(|p| p.trim())
                    .find(|p| p.starts_with("filename="))
                    .and_then(|p| p.strip_prefix("filename="))
                    .map(|f| f.trim_matches('"').to_string())
                    .filter(|f| !f.is_empty())
            }
        });

    let known_size: Option<u64> = headers
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());
    // Fail before reserving bandwidth or writing to a hostile pre-existing
    // staging object. A symlink/hardlink is never an owned download.
    let previous_stage = checked_remote_upload_stage(&temp_file_path)?;

    if let Some(sz) = known_size {
        if sz > 2_147_483_648 {
            return Err("Exceeds 2GB Telegram limit.".into());
        }
        let free_space = tokio::task::spawn_blocking({
            let temp_dir = temp_dir.clone();
            move || {
                let disks = sysinfo::Disks::new_with_refreshed_list();
                disks
                    .iter()
                    .filter(|d| temp_dir.starts_with(d.mount_point()))
                    .map(|d| d.available_space())
                    .next()
                    .unwrap_or(u64::MAX)
            }
        })
        .await
        .map_err(|e| format!("Disk check panicked: {}", e))?;
        if free_space < sz + 52_428_800 {
            return Err("Insufficient disk space in temp directory.".to_string());
        }
        bw_state.try_reserve_down(sz)?;
        if let Err(e) = bw_state.try_reserve_up(sz) {
            bw_state.release_down(sz);
            return Err(e);
        }
    }

    let display_total = known_size.unwrap_or(0); // 0 = unknown size to frontend
    let _ = app_handle.emit(
        "remote-upload-progress",
        RemoteProgressPayload {
            id: transfer_id.clone(),
            phase: "downloading",
            percent: 0,
            speed: 0,
            uploaded_bytes: 0,
            total_bytes: display_total,
        },
    );

    let temp_file_str = temp_file_path.to_string_lossy().to_string();

    let mut downloaded = 0u64;
    let mut range_supported = false;

    if let Some(accept_ranges) = headers.get(reqwest::header::ACCEPT_RANGES) {
        if accept_ranges.to_str().unwrap_or_default() == "bytes" {
            range_supported = true;
        }
    }

    // Inspect the exact owned stage without following symlinks. If the
    // HTTP origin cannot support an exact byte resume, safely truncate our
    // private regular file after opening (never unlink an unknown path).
    if let (Some(metadata), true, Some(sz), Some(_)) = (
        &previous_stage,
        range_supported,
        known_size,
        strong_etag.as_deref(),
    ) {
        if metadata.len() <= sz {
            downloaded = metadata.len();
        }
    }

    let need_download = known_size.is_none_or(|sz| downloaded < sz);

    let stream_res = if downloaded > 0 && need_download {
        let req = client
            .get(&url)
            .header(reqwest::header::RANGE, format!("bytes={}-", downloaded))
            .header(
                reqwest::header::IF_RANGE,
                strong_etag.as_deref().unwrap_or_default(),
            );
        match req.send().await {
            Ok(r) => r,
            Err(e) => {
                if let Some(sz) = known_size {
                    bw_state.release_down(sz);
                    bw_state.release_up(sz);
                }
                return Err(e.to_string());
            }
        }
    } else {
        res
    };

    // Only a valid 206 may append. A Range request returning 200 can safely
    // restart from byte zero, but 416/403/500 and other responses must not
    // truncate a legitimate checkpoint and upload an error body as the file.
    if !remote_upload_status_allowed(stream_res.status(), downloaded > 0 && need_download) {
        if let Some(sz) = known_size {
            bw_state.release_down(sz);
            bw_state.release_up(sz);
        }
        return Err(format!(
            "HTTP download returned status {}; keeping the existing private partial file",
            stream_res.status()
        ));
    }
    if stream_res
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|kind| kind.to_ascii_lowercase().contains("text/html"))
    {
        if let Some(sz) = known_size {
            bw_state.release_down(sz);
            bw_state.release_up(sz);
        }
        return Err("HTTP download returned an HTML page instead of a file".into());
    }

    let mut file = if downloaded > 0 && need_download {
        let status = stream_res.status();
        if status == reqwest::StatusCode::PARTIAL_CONTENT {
            let content_range = stream_res
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|value| value.to_str().ok());
            let response_etag = stream_res
                .headers()
                .get(reqwest::header::ETAG)
                .and_then(|value| value.to_str().ok());
            if !remote_upload_content_range_matches(
                content_range,
                downloaded,
                known_size.unwrap_or(0),
            ) || response_etag.is_some_and(|received| Some(received) != strong_etag.as_deref())
            {
                if let Some(sz) = known_size {
                    bw_state.release_down(sz);
                    bw_state.release_up(sz);
                }
                return Err("HTTP resume returned mismatched Content-Range or ETag; refusing to mix remote file versions".into());
            }
            match open_remote_upload_stage(&temp_file_path, previous_stage.is_some(), false, true)
                .await
            {
                Ok(f) => f,
                Err(e) => {
                    if let Some(sz) = known_size {
                        bw_state.release_down(sz);
                        bw_state.release_up(sz);
                    }
                    return Err(e.to_string());
                }
            }
        } else {
            downloaded = 0;
            match open_remote_upload_stage(&temp_file_path, previous_stage.is_some(), true, false)
                .await
            {
                Ok(f) => f,
                Err(e) => {
                    if let Some(sz) = known_size {
                        bw_state.release_down(sz);
                        bw_state.release_up(sz);
                    }
                    return Err(e.to_string());
                }
            }
        }
    } else if !need_download {
        match open_remote_upload_stage(&temp_file_path, previous_stage.is_some(), false, false)
            .await
        {
            Ok(f) => f,
            Err(e) => {
                if let Some(sz) = known_size {
                    bw_state.release_down(sz);
                    bw_state.release_up(sz);
                }
                return Err(e.to_string());
            }
        }
    } else {
        match open_remote_upload_stage(&temp_file_path, previous_stage.is_some(), true, false).await
        {
            Ok(f) => f,
            Err(e) => {
                if let Some(sz) = known_size {
                    bw_state.release_down(sz);
                    bw_state.release_up(sz);
                }
                return Err(e.to_string());
            }
        }
    };

    if need_download {
        let mut stream = stream_res.bytes_stream();
        let mut last_emit_time = std::time::Instant::now();
        let mut last_emit_bytes = downloaded;

        while let Some(chunk_result) = futures::StreamExt::next(&mut stream).await {
            if state
                .cancelled_transfers
                .read()
                .await
                .contains(&transfer_id)
            {
                state.cancelled_transfers.write().await.remove(&transfer_id);
                drop(file);
                let _ = tokio::fs::remove_file(&temp_file_path).await;
                if let Some(sz) = known_size {
                    bw_state.release_down(sz);
                    bw_state.release_up(sz);
                }
                return Err("Transfer cancelled".to_string());
            }

            let chunk = match chunk_result {
                Ok(c) => c,
                Err(e) => {
                    if let Some(sz) = known_size {
                        bw_state.release_down(sz);
                        bw_state.release_up(sz);
                    }
                    return Err(e.to_string());
                }
            };

            if let Err(e) = tokio::io::AsyncWriteExt::write_all(&mut file, &chunk).await {
                if let Some(sz) = known_size {
                    bw_state.release_down(sz);
                    bw_state.release_up(sz);
                }
                return Err(e.to_string());
            }
            downloaded += chunk.len() as u64;

            // Dynamic 2GB check when total size is unknown
            if known_size.is_none() && downloaded > 2_147_483_648 {
                drop(file);
                let _ = tokio::fs::remove_file(&temp_file_path).await;
                return Err("Downloaded file exceeds 2GB Telegram limit.".to_string());
            }

            let now = std::time::Instant::now();
            let dt = now.duration_since(last_emit_time).as_secs_f64();
            let emit_total = known_size.unwrap_or(downloaded);
            let emit_done = known_size.is_some_and(|sz| downloaded >= sz);
            if dt >= 0.25 || emit_done {
                let speed = if dt > 0.0 {
                    ((downloaded - last_emit_bytes) as f64 / dt) as u64
                } else {
                    0
                };
                let percent = if let Some(sz) = known_size {
                    if sz > 0 {
                        ((downloaded as f64 / sz as f64) * 100.0).min(99.0) as u8
                    } else {
                        0
                    }
                } else {
                    0u8
                };

                let _ = app_handle.emit(
                    "remote-upload-progress",
                    RemoteProgressPayload {
                        id: transfer_id.clone(),
                        phase: "downloading",
                        percent,
                        speed,
                        uploaded_bytes: downloaded,
                        total_bytes: emit_total,
                    },
                );
                last_emit_time = now;
                last_emit_bytes = downloaded;
            }

            let dl_limit = net_config.download_limit_bytes_per_sec();
            if dl_limit > 0 {
                let elapsed = last_emit_time.elapsed().as_secs_f64().max(0.001);
                let current_rate = (downloaded - last_emit_bytes) as f64 / elapsed;
                if current_rate > dl_limit as f64 {
                    let sleep_ms =
                        ((current_rate / dl_limit as f64 - 1.0) * elapsed * 1000.0) as u64;
                    if sleep_ms > 0 && sleep_ms < 5000 {
                        tokio::time::sleep(std::time::Duration::from_millis(sleep_ms)).await;
                    }
                }
            }
        }

        if let Err(e) = tokio::io::AsyncWriteExt::flush(&mut file).await {
            if let Some(sz) = known_size {
                bw_state.release_down(sz);
                bw_state.release_up(sz);
            }
            return Err(e.to_string());
        }
        if let Err(e) = file.sync_all().await {
            if let Some(sz) = known_size {
                bw_state.release_down(sz);
                bw_state.release_up(sz);
            }
            return Err(e.to_string());
        }
    }

    drop(file);
    if let Some(sz) = known_size {
        bw_state.release_down(sz);
        // Release the upfront upload reservation — we'll re-reserve based on actual size below
        bw_state.release_up(sz);
    }

    // Determine actual file size from disk (authoritative, works even without Content-Length)
    let actual_size = tokio::fs::metadata(&temp_file_path)
        .await
        .map_err(|e| format!("Failed to read downloaded file metadata: {}", e))?
        .len();

    if actual_size == 0 {
        let _ = tokio::fs::remove_file(&temp_file_path).await;
        return Err("Downloaded file is empty".to_string());
    }
    if let Some(expected_size) = known_size {
        if actual_size != expected_size {
            return Err(format!(
                "Downloaded file length did not match the server's Content-Length (expected {expected_size} bytes, got {actual_size}). Retrying will reuse or redownload the incomplete stage."
            ));
        }
    }

    if actual_size > 2_147_483_648 {
        let _ = tokio::fs::remove_file(&temp_file_path).await;
        return Err("Downloaded file exceeds 2GB Telegram limit.".to_string());
    }

    // URL downloads are only a staging source. Send the complete, validated
    // file through the SAME recoverable chunk uploader as normal files: one
    // stable logical ID, a hidden cross-device manifest, atomic local Drive
    // publication and post-commit FUSE invalidation. Never run a second raw
    // Telegram send path or pre-reserve bandwidth that the uploader reserves.
    if state
        .cancelled_transfers
        .read()
        .await
        .contains(&transfer_id)
    {
        state.cancelled_transfers.write().await.remove(&transfer_id);
        return Err("Transfer cancelled".to_string());
    }
    checked_remote_upload_stage(&temp_file_path)?
        .ok_or_else(|| "Completed remote download stage is missing".to_string())?;
    let file_name = server_filename.unwrap_or_else(|| {
        reqwest::Url::parse(&url)
            .ok()
            .and_then(|parsed| {
                parsed
                    .path_segments()
                    .and_then(|mut segments| segments.next_back())
                    .filter(|part| !part.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "remote_file".to_string())
    });
    let _ = app_handle.emit(
        "remote-upload-progress",
        RemoteProgressPayload {
            id: transfer_id.clone(),
            phase: "uploading",
            percent: 0,
            speed: 0,
            uploaded_bytes: 0,
            total_bytes: actual_size,
        },
    );

    // Boost has no external TDLib-setup dependency, and is the existing
    // authenticated Grammers-based transfer lane on desktop and mobile.
    // Failed transfers retain this *private* stage so the unchanged transfer
    // ID can reuse its verified Telegram chunks on retry. Delete the stage
    // only after the normal upload journal has reached success.
    let result = cmd_upload_file_inner(
        temp_file_str,
        folder_id,
        Some(transfer_id.clone()),
        Some("boost".to_string()),
        None,
        None,
        Some(file_name),
        None,
        None,
        app_handle.clone(),
        state,
        tdlib_state,
        db_pool,
        bw_state,
        net_config,
    )
    .await
    .map_err(|error| {
        format!(
        "Remote download is staged, but the recoverable Telegram upload did not finish: {error}"
    )
    })?;
    let _ = tokio::fs::remove_file(&temp_file_path).await;
    let _ = app_handle.emit(
        "remote-upload-progress",
        RemoteProgressPayload {
            id: transfer_id,
            phase: "uploading",
            percent: 100,
            speed: 0,
            uploaded_bytes: actual_size,
            total_bytes: actual_size,
        },
    );
    Ok(result.message)
}

#[cfg(test)]
mod split_tests {
    use super::{
        account_tier_for_verified_flag, adapt_download_lanes, adapt_upload_parallelism,
        boost_connect_retry_delay, boost_download_connection_limit, boost_transport_label,
        checked_upload_part_count, clean_file_uri, ordered_part_ids, parse_part_name,
        split_part_caption, split_part_name, telegram_upload_chunk_size, upload_media_kind,
        upload_part_size_for_account, upload_pool_plan, upload_similarity_key,
        BOOST_DOWNLOAD_ADAPT_CHUNKS, BOOST_DOWNLOAD_CONNECT_ATTEMPTS,
        BOOST_DOWNLOAD_CONNECT_RETRY_DELAY, BOOST_DOWNLOAD_CONNECT_TIMEOUT,
        BOOST_DOWNLOAD_INITIAL_LANES, BOOST_DOWNLOAD_MAX_LANES, BOOST_DOWNLOAD_POOL_DEADLINE,
        BOOST_DOWNLOAD_WORKERS, BOOST_RAW_DOWNLOAD_CHUNK_SIZE, PREMIUM_SPLIT_PART_SIZE,
        SPLIT_PART_SIZE, UPLOAD_MAIN_SINGLE_WORKERS, UPLOAD_PART_WORKERS,
    };
    use std::collections::HashMap;

    #[test]
    fn file_uri_normalization_decodes_ios_paths() {
        assert_eq!(
            clean_file_uri("file:///var/mobile/Containers/Data/My%20File.pdf"),
            "/var/mobile/Containers/Data/My File.pdf"
        );
        assert_eq!(
            clean_file_uri("/var/mobile/Containers/Data/plain.txt"),
            "/var/mobile/Containers/Data/plain.txt"
        );
    }

    #[test]
    fn version_similarity_ignores_technical_media_suffixes_without_using_content_identity() {
        assert_eq!(
            upload_similarity_key("Interstellar.1080p.BluRay.mkv"),
            "interstellar"
        );
        assert_eq!(
            upload_similarity_key("Interstellar.2160p.HDR.HEVC.mkv"),
            "interstellar"
        );
        assert_ne!(
            upload_similarity_key("Interstellar.2160p.HDR.mkv"),
            upload_similarity_key("Arrival.2160p.HDR.mkv")
        );
        assert_eq!(upload_media_kind("movie.mkv"), "video");
        assert_eq!(upload_media_kind("movie.pdf"), "document");
    }

    #[test]
    fn upload_pool_matches_reference_connection_policy() {
        // Premium uses the same Telegram 4 GiB file limit; this only increases
        // connections per currently uploading file, never the file-part size.
        assert_eq!(
            upload_pool_plan(true, 16, 1),
            ("media-pool", 16, 8, false, UPLOAD_PART_WORKERS)
        );
        assert_eq!(
            upload_pool_plan(true, 8, 1),
            ("media-pool", 8, 8, false, UPLOAD_PART_WORKERS)
        );
        assert_eq!(
            upload_pool_plan(false, 16, 3),
            ("tmp-session-pool", 3, 3, true, UPLOAD_PART_WORKERS)
        );
        assert_eq!(
            upload_pool_plan(false, 16, 1),
            ("main-single", 1, 1, true, UPLOAD_MAIN_SINGLE_WORKERS)
        );
        assert_eq!(
            upload_pool_plan(true, 1, 1),
            ("media-pool", 1, 1, false, UPLOAD_PART_WORKERS)
        );
    }

    #[test]
    fn single_file_parallelism_scales_like_reference_uploader() {
        assert_eq!(
            adapt_upload_parallelism("media-pool", 4, 16, 8, None, 10.0),
            (5, 20)
        );
        assert_eq!(
            adapt_upload_parallelism("media-pool", 5, 20, 8, Some(10.0), 10.0),
            (6, 25)
        );
        assert_eq!(
            adapt_upload_parallelism("media-pool", 6, 25, 8, Some(10.0), 8.0),
            (5, 19)
        );
        assert_eq!(
            adapt_upload_parallelism("main-single", 1, 5, 1, None, 10.0),
            (1, 6)
        );
        assert_eq!(
            adapt_upload_parallelism("main-single", 1, 6, 1, Some(10.0), 8.0),
            (1, 5)
        );
    }

    #[test]
    fn boost_download_parallelism_scales_conservatively() {
        assert_eq!(adapt_download_lanes(4, 8, None, 10.0), 5);
        assert_eq!(adapt_download_lanes(5, 8, Some(10.0), 10.1), 6);
        assert_eq!(adapt_download_lanes(6, 8, Some(10.0), 8.0), 5);
        assert_eq!(adapt_download_lanes(8, 8, Some(10.0), 11.0), 8);
        assert_eq!(adapt_download_lanes(1, 1, Some(10.0), 5.0), 1);
    }

    #[test]
    fn boost_transport_labels_distinguish_raw_lanes_from_fallback() {
        assert_eq!(boost_transport_label(true), "boost-raw");
        assert_eq!(boost_transport_label(false), "boost-shared");
    }

    #[test]
    fn boost_download_lane_retries_are_bounded() {
        assert_eq!(BOOST_DOWNLOAD_CONNECT_ATTEMPTS, 3);
        assert_eq!(BOOST_DOWNLOAD_CONNECT_TIMEOUT.as_secs(), 8);
        assert_eq!(BOOST_DOWNLOAD_POOL_DEADLINE.as_secs(), 25);
        assert_eq!(
            boost_connect_retry_delay("FLOOD_WAIT_4"),
            std::time::Duration::from_secs(4)
        );
        assert_eq!(
            boost_connect_retry_delay("connection reset by peer"),
            BOOST_DOWNLOAD_CONNECT_RETRY_DELAY
        );
        assert_eq!(
            boost_connect_retry_delay("FLOOD_WAIT_99"),
            std::time::Duration::from_secs(10)
        );
    }

    #[test]
    fn boost_download_defaults_match_github_main_and_adapt_lanes() {
        assert_eq!(BOOST_DOWNLOAD_WORKERS, 4);
        assert_eq!(BOOST_DOWNLOAD_INITIAL_LANES, 4);
        assert_eq!(BOOST_DOWNLOAD_MAX_LANES, 8);
        assert_eq!(boost_download_connection_limit(), BOOST_DOWNLOAD_MAX_LANES);
        assert_eq!(BOOST_DOWNLOAD_ADAPT_CHUNKS, 32);
        assert_eq!(adapt_download_lanes(4, 8, None, 10.0), 5);
        assert_eq!(adapt_download_lanes(7, 8, Some(10.0), 11.0), 8);
        assert_eq!(adapt_download_lanes(6, 8, Some(10.0), 8.0), 5);
    }

    #[test]
    fn boost_raw_download_chunk_satisfies_telegram_and_grammers_limits() {
        // This pinned Grammers revision rejects any decoded inner MTProto
        // message at or above 1,044,448 bytes. upload.getFile wraps the file
        // bytes in rpc_result/upload.file TL framing, so a full 1 MiB payload
        // can panic the receiver before TeraRelay gets an ordinary RPC error.
        // With precise=false Telegram additionally requires the 1 MiB download
        // window to be evenly divisible by limit, so 512 KiB is the largest
        // accepted stride below the decoder ceiling.
        const GRAMMERS_MAX_INNER_MESSAGE_SIZE: i32 = 1_044_448;
        const TELEGRAM_DOWNLOAD_WINDOW: i32 = 1024 * 1024;
        const { assert!(BOOST_RAW_DOWNLOAD_CHUNK_SIZE < GRAMMERS_MAX_INNER_MESSAGE_SIZE) };
        assert_eq!(BOOST_RAW_DOWNLOAD_CHUNK_SIZE, 512 * 1024);
        assert_eq!(BOOST_RAW_DOWNLOAD_CHUNK_SIZE % (4 * 1024), 0);
        assert_eq!(TELEGRAM_DOWNLOAD_WINDOW % BOOST_RAW_DOWNLOAD_CHUNK_SIZE, 0);
        let source = include_str!("fs.rs")
            .rsplit_once("#[cfg(test)]\nmod split_tests")
            .unwrap()
            .0
            .to_string();
        assert!(
            source.contains("precise: false") && !source.contains("precise: true"),
            "raw Boost chunks must use the Telegram-accepted 1 MiB window"
        );
    }

    #[test]
    fn main_single_uses_telethon_adaptive_part_sizes() {
        assert_eq!(
            telegram_upload_chunk_size(100 * 1024 * 1024, "main-single"),
            128 * 1024
        );
        assert_eq!(
            telegram_upload_chunk_size(101 * 1024 * 1024, "main-single"),
            256 * 1024
        );
        assert_eq!(
            telegram_upload_chunk_size(750 * 1024 * 1024, "main-single"),
            256 * 1024
        );
        assert_eq!(
            telegram_upload_chunk_size(751 * 1024 * 1024, "main-single"),
            512 * 1024
        );
        assert_eq!(telegram_upload_chunk_size(1, "media-pool"), 512 * 1024);
    }

    #[test]
    fn account_tier_display_never_mislabels_unknown_as_free_or_premium() {
        let premium = account_tier_for_verified_flag(Some(true));
        assert_eq!(premium.is_premium, Some(true));
        assert_eq!(premium.max_part_size_bytes, PREMIUM_SPLIT_PART_SIZE);

        let free = account_tier_for_verified_flag(Some(false));
        assert_eq!(free.is_premium, Some(false));
        assert_eq!(free.max_part_size_bytes, SPLIT_PART_SIZE);

        let unknown = account_tier_for_verified_flag(None);
        assert_eq!(unknown.is_premium, None);
        assert_eq!(unknown.max_part_size_bytes, SPLIT_PART_SIZE);
    }

    #[test]
    fn premium_upload_layout_is_account_based_and_preserves_resumes() {
        assert_eq!(
            upload_part_size_for_account(false, None, SPLIT_PART_SIZE).unwrap(),
            SPLIT_PART_SIZE
        );
        assert_eq!(
            upload_part_size_for_account(true, None, SPLIT_PART_SIZE).unwrap(),
            PREMIUM_SPLIT_PART_SIZE
        );
        assert_eq!(
            upload_part_size_for_account(true, Some(SPLIT_PART_SIZE), SPLIT_PART_SIZE).unwrap(),
            SPLIT_PART_SIZE
        );
        assert_eq!(
            upload_part_size_for_account(true, Some(PREMIUM_SPLIT_PART_SIZE), SPLIT_PART_SIZE)
                .unwrap(),
            PREMIUM_SPLIT_PART_SIZE
        );
        assert!(upload_part_size_for_account(
            false,
            Some(PREMIUM_SPLIT_PART_SIZE),
            SPLIT_PART_SIZE
        )
        .unwrap_err()
        .contains("preserved"));
        assert_eq!(
            upload_part_size_for_account(false, None, 1024).unwrap(),
            1024
        );
        assert_eq!(
            upload_part_size_for_account(false, None, PREMIUM_SPLIT_PART_SIZE).unwrap(),
            SPLIT_PART_SIZE
        );
        assert_eq!(PREMIUM_SPLIT_PART_SIZE.div_ceil(512 * 1024), 7630);
        assert!(
            PREMIUM_SPLIT_PART_SIZE.div_ceil(512 * 1024) * 512 * 1024 >= PREMIUM_SPLIT_PART_SIZE
        );
        assert_eq!(4_000_000_001u64.div_ceil(PREMIUM_SPLIT_PART_SIZE), 2);
        assert_eq!(8_000_000_001u64.div_ceil(PREMIUM_SPLIT_PART_SIZE), 3);
    }

    #[test]
    fn split_size_boundaries_are_unambiguous() {
        let decimal_4gb = 4_000_000_000u64;
        assert_eq!(SPLIT_PART_SIZE, 2_000_000_000);
        assert_eq!(decimal_4gb.div_ceil(SPLIT_PART_SIZE), 2);
        assert_eq!(decimal_4gb % SPLIT_PART_SIZE, 0);

        // 4 GiB is 4,294,967,296 bytes, which is larger than decimal 4 GB.
        // With a safe 2,000,000,000-byte Telegram document size it therefore
        // requires a third storage document. TeraRelay still presents one
        // logical 4.29 GB file to the user.
        let binary_4gib = 4u64 * 1024 * 1024 * 1024;
        assert_eq!(binary_4gib, 4_294_967_296);
        assert_eq!(binary_4gib.div_ceil(SPLIT_PART_SIZE), 3);
        assert_eq!(binary_4gib - (2 * SPLIT_PART_SIZE), 294_967_296);
    }

    #[test]
    fn large_part_numbers_round_trip_without_a_three_digit_ceiling() {
        for (caption, index, total) in [
            ("movie.mkv.tgdpart1000-1001", 1000, 1001),
            ("backup.tar.zst.tgdpart001-5000", 1, 5000),
            ("backup.tar.zst.tgdpart5000-5000", 5000, 5000),
            ("data.bin.tgdpart4294967295-4294967295", u32::MAX, u32::MAX),
        ] {
            let base = caption.split(".tgdpart").next().unwrap();
            assert_eq!(parse_part_name(caption), Some((base, index, total, None)));
            assert_eq!(split_part_name(base, index, total), caption);
        }
        let hash = "b".repeat(64);
        let caption = format!("movie.mkv.tgdpart1100-1100#{hash}");
        assert_eq!(
            parse_part_name(&caption),
            Some(("movie.mkv", 1100, 1100, Some(hash.as_str())))
        );
        assert_eq!(
            parse_part_name("data.bin.tgdpart4294967296-4294967296"),
            None
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn large_sparse_file_ranges_keep_offsets_above_two_terabytes() {
        use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let path =
            std::env::temp_dir().join(format!("terarelay-sparse-{}.bin", rand::random::<u64>()));
        let _cleanup = Cleanup(path.clone());
        let mut file = tokio::fs::File::create(&path).await.unwrap();
        file.set_len(2_199_023_255_552).await.unwrap();
        let offset = 2_199_023_255_520;
        let marker = b"terarelay-large-offset-marker-12";
        assert_eq!(marker.len(), 32);
        file.seek(std::io::SeekFrom::Start(offset)).await.unwrap();
        file.write_all(marker).await.unwrap();
        file.flush().await.unwrap();
        drop(file);
        let counter = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let mut reader = super::ProgressReader::new_range(
            path.to_str().unwrap(),
            offset,
            32,
            counter.clone(),
            true,
        )
        .await
        .unwrap();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes, marker);
        assert_eq!(counter.load(std::sync::atomic::Ordering::Relaxed), 32);
        use sha2::Digest;
        let expected = format!("{:x}", sha2::Sha256::digest(marker));
        assert_eq!(reader.finalize_hash(), Some(expected));
        assert_eq!(
            tokio::fs::metadata(&path).await.unwrap().len(),
            2_199_023_255_552
        );
    }

    #[test]
    fn legacy_part_candidates_reject_mixed_generations_and_unproven_duplicates() {
        let mut found = HashMap::new();
        super::insert_part_candidate(&mut found, 1, (20, 10, Some("b".repeat(64))), true).unwrap();
        super::insert_part_candidate(&mut found, 2, (12, 5, Some("a".repeat(64))), true).unwrap();
        // An older conflicting candidate must still be checked after all
        // declared indices were found in the newest messages.
        assert!(
            super::insert_part_candidate(&mut found, 1, (11, 10, Some("a".repeat(64))), true)
                .is_err()
        );
        let mut identical = HashMap::new();
        super::insert_part_candidate(&mut identical, 1, (20, 10, Some("a".repeat(64))), true)
            .unwrap();
        super::insert_part_candidate(&mut identical, 1, (11, 10, Some("a".repeat(64))), true)
            .unwrap();
        assert_eq!(identical[&1].0, 20);
        assert!(super::insert_part_candidate(
            &mut identical,
            1,
            (10, 9, Some("a".repeat(64))),
            true
        )
        .is_err());
        assert!(super::insert_part_candidate(&mut identical, 1, (9, 10, None), true).is_err());
        let mut old = HashMap::new();
        super::insert_part_candidate(&mut old, 1, (10, 10, None), true).unwrap();
        assert!(super::insert_part_candidate(&mut old, 1, (9, 10, None), true).is_err());
        assert!(super::legacy_source_part_matches(10, Some("a"), 10, Some("b"), false).is_err());
        assert!(super::legacy_source_part_matches(10, Some("a"), 10, None, false).is_err());
        super::legacy_source_part_matches(10, Some("a"), 10, Some("a"), false).unwrap();
        super::legacy_source_part_matches(10, None, 10, None, true).unwrap();
    }

    #[test]
    fn large_part_ordering_uses_actual_messages_and_reports_gaps() {
        let mut found = HashMap::new();
        found.insert(u32::MAX, (99, 1, None));
        found.insert(2, (22, 1, None));
        found.insert(1, (11, 1, None));
        assert_eq!(
            ordered_part_ids("file", u32::MAX, &found, false).unwrap(),
            vec![11, 22, 99]
        );
        assert!(ordered_part_ids("file", u32::MAX, &found, true)
            .unwrap_err()
            .contains("part 3/"));
        let complete: HashMap<_, _> = (1..=5000).rev().map(|i| (i, (i as i32, 1, None))).collect();
        assert_eq!(
            ordered_part_ids("file", 5000, &complete, true).unwrap(),
            (1..=5000).collect::<Vec<i32>>()
        );
        assert_eq!(
            checked_upload_part_count(10_000_000_000_000, 2_000_000_000).unwrap(),
            5000
        );
        assert!(checked_upload_part_count(u64::MAX, 1).is_err());
        assert!(checked_upload_part_count(1, 0).is_err());
    }

    #[test]
    fn part_name_round_trip() {
        assert_eq!(
            split_part_name("movie.mkv", 2, 5),
            "movie.mkv.tgdpart002-005"
        );
        assert_eq!(
            parse_part_name("movie.mkv.tgdpart002-005"),
            Some(("movie.mkv", 2, 5, None))
        );
        assert_eq!(
            parse_part_name(&split_part_name("a b (1).tar.gz", 999, 999)),
            Some(("a b (1).tar.gz", 999, 999, None))
        );
    }

    #[test]
    fn part_name_rejects_invalid() {
        assert_eq!(parse_part_name("movie.mkv"), None);
        assert_eq!(parse_part_name("movie.mkv.tgdpart000-005"), None); // idx 0
        assert_eq!(parse_part_name("movie.mkv.tgdpart006-005"), None); // idx > total
        assert_eq!(parse_part_name("movie.mkv.tgdpart01-005"), None); // not 3 digits
        assert_eq!(parse_part_name("movie.mkv.tgdpart001-0055"), None); // trailing junk
        assert_eq!(parse_part_name("movie.mkv.tgdpartabc-005"), None);
        assert_eq!(parse_part_name(".tgdpart001-005"), None); // empty base
    }

    #[test]
    fn part_name_with_checksum() {
        let hash = "a".repeat(64);
        let caption = split_part_caption("movie.mkv", 2, 5, Some(&hash));
        assert_eq!(caption, format!("movie.mkv.tgdpart002-005#{}", hash));
        assert_eq!(
            parse_part_name(&caption),
            Some(("movie.mkv", 2, 5, Some(hash.as_str())))
        );
        // Without hash, split_part_caption == split_part_name
        assert_eq!(
            split_part_caption("movie.mkv", 2, 5, None),
            split_part_name("movie.mkv", 2, 5)
        );

        // Malformed hashes invalidate the whole part name
        assert_eq!(
            parse_part_name(&format!("movie.mkv.tgdpart002-005#{}", "a".repeat(63))),
            None
        ); // too short
        assert_eq!(
            parse_part_name(&format!("movie.mkv.tgdpart002-005#{}", "A".repeat(64))),
            None
        ); // uppercase
        assert_eq!(
            parse_part_name(&format!("movie.mkv.tgdpart002-005#{}", "g".repeat(64))),
            None
        ); // not hex
        assert_eq!(parse_part_name("movie.mkv.tgdpart002-005#"), None); // empty hash
    }

    #[test]
    fn resume_skips_valid_parts() {
        use std::collections::HashMap;
        // 35 bytes, parts of 10 -> expected sizes 10,10,10,5
        let (size, part_size, total) = (35u64, 10u64, 4u32);

        // Nothing on Telegram yet: upload everything
        let empty = HashMap::new();
        assert_eq!(
            super::parts_to_upload(size, part_size, total, &empty),
            (vec![1, 2, 3, 4], vec![], 0)
        );

        // Parts 1 and 4 already uploaded with correct sizes: skip them
        let mut existing = HashMap::new();
        existing.insert(1u32, (101i32, 10u64, None));
        existing.insert(4u32, (104i32, 5u64, None));
        assert_eq!(
            super::parts_to_upload(size, part_size, total, &existing),
            (vec![2, 3], vec![], 15)
        );

        // Part 2 exists but with a wrong size: delete and re-upload it
        existing.insert(2u32, (102i32, 7u64, None));
        assert_eq!(
            super::parts_to_upload(size, part_size, total, &existing),
            (vec![2, 3], vec![102], 15)
        );

        // Everything valid: nothing to upload
        let mut all = HashMap::new();
        for (i, sz) in [(1u32, 10u64), (2, 10), (3, 10), (4, 5)] {
            all.insert(i, (100 + i as i32, sz, None));
        }
        assert_eq!(
            super::parts_to_upload(size, part_size, total, &all),
            (vec![], vec![], 35)
        );
    }

    /// Split a file into range readers (the upload path) and concatenate what
    /// they yield (the download path): must reproduce the file byte-for-byte.
    #[tokio::test]
    async fn range_readers_reassemble_file() {
        use tokio::io::AsyncReadExt;

        let path = std::env::temp_dir().join("tgd_split_roundtrip_test.bin");
        let path_str = path.to_string_lossy().to_string();

        // 35_003 bytes of deterministic data, 10_000-byte parts -> 4 parts,
        // last one short (5_003 bytes)
        let original: Vec<u8> = (0..35_003u64)
            .map(|i| (i.wrapping_mul(31).wrapping_add(i >> 8)) as u8)
            .collect();
        tokio::fs::write(&path, &original).await.unwrap();

        let size = original.len() as u64;
        let part_size: u64 = 10_000;
        let total_parts = size.div_ceil(part_size);
        assert_eq!(total_parts, 4);

        let counter = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let mut merged: Vec<u8> = Vec::with_capacity(original.len());
        for idx in 1..=total_parts {
            let offset = (idx - 1) * part_size;
            let len = part_size.min(size - offset);
            let mut reader =
                super::ProgressReader::new_range(&path_str, offset, len, counter.clone(), true)
                    .await
                    .unwrap();
            let mut buf = Vec::new();
            reader.read_to_end(&mut buf).await.unwrap();
            assert_eq!(buf.len() as u64, len, "part {} length", idx);

            // The reader's checksum must match hashing the range directly
            use sha2::Digest;
            let expected = format!("{:x}", sha2::Sha256::digest(&buf));
            assert_eq!(
                reader.finalize_hash().as_deref(),
                Some(expected.as_str()),
                "part {} hash",
                idx
            );

            merged.extend_from_slice(&buf);
        }

        assert_eq!(merged, original);
        // Shared counter must report the whole file (drives the progress bar)
        assert_eq!(counter.load(std::sync::atomic::Ordering::Relaxed), size);

        let _ = tokio::fs::remove_file(&path).await;
    }
}

#[cfg(test)]
mod android_path_tests {
    use super::clean_android_path;

    #[test]
    fn preserves_content_uri_permissions() {
        let uri = "content://com.android.providers.downloads.documents/document/raw%3A%2Fstorage%2Femulated%2F0%2FDownload%2Ftest.txt";
        assert_eq!(clean_android_path(uri), uri);
    }

    #[test]
    fn normalizes_legacy_raw_and_file_paths() {
        assert_eq!(
            clean_android_path("raw%3A%2Fstorage%2Ftest.txt"),
            "/storage/test.txt"
        );
        assert_eq!(
            clean_android_path("file:///storage/test.txt"),
            "/storage/test.txt"
        );
    }
}

#[cfg(test)]
mod universal_search_tests {
    use super::*;

    fn file(name: &str) -> FileMetadata {
        file_with_id(1, name)
    }

    fn file_with_id(id: i64, name: &str) -> FileMetadata {
        FileMetadata {
            id,
            folder_id: Some(7),
            name: name.to_string(),
            size: 10,
            mime_type: None,
            file_ext: None,
            created_at: String::new(),
            icon_type: "file".to_string(),
            is_split: false,
            logical_file_id: None,
            stack_id: None,
            stack_name: None,
            stack_version_count: 0,
            stack_label: None,
        }
    }

    fn result(id: i64, identity: &str, source: &'static str) -> UniversalSearchResult {
        let mut file = file_with_id(id, "result.mkv");
        file.logical_file_id = Some(identity.to_string());
        UniversalSearchResult {
            kind: "file".to_string(),
            file: Some(file),
            folder_id: None,
            folder_name: None,
            channel_id: Some(7),
            channel_name: "Movies".to_string(),
            folder_path: None,
            source,
        }
    }

    fn universal_search_test_db() -> DbConnection {
        let conn = sqlite::open(":memory:").unwrap();
        conn.execute(
            "CREATE TABLE folder_metadata (
                channel_id INTEGER PRIMARY KEY,
                name TEXT NOT NULL
            );
            CREATE TABLE logical_channels (
                logical_id TEXT PRIMARY KEY,
                backing_channel_id INTEGER NOT NULL UNIQUE,
                name TEXT NOT NULL,
                role TEXT NOT NULL DEFAULT 'owner',
                storage_version INTEGER NOT NULL DEFAULT 1,
                created_at INTEGER NOT NULL,
                joined_at INTEGER NOT NULL
            );
            CREATE TABLE logical_files (
                file_id TEXT PRIMARY KEY,
                logical_channel_id TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'complete'
            );
            CREATE TABLE channel_file_listing_cache (
                folder_key TEXT PRIMARY KEY NOT NULL,
                files_json TEXT NOT NULL,
                updated_at_ms INTEGER NOT NULL
            );",
        )
        .unwrap();
        Arc::new(Mutex::new(conn))
    }

    fn universal_search_command_source() -> &'static str {
        const SOURCE: &str = include_str!("fs.rs");
        let start = SOURCE
            .find("pub async fn cmd_search_universal")
            .expect("universal search command must exist");
        let end = SOURCE[start..]
            .find("/// Read cloud file manifests before assigning")
            .expect("universal search command must have a following marker")
            + start;
        &SOURCE[start..end]
    }

    #[test]
    fn universal_search_cache_key_parses_folder_and_personal_vault() {
        assert_eq!(
            parse_universal_search_cache_key("account:1001:folder:42"),
            Some(Some(42))
        );
        assert_eq!(
            parse_universal_search_cache_key("account:1001:personal-vault"),
            Some(None)
        );
        assert_eq!(
            parse_universal_search_cache_key("account:-7:folder:-1186739962237388"),
            Some(Some(-1186739962237388))
        );
    }

    #[test]
    fn universal_search_cache_key_rejects_malformed_keys() {
        for key in [
            "",
            "folder:42",
            "account:1001",
            "account::folder:42",
            "account:1001:folder:",
            "account:1001:folder:abc",
            "account:1001:folder:42:extra",
            "account:1001:personal-vault:extra",
            "account:1001:Personal-Vault",
            "account:1001:unknown:42",
            "account:1001:folder:42 ",
        ] {
            assert_eq!(parse_universal_search_cache_key(key), None, "key: {key}");
        }
    }

    #[test]
    fn windows_universal_search_preserves_shared_view_channel_identity() {
        assert_eq!(
            universal_search_result_channel_id(Some(-42), Some(42), true),
            Some(-42),
        );
        assert_eq!(
            universal_search_result_channel_id(Some(42), Some(42), true),
            Some(42),
        );
    }

    #[test]
    fn non_windows_universal_search_keeps_existing_file_channel_identity() {
        assert_eq!(
            universal_search_result_channel_id(Some(-42), Some(42), false),
            Some(42),
        );
    }

    #[test]
    fn universal_search_cached_results_only_include_current_terarelay_folders() {
        let db = universal_search_test_db();
        {
            let conn = db.lock().unwrap();
            conn.execute("INSERT INTO folder_metadata (channel_id, name) VALUES (42, 'Movies')")
                .unwrap();
            conn.execute(
                "INSERT INTO logical_channels (logical_id, backing_channel_id, name, role, storage_version, created_at, joined_at)
                 VALUES ('logical-77', 77, 'Music', 'owner', 1, 0, 0)",
            )
            .unwrap();
        }

        let known_folder = FileMetadata {
            folder_id: Some(42),
            ..file_with_id(1, "avatar-known.mkv")
        };
        let logical_only = FileMetadata {
            folder_id: Some(77),
            ..file_with_id(2, "avatar-logical.mkv")
        };
        let stale_folder = FileMetadata {
            folder_id: Some(9999),
            ..file_with_id(3, "avatar-stale.mkv")
        };
        let personal_vault = FileMetadata {
            folder_id: None,
            ..file_with_id(4, "avatar-vault.mkv")
        };
        write_cached_channel_listing(&db, 1001, Some(42), &[known_folder]).unwrap();
        write_cached_channel_listing(&db, 1001, Some(77), &[logical_only]).unwrap();
        write_cached_channel_listing(&db, 1001, Some(9999), &[stale_folder]).unwrap();
        write_cached_channel_listing(&db, 1001, None, &[personal_vault]).unwrap();

        let results = universal_search_cached_results(&db, Some(1001), "avatar").unwrap();
        let names = results
            .iter()
            .filter_map(|result| result.file.as_ref().map(|f| f.name.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            vec!["avatar-known.mkv", "avatar-logical.mkv", "avatar-vault.mkv"]
        );
        assert!(results.iter().all(|result| result.source == "cache"));
        assert!(results
            .iter()
            .all(|result| result.channel_name != "Unfiled files"));
    }

    #[test]
    fn universal_search_response_is_cache_only_without_live_failure() {
        let db = universal_search_test_db();
        {
            let conn = db.lock().unwrap();
            conn.execute("INSERT INTO folder_metadata (channel_id, name) VALUES (42, 'Movies')")
                .unwrap();
        }
        let cached = FileMetadata {
            folder_id: Some(42),
            ..file_with_id(1, "avatar.mkv")
        };
        write_cached_channel_listing(&db, 1001, Some(42), &[cached]).unwrap();

        // No Telegram client is provided and no live search is attempted, so a
        // Telegram error cannot affect this response.
        let response = universal_search_response(&db, Some(1001), "avatar").unwrap();
        assert_eq!(response.results.len(), 1);
        assert!(response.results.iter().all(|r| r.source == "cache"));
        assert!(!response.live_failed);
        assert_eq!(response.live_error, None);
    }

    #[test]
    fn universal_search_command_has_no_telegram_global_fallback() {
        let command = universal_search_command_source();
        assert!(!command.contains("SearchGlobal"));
        assert!(!command.contains("source: \"telegram\""));
        assert!(!command.contains("live_failed = true"));
    }

    #[test]
    fn universal_search_matches_name_path_stack_and_channel_case_insensitively() {
        assert!(universal_search_matches(
            &file("Avatar.MKV"),
            None,
            "Movies",
            "avatar"
        ));
        assert!(universal_search_matches(
            &file("notes.txt"),
            Some("Season 01/Extras"),
            "Movies",
            "extras"
        ));
        let mut stacked = file("episode.mkv");
        stacked.stack_name = Some("Firefly".to_string());
        assert!(universal_search_matches(
            &stacked, None, "Movies", "FIREFLY"
        ));
        assert!(universal_search_matches(
            &file("notes.txt"),
            None,
            "Movie Archive",
            "archive"
        ));
        assert!(!universal_search_matches(
            &file("notes.txt"),
            Some("Season 01"),
            "Movies",
            "avatar"
        ));
    }

    #[test]
    fn universal_search_finalize_prefers_cached_result_for_same_identity() {
        let results = vec![
            result(1, "logical-a", "cache"),
            result(1, "logical-a", "telegram"),
            result(2, "logical-b", "telegram"),
        ];
        let finalized = universal_search_finalize(results);
        assert_eq!(finalized.len(), 2);
        assert_eq!(finalized[0].source, "cache");
        assert_eq!(finalized[1].source, "telegram");
    }

    #[test]
    fn universal_search_finalize_drops_live_duplicate_of_cached_file() {
        let cached = result(1, "logical-a", "cache");
        let mut live = result(1, "unused", "telegram");
        if let Some(file) = live.file.as_mut() {
            file.logical_file_id = None;
        }
        let other = result(2, "logical-b", "telegram");
        let finalized = universal_search_finalize(vec![cached, live, other]);
        assert_eq!(finalized.len(), 2);
        assert_eq!(finalized[0].source, "cache");
        assert_eq!(finalized[1].source, "telegram");
    }

    #[test]
    fn universal_search_finalize_caps_results_at_100() {
        let results = (0..105)
            .map(|id| result(id, &format!("logical-{id}"), "cache"))
            .collect();
        assert_eq!(universal_search_finalize(results).len(), 100);
    }
}
