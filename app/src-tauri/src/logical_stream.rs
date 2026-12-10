use actix_web::{web::Bytes, Error};
use futures::{Stream, StreamExt};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

/// Keep a bounded private HTTP cache across full and ranged media responses.
/// WebKitGTK's intermittent 0.021s MP4 duration also occurred under no-store;
/// disabling range caching indefinitely caused avoidable Telegram re-fetches.
/// The small-file opt-in memory fallback works without changing this policy.
pub(super) fn media_stream_cache_control(_mime: &str) -> &'static str {
    "private, max-age=120"
}

/// Half-open byte ranges already stored in the Android playback cache.
/// Intervals are kept coalesced so a long sequential read never grows the list.
#[allow(dead_code)]
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct DiskCacheIntervals {
    ranges: Vec<(u64, u64)>,
}

impl DiskCacheIntervals {
    pub fn cached_prefix(&self, start: u64, len: u64) -> u64 {
        for &(from, to) in &self.ranges {
            if from <= start && start < to {
                return (to - start).min(len);
            }
        }
        0
    }

    pub fn add(&mut self, from: u64, to: u64) {
        if to <= from {
            return;
        }
        self.ranges.push((from, to));
        self.ranges.sort_unstable_by_key(|range| range.0);
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(self.ranges.len());
        for (start, end) in self.ranges.drain(..) {
            if let Some(last) = merged.last_mut() {
                if start <= last.1 {
                    last.1 = last.1.max(end);
                    continue;
                }
            }
            merged.push((start, end));
        }
        self.ranges = merged;
    }

    fn next_covered_start(&self, from: u64) -> Option<u64> {
        self.ranges
            .iter()
            .map(|(start, _)| *start)
            .find(|start| *start >= from)
    }

    fn is_complete(&self, total: u64) -> bool {
        total == 0
            || self.ranges.first().is_some_and(|(start, _)| *start == 0)
                && self.ranges.last().is_some_and(|(_, end)| *end >= total)
    }
}

/// Windows `set_len` reserves every byte of a normal file. Playback caches are
/// the size of the movie, so that reservation stalls VLC and mpv and fills the
/// disk when the next video opens. A sparse file stores only played ranges.
#[cfg(windows)]
fn enable_sparse_playback_cache(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    #[link(name = "kernel32")]
    extern "system" {
        fn DeviceIoControl(
            handle: *mut std::ffi::c_void,
            code: u32,
            input: *const u8,
            input_size: u32,
            output: *mut u8,
            output_size: u32,
            returned: *mut u32,
            overlapped: *mut std::ffi::c_void,
        ) -> i32;
    }
    const FSCTL_SET_SPARSE: u32 = 0x0009_00c4;
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle() as *mut std::ffi::c_void,
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Durable partial cache for Android's loopback playback stream. Bytes fetched
/// from Telegram are written once into one sparse file and reused by later
/// range requests, so seeking does not repeatedly hit Telegram. A complete
/// permanent cache file needs no network range fetch at all.
#[allow(dead_code)]
pub(crate) struct StreamDiskCache {
    file: Arc<std::sync::Mutex<std::fs::File>>,
    intervals: tokio::sync::Mutex<DiskCacheIntervals>,
    total: u64,
    prefetched: tokio::sync::Mutex<DiskCacheIntervals>,
}

#[allow(dead_code)]
impl StreamDiskCache {
    pub async fn open(root: &std::path::Path, key: &str, total: u64) -> Result<Self, String> {
        if key.is_empty()
            || key.len() > 160
            || !key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        {
            return Err("Invalid playback cache key".to_string());
        }
        tokio::fs::create_dir_all(root)
            .await
            .map_err(|error| format!("Could not prepare playback cache: {error}"))?;

        let complete_path = root.join(format!("{key}.video"));
        if let Ok(metadata) = tokio::fs::metadata(&complete_path).await {
            if metadata.is_file() && metadata.len() == total {
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .open(&complete_path)
                    .map_err(|error| format!("Could not open cached video: {error}"))?;
                let mut intervals = DiskCacheIntervals::default();
                intervals.add(0, total);
                let mut prefetched = DiskCacheIntervals::default();
                prefetched.add(0, total);
                return Ok(Self {
                    file: Arc::new(std::sync::Mutex::new(file)),
                    intervals: tokio::sync::Mutex::new(intervals),
                    total,
                    prefetched: tokio::sync::Mutex::new(prefetched),
                });
            }
        }

        // The bitmap is process-local by design. A stale sparse staging file
        // must never be mistaken for complete bytes after an app restart.
        let staging_path = root.join(format!(".terarelay-stream-{key}.part"));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&staging_path)
            .map_err(|error| format!("Could not create playback cache: {error}"))?;
        // Windows allocates a normal file's full length on set_len. A movie
        // would be reserved on disk before the first frame, so opening VLC or
        // mpv stalls and switching videos fills the disk. A sparse file keeps
        // only the ranges that were actually played. Linux already treats
        // set_len as sparse and is left unchanged.
        #[cfg(windows)]
        enable_sparse_playback_cache(&file)
            .map_err(|error| format!("Could not make the playback cache sparse: {error}"))?;
        file.set_len(total)
            .map_err(|error| format!("Could not size playback cache: {error}"))?;

        Ok(Self {
            file: Arc::new(std::sync::Mutex::new(file)),
            intervals: tokio::sync::Mutex::new(DiskCacheIntervals::default()),
            total,
            prefetched: tokio::sync::Mutex::new(DiskCacheIntervals::default()),
        })
    }

    pub fn total(&self) -> u64 {
        self.total
    }

    /// Claim one cache-ahead window. Overlapping probes reuse the same fill
    /// task instead of racing to download the same Telegram bytes twice.
    pub async fn claim_prefetch(&self, from: u64, to: u64) -> bool {
        if to <= from {
            return false;
        }
        let mut prefetched = self.prefetched.lock().await;
        let mut cursor = from;
        let mut claimed = false;
        while cursor < to {
            let covered = prefetched.cached_prefix(cursor, to - cursor);
            if covered > 0 {
                cursor += covered;
                continue;
            }
            let gap_end = prefetched.next_covered_start(cursor).unwrap_or(to);
            prefetched.add(cursor, gap_end);
            claimed = true;
            cursor = gap_end;
        }
        claimed
    }

    pub async fn cached_prefix(&self, start: u64, len: u64) -> u64 {
        self.intervals.lock().await.cached_prefix(start, len)
    }

    pub async fn read(&self, offset: u64, len: u64) -> Result<Bytes, String> {
        use std::io::{Read, Seek, SeekFrom};
        let file = Arc::clone(&self.file);
        let len_usize = len as usize;
        let out = tokio::task::spawn_blocking(move || {
            let mut file = file
                .lock()
                .map_err(|_| "Playback cache lock poisoned".to_string())?;
            file.seek(SeekFrom::Start(offset))
                .map_err(|error| format!("Could not seek cached video: {error}"))?;
            let mut buffer = vec![0_u8; len_usize];
            file.read_exact(&mut buffer)
                .map_err(|error| format!("Could not read cached video: {error}"))?;
            Ok::<Vec<u8>, String>(buffer)
        })
        .await
        .map_err(|error| format!("Playback cache read failed: {error}"))??;
        Ok(Bytes::from(out))
    }

    pub async fn write(&self, offset: u64, data: &[u8]) -> Result<(), String> {
        use std::io::{Seek, SeekFrom, Write};
        if data.is_empty() {
            return Ok(());
        }
        let file = Arc::clone(&self.file);
        let data = data.to_vec();
        let end = offset + data.len() as u64;
        tokio::task::spawn_blocking(move || {
            let mut file = file
                .lock()
                .map_err(|_| "Playback cache lock poisoned".to_string())?;
            file.seek(SeekFrom::Start(offset))
                .map_err(|error| format!("Could not seek playback cache: {error}"))?;
            file.write_all(&data)
                .map_err(|error| format!("Could not write playback cache: {error}"))?;
            Ok::<(), String>(())
        })
        .await
        .map_err(|error| format!("Playback cache write failed: {error}"))??;
        let mut intervals = self.intervals.lock().await;
        intervals.add(offset, end);
        let _complete = intervals.is_complete(self.total);
        Ok(())
    }
}

