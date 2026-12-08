// ── fMP4 Remux Module ───────────────────────────────────────────────────
// Handles on-the-fly conversion of progressive (moov-at-end) MP4 files into
// fragmented MP4 (fMP4), copying video and converting audio to AAC. The
// output fMP4 can be parsed by mp4box and fed into the frontend's MediaSource
// Extensions pipeline, eliminating the need to fall back to native <video>.
//
// Cache layout:
//   $APPDATA/streaming/fmp4/{folder_id}_{message_id}/output.mp4

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex as SyncMutex};
use std::time::{Duration, SystemTime};

use tokio::sync::Mutex;

use crate::commands::streaming::StreamConfig;
use crate::server::StreamTokenData;
use crate::transcode::TranscodeManager;
use actix_web::{web, HttpRequest, HttpResponse, Responder};

// ── Constants ────────────────────────────────────────────────────────

/// Subdirectory under the streaming cache root for fMP4 outputs.
const FMP4_DIR: &str = "fmp4";
// Completed videos remain reusable for a week, unless old idle windows exceed
// the soft cache budget. Recent playback windows are never evicted merely
// because a large video is being remuxed.
const FMP4_CACHE_BUDGET_BYTES: u64 = 256 * 1024 * 1024;
const FMP4_REUSE_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const FMP4_BUDGET_IDLE_AGE: Duration = Duration::from_secs(48 * 60 * 60);
const FMP4_ORPHAN_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Prune only unreferenced fMP4 output directories owned by this module.
/// An unknown path, symlink, or unexpected content is NEVER deletion evidence.
/// No Telegram payload, Drive staging, or authentication directory is traversed.
fn prune_inactive_fmp4_cache(
    root: &Path,
    protected: &HashSet<String>,
    now: SystemTime,
) -> Result<u64, String> {
    let metadata = match std::fs::symlink_metadata(root) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(format!("Cannot inspect fMP4 cache: {err}")),
    };
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err("Refusing to prune an unsafe fMP4 cache root".into());
    }
    let mut candidates = Vec::new();
    let mut total_bytes = 0u64;
    for folder in
        std::fs::read_dir(root).map_err(|err| format!("Cannot list private fMP4 cache: {err}"))?
    {
        let folder = folder.map_err(|err| err.to_string())?;
        let Some(key) = folder.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !key.contains("_job_") || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let folder_path = folder.path();
        let folder_meta = std::fs::symlink_metadata(&folder_path).map_err(|err| err.to_string())?;
        if !folder_meta.is_dir() || folder_meta.file_type().is_symlink() {
            continue;
        }
        let mut bytes = 0u64;
        let mut newest = folder_meta.modified().unwrap_or(now);
        let mut partial = false;
        let mut completed = false;
        let mut unknown = false;
        for item in std::fs::read_dir(&folder_path).map_err(|err| err.to_string())? {
            let item = item.map_err(|err| err.to_string())?;
            let Some(name) = item.file_name().to_str().map(str::to_owned) else {
                unknown = true;
                break;
            };
            if name != "output.mp4" && name != "output.mp4.part" {
                unknown = true;
                break;
            }
            let meta = std::fs::symlink_metadata(item.path()).map_err(|err| err.to_string())?;
            if !meta.is_file() || meta.file_type().is_symlink() {
                unknown = true;
                break;
            }
            bytes = bytes.saturating_add(meta.len());
            newest = newest.max(meta.modified().unwrap_or(now));
            partial |= name == "output.mp4.part";
            completed |= name == "output.mp4";
        }
        // Never remove unexpected, ambiguous, empty, or externally altered trees.
        if unknown || (partial == completed) {
            continue;
        }
        total_bytes = total_bytes.saturating_add(bytes);
        let age = now.duration_since(newest).unwrap_or_default();
        candidates.push((folder_path, key, bytes, age, partial));
    }
    // Do not use filesystem pressure as permission to delete recent playback.
    candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.3));
    let mut removed = 0u64;
    for (path, key, bytes, age, partial) in candidates {
        if protected.contains(&key) {
            continue;
        }
        let stale = if partial {
            age >= FMP4_ORPHAN_AGE
        } else {
            age >= FMP4_REUSE_AGE
                || (total_bytes > FMP4_CACHE_BUDGET_BYTES && age >= FMP4_BUDGET_IDLE_AGE)
        };
        if !stale {
            continue;
        }
        std::fs::remove_dir_all(&path).map_err(|err| {
            format!(
                "Could not prune owned fMP4 window {}: {err}",
                path.display()
            )
        })?;
        removed = removed.saturating_add(bytes);
        total_bytes = total_bytes.saturating_sub(bytes);
    }
    Ok(removed)
}
#[path = "fmp4_cleanup.rs"]
mod cleanup;

/// During TeraRelay startup, no previous-process fMP4 worker/readers can
/// exist. Remove only recognized temporary remux windows.
pub(crate) fn clean_previous_session_fmp4_cache(cache_root: &Path) {
    cleanup::purge_previous_fmp4_cache(cache_root);
}
#[path = "fmp4_seek.rs"]
mod seek;
#[cfg(test)]
use seek::probe_seek_anchor;
use seek::{prepare_remux_window, SeekAnchor};

// ── Types ────────────────────────────────────────────────────────────

#[derive(serde::Serialize, Clone)]
pub struct Fmp4StreamInfo {
    pub url: String,
    pub output_file_key: String,
    /// "ready" if the fMP4 is available, "processing" if download/remux is in progress.
    pub status: String,
    pub window_start_secs: f64,
}

#[derive(serde::Serialize, Clone)]
pub struct Fmp4StatusResult {
    pub status: String,
    pub error: Option<String>,
    /// True once the immutable output supports HTTP ranges and seeking.
    pub complete: bool,
}

/// Shared state for tracking in-flight fMP4 remux jobs.
/// Managed as Tauri state so both commands and the frontend can query progress.
#[derive(Clone)]
pub struct Fmp4RemuxState {
    /// Maps file_key → job status: None = not started, Some(None) = in progress,
    /// Some(Some(err)) = failed with error. Absent + output exists = ready.
    jobs: Arc<Mutex<HashMap<String, Option<String>>>>,
    active_sources: Arc<Mutex<HashMap<String, ActiveSource>>>,
    // An HTTP response can continue using an old window after UI cancellation.
    // Keep its path protected until the actual ranged/chunked body is dropped.
    http_readers: Arc<SyncMutex<HashMap<String, usize>>>,
}

struct HttpReadLease {
    key: String,
    readers: Arc<SyncMutex<HashMap<String, usize>>>,
}

impl Drop for HttpReadLease {
    fn drop(&mut self) {
        if let Ok(mut readers) = self.readers.lock() {
            if let Some(count) = readers.get_mut(&self.key) {
                *count -= 1;
                if *count == 0 {
                    readers.remove(&self.key);
                }
            }
        }
    }
}

/// Hold an HTTP media lease for the lifetime of the Actix response body, not
/// merely until the handler returns (the response can outlive the handler).
struct HttpLeaseBody<B> {
    inner: std::pin::Pin<Box<B>>,
    _lease: HttpReadLease,
}

impl<B: actix_web::body::MessageBody> actix_web::body::MessageBody for HttpLeaseBody<B> {
    type Error = B::Error;

    fn size(&self) -> actix_web::body::BodySize {
        self.inner.size()
    }

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<web::Bytes, Self::Error>>> {
        self.get_mut().inner.as_mut().poll_next(cx)
    }
}

