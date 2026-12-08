//! Android foreground service that keeps uploads and downloads alive after
//! the phone leaves the app, and shows them in the notification panel.
//!
//! Desktop builds keep the same commands as no-ops. The service class itself
//! is installed into the generated Android project by
//! `scripts/configure-android-updater.mjs`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

struct TransferSide {
    active: AtomicBool,
    title: Mutex<String>,
    body: Mutex<String>,
    progress: Mutex<i32>,
    paused: AtomicBool,
}

impl TransferSide {
    const fn new() -> Self {
        Self {
            active: AtomicBool::new(false),
            title: Mutex::new(String::new()),
            body: Mutex::new(String::new()),
            progress: Mutex::new(0),
            paused: AtomicBool::new(false),
        }
    }

    fn set(&self, active: bool, title: String, body: String, progress: i32, paused: bool) {
        if let Ok(mut slot) = self.title.lock() {
            *slot = title;
        }
        if let Ok(mut slot) = self.body.lock() {
            *slot = body;
        }
        if let Ok(mut slot) = self.progress.lock() {
            *slot = progress;
        }
        self.paused.store(paused, Ordering::SeqCst);
        self.active.store(active, Ordering::SeqCst);
    }

    fn snapshot(&self) -> Option<(String, String, i32, bool)> {
        if !self.active.load(Ordering::SeqCst) {
            return None;
        }
        let title = self.title.lock().ok()?.clone();
        let body = self.body.lock().ok()?.clone();
        let progress = self.progress.lock().ok().map(|guard| *guard).unwrap_or(-1);
        Some((
            if title.is_empty() {
                "Transfer".to_string()
            } else {
                title
            },
            if body.is_empty() {
                "In progress".to_string()
            } else {
                body
            },
            progress,
            self.paused.load(Ordering::SeqCst),
        ))
    }
}

static UPLOADS: TransferSide = TransferSide::new();
static DOWNLOADS: TransferSide = TransferSide::new();
static SERVICE_STARTED: AtomicBool = AtomicBool::new(false);

fn refresh_foreground_service() {
    let upload = UPLOADS.snapshot();
    let download = DOWNLOADS.snapshot();
    match (upload, download) {
        (None, None) => {
            if SERVICE_STARTED.swap(false, Ordering::SeqCst) {
                send_service("stop", "TeraRelay", "Transfers finished", 0, false);
            }
        }
        (Some((title, body, progress, paused)), None) => {
            SERVICE_STARTED.store(true, Ordering::SeqCst);
            send_service("start", &title, &body, progress, paused);
        }
        (None, Some((title, body, progress, paused))) => {
            SERVICE_STARTED.store(true, Ordering::SeqCst);
            send_service("start", &title, &body, progress, paused);
        }
        (
            Some((_, upload_body, upload_progress, upload_paused)),
            Some((_, download_body, download_progress, download_paused)),
        ) => {
            SERVICE_STARTED.store(true, Ordering::SeqCst);
            let progress = match (upload_progress, download_progress) {
                (up, down) if up >= 0 && down >= 0 => (up + down) / 2,
                (up, down) => up.max(down),
            };
            send_service(
                "start",
                "Transfers",
                &format!("{upload_body}\n{download_body}"),
                progress,
                upload_paused && download_paused,
            );
        }
    }
}

pub fn start_foreground_service() {
    UPLOADS.set(
        true,
        "Uploading".to_string(),
        "Keeping this upload running".to_string(),
        -1,
        false,
    );
    refresh_foreground_service();
}

pub fn stop_foreground_service() {
    UPLOADS.set(false, String::new(), String::new(), 0, false);
    refresh_foreground_service();
}

fn set_side(
    side: &TransferSide,
    active: bool,
    title: String,
    body: String,
    progress: i32,
    paused: bool,
) {
    side.set(active, title, body, progress, paused);
    refresh_foreground_service();
}

#[tauri::command]
pub fn cmd_start_foreground_service() {
    start_foreground_service();
}

#[tauri::command]
pub fn cmd_stop_foreground_service() {
    stop_foreground_service();
}

#[tauri::command]
pub fn cmd_set_upload_foreground(
    active: bool,
    title: String,
    body: String,
    progress: i32,
    paused: bool,
) {
    set_side(&UPLOADS, active, title, body, progress, paused);
}

#[tauri::command]
pub fn cmd_set_download_foreground(
    active: bool,
    title: String,
    body: String,
    progress: i32,
    paused: bool,
) {
    set_side(&DOWNLOADS, active, title, body, progress, paused);
}

#[cfg(not(target_os = "android"))]
fn send_service(_action: &str, _title: &str, _body: &str, _progress: i32, _paused: bool) {}

#[cfg(target_os = "android")]
fn send_service(action: &str, title: &str, body: &str, progress: i32, paused: bool) {
    if let Err(error) = send_service_jni(action, title, body, progress, paused) {
        log::warn!("Android transfer notification was not updated: {error}");
    }
}

#[cfg(target_os = "android")]
fn send_service_jni(
    action: &str,
    title: &str,
    body: &str,
    progress: i32,
    paused: bool,
) -> Result<(), String> {
    let ctx_obj = ndk_context::android_context();
    let vm = unsafe { jni::JavaVM::from_raw(ctx_obj.vm().cast()) }
        .map_err(|error| format!("JavaVM: {error}"))?;
    let mut env = vm
        .attach_current_thread()
        .map_err(|error| format!("JNI attach: {error}"))?;
    let ctx = unsafe { jni::objects::JObject::from_raw(ctx_obj.context().cast()) };

    let package = env
        .call_method(&ctx, "getPackageName", "()Ljava/lang/String;", &[])
        .map_err(|error| format!("getPackageName: {error}"))?
        .l()
        .map_err(|error| format!("package string: {error}"))?;
    let package_jstring: jni::objects::JString = package.into();
    let package = env
        .get_string(&package_jstring)
        .map(String::from)
        .map_err(|error| format!("package text: {error}"))?;
    let class_name = format!("{package}.TransferForegroundService").replace('.', "/");
    let class = env
        .find_class(&class_name)
        .map_err(|error| format!("TransferForegroundService: {error}"))?;

    let j_title = env
        .new_string(title)
        .map_err(|error| format!("title: {error}"))?;
    let j_body = env
        .new_string(body)
        .map_err(|error| format!("body: {error}"))?;
    env.call_static_method(
        class,
        action,
        "(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;II)V",
        &[
            jni::objects::JValue::from(&ctx),
            jni::objects::JValue::from(&j_title),
            jni::objects::JValue::from(&j_body),
            jni::objects::JValue::Int(progress),
            jni::objects::JValue::Int(i32::from(paused)),
        ],
    )
    .map_err(|error| format!("{action}: {error}"))?;
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
        return Err(format!("{action} threw a Java exception"));
    }
    Ok(())
}