/// One cache instance per logical video. Range requests from the same player
/// must see bytes written by earlier requests; otherwise every repeated range
/// would hit Telegram again and playback would keep stalling.
#[derive(Default)]
pub(crate) struct StreamCacheRegistry {
    entries: tokio::sync::Mutex<HashMap<String, Arc<StreamDiskCache>>>,
}

impl StreamCacheRegistry {
    pub async fn get_or_open(
        &self,
        root: &Path,
        key: &str,
        total: u64,
    ) -> Result<Arc<StreamDiskCache>, String> {
        let mut entries = self.entries.lock().await;
        if let Some(cache) = entries.get(key) {
            if cache.total() == total {
                return Ok(Arc::clone(cache));
            }
            // The remote file changed size; discard the stale in-memory map.
            entries.remove(key);
        }
        let cache = Arc::new(StreamDiskCache::open(root, key, total).await?);
        entries.insert(key.to_string(), Arc::clone(&cache));
        Ok(cache)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct PartRange {
    pub index: usize,
    pub start: u64,
    pub length: u64,
}

/// Native media players (LibVLC, mpv, ExoPlayer, FFmpeg/Lavf) handle
/// continuous open-ended `206` streams properly and should not be capped to
/// 2–4 MiB per HTTP response.
pub(super) fn is_native_media_player(user_agent: Option<&str>) -> bool {
    let Some(ua) = user_agent else {
        return false;
    };
    let lower = ua.to_ascii_lowercase();
    lower.contains("libmpv")
        || lower.contains("mpv")
        || lower.contains("libvlc")
        || lower.contains("vlc/")
        || lower.contains("lavf")
        || lower.contains("ffmpeg")
        || lower.contains("exoplayer")
}

/// The duration index probe is only useful when patching an MP4 for a browser
/// media element. Native players parse the source themselves, and HEAD probes
/// never need a body rewrite; neither should block the first HTTP response.
pub(super) fn should_probe_fmp4_duration(
    mime: &str,
    declared_duration_secs: Option<f64>,
    is_head_request: bool,
    is_native_player: bool,
) -> bool {
    mime.split(';')
        .next()
        .unwrap_or(mime)
        .trim()
        .eq_ignore_ascii_case("video/mp4")
        && declared_duration_secs.is_none()
        && !is_head_request
        && !is_native_player
}

/// Android WebView issues open-ended ranges (`bytes=N-`) while probing media.
/// Serving the full remainder makes it abort and re-request repeatedly, so cap
/// those replies on mobile while leaving desktop's native range behaviour intact.
pub(super) fn response_range_limit(configured: Option<u64>, mobile: bool) -> Option<u64> {
    configured.or_else(|| mobile.then_some(4 * 1024 * 1024))
}

/// Android WebView probes media with `Range: bytes=0-`. Answering a 6 GB file
/// with a 4 MiB `206` makes Chromium abort and re-probe forever, so the initial
/// probe must be a normal streaming `200` body. Later seeks still use ranges.
pub(super) fn full_body_for_open_ended_media_probe(
    mobile: bool,
    mime: &str,
    range_header: Option<&str>,
) -> bool {
    mobile
        && mime
            .split(';')
            .next()
            .unwrap_or(mime)
            .trim()
            .eq_ignore_ascii_case("video/mp4")
        && matches!(range_header, Some("bytes=0-") | Some("bytes=0- "))
}

/// The aligned window to fill behind a ranged playback response. The caller
/// streams the requested bytes first; this window is only used by the
/// background cache-ahead task, so a cold first play is not blocked on bytes
/// the player has not asked for yet.
pub(super) fn prefetch_window(
    requested_start: u64,
    requested_len: u64,
    chunk_size: u64,
    prefetch_size: u64,
    total: u64,
) -> Option<(u64, u64)> {
    if chunk_size == 0 || prefetch_size == 0 || requested_len == 0 {
        return None;
    }
    let block_start = (requested_start / chunk_size) * chunk_size;
    let block_end = block_start.saturating_add(prefetch_size).min(total);
    (block_end > block_start).then_some((block_start, block_end))
}

/// Split a byte range at Telegram's download chunk boundaries so every slice
/// can be fetched independently in parallel without changing the served bytes.
pub(super) fn split_aligned_ranges(start: u64, length: u64, chunk_size: u64) -> Vec<(u64, u64)> {
    if length == 0 || chunk_size == 0 {
        return vec![];
    }
    let end = start.saturating_add(length);
    let mut cursor = start;
    let mut ranges = Vec::new();
    while cursor < end {
        let chunk_end = (cursor / chunk_size)
            .saturating_add(1)
            .saturating_mul(chunk_size);
        let piece_end = end.min(chunk_end);
        if piece_end <= cursor {
            break;
        }
        ranges.push((cursor, piece_end - cursor));
        cursor = piece_end;
    }
    ranges
}

pub(super) fn part_ranges(sizes: &[u64], start: u64, end: u64) -> Option<Vec<PartRange>> {
    let total = sizes
        .iter()
        .try_fold(0u64, |sum, size| sum.checked_add(*size))?;
    if start > end || end >= total {
        return None;
    }
    let mut offset = 0;
    let mut ranges = Vec::new();
    for (index, size) in sizes.iter().copied().enumerate() {
        if size == 0 {
            continue;
        }
        let next = offset + size;
        if start < next && end >= offset {
            let local_start = start.saturating_sub(offset);
            let local_end = end.min(next - 1) - offset;
            ranges.push(PartRange {
                index,
                start: local_start,
                length: local_end - local_start + 1,
            });
        }
        offset = next;
    }
    Some(ranges)
}

pub(super) fn tail_part_ranges(sizes: &[u64], start: u64, length: u64) -> Option<Vec<PartRange>> {
    if length == 0 {
        return Some(Vec::new());
    }
    part_ranges(sizes, start, start.checked_add(length)?.saturating_sub(1))
}

pub(super) fn bounded_chunks<S, E>(
    source: S,
    mut skip: u64,
    mut remaining: Option<u64>,
) -> impl Stream<Item = Result<Bytes, Error>>
where
    S: Stream<Item = Result<Vec<u8>, E>>,
    E: std::fmt::Display,
{
    async_stream::stream! {
        if remaining == Some(0) {
            return;
        }
        futures::pin_mut!(source);
        while let Some(chunk) = source.next().await {
            let data = match chunk {
                Ok(data) => data,
                Err(error) => {
                    yield Err(actix_web::error::ErrorBadGateway(error.to_string()));
                    return;
                }
            };
            let leading = skip.min(data.len() as u64) as usize;
            skip -= leading as u64;
            let available = data.len() - leading;
            let length = remaining.map(|left| left.min(available as u64) as usize).unwrap_or(available);
            if length > 0 {
                yield Ok(Bytes::from(data).slice(leading..leading + length));
                if let Some(left) = remaining.as_mut() {
                    *left -= length as u64;
                    if *left == 0 {
                        return;
                    }
                }
            }
        }
        if skip > 0 || remaining.is_some_and(|left| left > 0) {
            yield Err(actix_web::error::ErrorBadGateway("Media part ended before the requested range"));
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Mp4BoxInfo {
    kind: [u8; 4],
    start: usize,
    header: usize,
    size: usize,
}

fn mp4_boxes(bytes: &[u8], start: usize, end: usize) -> Vec<Mp4BoxInfo> {
    let mut boxes = Vec::new();
    let mut cursor = start;
    while cursor + 8 <= end {
        let size = u32::from_be_bytes(bytes[cursor..cursor + 4].try_into().unwrap()) as usize;
        let mut kind = [0u8; 4];
        kind.copy_from_slice(&bytes[cursor + 4..cursor + 8]);
        let mut header = 8;
        let size = if size == 1 {
            if cursor + 16 > end {
                break;
            }
            header = 16;
            usize::try_from(u64::from_be_bytes(
                bytes[cursor + 8..cursor + 16].try_into().unwrap(),
            ))
            .unwrap_or(usize::MAX)
        } else if size == 0 {
            end - cursor
        } else {
            size
        };
        if size < header || cursor.saturating_add(size) > end {
            break;
        }
        boxes.push(Mp4BoxInfo {
            kind,
            start: cursor,
            header,
            size,
        });
        cursor += size;
    }
    boxes
}

/// Byte offset just after the first top-level `moov` box. A partial box means
/// the player-facing prefix is not complete yet and must not be patched.
pub(super) fn fmp4_moov_end(bytes: &[u8]) -> Option<usize> {
    mp4_boxes(bytes, 0, bytes.len())
        .into_iter()
        .find(|info| &info.kind == b"moov")
        .map(|info| info.start + info.size)
}

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn read_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_be_bytes(
        bytes.get(offset..offset + 8)?.try_into().ok()?,
    ))
}

/// Read the movie duration from the first `moov`/`mvhd`. Regular MP4 uploads
/// store the full duration there, so cold playback does not need to download
/// the 8 MiB tail index just to build a progress bar.
pub(super) fn mp4_duration_from_moov(bytes: &[u8]) -> Option<f64> {
    let mut cursor = 0usize;
    let mut moov = None;
    while cursor + 8 <= bytes.len() {
        let size = u32::from_be_bytes(bytes[cursor..cursor + 4].try_into().ok()?) as usize;
        let header = if size == 1 { 16 } else { 8 };
        if &bytes[cursor + 4..cursor + 8] == b"moov" {
            let body_start = cursor + header;
            let body_end = cursor.saturating_add(size).min(bytes.len());
            moov = Some((body_start, body_end));
            break;
        }
        if size < header || cursor.checked_add(size)? > bytes.len() {
            break;
        }
        cursor += size;
    }
    let (body_start, body_end) = moov?;
    if body_end <= body_start {
        return None;
    }
    let mvhd = mp4_boxes(bytes, body_start, body_end)
        .into_iter()
        .find(|info| &info.kind == b"mvhd")?;
    let body = mvhd.start + mvhd.header;
    let version = *bytes.get(body)?;
    let (timescale, duration) = match version {
        0 if body + 20 <= bytes.len() => (
            read_u32(bytes, body + 12)?,
            u64::from(read_u32(bytes, body + 16)?),
        ),
        1 if body + 32 <= bytes.len() => (read_u32(bytes, body + 20)?, read_u64(bytes, body + 24)?),
        _ => return None,
    };
    if timescale == 0 || duration == 0 {
        return None;
    }
    let seconds = duration as f64 / f64::from(timescale);
    (seconds.is_finite() && seconds > 0.0).then_some(seconds)
}

/// Read the cumulative presentation timeline from fragmented MP4 `sidx`
/// boxes. Telegram's tail index gives the real duration even when the `moov`
/// header itself leaves every duration field at zero.
pub(super) fn fmp4_duration_from_index(bytes: &[u8]) -> Option<f64> {
    let mut best = None;
    let mut cursor = 0usize;
    while cursor + 8 <= bytes.len() {
        if &bytes[cursor + 4..cursor + 8] != b"sidx" {
            cursor += 1;
            continue;
        }
        let size = u32::from_be_bytes(bytes[cursor..cursor + 4].try_into().ok()?) as usize;
        if size < 28 || cursor + size > bytes.len() {
            cursor += 1;
            continue;
        }
        if let Some(seconds) = parse_sidx_box(&bytes[cursor + 8..cursor + size]) {
            best = Some(best.map_or(seconds, |current: f64| current.max(seconds)));
        }
        cursor += size;
    }
    best.filter(|seconds| seconds.is_finite() && *seconds > 0.0)
}

fn parse_sidx_box(body: &[u8]) -> Option<f64> {
    let version = *body.first()?;
    let mut cursor = 4usize;
    let _reference_id = read_u32(body, cursor)?;
    cursor += 4;
    let timescale = read_u32(body, cursor)?;
    cursor += 4;
    let earliest = match version {
        0 => {
            let value = read_u32(body, cursor)? as u64;
            cursor += 4;
            let _first_offset = read_u32(body, cursor)?;
            cursor += 4;
            value
        }
        1 => {
            let value = read_u64(body, cursor)?;
            cursor += 8;
            let _first_offset = read_u64(body, cursor)?;
            cursor += 8;
            value
        }
        _ => return None,
    };
    cursor += 2; // reserved
    let references = u16::from_be_bytes(body.get(cursor..cursor + 2)?.try_into().ok()?) as usize;
    cursor += 2;
    if timescale == 0 {
        return None;
    }
    let mut duration = earliest;
    for _ in 0..references {
        let _reference = read_u32(body, cursor)?;
        let segment = read_u32(body, cursor + 4)?;
        let _flags = read_u32(body, cursor + 8)?;
        cursor += 12;
        duration = duration.checked_add(segment as u64)?;
    }
    let seconds = duration as f64 / f64::from(timescale);
    seconds.is_finite().then_some(seconds)
}

fn write_duration(bytes: &mut [u8], offset: usize, duration: u64, wide: bool) -> bool {
    if wide {
        if offset + 8 > bytes.len() {
            return false;
        }
        bytes[offset..offset + 8].copy_from_slice(&duration.to_be_bytes());
    } else {
        let Ok(duration) = u32::try_from(duration) else {
            return false;
        };
        if offset + 4 > bytes.len() {
            return false;
        }
        bytes[offset..offset + 4].copy_from_slice(&duration.to_be_bytes());
    }
    true
}

fn patch_mvhd(bytes: &mut [u8], info: Mp4BoxInfo, duration_secs: f64) -> Option<u32> {
    let body = info.start + info.header;
    let version = *bytes.get(body)?;
    let (timescale, duration_offset, wide) = match version {
        0 if body + 20 <= bytes.len() => (read_u32(bytes, body + 12)?, body + 16, false),
        1 if body + 32 <= bytes.len() => (read_u32(bytes, body + 20)?, body + 24, true),
        _ => return None,
    };
    if timescale == 0 {
        return None;
    }
    let duration = (duration_secs * f64::from(timescale)).round() as u64;
    write_duration(bytes, duration_offset, duration, wide).then_some(timescale)
}

fn patch_tkhd(bytes: &mut [u8], info: Mp4BoxInfo, movie_duration: u64) -> bool {
    let body = info.start + info.header;
    let Some(&version) = bytes.get(body) else {
        return false;
    };
    let (duration_offset, wide) = match version {
        0 => (body + 20, false),
        1 => (body + 28, true),
        _ => return false,
    };
    write_duration(bytes, duration_offset, movie_duration, wide)
}

/// Chromium derives fragmented MP4 duration from the last visible `sidx`
/// index, not from `mvhd` or `mehd`. Retarget the final complete index in the
/// player-facing prefix to the real presentation timeline so it reports the
/// full length without shifting any bytes.
fn patch_sidx_timeline(bytes: &mut [u8], info: Mp4BoxInfo, duration_secs: f64) -> bool {
    let body = info.start + info.header;
    let Some(&version) = bytes.get(body) else {
        return false;
    };
    let (timescale, earliest_offset, references_offset, wide) = match version {
        0 if body + 24 <= bytes.len() => (body + 8, body + 12, body + 24, false),
        1 if body + 32 <= bytes.len() => (body + 8, body + 12, body + 32, true),
        _ => return false,
    };
    let Some(timescale) = read_u32(bytes, timescale) else {
        return false;
    };
    if timescale == 0 {
        return false;
    }
    let Some(references) = bytes
        .get(body + if wide { 30 } else { 22 }..body + if wide { 32 } else { 24 })
        .and_then(|slice| slice.try_into().ok())
        .map(u16::from_be_bytes)
    else {
        return false;
    };
    let mut segment_ticks = 0u64;
    for index in 0..references as usize {
        let offset = references_offset + index * 12 + 4;
        let Some(segment) = read_u32(bytes, offset) else {
            return false;
        };
        let Some(next) = segment_ticks.checked_add(segment as u64) else {
            return false;
        };
        segment_ticks = next;
    }
    let full_ticks = (duration_secs * f64::from(timescale)).round() as u64;
    let Some(earliest) = full_ticks.checked_sub(segment_ticks) else {
        return false;
    };
    if wide {
        write_duration(bytes, earliest_offset, earliest, true)
    } else {
        let Ok(earliest) = u32::try_from(earliest) else {
            return false;
        };
        write_duration(bytes, earliest_offset, earliest as u64, false)
    }
}

/// Declare the full fragmented timeline in `mvex/mehd`. Telegram fragmented
/// uploads often omit this box, so insert it by shrinking a trailing metadata
/// box inside `moov`; keeping `moov` the same size preserves every media offset
/// after the header.
fn patch_mehd(
    bytes: &mut Vec<u8>,
    mvex: Mp4BoxInfo,
    moov_children: &[Mp4BoxInfo],
    movie_duration: u64,
) -> bool {
    let mvex_children = mp4_boxes(bytes, mvex.start + mvex.header, mvex.start + mvex.size);
    if let Some(existing) = mvex_children.iter().find(|info| &info.kind == b"mehd") {
        let body = existing.start + existing.header;
        let wide = matches!(bytes.get(body), Some(1));
        return write_duration(bytes, body + 4, movie_duration, wide);
    }
    const MEHD_BYTES: usize = 20;
    let Some(donor) = moov_children
        .iter()
        .rfind(|info| info.start >= mvex.start + mvex.size && info.size >= MEHD_BYTES + 8)
        .copied()
    else {
        return false;
    };
    let donor_end = donor.start + donor.size;
    if donor_end > bytes.len() {
        return false;
    }
    bytes.drain(donor_end - MEHD_BYTES..donor_end);
    bytes[donor.start..donor.start + 4]
        .copy_from_slice(&((donor.size - MEHD_BYTES) as u32).to_be_bytes());
    let mut mehd = Vec::with_capacity(MEHD_BYTES);
    mehd.extend_from_slice(&(MEHD_BYTES as u32).to_be_bytes());
    mehd.extend_from_slice(b"mehd");
    mehd.push(1);
    mehd.extend_from_slice(&[0, 0, 0]);
    mehd.extend_from_slice(&movie_duration.to_be_bytes());
    let insert_at = mvex.start + mvex.header;
    bytes.splice(insert_at..insert_at, mehd);
    bytes[mvex.start..mvex.start + 4]
        .copy_from_slice(&((mvex.size + MEHD_BYTES) as u32).to_be_bytes());
    true
}

fn patch_mdhd(bytes: &mut [u8], info: Mp4BoxInfo, duration_secs: f64) -> Option<bool> {
    let body = info.start + info.header;
    let &version = bytes.get(body)?;
    let (timescale, duration_offset, wide) = match version {
        0 if body + 20 <= bytes.len() => (read_u32(bytes, body + 12)?, body + 16, false),
        1 if body + 32 <= bytes.len() => (read_u32(bytes, body + 20)?, body + 24, true),
        _ => return None,
    };
    if timescale == 0 {
        return None;
    }
    let duration = (duration_secs * f64::from(timescale)).round() as u64;
    Some(write_duration(bytes, duration_offset, duration, wide))
}

/// Fragmented MP4 files served by Telegram often have zero `mvhd`/`tkhd`/
/// `mdhd` durations while their real length lives in the document attributes.
/// Chromium reports only the buffered prefix as the video duration unless the
/// header is corrected, so fill the existing fixed-width fields in place.
pub(super) fn patch_fmp4_duration_header(bytes: &mut Vec<u8>, duration_secs: f64) -> bool {
    if !duration_secs.is_finite() || duration_secs <= 0.0 {
        return false;
    }
    let top_boxes = mp4_boxes(bytes, 0, bytes.len());
    let Some(moov) = top_boxes.iter().find(|info| &info.kind == b"moov").copied() else {
        return false;
    };
    let children = mp4_boxes(bytes, moov.start + moov.header, moov.start + moov.size);
    let Some(mvex) = children.iter().find(|info| &info.kind == b"mvex").copied() else {
        return false;
    };
    let movie_timescale = children
        .iter()
        .find(|info| &info.kind == b"mvhd")
        .and_then(|info| patch_mvhd(bytes.as_mut_slice(), *info, duration_secs));
    let mut patched = movie_timescale.is_some();
    let movie_duration = movie_timescale
        .map(|timescale| (duration_secs * f64::from(timescale)).round() as u64)
        .unwrap_or(0);
    for child in &children {
        if &child.kind != b"trak" {
            continue;
        }
        let trak_children = mp4_boxes(bytes, child.start + child.header, child.start + child.size);
        if movie_duration > 0 {
            for trak_child in trak_children.iter().filter(|info| &info.kind == b"tkhd") {
                patched |= patch_tkhd(bytes.as_mut_slice(), *trak_child, movie_duration);
            }
        }
        for mdia in trak_children.iter().filter(|info| &info.kind == b"mdia") {
            for media_child in mp4_boxes(bytes, mdia.start + mdia.header, mdia.start + mdia.size) {
                if &media_child.kind == b"mdhd" {
                    patched |= patch_mdhd(bytes.as_mut_slice(), media_child, duration_secs)
                        .unwrap_or(false);
                }
            }
        }
    }
    if movie_duration > 0 {
        patched |= patch_mehd(bytes, mvex, &children, movie_duration);
    }
    if let Some(index) = top_boxes
        .iter()
        .rfind(|info| &info.kind == b"sidx" && info.start >= moov.start + moov.size)
        .copied()
    {
        patched |= patch_sidx_timeline(bytes.as_mut_slice(), index, duration_secs);
    }
    patched
}

/// Chromium only trusts the last `sidx` it has seen for fragmented duration.
/// Keep the first few early indexes untouched so time zero remains playable,
/// then patch a later index once enough of the timeline is buffered.
pub(super) fn fmp4_patch_prefix_ready(bytes: &[u8], max_len: usize) -> bool {
    if bytes.len() >= max_len {
        return true;
    }
    let Some(end) = fmp4_moov_end(bytes) else {
        return false;
    };
    mp4_boxes(bytes, end, bytes.len())
        .iter()
        .filter(|info| &info.kind == b"sidx")
        .count()
        >= 3
}

/// Patch only the buffered header prefix so playback still starts from the
/// first byte without waiting for the whole fragmented MP4 to arrive.
pub(super) fn patch_fmp4_header_stream<S>(
    source: S,
    duration_secs: Option<f64>,
) -> impl Stream<Item = Result<Bytes, Error>>
where
    S: Stream<Item = Result<Bytes, Error>> + 'static,
{
    async_stream::stream! {
        let Some(duration) = duration_secs.filter(|value| value.is_finite() && *value > 0.0) else {
            futures::pin_mut!(source);
            while let Some(chunk) = source.next().await {
                yield chunk;
            }
            return;
        };
        const MAX_HEADER_PREFIX: usize = 1024 * 1024;
        let mut prefix = Vec::new();
        let mut header_sent = false;
        futures::pin_mut!(source);
        while let Some(chunk) = source.next().await {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(error) => {
                    yield Err(error);
                    return;
                }
            };
            if header_sent {
                yield Ok(chunk);
                continue;
            }
            prefix.extend_from_slice(&chunk);
            if fmp4_patch_prefix_ready(&prefix, MAX_HEADER_PREFIX) {
                patch_fmp4_duration_header(&mut prefix, duration);
                header_sent = true;
                yield Ok(Bytes::from(std::mem::take(&mut prefix)));
            }
        }
        if !header_sent && !prefix.is_empty() {
            yield Ok(Bytes::from(prefix));
        }
    }
}

#[cfg_attr(
    not(test),
    allow(
        dead_code,
        reason = "Host playback tests call the duration-free range helper"
    )
)]
pub(super) fn range_response<F, S>(
    sizes: &[u64],
    mime: &str,
    req: &actix_web::HttpRequest,
    max_range_len: Option<u64>,
    source: F,
) -> actix_web::HttpResponse
where
    F: FnOnce(Vec<PartRange>) -> S,
    S: Stream<Item = Result<Bytes, Error>> + 'static,
{
    range_response_with_fmp4_duration(sizes, mime, req, max_range_len, None, source)
}