#[derive(Default)]
struct ActiveSource {
    generation: u64,
    key: Option<String>,
    cancel: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Fmp4RemuxState {
    pub fn new() -> Self {
        Self {
            jobs: Arc::new(Mutex::new(HashMap::new())),
            active_sources: Arc::new(Mutex::new(HashMap::new())),
            http_readers: Arc::new(SyncMutex::new(HashMap::new())),
        }
    }
}

impl Default for Fmp4RemuxState {
    fn default() -> Self {
        Self::new()
    }
}

// ── FFmpeg Remux ─────────────────────────────────────────────────────

/// Run FFmpeg to remux a progressive MP4 into a fragmented MP4 (fMP4).
///
/// Copies video packets and converts the selected audio to browser-compatible AAC.
///
/// # Flags
/// - `frag_keyframe`  — start a new fragment at every video keyframe
/// - `empty_moov`     — initial moov is minimal; track metadata lives in moof boxes
/// - `default_base_moof` — ensures each moof has the necessary base offset
///
/// These flags produce an fMP4 that mp4box's `initializeSegmentation()` can
/// handle, enabling full MSE playback.
// Local Telegram streaming can return a transient 5xx while resolving or
// re-fetching remote parts. Retry only transient transport failures, bounded
// to avoid masking a permanently missing/invalid upload as an endless spinner.
fn configure_http_input_retries(cmd: &mut tokio::process::Command, input_path: &Path) {
    let source = input_path.to_string_lossy();
    if source.starts_with("http://") || source.starts_with("https://") {
        cmd.args([
            "-rw_timeout",
            "20000000",
            "-reconnect_on_http_error",
            "5xx",
            "-reconnect_delay_max",
            "2",
        ]);
    }
}

#[cfg(test)]
pub async fn run_fmp4_remux(
    ffmpeg_path: &Path,
    input_path: &Path,
    output_path: &Path,
    audio_stream_index: Option<i32>,
    cancel_rx: &mut tokio::sync::oneshot::Receiver<()>,
    progress_callback: impl Fn(f32),
) -> Result<(), String> {
    let (anchor, encode_video) = if input_path.is_file() {
        prepare_remux_window(Path::new("ffprobe"), &input_path.to_string_lossy(), 0.0).await
    } else {
        (None, false)
    };
    run_fmp4_remux_at(
        ffmpeg_path,
        input_path,
        output_path,
        audio_stream_index,
        anchor,
        encode_video,
        cancel_rx,
        progress_callback,
    )
    .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "FFmpeg input, seek, cancellation, and progress controls remain explicit per run"
)]
async fn run_fmp4_remux_at(
    ffmpeg_path: &Path,
    input_path: &Path,
    output_path: &Path,
    audio_stream_index: Option<i32>,
    anchor: Option<SeekAnchor>,
    encode_video: bool,
    cancel_rx: &mut tokio::sync::oneshot::Receiver<()>,
    progress_callback: impl Fn(f32),
) -> Result<(), String> {
    // Ensure output directory exists
    if let Some(parent) = output_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create fMP4 output dir: {}", e))?;
    }

    let mut cmd = tokio::process::Command::new(ffmpeg_path);
    cmd.arg("-y");
    let input_name = input_path.to_string_lossy();
    configure_http_input_retries(&mut cmd, input_path);
    if let Some(anchor) = anchor {
        let timestamp = if encode_video {
            // Accurate input seek decodes from the prior keyframe and discards
            // frames before the requested elapsed position.
            anchor.window_start
        } else {
            cmd.args(["-seek_timestamp", "1"]);
            anchor.source_timestamp
        };
        cmd.arg("-ss").arg(format!("{timestamp:.6}"));
    }
    cmd.arg("-i")
        .arg(input_path)
        // Explicit mapping keeps playback deterministic when the source has
        // multiple audio tracks. Subtitles are handled separately as WebVTT.
        .arg("-map")
        .arg("0:V:0");

    if let Some(stream_index) = audio_stream_index {
        cmd.arg("-map").arg(format!("0:{stream_index}?"));
    } else {
        cmd.arg("-map").arg("0:a:0?");
    }

    cmd.args(["-sn", "-dn"]);
    if encode_video {
        cmd.args([
            "-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency",
            "-pix_fmt", "yuv420p", "-vf",
            "scale=w='min(1280,iw)':h='min(720,ih)':force_original_aspect_ratio=decrease:force_divisible_by=2",
            "-force_key_frames", "expr:gte(t,n_forced*2)",
        ]);
    } else {
        cmd.args(["-c:v", "copy"]);
    }
    cmd.arg("-c:a")
        .arg("aac")
        .arg("-b:a")
        .arg("192k")
        .arg("-ac")
        .arg("2")
        .arg("-movflags")
        // Leave the growing response append-only. An MP4 global index can
        // insert bytes before fragments that HTTP readers have already read.
        .arg("frag_keyframe+empty_moov+default_base_moof")
        .arg("-frag_duration")
        .arg("2000000")
        .arg("-flush_packets")
        .arg("1")
        .arg("-f")
        .arg("mp4")
        .arg(output_path)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .stdin(Stdio::null())
        .kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn FFmpeg for fMP4 remux: {}", e))?;

    let stderr = child
        .stderr
        .take()
        .ok_or("No stderr pipe for FFmpeg fMP4 remux")?;

    // Read stderr lines for progress (best-effort) and error collection
    let stderr_reader = tokio::io::BufReader::new(stderr);
    let mut lines = tokio::io::AsyncBufReadExt::lines(stderr_reader);
    let input_size = std::fs::metadata(input_path).map(|m| m.len()).unwrap_or(0);
    let mut stderr_tail = std::collections::VecDeque::new();

    let parse_result: Result<(), String> = loop {
        tokio::select! {
            _ = &mut *cancel_rx => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                // Windows can retain FFmpeg's output handle during delayed
                // handle teardown or antivirus scanning even after child.wait.
                // Allow bounded sharing-violation retries, but never claim
                // cancellation succeeded while an incomplete file remains.
                let mut cleanup_error = None;
                for attempt in 0..300 {
                    match std::fs::remove_file(output_path) {
                        Ok(()) => { cleanup_error = None; break; }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            cleanup_error = None;
                            break;
                        }
                        Err(e) if cfg!(windows) && attempt < 299
                            && (e.kind() == std::io::ErrorKind::PermissionDenied
                                || matches!(e.raw_os_error(), Some(32 | 33))) =>
                        {
                            cleanup_error = Some(e.to_string());
                            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        }
                        Err(e) => { cleanup_error = Some(e.to_string()); break; }
                    }
                }
                if let Some(error) = cleanup_error {
                    break Err(format!("Cancelled; could not remove incomplete output: {error}"));
                }
                break Err("Cancelled".to_string());
            }
            line_result = lines.next_line() => {
                match line_result {
                    Ok(Some(line)) => {
                        let mut safe_line = line.replace(input_name.as_ref(), "[video source]");
                        if let Some(token) = input_name.split("token=").nth(1).and_then(|value| value.split('&').next()) {
                            if !token.is_empty() { safe_line = safe_line.replace(token, "[redacted]"); }
                        }
                        stderr_tail.push_back(safe_line.chars().take(1024).collect::<String>());
                        if stderr_tail.len() > 8 { stderr_tail.pop_front(); }
                        // Parse time= for progress
                        if let Some(time_str) = line.split("time=").nth(1) {
                            let time_str = time_str.split_whitespace().next().unwrap_or("0");
                            if let Ok(secs) = parse_ffmpeg_time(time_str) {
                                // With -c copy, duration is the total input duration.
                                // Report progress based on time position.
                                if input_size > 0 && secs > 0.0 {
                                    // Coarse progress from stderr time markers
                                    progress_callback(0.5); // FFmpeg spends ~50% time reading input
                                }
                            }
                        }
                    }
                    Ok(None) => break Ok(()),
                    Err(e) => {
                        log::warn!("fMP4 remux: stderr read error: {}", e);
                        break Ok(());
                    }
                }
            }
        }
    };

    // Check cancellation
    parse_result?;

    let status = child
        .wait()
        .await
        .map_err(|e| format!("FFmpeg fMP4 wait error: {}", e))?;

    if !status.success() {
        let _ = std::fs::remove_file(output_path);
        return Err(format!(
            "FFmpeg fMP4 remux exited with code {:?}:\n{}",
            status.code(),
            stderr_tail.into_iter().collect::<Vec<_>>().join("\n")
        ));
    }

    // Verify output
    if !output_path.exists() {
        return Err("FFmpeg fMP4 remux completed but no output file was produced".to_string());
    }

    let output_size = std::fs::metadata(output_path).map(|m| m.len()).unwrap_or(0);
    if output_size == 0 {
        let _ = std::fs::remove_file(output_path);
        return Err("FFmpeg fMP4 remux produced an empty output file".to_string());
    }

    log::info!(
        "fMP4 remux: output {:?} ({} bytes)",
        output_path,
        output_size
    );

    Ok(())
}

/// Parse an FFmpeg time string like "00:05:30.12" into seconds.
fn parse_ffmpeg_time(time: &str) -> Result<f64, ()> {
    let parts: Vec<&str> = time.split(':').collect();
    if parts.len() == 3 {
        let h: f64 = parts[0].parse().map_err(|_| ())?;
        let m: f64 = parts[1].parse().map_err(|_| ())?;
        let s: f64 = parts[2].parse().map_err(|_| ())?;
        Ok(h * 3600.0 + m * 60.0 + s)
    } else {
        Err(())
    }
}

/// Publish a growing fMP4 only after moov and one complete moof/mdat pair.
/// Metadata alone is nonempty but cannot produce a decoded video frame.
fn has_playable_fragment(path: &Path) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(metadata) = file.metadata() else {
        return false;
    };
    let total = metadata.len();
    let mut offset = 0u64;
    let mut moov = false;
    let mut moof = false;
    while offset.saturating_add(8) <= total {
        if file.seek(SeekFrom::Start(offset)).is_err() {
            return false;
        }
        let mut header = [0u8; 8];
        if file.read_exact(&mut header).is_err() {
            return false;
        }
        let short_size = u32::from_be_bytes(header[..4].try_into().unwrap());
        let (size, header_size) = match short_size {
            0 => return false, // Size extends to EOF: not final while growing.
            1 => {
                let mut extended = [0u8; 8];
                if file.read_exact(&mut extended).is_err() {
                    return false;
                }
                (u64::from_be_bytes(extended), 16u64)
            }
            size => (u64::from(size), 8),
        };
        let Some(end) = offset.checked_add(size) else {
            return false;
        };
        if size < header_size || end > total {
            return false;
        }
        match &header[4..8] {
            b"moov" => moov = true,
            b"moof" => moof = true,
            b"mdat" if moov && moof && size > header_size => return true,
            _ => {}
        }
        offset = end;
    }
    false
}

