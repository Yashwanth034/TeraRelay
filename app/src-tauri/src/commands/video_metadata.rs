use crate::commands::streaming::StreamConfig;
use crate::commands::utils::resolve_peer;
use crate::mp4_utils;
use crate::transcode::TranscodeManager;
use crate::TelegramState;
use grammers_client::types::Media;
use std::sync::Arc;
use tauri::State;

#[derive(serde::Serialize)]
pub struct VideoMetadata {
    pub duration_secs: Option<f64>,
    pub video_codec: Option<String>,
    pub has_audio: bool,
    pub track_count: usize,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

#[derive(Debug, Clone, serde::Serialize, PartialEq)]
pub struct MediaTrackInfo {
    pub index: i32,
    pub kind: String,
    pub codec: String,
    pub language: Option<String>,
    pub title: Option<String>,
    pub channels: Option<u32>,
    pub channel_layout: Option<String>,
}

#[derive(serde::Serialize)]
pub struct MediaTrackProbe {
    pub audio_tracks: Vec<MediaTrackInfo>,
    pub subtitle_tracks: Vec<MediaTrackInfo>,
    pub duration_secs: Option<f64>,
    pub start_time_secs: Option<f64>,
}

#[derive(Debug, Clone, serde::Serialize, PartialEq)]
pub struct RichMediaMetadata {
    pub duration_secs: Option<f64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub video_codec: Option<String>,
    pub video_profile: Option<String>,
    pub pixel_format: Option<String>,
    pub dynamic_range: Option<String>,
    pub container: Option<String>,
    pub audio_tracks: Vec<MediaTrackInfo>,
    pub subtitle_tracks: Vec<MediaTrackInfo>,
}

#[derive(serde::Deserialize)]
pub struct BatchMetadataRequest {
    pub message_id: i32,
    pub file_name: String,
}

#[derive(serde::Serialize)]
pub struct BatchMetadataEntry {
    pub message_id: i32,
    pub duration_secs: Option<f64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

#[tauri::command]
pub async fn cmd_get_video_metadata(
    message_id: i32,
    folder_id: Option<i64>,
    state: State<'_, TelegramState>,
) -> Result<VideoMetadata, String> {
    let client = { state.client.lock().await.clone() };
    let client = client.ok_or_else(|| "Not connected to Telegram".to_string())?;

    let buffer = download_moov_chunk(&client, message_id, folder_id, &state).await?;
    let meta = parse_mp4_metadata(&buffer)?;
    let (width, height) = mp4_utils::scan_video_tkhd_dimensions(&buffer);

    Ok(VideoMetadata {
        duration_secs: meta.duration_secs,
        video_codec: meta.video_codec,
        has_audio: meta.has_audio,
        track_count: meta.track_count,
        width,
        height,
    })
}

#[tauri::command]
pub async fn cmd_probe_media_tracks(
    message_id: i32,
    folder_id: Option<i64>,
    config: State<'_, StreamConfig>,
) -> Result<MediaTrackProbe, String> {
    let folder_segment = folder_id
        .map(|id| id.to_string())
        .unwrap_or_else(|| "home".to_string());
    let stream_url = format!(
        "http://localhost:{}/stream/{}/{}?token={}",
        config.port,
        folder_segment,
        message_id,
        urlencoding::encode(&config.token)
    );

    let output = tokio::time::timeout(
        std::time::Duration::from_secs(12),
        tokio::process::Command::new("ffprobe")
            .arg("-v")
            .arg("error")
            .arg("-show_entries")
            .arg("format=duration,start_time:stream=index,codec_type,codec_name,channels,channel_layout:stream_tags=language,title")
            .arg("-of")
            .arg("json")
            .arg(&stream_url)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| "FFprobe timed out while reading media tracks".to_string())?
    .map_err(|e| format!("FFprobe is unavailable: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("FFprobe failed: {}", stderr.trim()));
    }

    let parsed: serde_json::Value =
        serde_json::from_slice(&output.stdout).map_err(|e| format!("Invalid FFprobe JSON: {e}"))?;

    Ok(parse_media_track_probe(parsed))
}

fn qa_rich_media_metadata(file_name: &str) -> RichMediaMetadata {
    let lower = file_name.to_ascii_lowercase();
    let is_dune = lower.contains("dune");
    let is_4k = lower.contains("2160p") || lower.contains("4k");
    let is_hdr = lower.contains("hdr");
    // Keep the small generated QA media fixtures truthful. Other QA filenames
    // retain the long movie presets used by the metadata presentation tests.
    let duration_secs = if lower.contains("episode 01") {
        3.0
    } else if lower.contains("episode 02") {
        4.0
    } else if lower.contains("trailer") {
        2.008
    } else if is_dune {
        9_960.0
    } else {
        10_140.0
    };

    RichMediaMetadata {
        duration_secs: Some(duration_secs),
        width: Some(if is_4k { 3840 } else { 1920 }),
        height: Some(if is_4k { 2160 } else { 1080 }),
        video_codec: Some(if is_4k {
            "hevc".to_string()
        } else {
            "h264".to_string()
        }),
        video_profile: None,
        pixel_format: Some(if is_4k {
            "yuv420p10le".to_string()
        } else {
            "yuv420p".to_string()
        }),
        dynamic_range: is_hdr.then(|| "HDR10".to_string()),
        container: Some("MKV".to_string()),
        audio_tracks: vec![MediaTrackInfo {
            index: 1,
            kind: "audio".to_string(),
            codec: "aac".to_string(),
            language: Some("eng".to_string()),
            title: None,
            channels: Some(if is_4k { 6 } else { 2 }),
            channel_layout: Some(if is_4k {
                "5.1".to_string()
            } else {
                "stereo".to_string()
            }),
        }],
        subtitle_tracks: if is_4k {
            (0..3)
                .map(|offset| MediaTrackInfo {
                    index: 2 + offset,
                    kind: "subtitle".to_string(),
                    codec: "subrip".to_string(),
                    language: Some("eng".to_string()),
                    title: None,
                    channels: None,
                    channel_layout: None,
                })
                .collect()
        } else {
            Vec::new()
        },
    }
}

fn container_from_file_name(file_name: &str) -> Option<String> {
    let extension = std::path::Path::new(file_name)
        .extension()?
        .to_str()?
        .to_ascii_uppercase();
    (!extension.is_empty()).then_some(extension)
}

fn parse_rich_media_metadata(parsed: serde_json::Value, file_name: &str) -> RichMediaMetadata {
    let tracks = parse_media_track_probe(parsed.clone());
    let video = parsed
        .get("streams")
        .and_then(serde_json::Value::as_array)
        .and_then(|streams| {
            streams.iter().find(|stream| {
                stream.get("codec_type").and_then(serde_json::Value::as_str) == Some("video")
            })
        });

    let width = video
        .and_then(|stream| stream.get("width"))
        .and_then(serde_json::Value::as_u64)
        .map(|value| value as u32);
    let height = video
        .and_then(|stream| stream.get("height"))
        .and_then(serde_json::Value::as_u64)
        .map(|value| value as u32);
    let video_codec = video
        .and_then(|stream| stream.get("codec_name"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    let video_profile = video
        .and_then(|stream| stream.get("profile"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    let pixel_format = video
        .and_then(|stream| stream.get("pix_fmt"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    let transfer = video
        .and_then(|stream| stream.get("color_transfer"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let primaries = video
        .and_then(|stream| stream.get("color_primaries"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let dynamic_range = match transfer {
        "smpte2084" if primaries == "bt2020" => Some("HDR10".to_string()),
        "smpte2084" => Some("HDR (PQ)".to_string()),
        "arib-std-b67" => Some("HLG".to_string()),
        _ => None,
    };

    let container = container_from_file_name(file_name).or_else(|| {
        parsed
            .get("format")
            .and_then(|format| format.get("format_name"))
            .and_then(serde_json::Value::as_str)
            .and_then(|value| value.split(',').next())
            .map(|value| value.to_ascii_uppercase())
    });

    RichMediaMetadata {
        duration_secs: tracks.duration_secs,
        width,
        height,
        video_codec,
        video_profile,
        pixel_format,
        dynamic_range,
        container,
        audio_tracks: tracks.audio_tracks,
        subtitle_tracks: tracks.subtitle_tracks,
    }
}

#[tauri::command]
pub async fn cmd_get_rich_media_metadata(
    message_id: i32,
    folder_id: Option<i64>,
    file_name: String,
    config: State<'_, StreamConfig>,
) -> Result<RichMediaMetadata, String> {
    if crate::commands::qa_feature_a::enabled() {
        return Ok(qa_rich_media_metadata(&file_name));
    }

    let folder_segment = folder_id
        .map(|id| id.to_string())
        .unwrap_or_else(|| "home".to_string());
    let stream_url = format!(
        "http://localhost:{}/stream/{}/{}?token={}",
        config.port,
        folder_segment,
        message_id,
        urlencoding::encode(&config.token)
    );

    let output = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        tokio::process::Command::new("ffprobe")
            .arg("-v")
            .arg("error")
            .arg("-show_entries")
            .arg("format=format_name,duration,start_time:stream=index,codec_type,codec_name,profile,width,height,pix_fmt,color_transfer,color_primaries,color_space,channels,channel_layout:stream_tags=language,title")
            .arg("-of")
            .arg("json")
            .arg(&stream_url)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| "FFprobe timed out while reading media details".to_string())?
    .map_err(|e| format!("FFprobe is unavailable: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("FFprobe failed: {}", stderr.trim()));
    }

    let parsed: serde_json::Value =
        serde_json::from_slice(&output.stdout).map_err(|e| format!("Invalid FFprobe JSON: {e}"))?;

    Ok(parse_rich_media_metadata(parsed, &file_name))
}

fn finite_probe_number(value: &serde_json::Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|n| n.is_finite())
}

fn parse_media_track_probe(parsed: serde_json::Value) -> MediaTrackProbe {
    let mut audio_tracks = Vec::new();
    let mut subtitle_tracks = Vec::new();

    for stream in parsed
        .get("streams")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(index) = stream.get("index").and_then(serde_json::Value::as_i64) else {
            continue;
        };
        let kind = stream
            .get("codec_type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        if kind != "audio" && kind != "subtitle" {
            continue;
        }

        let tags = stream.get("tags").and_then(serde_json::Value::as_object);
        let track = MediaTrackInfo {
            index: index as i32,
            kind: kind.clone(),
            codec: stream
                .get("codec_name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown")
                .to_string(),
            language: tags
                .and_then(|value| value.get("language"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
            title: tags
                .and_then(|value| value.get("title"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
            channels: stream
                .get("channels")
                .and_then(serde_json::Value::as_u64)
                .map(|value| value as u32),
            channel_layout: stream
                .get("channel_layout")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
        };

        if kind == "audio" {
            audio_tracks.push(track);
        } else {
            subtitle_tracks.push(track);
        }
    }

    MediaTrackProbe {
        audio_tracks,
        subtitle_tracks,
        duration_secs: finite_probe_number(&parsed["format"]["duration"]).filter(|n| *n > 0.0),
        start_time_secs: finite_probe_number(&parsed["format"]["start_time"]),
    }
}

#[tauri::command]
pub async fn cmd_prepare_subtitle_track(
    message_id: i32,
    folder_id: Option<i64>,
    stream_index: i32,
    config: State<'_, StreamConfig>,
    manager: State<'_, Arc<TranscodeManager>>,
) -> Result<String, String> {
    if stream_index < 0 {
        return Err("Invalid subtitle stream index".to_string());
    }

    let folder_value = folder_id.unwrap_or(0);
    let folder_segment = folder_id
        .map(|id| id.to_string())
        .unwrap_or_else(|| "home".to_string());
    let file_key = format!("{}_{}", folder_value, message_id);
    let output_dir = manager.cache_root.join("subtitles").join(&file_key);
    let output_path = output_dir.join(format!("{stream_index}.vtt"));

    if output_path.exists()
        && std::fs::metadata(&output_path)
            .map(|meta| meta.len() > 0)
            .unwrap_or(false)
    {
        return Ok(format!("/subtitle/{file_key}/{stream_index}.vtt"));
    }

    std::fs::create_dir_all(&output_dir)
        .map_err(|e| format!("Failed to create subtitle cache: {e}"))?;

    let stream_url = format!(
        "http://localhost:{}/stream/{}/{}?token={}",
        config.port,
        folder_segment,
        message_id,
        urlencoding::encode(&config.token)
    );

    let ffmpeg_path = manager
        .ffmpeg_path
        .lock()
        .await
        .clone()
        .unwrap_or_else(|| std::path::PathBuf::from("ffmpeg"));

    let output = tokio::time::timeout(
        std::time::Duration::from_secs(600),
        tokio::process::Command::new(ffmpeg_path)
            .arg("-y")
            .arg("-v")
            .arg("error")
            .arg("-i")
            .arg(&stream_url)
            .arg("-map")
            .arg(format!("0:{stream_index}"))
            .arg("-vn")
            .arg("-an")
            .arg("-c:s")
            .arg("webvtt")
            .arg(&output_path)
            .output(),
    )
    .await
    .map_err(|_| "Subtitle extraction timed out".to_string())?
    .map_err(|e| format!("Failed to launch FFmpeg for subtitles: {e}"))?;

    if !output.status.success() {
        let _ = std::fs::remove_file(&output_path);
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("Subtitle conversion failed: {}", stderr.trim()));
    }

    if !output_path.exists()
        || std::fs::metadata(&output_path)
            .map(|meta| meta.len() == 0)
            .unwrap_or(true)
    {
        let _ = std::fs::remove_file(&output_path);
        return Err("Subtitle conversion produced no output".to_string());
    }

    Ok(format!("/subtitle/{file_key}/{stream_index}.vtt"))
}

#[tauri::command]
pub async fn cmd_get_video_metadata_batch(
    requests: Vec<BatchMetadataRequest>,
    folder_id: Option<i64>,
    state: State<'_, TelegramState>,
) -> Result<Vec<BatchMetadataEntry>, String> {
    let client = { state.client.lock().await.clone() };
    let client = client.ok_or_else(|| "Not connected to Telegram".to_string())?;
    let peer = resolve_peer(&client, folder_id, &state.peer_cache).await?;

    let mut results: Vec<BatchMetadataEntry> = Vec::with_capacity(requests.len());

    for req in &requests {
        if !req.file_name.to_lowercase().ends_with(".mp4") {
            continue;
        }
        match download_and_process(&client, &peer, req).await {
            Ok(e) => results.push(e),
            Err(_) => results.push(BatchMetadataEntry {
                message_id: req.message_id,
                duration_secs: None,
                width: None,
                height: None,
            }),
        }
    }

    Ok(results)
}

// ── Internal helpers ─────────────────────────────────────────────────

struct ParsedMetadata {
    duration_secs: Option<f64>,
    video_codec: Option<String>,
    has_audio: bool,
    track_count: usize,
}

/// Download the first 2 MB of a file and parse metadata + scan tkhd.
async fn download_and_process(
    client: &grammers_client::Client,
    peer: &grammers_client::types::Peer,
    req: &BatchMetadataRequest,
) -> Result<BatchMetadataEntry, String> {
    let messages = client
        .get_messages_by_id(peer, &[req.message_id])
        .await
        .map_err(|e| e.to_string())?;
    let msg = messages
        .into_iter()
        .flatten()
        .next()
        .ok_or_else(|| format!("Message {} not found", req.message_id))?;
    let media = msg.media().ok_or_else(|| "No media".to_string())?;

    let size = match &media {
        Media::Document(d) => d.size() as u64,
        _ => return Err("Not a document".to_string()),
    };

    let buffer = download_bytes(client, &media, size).await?;
    let meta = parse_mp4_metadata(&buffer)?;
    let (width, height) = mp4_utils::scan_video_tkhd_dimensions(&buffer);

    Ok(BatchMetadataEntry {
        message_id: req.message_id,
        duration_secs: meta.duration_secs,
        width,
        height,
    })
}

async fn download_moov_chunk(
    client: &grammers_client::Client,
    message_id: i32,
    folder_id: Option<i64>,
    state: &TelegramState,
) -> Result<Vec<u8>, String> {
    let peer = resolve_peer(client, folder_id, &state.peer_cache).await?;
    let messages = client
        .get_messages_by_id(&peer, &[message_id])
        .await
        .map_err(|e| e.to_string())?;
    let msg = messages
        .into_iter()
        .flatten()
        .next()
        .ok_or_else(|| format!("Message {message_id} not found"))?;
    let media = msg.media().ok_or_else(|| "No media".to_string())?;
    let size = match &media {
        Media::Document(d) => d.size() as u64,
        _ => return Err("Not a document".to_string()),
    };
    download_bytes(client, &media, size).await
}

/// Download at most the first 2 MB from a Telegram document.
async fn download_bytes(
    client: &grammers_client::Client,
    media: &Media,
    file_size: u64,
) -> Result<Vec<u8>, String> {
    let max_bytes = std::cmp::min(2 * 1024 * 1024, file_size) as usize;
    let mut buffer: Vec<u8> = Vec::with_capacity(max_bytes);
    let mut download_iter = client.iter_download(media);
    download_iter = download_iter.chunk_size(65536);

    while buffer.len() < max_bytes {
        match download_iter.next().await {
            Ok(Some(chunk)) => {
                let remaining = max_bytes.saturating_sub(buffer.len());
                let take = std::cmp::min(chunk.len(), remaining);
                buffer.extend_from_slice(&chunk[..take]);
            }
            Ok(None) => break,
            Err(e) => return Err(format!("Download error: {e}")),
        }
    }
    if buffer.is_empty() {
        return Err("Downloaded zero bytes".to_string());
    }
    Ok(buffer)
}

fn parse_mp4_metadata(buffer: &[u8]) -> Result<ParsedMetadata, String> {
    let mut cursor = std::io::Cursor::new(buffer);
    let context = mp4parse::read_mp4(&mut cursor).map_err(|e| format!("MP4 parse error: {e}"))?;

    let video_track = context
        .tracks
        .iter()
        .find(|t| t.track_type == mp4parse::TrackType::Video);

    let has_audio = context
        .tracks
        .iter()
        .any(|t| t.track_type == mp4parse::TrackType::Audio);

    let duration_secs = video_track.and_then(|t| {
        let d = t.duration.as_ref()?;
        let ts = t.timescale.as_ref()?;
        Some((d.0 as f64) / (ts.0 as f64))
    });

    Ok(ParsedMetadata {
        duration_secs,
        video_codec: None,
        has_audio,
        track_count: context.tracks.len(),
    })
}

/// Result of reading only container headers from a Telegram file. It never
/// downloads media payload bytes, so a channel can be audited without copying
/// entire movies to the device.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct MediaHeaderAudioProbe {
    pub message_id: i32,
    pub container: String,
    pub has_audio: bool,
    pub audio_track_count: usize,
    /// Codec identifiers found in the small header window, e.g. `A_EAC3`.
    pub audio_codecs: Vec<String>,
    /// Whether Android WebView can decode every detected audio codec.
    pub audio_playable_in_webview: bool,
    pub video_track_count: usize,
    pub subtitle_track_count: usize,
    pub bytes_read: usize,
    /// True when the track list was found in the inspected header bytes.
    /// False means the container was recognized but its track list lives
    /// outside the small prefix/tail window, not that the file has no audio.
    pub complete: bool,
}

/// Inspect a remote file's header for audio without downloading the movie.
#[tauri::command]
pub async fn cmd_probe_media_audio_header(
    message_id: i32,
    folder_id: Option<i64>,
    state: State<'_, TelegramState>,
) -> Result<MediaHeaderAudioProbe, String> {
    const HEADER_WINDOW: usize = 2 * 1024 * 1024;
    const CHUNK_SIZE: i32 = 64 * 1024;

    let client = { state.client.lock().await.clone() };
    let client = client.ok_or_else(|| "Not connected to Telegram".to_string())?;
    let peer = resolve_peer(&client, folder_id, &state.peer_cache).await?;
    let messages = client
        .get_messages_by_id(&peer, &[message_id])
        .await
        .map_err(|e| e.to_string())?;
    let message = messages
        .into_iter()
        .flatten()
        .next()
        .ok_or_else(|| format!("Message {message_id} not found"))?;
    let media = message.media().ok_or_else(|| "No media".to_string())?;
    let size = match &media {
        Media::Document(document) => document.size() as u64,
        _ => return Err("Not a document".to_string()),
    };

    let head_len = HEADER_WINDOW.min(size as usize);
    let head = download_media_range(&client, &media, size, 0, head_len, CHUNK_SIZE).await?;
    let mut probe = probe_media_audio_bytes(&head);
    probe.message_id = message_id;
    probe.bytes_read = head.len();

    // MP4 molecular containers can place `moov` at the end. One more small
    // tail read completes the track list without fetching the media payload.
    if !probe.complete && probe.container == "mp4" && (size as usize) > head.len() {
        let tail_start = size.saturating_sub(HEADER_WINDOW as u64);
        let tail_len = (size - tail_start) as usize;
        let tail =
            download_media_range(&client, &media, size, tail_start, tail_len, CHUNK_SIZE).await?;
        let tail_probe = probe_media_audio_bytes(&tail);
        if tail_probe.complete {
            probe.container = tail_probe.container;
            probe.has_audio = tail_probe.has_audio;
            probe.audio_track_count = tail_probe.audio_track_count;
            probe.audio_codecs = tail_probe.audio_codecs;
            probe.audio_playable_in_webview = tail_probe.audio_playable_in_webview;
            probe.video_track_count = tail_probe.video_track_count;
            probe.subtitle_track_count = tail_probe.subtitle_track_count;
            probe.complete = true;
        }
        probe.bytes_read = probe.bytes_read.saturating_add(tail.len());
    }

    Ok(probe)
}

async fn download_media_range(
    client: &grammers_client::Client,
    media: &Media,
    file_size: u64,
    start: u64,
    length: usize,
    chunk_size: i32,
) -> Result<Vec<u8>, String> {
    if length == 0 || start >= file_size {
        return Ok(Vec::new());
    }
    let wanted = length.min((file_size - start) as usize);
    let skip_chunks = i32::try_from(start / chunk_size as u64)
        .map_err(|_| "Header probe range is too large".to_string())?;
    let mut skip_bytes = (start % chunk_size as u64) as usize;
    let mut download = client.iter_download(media).chunk_size(chunk_size);
    download = download.skip_chunks(skip_chunks);
    let mut bytes = Vec::with_capacity(wanted);
    while bytes.len() < wanted {
        match download.next().await {
            Ok(Some(chunk)) => {
                if skip_bytes > 0 {
                    let skipped = skip_bytes.min(chunk.len());
                    skip_bytes -= skipped;
                    if skipped >= chunk.len() {
                        continue;
                    }
                    let remaining = &chunk[skipped..];
                    let take = remaining.len().min(wanted - bytes.len());
                    bytes.extend_from_slice(&remaining[..take]);
                } else {
                    let take = chunk.len().min(wanted - bytes.len());
                    bytes.extend_from_slice(&chunk[..take]);
                }
            }
            Ok(None) => break,
            Err(error) => return Err(format!("Header probe download failed: {error}")),
        }
    }
    if bytes.is_empty() {
        return Err("Header probe downloaded zero bytes".to_string());
    }
    Ok(bytes)
}

/// Parse the small header prefix/tail produced by `cmd_probe_media_audio_header`.
/// This is deliberately dependency-free so it works inside Android WebView
/// builds where the `ffprobe` executable is unavailable.
fn probe_media_audio_bytes(bytes: &[u8]) -> MediaHeaderAudioProbe {
    let container = if bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
        "matroska"
    } else if bytes.len() >= 12 && &bytes[4..8] == b"ftyp"
        || bytes.len() >= 12 && &bytes[4..8] == b"moov"
        || bytes.starts_with(b"moov")
    {
        "mp4"
    } else if bytes.starts_with(b"RIFF") && bytes.len() >= 12 && &bytes[8..12] == b"AVI " {
        "avi"
    } else {
        "unknown"
    };

    let (audio_track_count, video_track_count, subtitle_track_count, complete, audio_codecs) =
        match container {
            "matroska" => probe_matroska_tracks(bytes),
            "mp4" => {
                let (audio, video, subtitle, complete) = probe_mp4_tracks(bytes);
                (
                    audio,
                    video,
                    subtitle,
                    complete,
                    probe_mp4_audio_codecs(bytes),
                )
            }
            _ => (0, 0, 0, false, Vec::new()),
        };
    let has_audio = audio_track_count > 0;
    // Android WebView picks a decodable track when one exists. Only block files
    // whose entire audio track list is undecodable; a mixed EAC3 + AAC movie
    // must not show a false unsupported-audio error.
    let audio_playable_in_webview = !has_audio
        || audio_codecs
            .iter()
            .any(|codec| webview_can_decode_audio(codec));

    MediaHeaderAudioProbe {
        message_id: -1,
        container: container.to_string(),
        has_audio,
        audio_track_count,
        audio_codecs,
        audio_playable_in_webview,
        video_track_count,
        subtitle_track_count,
        bytes_read: bytes.len(),
        complete,
    }
}

/// Codec names Chromium's Android WebView can decode from an MKV/MP4 source.
/// Codecs absent from Android's MediaCodec list (AC-3, E-AC-3, DTS, TrueHD)
/// are decoded by desktop players but leave the WebView video silent.
fn webview_can_decode_audio(codec: &str) -> bool {
    matches!(
        codec,
        "A_AAC"
            | "A_AAC/MPEG2/LC"
            | "A_AAC/MPEG2/LC/SBR"
            | "A_AAC/MPEG4/LC"
            | "A_AAC/MPEG4/LC/SBR"
            | "A_MP3"
            | "A_FLAC"
            | "A_OPUS"
            | "A_VORBIS"
            | "A_PCM/INT/LIT"
            | "A_PCM/INT/BIG"
            | "A_PCM/FLOAT/IEEE"
            | "mp4a"
            | "mp3 "
            | "fLaC"
            | "Opus"
            | "opus"
            | "alac"
    )
}

fn probe_mp4_audio_codecs(bytes: &[u8]) -> Vec<String> {
    const SIGNATURES: &[&[u8; 4]] = &[
        b"mp4a", b"mp3 ", b"fLaC", b"Opus", b"opus", b"alac", b"ac-3", b"ec-3", b"dtsc", b"dtse",
        b"dtsh", b"dtsl",
    ];
    let mut found = Vec::new();
    for signature in SIGNATURES {
        if bytes.windows(4).any(|window| window == *signature) {
            found.push(String::from_utf8_lossy(*signature).into_owned());
        }
    }
    found
}

fn read_ebml_id(bytes: &[u8], position: usize) -> Option<(u32, usize)> {
    let first = *bytes.get(position)?;
    let length = 1 + first.leading_zeros() as usize;
    if length == 0 || length > 4 || position + length > bytes.len() {
        return None;
    }
    let mut value = 0_u32;
    for byte in &bytes[position..position + length] {
        value = (value << 8) | u32::from(*byte);
    }
    Some((value, position + length))
}

fn read_ebml_size(bytes: &[u8], position: usize) -> Option<(usize, usize)> {
    let first = *bytes.get(position)?;
    let length = 1 + first.leading_zeros() as usize;
    if length == 0 || length > 8 || position + length > bytes.len() {
        return None;
    }
    // An eight-byte EBML size has no value bits in its leading byte; shifting
    // a u8 by 8 would overflow. MKV muxers commonly use this width for tracks.
    let mask = if length == 8 { 0 } else { 0xFF_u8 >> length };
    let mut value = u64::from(first & mask);
    let mut all_data_bits_set = (first & mask) == mask;
    for byte in &bytes[position + 1..position + length] {
        value = (value << 8) | u64::from(*byte);
        all_data_bits_set &= *byte == 0xFF;
    }
    let next = position + length;
    let size = if all_data_bits_set {
        bytes.len().saturating_sub(next)
    } else {
        usize::try_from(value)
            .unwrap_or(usize::MAX)
            .min(bytes.len().saturating_sub(next))
    };
    Some((size, next))
}

fn probe_matroska_tracks(bytes: &[u8]) -> (usize, usize, usize, bool, Vec<String>) {
    const TRACK_ENTRY: u32 = 0xAE;
    const TRACK_TYPE: u32 = 0x83;
    const CODEC_ID: u32 = 0x86;
    const SUBTITLE_TRACK: u8 = 17;
    let mut position = 0;
    while position + 4 <= bytes.len() {
        if bytes[position..position + 4] != [0x16, 0x54, 0xAE, 0x6B] {
            position += 1;
            continue;
        }
        let Some((size, body_start)) = read_ebml_size(bytes, position + 4) else {
            position += 1;
            continue;
        };
        let body_end = body_start.saturating_add(size).min(bytes.len());
        let mut cursor = body_start;
        let mut audio = 0;
        let mut video = 0;
        let mut subtitle = 0;
        let mut codecs = Vec::new();
        let mut found_entry = false;
        while cursor < body_end {
            let Some((id, after_id)) = read_ebml_id(bytes, cursor) else {
                break;
            };
            let Some((child_size, child_start)) = read_ebml_size(bytes, after_id) else {
                break;
            };
            let child_end = child_start.saturating_add(child_size).min(body_end);
            if id == TRACK_ENTRY {
                found_entry = true;
                let mut nested = child_start;
                let mut track_type = None;
                while nested < child_end {
                    let Some((nested_id, nested_after_id)) = read_ebml_id(bytes, nested) else {
                        break;
                    };
                    let Some((nested_size, nested_start)) = read_ebml_size(bytes, nested_after_id)
                    else {
                        break;
                    };
                    let nested_end = nested_start.saturating_add(nested_size).min(child_end);
                    if nested_id == TRACK_TYPE && nested_start < nested_end {
                        let kind = bytes[nested_start];
                        track_type = Some(kind);
                        match kind {
                            1 => video += 1,
                            2 => audio += 1,
                            SUBTITLE_TRACK => subtitle += 1,
                            _ => {}
                        }
                    } else if nested_id == CODEC_ID
                        && track_type == Some(2)
                        && nested_start < nested_end
                        && nested_end - nested_start <= 128
                    {
                        let name = String::from_utf8_lossy(&bytes[nested_start..nested_end])
                            .trim_end_matches('\0')
                            .to_string();
                        if !name.is_empty() {
                            codecs.push(name);
                        }
                    }
                    nested = if nested_end > nested {
                        nested_end
                    } else {
                        nested_after_id
                    };
                }
            }
            cursor = if child_end > cursor {
                child_end
            } else {
                after_id
            };
        }
        if found_entry {
            return (audio, video, subtitle, true, codecs);
        }
        position += 1;
    }
    (0, 0, 0, false, Vec::new())
}

fn probe_mp4_tracks(bytes: &[u8]) -> (usize, usize, usize, bool) {
    let top_level = mp4_header_boxes(bytes, 0, bytes.len());
    let Some(moov) = top_level.iter().find(|box_info| &box_info.kind == b"moov") else {
        return (0, 0, 0, false);
    };
    let moov_end = moov.start.saturating_add(moov.size).min(bytes.len());
    let moov_children = mp4_header_boxes(bytes, moov.start + moov.header, moov_end);
    let mut audio = 0;
    let mut video = 0;
    let mut subtitle = 0;
    let mut found_trak = false;
    for trak in moov_children.iter().filter(|info| &info.kind == b"trak") {
        found_trak = true;
        let trak_end = trak.start.saturating_add(trak.size).min(moov_end);
        let trak_children = mp4_header_boxes(bytes, trak.start + trak.header, trak_end);
        for mdia in trak_children.iter().filter(|info| &info.kind == b"mdia") {
            let mdia_end = mdia.start.saturating_add(mdia.size).min(trak_end);
            let mdia_children = mp4_header_boxes(bytes, mdia.start + mdia.header, mdia_end);
            for hdlr in mdia_children.iter().filter(|info| &info.kind == b"hdlr") {
                let body = hdlr.start + hdlr.header;
                if body + 12 <= bytes.len() {
                    match &bytes[body + 8..body + 12] {
                        b"soun" => audio += 1,
                        b"vide" => video += 1,
                        b"subp" | b"text" => subtitle += 1,
                        _ => {}
                    }
                }
            }
        }
    }
    (audio, video, subtitle, found_trak)
}

struct HeaderMp4Box {
    kind: [u8; 4],
    start: usize,
    header: usize,
    size: usize,
}

fn mp4_header_boxes(bytes: &[u8], start: usize, end: usize) -> Vec<HeaderMp4Box> {
    let mut boxes = Vec::new();
    let mut cursor = start;
    while cursor + 8 <= end {
        let size32 = u32::from_be_bytes(bytes[cursor..cursor + 4].try_into().unwrap()) as usize;
        let mut kind = [0_u8; 4];
        kind.copy_from_slice(&bytes[cursor + 4..cursor + 8]);
        let mut header = 8;
        let size = if size32 == 1 {
            if cursor + 16 > end {
                break;
            }
            header = 16;
            usize::try_from(u64::from_be_bytes(
                bytes[cursor + 8..cursor + 16].try_into().unwrap(),
            ))
            .unwrap_or(usize::MAX)
        } else if size32 == 0 {
            end.saturating_sub(cursor)
        } else {
            size32
        };
        if size < header || cursor.saturating_add(size) > end {
            break;
        }
        boxes.push(HeaderMp4Box {
            kind,
            start: cursor,
            header,
            size,
        });
        cursor += size;
    }
    boxes
}

#[cfg(test)]
mod track_probe_tests {
    use super::*;
    #[test]
    fn track_probe_keeps_complete_source_duration_and_selected_track_metadata() {
        let probe = parse_media_track_probe(serde_json::json!({
            "format":{"duration":"7200.064","start_time":"-0.064"},
            "streams":[{"index":2,"codec_type":"audio","codec_name":"aac","channels":2,"tags":{"language":"tel"}},
                       {"index":3,"codec_type":"subtitle","codec_name":"subrip"}]
        }));
        assert_eq!(probe.duration_secs, Some(7200.064));
        assert_eq!(probe.start_time_secs, Some(-0.064));
        assert_eq!(probe.audio_tracks[0].index, 2);
        assert_eq!(probe.audio_tracks[0].language.as_deref(), Some("tel"));
        assert_eq!(probe.subtitle_tracks[0].index, 3);
    }
    #[test]
    fn unknown_or_nonfinite_duration_does_not_create_a_false_movie_length() {
        for duration in ["N/A", "NaN", "inf", "-1", "0"] {
            let probe =
                parse_media_track_probe(serde_json::json!({"format":{"duration":duration}}));
            assert_eq!(probe.duration_secs, None);
        }
    }

    #[test]
    fn rich_probe_extracts_video_hdr_audio_and_subtitle_details() {
        let metadata = parse_rich_media_metadata(
            serde_json::json!({
                "format":{"duration":"10140.0","format_name":"matroska,webm"},
                "streams":[
                    {
                        "index":0,
                        "codec_type":"video",
                        "codec_name":"hevc",
                        "profile":"Main 10",
                        "width":3840,
                        "height":2160,
                        "pix_fmt":"yuv420p10le",
                        "color_transfer":"smpte2084",
                        "color_primaries":"bt2020"
                    },
                    {
                        "index":1,
                        "codec_type":"audio",
                        "codec_name":"aac",
                        "channels":6,
                        "channel_layout":"5.1",
                        "tags":{"language":"eng"}
                    },
                    {
                        "index":2,
                        "codec_type":"subtitle",
                        "codec_name":"subrip",
                        "tags":{"language":"eng"}
                    }
                ]
            }),
            "Interstellar.2160p.HDR.mkv",
        );

        assert_eq!(metadata.duration_secs, Some(10_140.0));
        assert_eq!(metadata.width, Some(3840));
        assert_eq!(metadata.height, Some(2160));
        assert_eq!(metadata.video_codec.as_deref(), Some("hevc"));
        assert_eq!(metadata.dynamic_range.as_deref(), Some("HDR10"));
        assert_eq!(metadata.container.as_deref(), Some("MKV"));
        assert_eq!(metadata.audio_tracks.len(), 1);
        assert_eq!(
            metadata.audio_tracks[0].channel_layout.as_deref(),
            Some("5.1")
        );
        assert_eq!(metadata.subtitle_tracks.len(), 1);
    }

    #[test]
    fn qa_generated_clip_metadata_preserves_the_fixture_durations() {
        assert_eq!(
            qa_rich_media_metadata("Episode 01.mp4").duration_secs,
            Some(3.0)
        );
        assert_eq!(
            qa_rich_media_metadata("Episode 02.mp4").duration_secs,
            Some(4.0)
        );
        assert_eq!(
            qa_rich_media_metadata("Trailer.mkv").duration_secs,
            Some(2.008)
        );
        // Existing generic movie fixtures keep their established long presets.
        assert_eq!(
            qa_rich_media_metadata("Interstellar.2160p.HDR.mkv").duration_secs,
            Some(10_140.0)
        );
    }

    fn ebml_element(id: &[u8], body: &[u8]) -> Vec<u8> {
        let mut out = id.to_vec();
        if body.len() < 127 {
            out.push(0x80 | body.len() as u8);
        } else if body.len() < 16_383 {
            out.push(0x40 | ((body.len() >> 8) as u8));
            out.push(body.len() as u8);
        } else {
            panic!("fixture is too large for the test encoder");
        }
        out.extend_from_slice(body);
        out
    }

    fn mkv_header_with_tracks(track_types: &[u8]) -> Vec<u8> {
        let entries: Vec<Vec<u8>> = track_types
            .iter()
            .map(|kind| ebml_element(&[0xAE], &ebml_element(&[0x83], &[*kind])))
            .collect();
        let tracks_body = entries.concat();
        let tracks = ebml_element(&[0x16, 0x54, 0xAE, 0x6B], &tracks_body);
        let header = ebml_element(&[0x1A, 0x45, 0xDF, 0xA3], &[0x42, 0x86, 0x81, 0x01]);
        let mut segment = vec![0x18, 0x53, 0x80, 0x67];
        segment.extend_from_slice(&[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        segment.extend_from_slice(&tracks);
        [header, segment].concat()
    }

    fn mkv_header_with_audio_codecs(codec_ids: &[&[u8]]) -> Vec<u8> {
        let entries: Vec<Vec<u8>> = codec_ids
            .iter()
            .map(|codec_id| {
                ebml_element(
                    &[0xAE],
                    &[ebml_element(&[0x83], &[2]), ebml_element(&[0x86], codec_id)].concat(),
                )
            })
            .collect();
        let tracks = ebml_element(&[0x16, 0x54, 0xAE, 0x6B], &entries.concat());
        let header = ebml_element(&[0x1A, 0x45, 0xDF, 0xA3], &[0x42, 0x86, 0x81, 0x01]);
        let mut segment = vec![0x18, 0x53, 0x80, 0x67];
        segment.extend_from_slice(&[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        segment.extend_from_slice(&tracks);
        [header, segment].concat()
    }

    fn mkv_header_with_audio_codec(codec_id: &[u8]) -> Vec<u8> {
        mkv_header_with_audio_codecs(&[codec_id])
    }

    #[test]
    fn mkv_header_probe_detects_audio_without_downloading_the_movie() {
        let probe = probe_media_audio_bytes(&mkv_header_with_tracks(&[1, 2]));
        assert_eq!(probe.container, "matroska");
        assert_eq!(probe.audio_track_count, 1);
        assert!(probe.has_audio);
    }

    #[test]
    fn mkv_header_probe_flags_eac3_audio_as_unplayable_in_webview() {
        let probe = probe_media_audio_bytes(&mkv_header_with_audio_codec(b"A_EAC3"));
        assert_eq!(probe.audio_track_count, 1);
        assert_eq!(probe.audio_codecs, vec!["A_EAC3"]);
        assert!(!probe.audio_playable_in_webview);
    }

    #[test]
    fn mkv_header_probe_allows_aac_audio_in_webview() {
        let probe = probe_media_audio_bytes(&mkv_header_with_audio_codec(b"A_AAC"));
        assert_eq!(probe.audio_codecs, vec!["A_AAC"]);
        assert!(probe.audio_playable_in_webview);
    }

    #[test]
    fn mkv_header_probe_allows_a_file_with_one_decodable_audio_track() {
        let probe = probe_media_audio_bytes(&mkv_header_with_audio_codecs(&[b"A_EAC3", b"A_AAC"]));
        assert_eq!(probe.audio_track_count, 2);
        assert_eq!(probe.audio_codecs, vec!["A_EAC3", "A_AAC"]);
        assert!(probe.audio_playable_in_webview);
    }

    #[test]
    fn mkv_header_probe_reports_a_video_only_source() {
        let probe = probe_media_audio_bytes(&mkv_header_with_tracks(&[1]));
        assert_eq!(probe.audio_track_count, 0);
        assert!(!probe.has_audio);
    }

    #[test]
    fn mkv_header_probe_counts_subtitle_tracks_without_treating_them_as_audio() {
        let probe = probe_media_audio_bytes(&mkv_header_with_tracks(&[1, 2, 17]));
        assert_eq!(probe.audio_track_count, 1);
        assert_eq!(probe.video_track_count, 1);
        assert_eq!(probe.subtitle_track_count, 1);
        assert!(probe.has_audio);
    }

    fn mp4_box(kind: &[u8; 4], body: Vec<u8>) -> Vec<u8> {
        let size = (body.len() + 8) as u32;
        let mut out = size.to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(&body);
        out
    }

    fn mp4_trak(handler: &[u8; 4]) -> Vec<u8> {
        let mut hdlr = vec![0_u8; 8];
        hdlr.extend_from_slice(handler);
        hdlr.extend_from_slice(&[0_u8; 12]);
        mp4_box(b"trak", mp4_box(b"mdia", mp4_box(b"hdlr", hdlr)))
    }

    #[test]
    fn mp4_header_probe_counts_audio_and_video_tracks() {
        let mut moov_body = Vec::new();
        moov_body.extend(mp4_trak(b"vide"));
        moov_body.extend(mp4_trak(b"soun"));
        let mut bytes = mp4_box(b"ftyp", b"isom".to_vec());
        bytes.extend(mp4_box(b"moov", moov_body));
        let probe = probe_media_audio_bytes(&bytes);
        assert_eq!(probe.container, "mp4");
        assert_eq!(probe.audio_track_count, 1);
        assert_eq!(probe.video_track_count, 1);
        assert!(probe.has_audio);
        assert!(probe.complete);
    }

    #[test]
    fn mp4_header_probe_without_moov_is_incomplete_not_audio_free() {
        let bytes = mp4_box(b"ftyp", b"isom".to_vec());
        let probe = probe_media_audio_bytes(&bytes);
        assert_eq!(probe.container, "mp4");
        assert!(!probe.has_audio);
        assert!(!probe.complete);
    }

    #[test]
    fn mp4_header_probe_flags_eac3_audio_as_unplayable_in_webview() {
        let mut moov_body = Vec::new();
        moov_body.extend(mp4_trak(b"vide"));
        moov_body.extend(mp4_trak(b"soun"));
        moov_body.extend_from_slice(b"ec-3");
        let mut bytes = mp4_box(b"ftyp", b"isom".to_vec());
        bytes.extend(mp4_box(b"moov", moov_body));
        let probe = probe_media_audio_bytes(&bytes);
        assert!(probe.has_audio);
        assert!(probe.audio_codecs.iter().any(|codec| codec == "ec-3"));
        assert!(!probe.audio_playable_in_webview);
    }

    #[test]
    fn mp4_header_probe_counts_subtitle_tracks_without_treating_them_as_audio() {
        let mut moov_body = Vec::new();
        moov_body.extend(mp4_trak(b"vide"));
        moov_body.extend(mp4_trak(b"soun"));
        moov_body.extend(mp4_trak(b"subp"));
        let mut bytes = mp4_box(b"ftyp", b"isom".to_vec());
        bytes.extend(mp4_box(b"moov", moov_body));
        let probe = probe_media_audio_bytes(&bytes);
        assert_eq!(probe.audio_track_count, 1);
        assert_eq!(probe.video_track_count, 1);
        assert_eq!(probe.subtitle_track_count, 1);
    }

    fn ebml_element_eight_byte_size(id: &[u8], body: &[u8]) -> Vec<u8> {
        assert!(body.len() < (1_usize << 49));
        let width = (body.len() as u64).to_be_bytes();
        let mut out = id.to_vec();
        out.push(0x01);
        out.extend_from_slice(&width[1..]);
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn mkv_header_probe_counts_tracks_with_eight_byte_ebml_sizes() {
        let video = ebml_element_eight_byte_size(&[0xAE], &ebml_element(&[0x83], &[1]));
        let audio = ebml_element_eight_byte_size(&[0xAE], &ebml_element(&[0x83], &[2]));
        let tracks = ebml_element(&[0x16, 0x54, 0xAE, 0x6B], &[video, audio].concat());
        let header = ebml_element(&[0x1A, 0x45, 0xDF, 0xA3], &[0x42, 0x86, 0x81, 0x01]);
        let mut segment = vec![0x18, 0x53, 0x80, 0x67];
        segment.extend_from_slice(&[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        segment.extend_from_slice(&tracks);
        let probe = probe_media_audio_bytes(&[header, segment].concat());
        assert_eq!(probe.audio_track_count, 1);
        assert_eq!(probe.video_track_count, 1);
        assert!(probe.has_audio);
        assert!(probe.complete);
    }
}