pub(super) fn range_response_with_fmp4_duration<F, S>(
    sizes: &[u64],
    mime: &str,
    req: &actix_web::HttpRequest,
    max_range_len: Option<u64>,
    duration_secs: Option<f64>,
    source: F,
) -> actix_web::HttpResponse
where
    F: FnOnce(Vec<PartRange>) -> S,
    S: Stream<Item = Result<Bytes, Error>> + 'static,
{
    range_response_with_mobile(
        sizes,
        mime,
        req,
        max_range_len,
        cfg!(target_os = "android"),
        duration_secs,
        source,
    )
}

fn range_response_with_mobile<F, S>(
    sizes: &[u64],
    mime: &str,
    req: &actix_web::HttpRequest,
    max_range_len: Option<u64>,
    mobile: bool,
    duration_secs: Option<f64>,
    source: F,
) -> actix_web::HttpResponse
where
    F: FnOnce(Vec<PartRange>) -> S,
    S: Stream<Item = Result<Bytes, Error>> + 'static,
{
    use actix_web::HttpResponse;
    let Some(total) = sizes
        .iter()
        .try_fold(0u64, |sum, size| sum.checked_add(*size))
    else {
        return HttpResponse::BadGateway().body("Video size overflow");
    };
    let requested = req.headers().get(actix_web::http::header::RANGE);
    let range_text = requested.and_then(|value| value.to_str().ok());
    let native_player = is_native_media_player(
        req.headers()
            .get(actix_web::http::header::USER_AGENT)
            .and_then(|value| value.to_str().ok()),
    );
    let full_probe =
        !native_player && full_body_for_open_ended_media_probe(mobile, mime, range_text);
    let effective_requested = if full_probe { None } else { requested };
    let (start, end) = if let Some(range) = effective_requested {
        match range
            .to_str()
            .ok()
            .and_then(|range| super::parse_range_header(range, total))
        {
            Some(range) => range,
            None => {
                return HttpResponse::RangeNotSatisfiable()
                    .insert_header(("Content-Range", format!("bytes */{}", total)))
                    .insert_header(("Accept-Ranges", "bytes"))
                    .finish()
            }
        }
    } else {
        (0, total.saturating_sub(1))
    };
    // A cached mobile WebView stream caps each ranged reply so an open-ended
    // probe (`bytes=N-`) cannot pin a multi-gigabyte response open while WebView
    // is only looking for MP4 metadata. Native players (LibVLC, mpv) and
    // desktop keep unbounded ranges.
    let max_range_len = if native_player {
        None
    } else {
        response_range_limit(max_range_len, mobile)
    };
    let (start, end) = match max_range_len {
        Some(limit) if requested.is_some() && limit > 0 => {
            (start, end.min(start.saturating_add(limit - 1)))
        }
        _ => (start, end),
    };
    let ranges = if total == 0 {
        Vec::new()
    } else {
        part_ranges(sizes, start, end).expect("validated range")
    };
    let mut response = if effective_requested.is_some() {
        let mut response = HttpResponse::PartialContent();
        response.insert_header((
            "Content-Range",
            format!("bytes {}-{}/{}", start, end, total),
        ));
        response
    } else {
        HttpResponse::Ok()
    };
    response.insert_header((
        "Content-Length",
        if total == 0 { 0 } else { end - start + 1 }.to_string(),
    ));
    response.insert_header(("Content-Type", mime.to_string()));
    response.insert_header(("Accept-Ranges", "bytes"));
    response.insert_header(("Cache-Control", media_stream_cache_control(mime)));
    if *req.method() == actix_web::http::Method::HEAD {
        return response.finish();
    }
    let patched = patch_fmp4_header_stream(source(ranges), duration_secs);
    let counted = async_stream::stream! {
        let mut served = 0u64;
        let started = std::time::Instant::now();
        futures::pin_mut!(patched);
        while let Some(item) = patched.next().await {
            match &item {
                Ok(bytes) => served += bytes.len() as u64,
                Err(error) => log::warn!(
                    "stream body error start={start} end={end} served={served} elapsed_ms={}: {error}",
                    started.elapsed().as_millis()
                ),
            }
            yield item;
        }
        log::info!(
            "stream body done start={start} end={end} total={total} served={served} elapsed_ms={}",
            started.elapsed().as_millis()
        );
    };
    response.streaming(counted)
}