fn growing_mp4(
    partial: std::path::PathBuf,
    finished: std::path::PathBuf,
    idle_timeout: std::time::Duration,
) -> impl futures::Stream<Item = Result<web::Bytes, actix_web::Error>> {
    growing_mp4_with_eof(partial, finished, idle_timeout, |_| {})
}

fn growing_mp4_with_eof(
    partial: std::path::PathBuf,
    finished: std::path::PathBuf,
    idle_timeout: std::time::Duration,
    mut at_eof: impl FnMut(bool),
) -> impl futures::Stream<Item = Result<web::Bytes, actix_web::Error>> {
    async_stream::stream! {
        use tokio::io::AsyncReadExt;
        let mut file = match tokio::fs::File::open(&partial).await {
            Ok(file) => file,
            Err(_) => match tokio::fs::File::open(&finished).await {
                Ok(file) => file,
                Err(error) => { yield Err(actix_web::error::ErrorBadGateway(error)); return; }
            }
        };
        let mut last_data = tokio::time::Instant::now();
        let mut completed = false;
        let mut buffer = vec![0u8; 65_536];
        loop {
            match file.read(&mut buffer).await {
                Ok(0) => {
                    at_eof(false);
                    if completed { return; }
                    if tokio::fs::try_exists(&finished).await.unwrap_or(false) {
                        // Completion can occur after the preceding read saw
                        // EOF. Drain the now-final descriptor before stopping.
                        completed = true;
                        continue;
                    }
                    at_eof(true);
                    if !tokio::fs::try_exists(&partial).await.unwrap_or(false) {
                        // Rename may occur between the two existence checks.
                        if tokio::fs::try_exists(&finished).await.unwrap_or(false) {
                            completed = true;
                            continue;
                        }
                        yield Err(actix_web::error::ErrorBadGateway("Video remux failed"));
                        return;
                    }
                    if last_data.elapsed() >= idle_timeout {
                        yield Err(actix_web::error::ErrorGatewayTimeout("Video stream stopped receiving data"));
                        return;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
                Ok(length) => {
                    last_data = tokio::time::Instant::now();
                    yield Ok(web::Bytes::copy_from_slice(&buffer[..length]));
                }
                Err(error) => { yield Err(actix_web::error::ErrorBadGateway(error)); return; }
            }
        }
    }
}

// ── Tauri Commands ───────────────────────────────────────────────────

/// Prepare a fragmented MP4 stream for a progressive MP4 file.
///
/// Returns immediately with `status: "ready"` if the fMP4 is cached, or
/// `status: "processing"` after spawning the remux in the background.
/// The frontend polls until a complete media fragment can be played.
fn protected_fmp4_windows(
    active: &HashMap<String, ActiveSource>,
    jobs: &HashMap<String, Option<String>>,
) -> HashSet<String> {
    // A terminal failed/cancelled job no longer owns its temporary file.
    // Protect running jobs and actual playback references only; otherwise
    // old error records permanently prevent orphan-partial cleanup.
    let mut protected: HashSet<String> = jobs
        .iter()
        .filter_map(|(key, status)| status.is_none().then_some(key.clone()))
        .collect();
    protected.extend(active.values().filter_map(|entry| entry.key.clone()));
    protected
}

impl Fmp4RemuxState {
    fn begin_http_read(&self, key: &str) -> Result<HttpReadLease, String> {
        let mut readers = self
            .http_readers
            .lock()
            .map_err(|_| "fMP4 HTTP reader registry is unavailable".to_string())?;
        let count = readers.entry(key.to_owned()).or_default();
        *count = count
            .checked_add(1)
            .ok_or("Too many simultaneous readers for one fMP4 window")?;
        Ok(HttpReadLease {
            key: key.to_owned(),
            readers: self.http_readers.clone(),
        })
    }

    pub(crate) async fn prune_idle_cache(&self, root: &Path) {
        // Hold both registry locks while selecting and deleting candidates so
        // no prepare/cancel can claim a window halfway through eviction.
        let active = self.active_sources.lock().await;
        let jobs = self.jobs.lock().await;
        let readers = match self.http_readers.lock() {
            Ok(readers) => readers,
            Err(_) => {
                log::warn!("Deferred fMP4 cache cleanup: HTTP reader registry is unavailable");
                return;
            }
        };
        let mut protected = protected_fmp4_windows(&active, &jobs);
        protected.extend(readers.keys().cloned());
        match prune_inactive_fmp4_cache(root, &protected, SystemTime::now()) {
            Ok(bytes) if bytes > 0 => log::info!("Pruned {bytes} bytes of inactive fMP4 cache"),
            Err(error) => log::warn!("Deferred safe fMP4 cache cleanup: {error}"),
            _ => {}
        }
    }

    async fn reserve_source(&self, source: &str) -> u64 {
        let mut active = self.active_sources.lock().await;
        let entry = active.entry(source.to_string()).or_default();
        entry.generation += 1;
        entry.generation
    }

    async fn install_job(
        &self,
        source: &str,
        generation: u64,
        file_key: &str,
        cancel: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> Result<(), String> {
        let mut active = self.active_sources.lock().await;
        let entry = active.get_mut(source).ok_or("Video source changed")?;
        if entry.generation != generation {
            return Err("Video source changed".to_string());
        }
        Self::replace_source_job(entry, file_key, cancel);
        Ok(())
    }

    fn replace_source_job(
        entry: &mut ActiveSource,
        file_key: &str,
        cancel: Option<tokio::sync::oneshot::Sender<()>>,
    ) {
        if let Some(previous) = entry.cancel.take() {
            let _ = previous.send(());
        }
        entry.key = Some(file_key.to_string());
        entry.cancel = cancel;
    }

    async fn claim_cached_window(
        &self,
        source: &str,
        generation: u64,
        root: &Path,
        stem: &str,
    ) -> Result<Option<String>, String> {
        // Reserve the cached directory while holding the same locks used by
        // cleanup; it cannot be pruned between lookup and playback claim.
        let mut active = self.active_sources.lock().await;
        let _jobs = self.jobs.lock().await;
        let entry = active.get_mut(source).ok_or("Video source changed")?;
        if entry.generation != generation {
            return Err("Video source changed".to_string());
        }
        let cached = cached_window_key(root, stem);
        if let Some(ref key) = cached {
            Self::replace_source_job(entry, key, None);
        }
        Ok(cached)
    }

    async fn cancel_key(&self, file_key: &str, session_id: Option<&str>) -> bool {
        let mut active = self.active_sources.lock().await;
        let matching: Vec<_> = active
            .iter()
            .filter(|(key, entry)| {
                entry.key.as_deref() == Some(file_key)
                    && session_id.is_none_or(|id| key.ends_with(&format!(":{id}")))
            })
            .map(|(key, _)| key.clone())
            .collect();
        // A legacy request with no player identity cannot safely choose
        // between two active sessions of the same movie.
        if session_id.is_none() && matching.len() > 1 {
            return false;
        }
        let Some(key) = matching.first() else {
            return false;
        };
        let Some(entry) = active.get_mut(key) else {
            return false;
        };
        if let Some(cancel) = entry.cancel.take() {
            let _ = cancel.send(());
        }
        entry.key = None;
        true
    }
}

fn cached_window_key(root: &Path, stem: &str) -> Option<String> {
    let prefix = format!("{stem}_job_");
    std::fs::read_dir(root)
        .ok()?
        .filter_map(Result::ok)
        .find_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            if name.starts_with(&prefix)
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                && std::fs::metadata(entry.path().join("output.mp4")).is_ok_and(|m| m.len() > 0)
            {
                Some(name)
            } else {
                None
            }
        })
}

#[tauri::command]
#[expect(
    clippy::too_many_arguments,
    reason = "Tauri exposes each stream request input and managed state as a separate IPC parameter"
)]
pub async fn cmd_prepare_fmp4_stream(
    message_id: i32,
    folder_id: Option<i64>,
    audio_stream_index: Option<i32>,
    start_time_secs: Option<f64>,
    session_id: String,
    stream_config: tauri::State<'_, StreamConfig>,
    manager: tauri::State<'_, Arc<TranscodeManager>>,
    remux_state: tauri::State<'_, Fmp4RemuxState>,
) -> Result<Fmp4StreamInfo, String> {
    if audio_stream_index.is_some_and(|index| index < 0) {
        return Err("Invalid audio stream index".to_string());
    }
    let requested = start_time_secs.unwrap_or(0.0);
    if !requested.is_finite() || requested < 0.0 || requested > u64::MAX as f64 / 1000.0 {
        return Err("Invalid video seek position".to_string());
    }
    let folder_id = folder_id.unwrap_or(0);
    let source_key = format!("{folder_id}_{message_id}");
    // Remux intents are per-player. Two windows playing the same movie must
    // not cancel each other's seek/probe state.
    let source_session_key = format!("{source_key}:{session_id}");
    if !manager.has_stream_session(&source_key, &session_id).await {
        return Err("Streaming session closed; refusing stale fMP4 remux".into());
    }
    // Reserve before awaiting the probe, so an older seek cannot replace a newer one.
    let generation = remux_state.reserve_source(&source_session_key).await;
    let input_url = format!(
        "http://localhost:{}/stream/{}/{}?token={}",
        stream_config.port,
        if folder_id == 0 {
            "me".to_string()
        } else {
            folder_id.to_string()
        },
        message_id,
        urlencoding::encode(&stream_config.token),
    );
    let (anchor, encode_video) =
        prepare_remux_window(Path::new("ffprobe"), &input_url, requested).await;
    if !manager.has_stream_session(&source_key, &session_id).await {
        return Err("Streaming player closed during remux preparation".into());
    }
    let window_start = anchor.map(|anchor| anchor.window_start).unwrap_or(0.0);
    let audio_key = audio_stream_index
        .map(|index| index.to_string())
        .unwrap_or_else(|| "default".to_string());
    let mode = if encode_video {
        "seek2_avc"
    } else {
        "seek1_aac"
    };
    let stem = format!(
        "{}_{}_a{}_s{}_{mode}",
        folder_id,
        message_id,
        audio_key,
        (window_start * 1000.0).round() as u64
    );
    let root = manager.cache_root.join(FMP4_DIR);
    remux_state.prune_idle_cache(&root).await;
    if let Some(file_key) = remux_state
        .claim_cached_window(&source_session_key, generation, &root, &stem)
        .await?
    {
        return Ok(Fmp4StreamInfo {
            url: format!("/fmp4/{file_key}/output.mp4"),
            output_file_key: file_key,
            status: "ready".to_string(),
            window_start_secs: window_start,
        });
    }
    let ffmpeg_path = manager
        .ffmpeg_path
        .lock()
        .await
        .clone()
        .ok_or("FFmpeg is not available. Install FFmpeg to enable fMP4 streaming.")?;
    // Separate partial files prevent cancellation cleanup from removing a replacement job.
    let file_key = format!("{stem}_job_{:016x}", rand::random::<u64>());
    let output_dir = root.join(&file_key);
    let output_path = output_dir.join("output.mp4");
    let partial_path = output_dir.join("output.mp4.part");
    let ready_path = output_dir.join("output.mp4.ready");
    if !manager.has_stream_session(&source_key, &session_id).await {
        return Err("Streaming player closed before remux started".into());
    }
    let (cancel_tx, mut cancel_rx) = tokio::sync::oneshot::channel();
    remux_state
        .install_job(&source_session_key, generation, &file_key, Some(cancel_tx))
        .await?;
    remux_state.jobs.lock().await.insert(file_key.clone(), None);
    let remux_state = remux_state.inner().clone();
    let job_key = file_key.clone();
    tokio::spawn(async move {
        let result: Result<(), String> = async {
            run_fmp4_remux_at(
                &ffmpeg_path,
                Path::new(&input_url),
                &partial_path,
                audio_stream_index,
                anchor,
                encode_video,
                &mut cancel_rx,
                |_| {},
            )
            .await?;
            if !has_playable_fragment(&partial_path) {
                return Err("Remux output contains no complete video fragment".to_string());
            }
            // Publish a normal seekable MP4 only after the growing fMP4 ends.
            // WebKit/GStreamer intermittently reads a completed fragmented
            // HTTP MP4 as a millisecond-long clip even after decoder reloads.
            // Repack locally with stream copy: no re-encode or remote fetch.
            // The original partial remains available to existing streamers.
            let mut finalize = tokio::process::Command::new(&ffmpeg_path)
                .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
                .arg(&partial_path)
                .args(["-map", "0", "-c", "copy", "-movflags", "+faststart", "-f", "mp4"])
                .arg(&ready_path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .map_err(|error| format!("Failed to start MP4 finalization: {error}"))?;
            let status = tokio::select! {
                result = finalize.wait() =>
                    result.map_err(|error| format!("Failed to wait for MP4 finalization: {error}"))?,
                _ = &mut cancel_rx => {
                    let _ = finalize.kill().await;
                    let _ = finalize.wait().await;
                    return Err("Cancelled".to_string());
                }
            };
            if !status.success() {
                return Err("Could not finalize the seekable MP4".to_string());
            }
            if !std::fs::metadata(&ready_path).is_ok_and(|metadata| metadata.len() > 0) {
                return Err("Finalized MP4 is missing or empty".to_string());
            }
            std::fs::rename(&ready_path, &output_path)
                .map_err(|error| format!("Failed to publish finalized MP4: {error}"))?;
            // The old fMP4 descriptor may still be serving a reader on Windows.
            // Never remove the final file on a failed best-effort old-partial
            // cleanup; cache pruning owns the remaining disposable file.
            let _ = std::fs::remove_file(&partial_path);
            Ok(())
        }
        .await;
        let mut jobs = remux_state.jobs.lock().await;
        match result {
            Ok(()) => {
                jobs.remove(&job_key);
            }
            Err(error) => {
                let _ = std::fs::remove_file(&ready_path);
                let _ = std::fs::remove_file(&partial_path);
                jobs.insert(job_key, Some(error));
            }
        }
    });
    Ok(Fmp4StreamInfo {
        url: format!("/fmp4/{file_key}/output.mp4"),
        output_file_key: file_key,
        status: "processing".to_string(),
        window_start_secs: window_start,
    })
}

/// Stop only the requested remux window; stale cleanup cannot cancel its replacement.
#[tauri::command]
pub async fn cmd_cancel_fmp4_stream(
    file_key: String,
    session_id: Option<String>,
    manager: tauri::State<'_, Arc<TranscodeManager>>,
    remux_state: tauri::State<'_, Fmp4RemuxState>,
) -> Result<bool, String> {
    let cancelled = remux_state
        .cancel_key(&file_key, session_id.as_deref())
        .await;
    // This is the ordinary playback-stop/seek-change event. Only old,
    // unreferenced, safely reusable cache candidates are eligible for pruning.
    remux_state
        .prune_idle_cache(&manager.cache_root.join(FMP4_DIR))
        .await;
    Ok(cancelled)
}

fn playable_output_status(output_dir: &Path, allow_partial: bool) -> Option<Fmp4StatusResult> {
    if std::fs::metadata(output_dir.join("output.mp4")).is_ok_and(|metadata| metadata.len() > 0) {
        return Some(Fmp4StatusResult {
            status: "ready".to_string(),
            error: None,
            complete: true,
        });
    }
    if allow_partial && has_playable_fragment(&output_dir.join("output.mp4.part")) {
        return Some(Fmp4StatusResult {
            status: "ready".to_string(),
            error: None,
            complete: false,
        });
    }
    None
}

/// Poll the status of an fMP4 remux job.
#[tauri::command]
pub async fn cmd_get_fmp4_status(
    file_key: String,
    manager: tauri::State<'_, Arc<TranscodeManager>>,
    remux_state: tauri::State<'_, Fmp4RemuxState>,
) -> Result<Fmp4StatusResult, String> {
    let output_dir = manager.cache_root.join(FMP4_DIR).join(&file_key);
    if let Some(status) = playable_output_status(&output_dir, false) {
        return Ok(status);
    }
    let jobs = remux_state.jobs.lock().await;
    match jobs.get(&file_key) {
        Some(None) => Ok(
            playable_output_status(&output_dir, true).unwrap_or(Fmp4StatusResult {
                status: "processing".to_string(),
                error: None,
                complete: false,
            }),
        ),
        Some(Some(error)) => Ok(Fmp4StatusResult {
            status: "error".to_string(),
            error: Some(error.clone()),
            complete: false,
        }),
        None => Ok(Fmp4StatusResult {
            status: "not_found".to_string(),
            error: None,
            complete: false,
        }),
    }
}

// ── Actix Serving Route ──────────────────────────────────────────────

#[derive(serde::Deserialize)]
struct Fmp4Query {
    token: Option<String>,
}

/// Revision aliases share one canonical remote window. Their purpose is to
/// make WebKit/GStreamer's native URI cache distinguish a growing partial
/// media response from a finished, independently ranged media response.
fn canonical_fmp4_file_key(requested_key: &str) -> &str {
    match requested_key.rsplit_once("__refresh_") {
        Some((base, revision))
            if !base.is_empty()
                && !revision.is_empty()
                && revision.len() <= 10
                && revision.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            base
        }
        _ => requested_key,
    }
}