pub(super) type PartKey = (bool, i64, i32);
#[derive(Clone)]
pub(super) struct CachedParts {
    pub ids: Vec<i32>,
    pub metadata: Vec<(u64, String)>,
    created: std::time::Instant,
}
#[derive(Default)]
pub(super) struct PartCache {
    entries: std::sync::Mutex<std::collections::HashMap<PartKey, CachedParts>>,
}
impl PartCache {
    pub fn get(&self, key: PartKey) -> Option<CachedParts> {
        let mut entries = self.entries.lock().ok()?;
        entries.retain(|_, parts| parts.created.elapsed() < std::time::Duration::from_secs(300));
        entries.get(&key).cloned()
    }
    pub fn insert(&self, key: PartKey, ids: Vec<i32>, metadata: Vec<(u64, String)>) {
        if let Ok(mut entries) = self.entries.lock() {
            if entries.len() >= 128 && !entries.contains_key(&key) {
                if let Some(oldest) = entries
                    .iter()
                    .min_by_key(|(_, entry)| entry.created)
                    .map(|(key, _)| *key)
                {
                    entries.remove(&oldest);
                }
            }
            entries.insert(
                key,
                CachedParts {
                    ids,
                    metadata,
                    created: std::time::Instant::now(),
                },
            );
        }
    }
    pub fn invalidate(&self, key: PartKey) {
        if let Ok(mut entries) = self.entries.lock() {
            entries.remove(&key);
        }
    }
}

#[cfg(test)]
mod disk_cache_tests {
    use super::*;

    #[test]
    fn windows_playback_cache_is_sparse_before_the_movie_length_is_reserved() {
        let source = include_str!("logical_stream.rs");
        let open = source
            .split_once("pub async fn open(")
            .unwrap()
            .1
            .split_once("pub fn total(")
            .unwrap()
            .0;
        let sparse = open
            .find("enable_sparse_playback_cache(&file)")
            .expect("sparse conversion");
        let reserve = open.find("set_len(total)").expect("length reservation");
        assert!(sparse < reserve);
        assert!(open.contains("#[cfg(windows)]"));
    }

    #[test]
    fn native_players_and_head_probes_never_wait_for_fmp4_tail_index() {
        assert!(!should_probe_fmp4_duration("video/mp4", None, false, true,));
        assert!(!should_probe_fmp4_duration("video/mp4", None, true, false));
        assert!(!should_probe_fmp4_duration("video/mp4", None, false, true));
        assert!(!should_probe_fmp4_duration(
            "video/mp4",
            Some(120.0),
            false,
            false,
        ));
        assert!(!should_probe_fmp4_duration(
            "video/x-matroska",
            None,
            false,
            false,
        ));
        assert!(should_probe_fmp4_duration(
            "video/mp4; codecs=avc1",
            None,
            false,
            false,
        ));
    }

    #[test]
    fn cached_intervals_coalesce_and_expose_only_contiguous_bytes() {
        let mut intervals = DiskCacheIntervals::default();
        assert_eq!(intervals.cached_prefix(100, 50), 0);

        intervals.add(0, 512);
        assert_eq!(intervals.cached_prefix(0, 600), 512);
        assert_eq!(intervals.cached_prefix(400, 200), 112);
        assert_eq!(intervals.cached_prefix(512, 50), 0);

        intervals.add(512, 1024);
        assert_eq!(intervals.cached_prefix(100, 2000), 924);

        intervals.add(2048, 4096);
        assert_eq!(intervals.cached_prefix(1024, 5000), 0);
        assert_eq!(intervals.cached_prefix(2048, 5000), 2048);
    }

    #[test]
    fn cached_intervals_reject_inverted_ranges() {
        let mut intervals = DiskCacheIntervals::default();
        intervals.add(10, 10);
        intervals.add(20, 5);
        assert_eq!(intervals.cached_prefix(10, 5), 0);
    }

    #[test]
    fn prefetch_window_aligns_to_chunks_and_clamps_to_media_size() {
        assert_eq!(
            prefetch_window(1024, 1024, 512 * 1024, 8 * 1024 * 1024, 6 * 1024 * 1024),
            Some((0, 6 * 1024 * 1024))
        );
        assert_eq!(
            prefetch_window(700_000, 1024, 512 * 1024, 8 * 1024 * 1024, 12 * 1024 * 1024),
            Some((512 * 1024, 512 * 1024 + 8 * 1024 * 1024))
        );
        assert_eq!(
            prefetch_window(0, 1024, 512 * 1024, 8 * 1024 * 1024, 0),
            None
        );
    }