#[cfg(test)]
mod revision_url_tests {
    use super::canonical_fmp4_file_key;

    #[test]
    fn native_media_path_revisions_keep_exact_canonical_window_identity() {
        assert_eq!(canonical_fmp4_file_key("folder_12"), "folder_12");
        assert_eq!(canonical_fmp4_file_key("folder_12__refresh_2"), "folder_12");
        assert_eq!(
            canonical_fmp4_file_key("folder_12__refresh_2345678901"),
            "folder_12"
        );
        for invalid in [
            "folder_12__refresh_",
            "folder_12__refresh_malicious",
            "folder_12__refresh_12345678901",
            "__refresh_1",
        ] {
            assert_eq!(canonical_fmp4_file_key(invalid), invalid);
        }
    }
}

/// GET /fmp4/{file_key}/output.mp4
///
/// Serves a pre-remuxed fragmented MP4 file. Token validation matches the
/// existing streaming server pattern.
#[actix_web::get("/fmp4/{file_key}/output.mp4")]
async fn serve_fmp4(
    _req: HttpRequest,
    path: web::Path<String>,
    query: web::Query<Fmp4Query>,
    manager: web::Data<std::sync::Arc<TranscodeManager>>,
    token_data: web::Data<StreamTokenData>,
    remux_state: web::Data<Fmp4RemuxState>,
) -> impl Responder {
    let requested_key = path.into_inner();
    // A new URL *path* (not just a changed query) is required when
    // switching WebKit/GStreamer from the growing response to the completed
    // ranged file. Map these bounded revision aliases back to the exact same
    // cache object, reader lease, authorization and containment checks.
    let file_key = canonical_fmp4_file_key(&requested_key).to_string();

    // Validate token
    match &query.token {
        Some(t) if t == &token_data.token => {}
        _ => return HttpResponse::Forbidden().body("Invalid or missing stream token"),
    }

    // Sanitize file_key to prevent path traversal
    if file_key
        .chars()
        .any(|c| !c.is_alphanumeric() && c != '_' && c != '-')
    {
        return HttpResponse::BadRequest().body("Invalid file key");
    }

    // Reserve this window before filesystem probes so age-based cleanup
    // cannot unlink it between path validation and an HTTP range/open.
    let reader_lease = match remux_state.begin_http_read(&file_key) {
        Ok(lease) => lease,
        Err(error) => {
            log::warn!("Could not protect an active fMP4 response: {error}");
            return HttpResponse::ServiceUnavailable().body("Media temporarily unavailable");
        }
    };

    // Build path and validate it stays within the cache root
    let fmp4_root = manager.cache_root.join(FMP4_DIR);
    let finished = fmp4_root.join(&file_key).join("output.mp4");
    let partial = fmp4_root.join(&file_key).join("output.mp4.part");
    let file_path = if finished.exists() {
        &finished
    } else {
        &partial
    };

    // Keep the existing canonical-path containment check for both files.
    let safe_path = match file_path
        .canonicalize()
        .or_else(|_| finished.canonicalize())
    {
        Ok(path) => path,
        Err(_) => return HttpResponse::NotFound().body("File not found"),
    };

    let safe_root = fmp4_root
        .canonicalize()
        .unwrap_or_else(|_| fmp4_root.clone());
    if !safe_path.starts_with(&safe_root) {
        log::error!(
            "fMP4 path traversal attempt: {:?} not under {:?}",
            safe_path,
            safe_root
        );
        return HttpResponse::Forbidden().body("Access denied");
    }

    if safe_path
        .file_name()
        .is_some_and(|name| name == "output.mp4.part")
    {
        if !has_playable_fragment(&safe_path) && !finished.exists() {
            return HttpResponse::ServiceUnavailable()
                .insert_header(("Retry-After", "1"))
                .body("Video fragment is not ready");
        }
        // The final length is unknown while FFmpeg writes. Send a growing,
        // chunked response, then use NamedFile ranges once atomically finished.
        return HttpResponse::Ok()
            .insert_header(("Content-Type", "video/mp4"))
            .insert_header(("Cache-Control", "no-store"))
            .insert_header(("Accept-Ranges", "none"))
            .streaming(growing_mp4(
                safe_path,
                finished,
                std::time::Duration::from_secs(120),
            ))
            .map_body(|_, body| HttpLeaseBody {
                inner: Box::pin(body),
                _lease: reader_lease,
            })
            .map_into_boxed_body();
    }

    // Use NamedFile for automatic Range/Content-Range support and
    // streaming from disk (no full-file memory load). actix-files 0.7 exposes
    // synchronous open(), so run the filesystem operation on Tokio's blocking
    // pool rather than blocking an Actix request worker.
    let open_path = safe_path.clone();
    match tokio::task::spawn_blocking(move || actix_files::NamedFile::open(open_path)).await {
        Ok(Ok(f)) => f
            .set_content_type("video/mp4".parse().unwrap())
            .into_response(&_req)
            .map_body(|_, body| HttpLeaseBody {
                inner: Box::pin(body),
                _lease: reader_lease,
            })
            .map_into_boxed_body(),
        Ok(Err(e)) => {
            log::error!("Failed to open fMP4 file {:?}: {}", safe_path, e);
            HttpResponse::InternalServerError().body("Failed to read file")
        }
        Err(e) => {
            log::error!(
                "fMP4 blocking file-open task failed for {:?}: {}",
                safe_path,
                e
            );
            HttpResponse::InternalServerError().body("Failed to read file")
        }
    }
}