    #[actix_web::test]
    async fn prefetch_claims_coalesce_overlapping_windows() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("terarelay-prefetch-claim-{unique}"));
        let cache = StreamDiskCache::open(&root, "clip", 1024 * 1024)
            .await
            .unwrap();

        assert!(cache.claim_prefetch(0, 8 * 1024).await);
        assert!(cache.claim_prefetch(4096, 12 * 1024).await);
        assert!(!cache.claim_prefetch(8192, 12 * 1024).await);
        assert!(cache.claim_prefetch(64 * 1024, 128 * 1024).await);
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[actix_web::test]
    async fn registry_reuses_bytes_written_by_an_earlier_range_request() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("terarelay-cache-registry-{unique}"));
        let registry = StreamCacheRegistry::default();

        let first = registry.get_or_open(&root, "clip", 4096).await.unwrap();
        first.write(0, &[1, 2, 3, 4]).await.unwrap();
        let second = registry.get_or_open(&root, "clip", 4096).await.unwrap();

        assert_eq!(second.cached_prefix(0, 4).await, 4);
        assert_eq!(&second.read(0, 4).await.unwrap()[..], &[1, 2, 3, 4]);
        assert_eq!(second.total(), 4096);
        let _ = tokio::fs::remove_dir_all(&root).await;
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;
    #[test]
    fn repeated_ranges_reuse_parts_and_changed_media_invalidates_them() {
        let cache = PartCache::default();
        let key = (false, 99, 7);
        let metadata = vec![
            (4, "clip.mp4.tgdpart001-002".to_string()),
            (3, "clip.mp4.tgdpart002-002".to_string()),
        ];
        cache.insert(key, vec![7, 8], metadata.clone());
        assert_eq!(cache.get(key).unwrap().ids, [7, 8]);
        assert_eq!(cache.get(key).unwrap().metadata, metadata);
        assert!(
            cache.get((false, 100, 7)).is_none(),
            "Different Saved Messages account reused parts"
        );
        assert!(
            cache.get((true, 99, 7)).is_none(),
            "Channel and user IDs were conflated"
        );
        cache.invalidate(key);
        assert!(
            cache.get(key).is_none(),
            "Changed/deleted parts remained cached"
        );
    }
}

#[cfg(test)]
mod response_tests {
    use super::*;

    #[actix_web::test]
    async fn response_headers_and_bytes_describe_the_whole_logical_video() {
        let request = actix_web::test::TestRequest::default()
            .insert_header(("Range", "bytes=3-11"))
            .to_http_request();
        let response = range_response(&[5, 4, 6], "video/mp4", &request, None, |ranges| {
            let parts = [
                b"abcde".as_slice(),
                b"fghi".as_slice(),
                b"jklmno".as_slice(),
            ];
            let bytes: Vec<u8> = ranges
                .into_iter()
                .flat_map(|range| {
                    parts[range.index][range.start as usize..(range.start + range.length) as usize]
                        .to_vec()
                })
                .collect();
            futures::stream::iter([Ok::<_, actix_web::Error>(Bytes::from(bytes))])
        });
        assert_eq!(
            response.status(),
            actix_web::http::StatusCode::PARTIAL_CONTENT
        );
        assert_eq!(
            response.headers().get("Content-Range").unwrap(),
            "bytes 3-11/15"
        );
        assert_eq!(response.headers().get("Content-Length").unwrap(), "9");
        assert_eq!(
            actix_web::body::to_bytes(response.into_body())
                .await
                .unwrap()
                .as_ref(),
            b"defghijkl"
        );
    }

    #[actix_web::test]
    async fn android_initial_open_ended_video_probe_streams_full_body() {
        let request = actix_web::test::TestRequest::default()
            .insert_header(("Range", "bytes=0-"))
            .to_http_request();
        let response = super::range_response_with_mobile(
            &[12],
            "video/mp4",
            &request,
            None,
            true,
            None,
            |ranges| {
                assert_eq!(ranges.len(), 1);
                assert_eq!(ranges[0].start, 0);
                assert_eq!(ranges[0].length, 12);
                futures::stream::iter([Ok::<_, actix_web::Error>(Bytes::from_static(
                    b"abcdefghijkl",
                ))])
            },
        );
        assert_eq!(response.status(), actix_web::http::StatusCode::OK);
        assert_eq!(response.headers().get("Content-Range"), None);
        assert_eq!(response.headers().get("Content-Length").unwrap(), "12");
    }

    #[actix_web::test]
    async fn desktop_initial_open_ended_video_probe_keeps_its_range() {
        let request = actix_web::test::TestRequest::default()
            .insert_header(("Range", "bytes=0-"))
            .to_http_request();
        let response = super::range_response_with_mobile(
            &[12],
            "video/mp4",
            &request,
            None,
            false,
            None,
            |_| futures::stream::empty::<Result<Bytes, actix_web::Error>>(),
        );
        assert_eq!(
            response.status(),
            actix_web::http::StatusCode::PARTIAL_CONTENT
        );
        assert_eq!(
            response.headers().get("Content-Range").unwrap(),
            "bytes 0-11/12"
        );
    }

    #[actix_web::test]
    async fn cached_mobile_ranges_are_capped_so_open_ended_probes_finish() {
        let request = actix_web::test::TestRequest::default()
            .insert_header(("Range", "bytes=3-"))
            .to_http_request();
        let response = range_response(&[12], "video/mp4", &request, Some(4), |_| {
            futures::stream::iter([Ok::<_, actix_web::Error>(Bytes::from_static(b"defg"))])
        });
        assert_eq!(
            response.headers().get("Content-Range").unwrap(),
            "bytes 3-6/12"
        );
        assert_eq!(response.headers().get("Content-Length").unwrap(), "4");
        assert_eq!(
            actix_web::body::to_bytes(response.into_body())
                .await
                .unwrap()
                .as_ref(),
            b"defg"
        );
    }

    #[actix_web::test]
    async fn mp4_http_ranges_preserve_bounded_private_cache() {
        // No-store improved some native WebKitGTK runs but failed on later
        // repeats. Do not force redundant Telegram re-downloads for every
        // seek while the WebKit/GStreamer 0.021s decoder defect remains open.
        let request = actix_web::test::TestRequest::default()
            .insert_header(("Range", "bytes=0-3"))
            .to_http_request();
        let response = range_response(&[12], "video/mp4", &request, None, |_| {
            futures::stream::iter([Ok::<_, actix_web::Error>(Bytes::from_static(b"test"))])
        });
        assert_eq!(
            response.status(),
            actix_web::http::StatusCode::PARTIAL_CONTENT
        );
        assert_eq!(
            response.headers().get("Cache-Control").unwrap(),
            "private, max-age=120"
        );
        assert_eq!(
            response.headers().get("Content-Range").unwrap(),
            "bytes 0-3/12"
        );
        let request = actix_web::test::TestRequest::default().to_http_request();
        let full_mp4 = range_response(&[12], "video/mp4", &request, None, |_| {
            futures::stream::empty::<Result<Bytes, actix_web::Error>>()
        });
        assert_eq!(full_mp4.status(), actix_web::http::StatusCode::OK);
        assert_eq!(
            full_mp4.headers().get("Cache-Control").unwrap(),
            "private, max-age=120",
            "The full 200 MP4 response must not disagree with its 206 ranges"
        );
        let non_mp4 = range_response(&[12], "video/x-matroska", &request, None, |_| {
            futures::stream::empty::<Result<Bytes, actix_web::Error>>()
        });
        assert_eq!(
            non_mp4.headers().get("Cache-Control").unwrap(),
            "private, max-age=120",
            "The experimental native MP4 cache policy must not affect MKV"
        );
    }