#[cfg(test)]
mod fmp4_cache_lifecycle_tests {
    use super::*;
    use std::fs;

    #[test]
    fn transient_http_remux_retries_are_bounded_and_not_enabled_for_local_files() {
        let mut http = tokio::process::Command::new("ffmpeg");
        configure_http_input_retries(&mut http, Path::new("http://127.0.0.1:4411/stream/12/35"));
        let args: Vec<_> = http
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(args
            .windows(2)
            .any(|pair| pair == ["-reconnect_on_http_error", "5xx"]));
        assert!(args
            .windows(2)
            .any(|pair| pair == ["-reconnect_delay_max", "2"]));
        // Ubuntu's FFmpeg 6.1 does not support the newer max_retries
        // and delay_total_max options; do not break older packaged helpers.
        assert!(!args.iter().any(|arg| arg == "-reconnect_max_retries"));
        let mut local = tokio::process::Command::new("ffmpeg");
        configure_http_input_retries(&mut local, Path::new("/tmp/video.mp4"));
        assert_eq!(local.as_std().get_args().count(), 0);
    }

    fn cache_fixture() -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "terarelay-fmp4-prune-{:032x}",
            rand::random::<u128>()
        ));
        fs::create_dir(&root).unwrap();
        root
    }

    fn window(root: &Path, key: &str, name: &str, size: u64) -> std::path::PathBuf {
        let path = root.join(key);
        fs::create_dir(&path).unwrap();
        let file = fs::File::create(path.join(name)).unwrap();
        file.set_len(size).unwrap();
        path
    }

    #[test]
    fn terminal_errors_do_not_pin_abandoned_windows_but_active_players_do() {
        let mut jobs = HashMap::new();
        jobs.insert("working_job_111".to_string(), None);
        jobs.insert("failed_job_222".to_string(), Some("ffmpeg stopped".into()));
        let active = HashMap::from([(
            "source".to_string(),
            ActiveSource {
                generation: 1,
                key: Some("viewing_job_333".into()),
                cancel: None,
            },
        )]);
        let protected = protected_fmp4_windows(&active, &jobs);
        assert!(protected.contains("working_job_111"));
        assert!(protected.contains("viewing_job_333"));
        assert!(!protected.contains("failed_job_222"));
    }

    #[test]
    fn http_response_body_lease_survives_handler_and_prevents_cache_eviction() {
        let root = cache_fixture();
        let key = "http_job_abc";
        let path = window(&root, key, "output.mp4", 51);
        let remux = Fmp4RemuxState::new();
        let lease = remux.begin_http_read(key).unwrap();
        let response = HttpResponse::Ok()
            .body("media")
            .map_body(|_, body| HttpLeaseBody {
                inner: Box::pin(body),
                _lease: lease,
            })
            .map_into_boxed_body();
        let future = SystemTime::now() + Duration::from_secs(8 * 24 * 60 * 60);
        let protected: HashSet<String> =
            remux.http_readers.lock().unwrap().keys().cloned().collect();
        assert!(protected.contains(key));
        assert_eq!(
            prune_inactive_fmp4_cache(&root, &protected, future).unwrap(),
            0
        );
        assert!(path.exists());
        drop(response);
        assert!(remux.http_readers.lock().unwrap().is_empty());
        assert_eq!(
            prune_inactive_fmp4_cache(&root, &HashSet::new(), future).unwrap(),
            51
        );
        assert!(!path.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn cached_window_is_claimed_before_pruning_and_released_after_cancel() {
        let root = cache_fixture();
        let key = "preview_job_abc";
        let path = window(&root, key, "output.mp4", 42);
        let state = Fmp4RemuxState::new();
        let generation = state.reserve_source("source").await;
        assert_eq!(
            state
                .claim_cached_window("source", generation, &root, "preview")
                .await
                .unwrap(),
            Some(key.to_owned())
        );
        let future = SystemTime::now() + Duration::from_secs(8 * 24 * 60 * 60);
        let protected = {
            let active = state.active_sources.lock().await;
            let jobs = state.jobs.lock().await;
            protected_fmp4_windows(&active, &jobs)
        };
        assert!(protected.contains(key));
        assert_eq!(
            prune_inactive_fmp4_cache(&root, &protected, future).unwrap(),
            0,
            "active cached playback must not be evicted"
        );
        assert!(path.exists());
        assert!(state.cancel_key(key, None).await);
        let protected = {
            let active = state.active_sources.lock().await;
            let jobs = state.jobs.lock().await;
            protected_fmp4_windows(&active, &jobs)
        };
        assert_eq!(
            prune_inactive_fmp4_cache(&root, &protected, future).unwrap(),
            42
        );
        assert!(!path.exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn inactive_window_pruning_preserves_recent_active_and_unknown_files() {
        let root = cache_fixture();
        let completed = window(&root, "complete_job_abc", "output.mp4", 17);
        let active = window(&root, "active_job_123", "output.mp4", 23);
        let partial = window(&root, "partial_job_def", "output.mp4.part", 11);
        let unknown = window(&root, "unknown_job_ghi", "user-data.txt", 9);
        let now = SystemTime::now();
        let protected = HashSet::from(["active_job_123".to_string()]);

        assert_eq!(
            prune_inactive_fmp4_cache(&root, &protected, now).unwrap(),
            0,
            "recent reusable data and active media must remain"
        );
        let after_two_days = now + Duration::from_secs(2 * 24 * 60 * 60);
        assert_eq!(
            prune_inactive_fmp4_cache(&root, &protected, after_two_days).unwrap(),
            11
        );
        assert!(!partial.exists(), "crash-abandoned partial is recovered");
        assert!(completed.exists(), "recent completed remux is reusable");
        assert!(active.exists(), "active source is never evicted");
        assert!(unknown.join("user-data.txt").exists());

        let after_eight_days = now + Duration::from_secs(8 * 24 * 60 * 60);
        assert_eq!(
            prune_inactive_fmp4_cache(&root, &protected, after_eight_days).unwrap(),
            17
        );
        assert!(!completed.exists());
        assert!(active.exists());
        assert_eq!(fs::read(unknown.join("user-data.txt")).unwrap().len(), 9);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn cache_budget_evicts_only_old_unreferenced_completed_windows() {
        let root = cache_fixture();
        let first = window(&root, "large_job_123", "output.mp4", 140 * 1024 * 1024);
        let second = window(&root, "large_job_456", "output.mp4", 140 * 1024 * 1024);
        let now = SystemTime::now();
        assert_eq!(
            prune_inactive_fmp4_cache(&root, &HashSet::new(), now).unwrap(),
            0,
            "even large outputs must not be evicted while recent"
        );
        let later = now + Duration::from_secs(3 * 24 * 60 * 60);
        assert_eq!(
            prune_inactive_fmp4_cache(&root, &HashSet::new(), later).unwrap(),
            140 * 1024 * 1024
        );
        assert_ne!(first.exists(), second.exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn fmp4_cleanup_never_traverses_cache_symlinks() {
        use std::os::unix::fs::symlink;
        let root = cache_fixture();
        let external = cache_fixture();
        fs::write(external.join("untouched.bin"), b"private").unwrap();
        symlink(&external, root.join("external_job_111")).unwrap();
        let now = SystemTime::now() + Duration::from_secs(15 * 24 * 60 * 60);
        assert_eq!(
            prune_inactive_fmp4_cache(&root, &HashSet::new(), now).unwrap(),
            0
        );
        assert_eq!(
            fs::read(external.join("untouched.bin")).unwrap(),
            b"private"
        );
        let link_root = cache_fixture();
        symlink(&root, link_root.join("fmp4")).unwrap();
        assert!(prune_inactive_fmp4_cache(&link_root.join("fmp4"), &HashSet::new(), now).is_err());
        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&external).unwrap();
        fs::remove_dir_all(&link_root).unwrap();
    }
}

#[cfg(test)]
mod streaming_readiness_tests {
    use super::*;
    use futures::StreamExt;

    pub(super) struct Fixture(pub(super) std::path::PathBuf);
    impl Fixture {
        pub(super) fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "terarelay-fmp4-test-{:032x}",
                rand::random::<u128>()
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn atom(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut bytes = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
        bytes.extend_from_slice(kind);
        bytes.extend_from_slice(payload);
        bytes
    }

    #[test]
    fn header_only_or_partial_fragment_is_not_ready() {
        let fixture = Fixture::new();
        let path = fixture.0.join("output.mp4.part");
        let mut bytes = atom(b"ftyp", b"isom");
        bytes.extend(atom(b"moov", b"init"));
        std::fs::write(&path, &bytes).unwrap();
        assert!(
            !has_playable_fragment(&path),
            "Header-only output is not a playable video"
        );
        bytes.extend(atom(b"moof", b"fragment"));
        let mut data = atom(b"mdat", b"video");
        bytes.extend_from_slice(&data[..data.len() - 1]);
        std::fs::write(&path, &bytes).unwrap();
        assert!(
            !has_playable_fragment(&path),
            "Partial media data must not be published"
        );
        bytes.push(data.pop().unwrap());
        std::fs::write(&path, bytes).unwrap();
        assert!(has_playable_fragment(&path));
    }

    #[tokio::test]
    async fn growing_stream_waits_for_more_bytes_and_finishes_after_atomic_rename() {
        let fixture = Fixture::new();
        let partial = fixture.0.join("output.mp4.part");
        let finished = fixture.0.join("output.mp4");
        std::fs::write(&partial, b"first").unwrap();
        let stream = growing_mp4(
            partial.clone(),
            finished.clone(),
            std::time::Duration::from_secs(2),
        );
        futures::pin_mut!(stream);
        assert_eq!(stream.next().await.unwrap().unwrap().as_ref(), b"first");
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(30), stream.next())
                .await
                .is_err()
        );
        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&partial)
            .unwrap()
            .write_all(b"second")
            .unwrap();
        std::fs::rename(&partial, &finished).unwrap();
        assert_eq!(stream.next().await.unwrap().unwrap().as_ref(), b"second");
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn final_bytes_written_between_eof_and_completion_check_are_drained() {
        let fixture = Fixture::new();
        let partial = fixture.0.join("output.mp4.part");
        let finished = fixture.0.join("output.mp4");
        std::fs::write(&partial, b"first").unwrap();
        let mut completed = false;
        let stream = growing_mp4_with_eof(
            partial.clone(),
            finished.clone(),
            std::time::Duration::from_secs(2),
            move |before_partial| {
                if completed || before_partial {
                    return;
                }
                completed = true;
                use std::io::Write;
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(&partial)
                    .unwrap()
                    .write_all(b"tail")
                    .unwrap();
                std::fs::rename(&partial, &finished).unwrap();
            },
        );
        futures::pin_mut!(stream);
        let mut received = Vec::new();
        while let Some(chunk) = stream.next().await {
            received.extend_from_slice(&chunk.unwrap());
        }
        assert_eq!(
            received, b"firsttail",
            "Atomic completion lost the bytes written after the previous EOF"
        );
    }

    #[tokio::test]
    async fn rename_between_existence_checks_is_completion_not_failure() {
        let fixture = Fixture::new();
        let partial = fixture.0.join("output.mp4.part");
        let finished = fixture.0.join("output.mp4");
        std::fs::write(&partial, b"first").unwrap();
        let mut completed = false;
        let stream = growing_mp4_with_eof(
            partial.clone(),
            finished.clone(),
            std::time::Duration::from_secs(2),
            move |before_partial| {
                if completed || !before_partial {
                    return;
                }
                completed = true;
                use std::io::Write;
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(&partial)
                    .unwrap()
                    .write_all(b"tail")
                    .unwrap();
                std::fs::rename(&partial, &finished).unwrap();
            },
        );
        futures::pin_mut!(stream);
        let mut received = Vec::new();
        while let Some(chunk) = stream.next().await {
            received.extend_from_slice(&chunk.unwrap());
        }
        assert_eq!(received, b"firsttail");
    }

    #[test]
    fn early_playback_and_finished_seekable_output_have_distinct_status() {
        let fixture = Fixture::new();
        let partial = fixture.0.join("output.mp4.part");
        let mut bytes = atom(b"ftyp", b"isom");
        bytes.extend(atom(b"moov", b"init"));
        std::fs::write(&partial, &bytes).unwrap();
        assert!(playable_output_status(&fixture.0, true).is_none());
        bytes.extend(atom(b"moof", b"fragment"));
        bytes.extend(atom(b"mdat", b"video"));
        std::fs::write(&partial, bytes).unwrap();
        assert!(!playable_output_status(&fixture.0, true).unwrap().complete);
        assert!(
            playable_output_status(&fixture.0, false).is_none(),
            "An orphan partial is not an active stream"
        );
        std::fs::rename(partial, fixture.0.join("output.mp4")).unwrap();
        let finished = playable_output_status(&fixture.0, false).unwrap();
        assert!(finished.complete);
        assert_eq!(finished.status, "ready");
    }

    #[tokio::test]
    async fn failed_remux_does_not_leave_a_successful_truncated_stream() {
        let fixture = Fixture::new();
        let partial = fixture.0.join("output.mp4.part");
        std::fs::write(&partial, b"first").unwrap();
        let stream = growing_mp4(
            partial.clone(),
            fixture.0.join("output.mp4"),
            std::time::Duration::from_secs(2),
        );
        futures::pin_mut!(stream);
        assert!(stream.next().await.unwrap().is_ok());
        std::fs::remove_file(partial).unwrap();
        assert!(stream.next().await.unwrap().is_err());
    }
}

/// Register fMP4 routes on the Actix service config.
pub fn configure_fmp4_routes(cfg: &mut web::ServiceConfig) {
    cfg.service(serve_fmp4);
}

#[cfg(test)]
mod audio_compatibility_tests {
    use super::*;

    #[tokio::test]
    async fn failed_http_remux_reports_the_decoder_error_without_the_source_token() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let root = std::env::temp_dir().join(format!(
            "terarelay-invalid-http-{:032x}",
            rand::random::<u128>()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let output = root.join("output.mp4.part");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/bad?token=qa-private-test",
            listener.local_addr().unwrap()
        );
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let _ = socket.read(&mut request).await;
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 16\r\nConnection: close\r\n\r\nnot a video file").await.unwrap();
        });
        let (_cancel, mut cancel_rx) = tokio::sync::oneshot::channel();
        // A CI FFmpeg startup failure must not leave the synthetic HTTP
        // listener waiting forever and hide the original decoder failure.
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(40),
            run_fmp4_remux(
                Path::new("ffmpeg"),
                Path::new(&url),
                &output,
                None,
                &mut cancel_rx,
                |_| {},
            ),
        )
        .await
        .expect("Invalid-input FFmpeg probe timed out")
        .unwrap_err();
        // The spawned server may never receive a request when FFmpeg exits
        // before opening the input. Bound the join rather than hanging CI.
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .expect("FFmpeg never connected to the isolated HTTP fixture")
            .expect("Isolated HTTP fixture task panicked");
        std::fs::remove_dir_all(root).unwrap();
        assert!(
            error.contains("Invalid data"),
            "Decoder failure was reduced to an opaque exit code: {error}"
        );
        assert!(
            !error.contains("qa-private-test"),
            "Stream token leaked into the playback error"
        );
    }

    #[tokio::test]
    async fn stalled_http_input_fails_instead_of_waiting_indefinitely() {
        let root = std::env::temp_dir().join(format!(
            "terarelay-stalled-http-{:032x}",
            rand::random::<u128>()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let output = root.join("output.mp4.part");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/stalled", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
            drop(socket);
        });
        let (_cancel, mut cancel_rx) = tokio::sync::oneshot::channel();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(24),
            run_fmp4_remux(
                Path::new("ffmpeg"),
                Path::new(&url),
                &output,
                None,
                &mut cancel_rx,
                |_| {},
            ),
        )
        .await;
        server.abort();
        std::fs::remove_dir_all(root).unwrap();
        assert!(
            result.is_ok(),
            "HTTP video input remained stalled with no timeout"
        );
        assert!(result.unwrap().is_err());
    }

    #[tokio::test]
    async fn legacy_avi_video_becomes_browser_compatible_h264() {
        let ffmpeg = Path::new("ffmpeg");
        if tokio::process::Command::new(ffmpeg)
            .arg("-version")
            .output()
            .await
            .is_err()
        {
            return;
        }
        let root =
            std::env::temp_dir().join(format!("terarelay-avi-{:032x}", rand::random::<u128>()));
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("legacy.avi");
        let output = root.join("playback.mp4");
        let generated = tokio::process::Command::new(ffmpeg)
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=24",
                "-t",
                "2",
                "-c:v",
                "mpeg4",
            ])
            .arg(&source)
            .output()
            .await
            .unwrap();
        assert!(
            generated.status.success(),
            "{}",
            String::from_utf8_lossy(&generated.stderr)
        );

        let (_cancel, mut cancel_rx) = tokio::sync::oneshot::channel();
        run_fmp4_remux(ffmpeg, &source, &output, None, &mut cancel_rx, |_| {})
            .await
            .unwrap();
        let probe = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=codec_name,pix_fmt",
                "-of",
                "csv=p=0",
            ])
            .arg(&output)
            .output()
            .await
            .unwrap();
        std::fs::remove_dir_all(root).unwrap();
        assert!(probe.status.success());
        assert_eq!(
            String::from_utf8_lossy(&probe.stdout).trim(),
            "h264,yuv420p"
        );
    }

    #[tokio::test]
    async fn eac3_surround_audio_becomes_aac_without_changing_the_video_codec() {
        let ffmpeg = Path::new("ffmpeg");
        if tokio::process::Command::new(ffmpeg)
            .arg("-version")
            .output()
            .await
            .is_err()
        {
            eprintln!("SKIP audio compatibility fixture: FFmpeg unavailable");
            return;
        }
        let root =
            std::env::temp_dir().join(format!("terarelay-eac3-{:032x}", rand::random::<u128>()));
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("surround.mkv");
        let output = root.join("playback.mp4");
        let generated = tokio::process::Command::new(ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=24",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=channel_layout=5.1:sample_rate=48000",
                "-t",
                "2",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-g",
                "24",
                "-c:a",
                "eac3",
            ])
            .arg(&source)
            .output()
            .await
            .unwrap();
        assert!(
            generated.status.success(),
            "{}",
            String::from_utf8_lossy(&generated.stderr)
        );
        let (_cancel, mut cancel_rx) = tokio::sync::oneshot::channel();
        run_fmp4_remux(ffmpeg, &source, &output, None, &mut cancel_rx, |_| {})
            .await
            .unwrap();
        let probe = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type,codec_name,channels",
                "-of",
                "json",
            ])
            .arg(&output)
            .output()
            .await
            .unwrap();
        let info: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
        let streams = info["streams"].as_array().unwrap();
        let video = streams.iter().find(|s| s["codec_type"] == "video").unwrap();
        let audio = streams.iter().find(|s| s["codec_type"] == "audio").unwrap();
        let video_codec = video["codec_name"].as_str().unwrap().to_string();
        let audio_codec = audio["codec_name"].as_str().unwrap().to_string();
        let audio_channels = audio["channels"].as_u64().unwrap();
        let mut packet_hashes = Vec::new();
        for path in [&source, &output] {
            let probe = tokio::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-select_streams",
                    "v:0",
                    "-show_packets",
                    "-show_data_hash",
                    "sha256",
                    "-show_entries",
                    "packet=data_hash",
                    "-of",
                    "json",
                ])
                .arg(path)
                .output()
                .await
                .unwrap();
            let info: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
            packet_hashes.push(info["packets"].clone());
        }
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(
            packet_hashes[0], packet_hashes[1],
            "Video packets were re-encoded"
        );
        assert_eq!(
            audio_channels, 2,
            "Fallback did not produce browser-compatible stereo"
        );
        assert_eq!(video_codec, "h264", "Remux changed the video codec");
        assert_eq!(
            audio_codec, "aac",
            "EAC3 was copied into the browser fallback instead of compatible AAC"
        );
    }
}

#[cfg(test)]
mod seek_playback_tests {
    use super::*;
    use crate::server::parse_range_header;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    mod logical {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/logical_stream.rs"
        ));
    }

    #[tokio::test]
    async fn superseded_probe_and_stale_cancellation_cannot_replace_the_latest_window() {
        let state = Fmp4RemuxState::new();
        let first = state.reserve_source("movie").await;
        let latest = state.reserve_source("movie").await;
        let (old_tx, mut old_rx) = tokio::sync::oneshot::channel();
        assert!(state
            .install_job("movie", first, "old", Some(old_tx))
            .await
            .is_err());
        assert!(old_rx.try_recv().is_err());
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        state
            .install_job("movie", latest, "latest", Some(tx))
            .await
            .unwrap();
        assert!(!state.cancel_key("old", None).await);
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        assert!(state.cancel_key("latest", None).await);
        rx.await.unwrap();
    }

    #[derive(Clone)]
    struct MultipartFixture {
        paths: Vec<std::path::PathBuf>,
        sizes: Vec<u64>,
        sent: Arc<AtomicU64>,
        part_two_media: Arc<AtomicBool>,
    }
    async fn fixture_response(req: HttpRequest, data: web::Data<MultipartFixture>) -> HttpResponse {
        let data = data.get_ref().clone();
        logical::range_response(
            &data.sizes.clone(),
            "video/x-matroska",
            &req,
            None,
            move |ranges| {
                async_stream::stream! {
                    use tokio::io::{AsyncReadExt, AsyncSeekExt};
                    for range in ranges {
                        if range.index == 1 && range.start + 65536 < data.sizes[1] {
                            data.part_two_media.store(true, Ordering::Relaxed);
                        }
                        let mut file = tokio::fs::File::open(&data.paths[range.index]).await.unwrap();
                        file.seek(std::io::SeekFrom::Start(range.start)).await.unwrap();
                        let mut remaining = range.length;
                        let mut buffer = vec![0u8; 65536];
                        while remaining > 0 {
                            let length = remaining.min(buffer.len() as u64) as usize;
                            let read = file.read(&mut buffer[..length]).await.unwrap();
                            if read == 0 { break; }
                            remaining -= read as u64;
                            data.sent.fetch_add(read as u64, Ordering::Relaxed);
                            yield Ok(web::Bytes::copy_from_slice(&buffer[..read]));
                            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                        }
                    }
                }
            },
        )
    }
    async fn probe(path: &Path, options: &[&str]) -> serde_json::Value {
        let output = tokio::process::Command::new("ffprobe")
            .args(["-v", "error"])
            .args(options)
            .args(["-of", "json"])
            .arg(path)
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }
    fn complete_prefix(bytes: &[u8]) -> &[u8] {
        let mut end = 0;
        while end + 8 <= bytes.len() {
            let short = u32::from_be_bytes(bytes[end..end + 4].try_into().unwrap());
            let size = if short == 1 {
                if end + 16 > bytes.len() {
                    break;
                }
                u64::from_be_bytes(bytes[end + 8..end + 16].try_into().unwrap()) as usize
            } else {
                short as usize
            };
            if size < 8 || end + size > bytes.len() {
                break;
            }
            end += size;
        }
        &bytes[..end]
    }

    #[actix_web::test]
    async fn multipart_seek_produces_playable_selected_audio_before_full_remux_and_cancels() {
        let fixture = streaming_readiness_tests::Fixture::new();
        let generated = fixture.0.join("source.mkv");
        let supplied = std::env::var_os("TERA_QA_MULTIPART_SOURCE").map(std::path::PathBuf::from);
        let source = supplied.as_deref().unwrap_or(&generated);
        let large = supplied.is_some();
        if !large {
            let output = tokio::process::Command::new("ffmpeg")
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=160x90:rate=2",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:sample_rate=16000",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=880:sample_rate=16000",
                    // Keep startup metadata reads small relative to the movie;
                    // a two-minute 1.8 MB fixture is smaller than the probe budget.
                    "-t",
                    "600",
                    "-map",
                    "0:v:0",
                    "-map",
                    "1:a:0",
                    "-map",
                    "2:a:0",
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-g",
                    "16",
                    "-c:a",
                    "aac",
                    "-b:a",
                    "32k",
                    "-metadata:s:a:1",
                    "language=tel",
                ])
                .arg(source)
                .output()
                .await
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let bytes = std::fs::read(source).unwrap();
        let cut = bytes.len() / 2;
        let first = fixture.0.join("movie.tgdpart001-002");
        let second = fixture.0.join("movie.tgdpart002-002");
        std::fs::write(&first, &bytes[..cut]).unwrap();
        std::fs::write(&second, &bytes[cut..]).unwrap();
        let sent = Arc::new(AtomicU64::new(0));
        let part_two = Arc::new(AtomicBool::new(false));
        let data = MultipartFixture {
            paths: vec![first, second],
            sizes: vec![cut as u64, (bytes.len() - cut) as u64],
            sent: sent.clone(),
            part_two_media: part_two.clone(),
        };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let source_url = format!("http://{}/source?token=qa", listener.local_addr().unwrap());
        let server = actix_web::HttpServer::new(move || {
            actix_web::App::new()
                .app_data(web::Data::new(data.clone()))
                .route("/source", web::get().to(fixture_response))
        })
        .workers(1)
        .disable_signals()
        .listen(listener)
        .unwrap()
        .run();
        let handle = server.handle();
        let server_task = tokio::spawn(server);
        let response = reqwest::Client::new()
            .get(&source_url)
            .header("Range", format!("bytes={}-{}", cut - 16, cut + 15))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            response.bytes().await.unwrap().as_ref(),
            &bytes[cut - 16..cut + 16]
        );
        part_two.store(false, Ordering::Relaxed);
        let requested = if large { 5403.25 } else { 400.25 };
        let anchor = probe_seek_anchor(Path::new("ffprobe"), &source_url, requested)
            .await
            .unwrap();
        // FFmpeg builds differ in whether AAC priming shifts the container
        // start below zero. Read that offset from the local fixture rather
        // than assuming every encoder/muxer reports exactly -0.064 seconds.
        let source_info = probe(source, &["-show_entries", "format=start_time"]).await;
        let source_start = seek::finite_number(&source_info["format"]["start_time"])
            .expect("Fixture must have a finite source start timestamp");
        let expected_timestamp = if large { 5400.0 } else { 400.0 };
        // Native FFmpeg builds may report a keyframe a few video ticks past
        // the nominal GOP boundary (for example 400.064 instead of 400.0).
        // Verify the correct seek window without requiring identical PTS
        // rounding from every platform's muxer.
        assert!(
            (anchor.source_timestamp - expected_timestamp).abs() < 0.5
                && anchor.source_timestamp <= requested,
            "{anchor:?}"
        );
        let expected_window_start = (anchor.source_timestamp - source_start).max(0.0);
        assert!(
            (anchor.window_start - expected_window_start).abs() < 0.001,
            "{anchor:?}"
        );
        eprintln!(
            "QA multipart source bytes={}, probe bytes={}",
            bytes.len(),
            sent.load(Ordering::Relaxed)
        );
        let partial = fixture.0.join("output.mp4.part");
        let snapshot = fixture.0.join("playable.mp4");
        let (cancel_tx, mut cancel_rx) = tokio::sync::oneshot::channel();
        let output = partial.clone();
        let url = source_url.clone();
        let remux = tokio::spawn(async move {
            run_fmp4_remux_at(
                Path::new("ffmpeg"),
                Path::new(&url),
                &output,
                Some(2),
                Some(anchor),
                false,
                &mut cancel_rx,
                |_| {},
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            while !has_playable_fragment(&partial) {
                assert!(
                    !remux.is_finished(),
                    "Remux ended before publishing a fragment"
                );
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(
            !remux.is_finished(),
            "Playback still waits for the entire remux"
        );
        let available = std::fs::read(&partial).unwrap();
        std::fs::write(&snapshot, complete_prefix(&available)).unwrap();
        assert!(
            part_two.load(Ordering::Relaxed),
            "Seek never reached the second physical file"
        );
        let transferred = sent.load(Ordering::Relaxed);
        assert!(
            transferred < bytes.len() as u64 / 2,
            "Seek downloaded the movie prefix: {transferred}"
        );
        cancel_tx.send(()).unwrap();
        assert_eq!(remux.await.unwrap().unwrap_err(), "Cancelled");
        assert!(
            !partial.exists(),
            "Cancelled remux left an incomplete output"
        );
        let info = probe(
            &snapshot,
            &[
                "-show_entries",
                "stream=codec_name,codec_type,channels:stream_tags=language",
            ],
        )
        .await;
        let streams = info["streams"].as_array().unwrap();
        assert_eq!(
            streams.iter().find(|s| s["codec_type"] == "video").unwrap()["codec_name"],
            "h264"
        );
        let audio = streams.iter().find(|s| s["codec_type"] == "audio").unwrap();
        assert_eq!(audio["codec_name"], "aac");
        assert_eq!(audio["channels"], 2);
        assert_eq!(audio["tags"]["language"], "tel");
        let source_packets = probe(
            source,
            &[
                "-read_intervals",
                &format!("{}%+#1", requested + source_start),
                "-select_streams",
                "v:0",
                "-show_packets",
                "-show_data_hash",
                "sha256",
                "-show_entries",
                "packet=data_hash",
            ],
        )
        .await;
        let output_packets = probe(
            &snapshot,
            &[
                "-read_intervals",
                "%+#1",
                "-select_streams",
                "v:0",
                "-show_packets",
                "-show_data_hash",
                "sha256",
                "-show_entries",
                "packet=data_hash",
            ],
        )
        .await;
        assert_eq!(
            source_packets["packets"][0]["data_hash"],
            output_packets["packets"][0]["data_hash"]
        );
        println!("PASS multipart movie seek at {requested}s; first fragment after {transferred} / {} bytes", bytes.len());
        handle.stop(true).await;
        server_task.await.unwrap().unwrap();
    }
}