    #[actix_web::test]
    async fn invalid_ranges_do_not_start_a_download() {
        let request = actix_web::test::TestRequest::default()
            .insert_header(("Range", "bytes=15-"))
            .to_http_request();
        let response = range_response(&[5, 4, 6], "video/mp4", &request, None, |_| {
            panic!("An unsatisfiable range fetched the video");
            #[allow(unreachable_code)]
            futures::stream::empty::<Result<Bytes, actix_web::Error>>()
        });
        assert_eq!(
            response.status(),
            actix_web::http::StatusCode::RANGE_NOT_SATISFIABLE
        );
        assert_eq!(
            response.headers().get("Content-Range").unwrap(),
            "bytes */15"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{stream, StreamExt};

    #[test]
    fn android_initial_open_ended_video_probe_is_full_body_only() {
        assert!(super::full_body_for_open_ended_media_probe(
            true,
            "video/mp4",
            Some("bytes=0-")
        ));
        assert!(!super::full_body_for_open_ended_media_probe(
            false,
            "video/mp4",
            Some("bytes=0-")
        ));
        assert!(!super::full_body_for_open_ended_media_probe(
            true,
            "video/mp4",
            Some("bytes=83820544-")
        ));
        assert!(!super::full_body_for_open_ended_media_probe(
            true,
            "video/mp4",
            Some("bytes=0-4194303")
        ));
        assert!(!super::full_body_for_open_ended_media_probe(
            true,
            "video/x-matroska",
            Some("bytes=0-")
        ));
    }

    fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&((body.len() + 8) as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out
    }

    fn mp4_full_box(kind: &[u8; 4], version: u8, body: &[u8]) -> Vec<u8> {
        let mut full = vec![version, 0, 0, 0];
        full.extend_from_slice(body);
        mp4_box(kind, &full)
    }

    fn fragmented_mp4_header() -> Vec<u8> {
        let mvhd_body = {
            let mut b = Vec::new();
            b.extend_from_slice(&0u32.to_be_bytes()); // creation
            b.extend_from_slice(&0u32.to_be_bytes()); // modification
            b.extend_from_slice(&1000u32.to_be_bytes()); // movie timescale
            b.extend_from_slice(&0u32.to_be_bytes()); // duration to patch
            b.resize(96, 0);
            b
        };
        let tkhd_body = {
            let mut b = Vec::new();
            b.extend_from_slice(&0u32.to_be_bytes()); // creation
            b.extend_from_slice(&0u32.to_be_bytes()); // modification
            b.extend_from_slice(&1u32.to_be_bytes()); // track id
            b.extend_from_slice(&0u32.to_be_bytes()); // reserved
            b.extend_from_slice(&0u32.to_be_bytes()); // duration to patch
            b.resize(84, 0);
            b
        };
        let mdhd_body = {
            let mut b = Vec::new();
            b.extend_from_slice(&0u32.to_be_bytes()); // creation
            b.extend_from_slice(&0u32.to_be_bytes()); // modification
            b.extend_from_slice(&90000u32.to_be_bytes()); // media timescale
            b.extend_from_slice(&0u32.to_be_bytes()); // duration to patch
            b.extend_from_slice(&0u16.to_be_bytes()); // language
            b.extend_from_slice(&0u16.to_be_bytes()); // quality
            b
        };
        let mdia = mp4_box(b"mdia", &mp4_full_box(b"mdhd", 0, &mdhd_body));
        let trak = mp4_box(
            b"trak",
            &[mp4_full_box(b"tkhd", 0, &tkhd_body), mdia].concat(),
        );
        let mvex = mp4_box(b"mvex", &mp4_box(b"trex", &[0u8; 24]));
        let moov = mp4_box(
            b"moov",
            &[mp4_full_box(b"mvhd", 0, &mvhd_body), trak, mvex].concat(),
        );
        [mp4_box(b"ftyp", b"isom"), moov, mp4_box(b"moof", &[0u8; 8])].concat()
    }

    fn contains_u32(haystack: &[u8], value: u32) -> bool {
        let needle = value.to_be_bytes();
        haystack.windows(4).any(|window| window == needle)
    }

    fn sidx_box(earliest: u64, duration: u32) -> Vec<u8> {
        let mut body = Vec::new();
        body.push(1);
        body.extend_from_slice(&[0, 0, 0]);
        body.extend_from_slice(&1u32.to_be_bytes());
        body.extend_from_slice(&90_000u32.to_be_bytes());
        body.extend_from_slice(&earliest.to_be_bytes());
        body.extend_from_slice(&0u64.to_be_bytes());
        body.extend_from_slice(&0u16.to_be_bytes());
        body.extend_from_slice(&1u16.to_be_bytes());
        body.extend_from_slice(&107_125u32.to_be_bytes());
        body.extend_from_slice(&duration.to_be_bytes());
        body.extend_from_slice(&0x8000_0000u32.to_be_bytes());
        mp4_box(b"sidx", &body)
    }

    fn fragmented_mp4_header_with_donor() -> Vec<u8> {
        let header = fragmented_mp4_header();
        let moov = mp4_boxes(&header, 0, header.len())
            .into_iter()
            .find(|info| &info.kind == b"moov")
            .expect("synthetic header should contain moov");
        let donor = mp4_box(b"udta", &[0x7f; 89]);
        let mut out = header[..moov.start].to_vec();
        out.extend_from_slice(&((moov.size + donor.len()) as u32).to_be_bytes());
        out.extend_from_slice(b"moov");
        out.extend_from_slice(&header[moov.start + 8..moov.start + moov.size]);
        out.extend_from_slice(&donor);
        out.extend_from_slice(&header[moov.start + moov.size..]);
        out
    }

    #[test]
    fn leading_moov_exposes_the_real_duration_without_the_tail_index() {
        let mut header = fragmented_mp4_header();
        assert_eq!(mp4_duration_from_moov(&header), None);
        assert!(patch_fmp4_duration_header(&mut header, 9700.0));
        assert_eq!(mp4_duration_from_moov(&header), Some(9700.0));

        // A partial buffer that only reaches the moov header must still read
        // mvhd instead of waiting for the whole (possibly huge) moov.
        let moov = mp4_boxes(&header, 0, header.len())
            .into_iter()
            .find(|info| &info.kind == b"moov")
            .expect("synthetic header should contain moov");
        let prefix = &header[..moov.start + moov.header + 120];
        assert_eq!(mp4_duration_from_moov(prefix), Some(9700.0));
    }

    #[test]
    fn fragmented_mp4_fragment_duration_is_declared_without_shifting_media() {
        let mut header = fragmented_mp4_header_with_donor();
        let original_len = header.len();
        let original_moov_end = fmp4_moov_end(&header).expect("moov should be complete");
        assert!(patch_fmp4_duration_header(&mut header, 9700.0));
        assert_eq!(header.len(), original_len);
        assert_eq!(fmp4_moov_end(&header), Some(original_moov_end));

        let moov = mp4_boxes(&header, 0, header.len())
            .into_iter()
            .find(|info| &info.kind == b"moov")
            .expect("patched header should contain moov");
        let children = mp4_boxes(&header, moov.start + moov.header, moov.start + moov.size);
        let mvex = children
            .iter()
            .find(|info| &info.kind == b"mvex")
            .expect("patched header should contain mvex");
        let mehd = mp4_boxes(&header, mvex.start + mvex.header, mvex.start + mvex.size)
            .into_iter()
            .find(|info| &info.kind == b"mehd")
            .expect("fragmented duration must be declared in mvex");
        let body = mehd.start + mehd.header;
        assert_eq!(header[body], 1);
        assert_eq!(
            u64::from_be_bytes(header[body + 4..body + 12].try_into().unwrap()),
            9_700_000
        );
        let donor = children
            .iter()
            .find(|info| &info.kind == b"udta")
            .expect("donor box should remain valid");
        assert_eq!(donor.size, 77);
    }

    #[test]
    fn fragmented_mp4_header_duration_matches_telegram_duration() {
        let mut header = fragmented_mp4_header();
        assert!(!contains_u32(&header, 9_700_000));
        assert!(!contains_u32(&header, 873_000_000));
        assert!(patch_fmp4_duration_header(&mut header, 9700.0));
        assert!(contains_u32(&header, 9_700_000));
        assert!(contains_u32(&header, 873_000_000));
        assert!(!patch_fmp4_duration_header(
            &mut b"not an mp4".to_vec(),
            9700.0
        ));
        assert!(!patch_fmp4_duration_header(&mut header, f64::NAN));
    }

    #[test]
    fn fragmented_patch_prefix_waits_for_later_indexes() {
        let mut prefix = fragmented_mp4_header();
        assert!(!fmp4_patch_prefix_ready(&prefix, 1024));
        prefix.extend_from_slice(&sidx_box(0, 900_000));
        assert!(!fmp4_patch_prefix_ready(&prefix, 1024));
        prefix.extend_from_slice(&sidx_box(900_000, 900_000));
        prefix.extend_from_slice(&sidx_box(1_800_000, 900_000));
        assert!(fmp4_patch_prefix_ready(&prefix, 1024));
        assert!(fmp4_patch_prefix_ready(b"short", 4));
    }

    #[test]
    fn fragmented_mp4_last_sidx_reports_full_timeline() {
        let mut prefix = fragmented_mp4_header();
        prefix.extend_from_slice(&sidx_box(0, 900_000));
        prefix.extend_from_slice(&sidx_box(900_000, 900_000));
        assert_eq!(fmp4_duration_from_index(&prefix), Some(20.0));
        assert!(patch_fmp4_duration_header(&mut prefix, 9700.0));
        assert_eq!(fmp4_duration_from_index(&prefix), Some(9700.0));
    }

    #[test]
    fn fragmented_mp4_header_patch_waits_for_complete_moov() {
        let header = fragmented_mp4_header();
        assert_eq!(fmp4_moov_end(&header[..8]), None);
        let end = fmp4_moov_end(&header).expect("complete moov should be detected");
        assert!(end <= header.len());
        assert!(fmp4_moov_end(&header[..end - 1]).is_none());
    }

    #[test]
    fn tail_part_ranges_map_window_across_part_boundaries() {
        assert_eq!(
            tail_part_ranges(&[10, 5, 20], 12, 8),
            Some(vec![
                PartRange {
                    index: 1,
                    start: 2,
                    length: 3,
                },
                PartRange {
                    index: 2,
                    start: 0,
                    length: 5,
                },
            ])
        );
        assert_eq!(
            tail_part_ranges(&[10], 3, 4),
            Some(vec![PartRange {
                index: 0,
                start: 3,
                length: 4,
            }])
        );
        assert!(tail_part_ranges(&[10], 10, 1).is_none());
    }

    #[test]
    fn fragmented_mp4_duration_comes_from_tail_index() {
        assert_eq!(fmp4_duration_from_index(&fragmented_mp4_header()), None);
        let mut body = Vec::new();
        body.push(1); // version 1
        body.extend_from_slice(&[0, 0, 0]); // flags
        body.extend_from_slice(&1u32.to_be_bytes()); // reference_ID
        body.extend_from_slice(&90_000u32.to_be_bytes()); // timescale
        body.extend_from_slice(&872_100_000u64.to_be_bytes()); // earliest presentation
        body.extend_from_slice(&0u64.to_be_bytes()); // first_offset
        body.extend_from_slice(&0u16.to_be_bytes()); // reserved
        body.extend_from_slice(&1u16.to_be_bytes()); // reference_count
        body.extend_from_slice(&4_043_048u32.to_be_bytes()); // reference_size
        body.extend_from_slice(&900_000u32.to_be_bytes()); // subsegment_duration
        body.extend_from_slice(&0x8000_0000u32.to_be_bytes()); // flags
        let mut tail = vec![0u8; 100];
        tail.extend_from_slice(&mp4_box(b"sidx", &body));
        assert_eq!(fmp4_duration_from_index(&tail), Some(9700.0));
    }

    #[test]
    fn android_open_ended_media_ranges_are_bounded() {
        assert_eq!(
            super::response_range_limit(None, true),
            Some(4 * 1024 * 1024)
        );
        assert_eq!(super::response_range_limit(None, false), None);
        assert_eq!(
            super::response_range_limit(Some(2 * 1024 * 1024), false),
            Some(2 * 1024 * 1024)
        );
        assert_eq!(
            super::response_range_limit(Some(2 * 1024 * 1024), true),
            Some(2 * 1024 * 1024)
        );
    }

    #[test]
    fn transport_ranges_split_on_telegram_chunk_boundaries() {
        assert_eq!(super::split_aligned_ranges(0, 0, 512 * 1024), vec![]);
        assert_eq!(
            super::split_aligned_ranges(0, 512 * 1024, 512 * 1024),
            vec![(0, 512 * 1024)]
        );
        assert_eq!(
            super::split_aligned_ranges(100, 1024 * 1024, 512 * 1024),
            vec![
                (100, 512 * 1024 - 100),
                (512 * 1024, 512 * 1024),
                (1024 * 1024, 100),
            ]
        );
        assert_eq!(
            super::split_aligned_ranges(512 * 1024 + 7, 10, 512 * 1024),
            vec![(512 * 1024 + 7, 10)]
        );
    }

    #[test]
    fn ranges_cross_part_boundaries_without_restarting_file_offsets() {
        assert_eq!(
            part_ranges(&[5, 4, 6], 3, 11).unwrap(),
            vec![
                PartRange {
                    index: 0,
                    start: 3,
                    length: 2
                },
                PartRange {
                    index: 1,
                    start: 0,
                    length: 4
                },
                PartRange {
                    index: 2,
                    start: 0,
                    length: 3
                },
            ]
        );
        assert_eq!(
            part_ranges(&[5, 4, 6], 9, 14).unwrap(),
            vec![PartRange {
                index: 2,
                start: 0,
                length: 6
            }]
        );
        assert!(part_ranges(&[5, 4], 9, 9).is_none());
        assert!(part_ranges(&[u64::MAX, 1], 0, 1).is_none());
    }

    #[test]
    fn forty_gib_range_crosses_telegram_parts_without_32_bit_truncation() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let sizes = vec![2 * GIB; 24]; // 48 GiB logical movie; 24 physical parts
        let start = 40 * GIB - 128;
        let end = 40 * GIB + 3967; // exactly 4096 requested bytes
        assert_eq!(
            part_ranges(&sizes, start, end).unwrap(),
            vec![
                PartRange {
                    index: 19,
                    start: 2 * GIB - 128,
                    length: 128
                },
                PartRange {
                    index: 20,
                    start: 0,
                    length: 3968
                },
            ]
        );
        let random_seek = 45 * GIB + 123456;
        assert_eq!(
            part_ranges(&sizes, random_seek, random_seek + 65535).unwrap(),
            vec![PartRange {
                index: 22,
                start: GIB + 123456,
                length: 65536
            }],
        );
    }

    #[actix_web::test]
    async fn exact_bytes_survive_transport_chunk_and_file_part_boundaries() {
        let data: [&[u8]; 3] = [b"abcde", b"fghi", b"jklmno"];
        let mut actual = Vec::new();
        for part in part_ranges(&[5, 4, 6], 3, 11).unwrap() {
            let chunks: Vec<Result<Vec<u8>, &'static str>> =
                data[part.index].chunks(2).map(|c| Ok(c.to_vec())).collect();
            let bytes = bounded_chunks(stream::iter(chunks), part.start, Some(part.length));
            futures::pin_mut!(bytes);
            while let Some(chunk) = bytes.next().await {
                actual.extend_from_slice(&chunk.unwrap());
            }
        }
        assert_eq!(actual, b"defghijkl");
    }

    #[actix_web::test]
    async fn truncated_media_is_an_error_not_a_successful_short_body() {
        let source = stream::iter(vec![Ok::<_, &'static str>(b"short".to_vec())]);
        let bytes = bounded_chunks(source, 0, Some(8));
        futures::pin_mut!(bytes);
        assert_eq!(&bytes.next().await.unwrap().unwrap()[..], b"short");
        assert!(bytes.next().await.unwrap().is_err());
    }

    #[actix_web::test]
    async fn telegram_failure_mid_range_propagates_as_http_body_error() {
        let interrupted = stream::iter(vec![
            Ok::<Vec<u8>, &'static str>(b"first".to_vec()),
            Err("Telegram transport interrupted"),
            Ok(b"should never be served".to_vec()),
        ]);
        let response = actix_web::HttpResponse::PartialContent()
            .insert_header(("Content-Length", "10"))
            .streaming(bounded_chunks(interrupted, 0, Some(10)));
        assert!(
            actix_web::body::to_bytes(response.into_body())
                .await
                .is_err(),
            "a failed Telegram download must not look like successful HTTP EOF"
        );
    }

    #[actix_web::test]
    async fn zero_length_ranges_do_not_fetch_transport_data() {
        let source = stream::iter(vec![Err::<Vec<u8>, _>("must not fetch")]);
        let bytes = bounded_chunks(source, 0, Some(0));
        futures::pin_mut!(bytes);
        assert!(bytes.next().await.is_none());
    }
}
