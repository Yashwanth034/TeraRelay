#[path = "logical_stream.rs"]
pub(crate) mod logical_stream;

use crate::commands::utils::resolve_peer;
use crate::commands::TelegramState;
use crate::transcode::TranscodeManager;
use actix_cors::Cors;
use actix_web::{get, web, App, HttpResponse, HttpServer, Responder};
use grammers_client::types::Media;

use std::collections::HashMap;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

/// Holds the per-session streaming token for Actix validation
pub struct StreamTokenData {
    pub token: String,
}

#[derive(serde::Deserialize)]
struct StreamQuery {
    token: Option<String>,
    #[serde(rename = "cacheKey")]
    cache_key: Option<String>,
    #[serde(rename = "expectedSize")]
    expected_size: Option<u64>,
    #[serde(rename = "invalidateOnError")]
    invalidate_on_error: Option<bool>,
    native: Option<bool>,
}

#[get("/subtitle/{file_key}/{stream_index}.vtt")]
async fn serve_subtitle(
    path: web::Path<(String, i32)>,
    query: web::Query<StreamQuery>,
    manager: web::Data<Arc<TranscodeManager>>,
    token_data: web::Data<StreamTokenData>,
) -> impl Responder {
    match &query.token {
        Some(token) if token == &token_data.token => {}
        _ => return HttpResponse::Forbidden().body("Invalid or missing stream token"),
    }

    let (file_key, stream_index) = path.into_inner();
    if stream_index < 0
        || file_key
            .chars()
            .any(|c| !c.is_alphanumeric() && c != '_' && c != '-')
    {
        return HttpResponse::BadRequest().body("Invalid subtitle path");
    }

    let root = manager.cache_root.join("subtitles");
    let file_path = root.join(&file_key).join(format!("{stream_index}.vtt"));
    let safe_path = match file_path.canonicalize() {
        Ok(path) => path,
        Err(_) => return HttpResponse::NotFound().body("Subtitle not found"),
    };
    let safe_root = root.canonicalize().unwrap_or(root);
    if !safe_path.starts_with(&safe_root) {
        return HttpResponse::Forbidden().body("Access denied");
    }

    match std::fs::read(safe_path) {
        Ok(bytes) => HttpResponse::Ok()
            .insert_header(("Content-Type", "text/vtt; charset=utf-8"))
            .insert_header(("Cache-Control", "private, max-age=3600"))
            .body(bytes),
        Err(_) => HttpResponse::NotFound().body("Subtitle not found"),
    }
}

pub fn parse_range_header(header_val: &str, total_size: u64) -> Option<(u64, u64)> {
    if total_size == 0 {
        return None;
    }

    let raw = header_val.trim();
    let value = raw.strip_prefix("bytes=")?;
    if value.contains(',') {
        // Multiple ranges are not supported by this lightweight local server.
        return None;
    }

    let (start_text, end_text) = value.split_once('-')?;
    let start_text = start_text.trim();
    let end_text = end_text.trim();

    if start_text.is_empty() {
        // RFC 7233 suffix-byte-range-spec: "bytes=-N" means the last N bytes.
        let suffix_len = end_text.parse::<u64>().ok()?;
        if suffix_len == 0 {
            return None;
        }
        let suffix_len = suffix_len.min(total_size);
        return Some((total_size - suffix_len, total_size - 1));
    }

    let start = start_text.parse::<u64>().ok()?;
    if start >= total_size {
        return None;
    }

    let end = if end_text.is_empty() {
        total_size - 1
    } else {
        end_text.parse::<u64>().ok()?.min(total_size - 1)
    };

    (start <= end).then_some((start, end))
}

#[cfg(test)]
mod range_tests {
    use super::{parse_range_header, StreamQuery};

    #[test]
    fn windows_drive_streams_can_invalidate_stale_media_references_after_a_failed_range() {
        let enabled =
            actix_web::web::Query::<StreamQuery>::from_query("invalidateOnError=true").unwrap();
        assert_eq!(enabled.0.invalidate_on_error, Some(true));

        let default = actix_web::web::Query::<StreamQuery>::from_query("").unwrap();
        assert_eq!(default.0.invalidate_on_error, None);

        let source = include_str!("server.rs");
        let stream_builder = source
            .rsplit_once("async fn build_logical_stream_response(")
            .unwrap()
            .1
            .split_once("#[actix_web::head")
            .unwrap()
            .0;
        assert!(stream_builder.contains("invalidate_stream_media_on_error"));
        assert!(stream_builder.contains("invalidate_stream_media(media_key)"));

        let handler = source
            .rsplit_once("async fn stream_media_inner(")
            .unwrap()
            .1;
        let refresh = handler
            .find("refresh_aliases")
            .expect("Windows playback loads saved shared-channel aliases");
        let resolve = handler.find("resolve_peer(").expect("peer resolution");
        assert!(refresh < resolve);
        assert!(handler.contains("#[cfg(target_os = \"windows\")]"));

        let drive = include_str!("drive_mount.rs");
        let legacy_reader = drive
            .rsplit_once("fn fetch_stream_range(")
            .unwrap()
            .1
            .split_once("fn fetch_encrypted_plain_chunk(")
            .unwrap()
            .0;
        let v2_reader = drive
            .rsplit_once("fn fetch_v2_plain_crypto_chunk(")
            .unwrap()
            .1
            .split_once("fn fetch_remote_block(")
            .unwrap()
            .0;
        for reader in [legacy_reader, v2_reader] {
            assert!(reader.contains("if cfg!(target_os = \"windows\")"));
            assert!(reader.contains("\"&invalidateOnError=true\""));
        }
    }

    #[test]
    fn parses_closed_range() {
        assert_eq!(parse_range_header("bytes=100-199", 1_000), Some((100, 199)));
    }

    #[test]
    fn parses_open_ended_range() {
        assert_eq!(parse_range_header("bytes=900-", 1_000), Some((900, 999)));
    }

    #[test]
    fn parses_suffix_range() {
        assert_eq!(parse_range_header("bytes=-100", 1_000), Some((900, 999)));
        assert_eq!(parse_range_header("bytes=-5000", 1_000), Some((0, 999)));
    }

    #[test]
    fn clamps_end_to_file_size() {
        assert_eq!(
            parse_range_header("bytes=950-5000", 1_000),
            Some((950, 999))
        );
    }

    #[test]
    fn rejects_invalid_or_unsatisfiable_ranges() {
        assert_eq!(parse_range_header("bytes=1000-", 1_000), None);
        assert_eq!(parse_range_header("bytes=200-100", 1_000), None);
        assert_eq!(parse_range_header("bytes=-0", 1_000), None);
        assert_eq!(parse_range_header("bytes=0-1,4-5", 1_000), None);
        assert_eq!(parse_range_header("items=0-1", 1_000), None);
        assert_eq!(parse_range_header("bytes=0-1", 0), None);
    }

    #[test]
    fn mp4_http_media_preserves_private_range_cache_until_decoder_fix() {
        use super::logical_stream::media_stream_cache_control;

        assert_eq!(
            media_stream_cache_control("video/mp4"),
            "private, max-age=120"
        );
        assert_eq!(
            media_stream_cache_control("VIDEO/MP4"),
            "private, max-age=120"
        );
        assert_eq!(
            media_stream_cache_control("video/mp4; codecs=avc1"),
            "private, max-age=120"
        );
        for other in [
            "video/x-matroska",
            "video/webm",
            "image/jpeg",
            "application/pdf",
            "application/octet-stream",
        ] {
            assert_eq!(
                media_stream_cache_control(other),
                "private, max-age=120",
                "unrelated media cannot lose its cache policy"
            );
        }
    }

    #[test]
    fn invalid_signed_telegram_sizes_fail_before_http_streaming() {
        assert_eq!(super::checked_stream_document_size(0_i64).unwrap(), 0);
        assert_eq!(super::checked_stream_document_size(8192_i64).unwrap(), 8192);
        assert_eq!(
            super::checked_stream_document_size(i64::MAX).unwrap(),
            i64::MAX as u64
        );
        assert!(super::checked_stream_document_size(-1_i64).is_err());
        assert!(super::checked_stream_document_size(i64::MIN).is_err());

        let source = include_str!("server.rs");
        let shared = source
            .rsplit_once("pub fn build_media_response(")
            .unwrap()
            .1
            .split_once("struct LogicalStreamMedia")
            .unwrap()
            .0;
        let parts = source
            .rsplit_once("async fn resolve_stream_media(")
            .unwrap()
            .1
            .split_once("fn build_logical_stream_response(")
            .unwrap()
            .0;
        let video = source
            .rsplit_once("fn build_logical_stream_response(")
            .unwrap()
            .1
            .split_once("logical_stream::range_response_with_fmp4_duration(")
            .unwrap()
            .0;
        for section in [shared, parts, video] {
            assert!(
                !section.contains("size() as u64")
                    && section.contains("checked_stream_document_size("),
                "all streaming routes must reject negative Telegram sizes before casting"
            );
        }
    }

    #[test]
    fn cdn_seek_chunk_index_must_reject_i32_overflow() {
        const CHUNK_BYTES: u64 = 65_536;
        assert_eq!(super::checked_cdn_seek_chunk_index(0).unwrap(), 0);
        assert_eq!(
            super::checked_cdn_seek_chunk_index(CHUNK_BYTES * 8).unwrap(),
            8
        );
        assert_eq!(
            super::checked_cdn_seek_chunk_index(i32::MAX as u64 * CHUNK_BYTES).unwrap(),
            i32::MAX
        );
        assert!(
            super::checked_cdn_seek_chunk_index((i32::MAX as u64 + 1) * CHUNK_BYTES).is_err(),
            "large Telegram seek offsets cannot wrap into an earlier download chunk"
        );
        assert!(super::checked_cdn_seek_chunk_index(u64::MAX).is_err());
        let source = include_str!("server.rs");
        let route = source
            .rsplit_once("pub fn build_media_response(")
            .unwrap()
            .1
            .split_once("struct LogicalStreamMedia")
            .unwrap()
            .0;
        assert!(
            route.contains("checked_cdn_seek_chunk_index(cdn_aligned_start)")
                && !route.contains("(cdn_aligned_start / CHUNK_SIZE as u64) as i32"),
            "direct HTTP range streaming must use checked Telegram chunk indices"
        );
    }

    #[test]
    fn stream_cors_exposes_range_headers_to_webview() {
        let source = include_str!("server.rs");
        let cors = source
            .rsplit_once("let cors = Cors::default()")
            .unwrap()
            .1
            .split_once("App::new()")
            .unwrap()
            .0;
        assert!(
            cors.contains("expose_headers") && cors.contains("Content-Range"),
            "the WebView must be able to read Content-Range on authenticated media responses"
        );
        assert!(
            cors.contains("Accept-Ranges"),
            "the WebView must be able to read Accept-Ranges before issuing seeks"
        );
    }

    #[test]
    fn stream_native_hint_must_use_a_serde_boolean_literal() {
        let valid = actix_web::web::Query::<StreamQuery>::from_query("token=test&native=true")
            .expect("native=true is valid for Option<bool>");
        assert_eq!(valid.0.native, Some(true));
        assert!(
            actix_web::web::Query::<StreamQuery>::from_query("token=test&native=1").is_err(),
            "native=1 must be rejected by the query extractor; callers must send native=true"
        );
    }

    #[test]
    fn every_player_uses_the_bounded_shared_telegram_fetch() {
        let source = include_str!("server.rs");
        let builder = source
            .rsplit_once("async fn build_logical_stream_response(")
            .unwrap()
            .1
            .split_once("#[actix_web::head")
            .unwrap()
            .0;
        let helper = source
            .rsplit_once("async fn fetch_stream_piece(")
            .unwrap()
            .1
            .split_once("async fn fill_cache_window(")
            .unwrap()
            .0;
        let permit_acquirer = source
            .rsplit_once("async fn acquire_stream_permit()")
            .unwrap()
            .1
            .split_once("/// Prefetch only when there is spare capacity")
            .unwrap()
            .0;

        assert!(
            !builder.contains("build_native_logical_stream_response"),
            "native players must not bypass the bounded fetch path"
        );
        assert!(
            builder.contains("fetch_stream_piece("),
            "VLC/mpv and the WebView must share the same bounded Telegram fetch"
        );
        assert!(
            helper.contains("acquire_stream_permit().await?")
                && helper.contains("try_acquire_prefetch_permit()")
                && permit_acquirer.contains("stream_download_permits()"),
            "every getFile call must share one bounded permit pool so playback cannot trip FLOOD_WAIT"
        );
        assert!(
            helper.contains("STREAM_DOWNLOAD_ATTEMPTS"),
            "a transient transport failure must retry instead of closing the player"
        );
    }

    #[test]
    fn stream_response_carries_full_fmp4_duration_to_webview() {
        let source = include_str!("server.rs");
        let builder = source
            .rsplit_once("fn build_logical_stream_response(")
            .unwrap()
            .1
            .split_once("#[get(\"/stream")
            .unwrap()
            .0;
        let route = source.rsplit_once("async fn stream_media(").unwrap().1;
        assert!(
            route.contains("document.duration()"),
            "the authenticated stream must use Telegram's full document duration"
        );
        assert!(
            builder.contains("range_response_with_fmp4_duration("),
            "the stream response must patch fragmented MP4 duration metadata"
        );
    }

    #[test]
    fn stream_response_probes_tail_index_for_full_duration() {
        let source = include_str!("server.rs");
        let builder = source
            .rsplit_once("fn build_logical_stream_response(")
            .unwrap()
            .1
            .split_once("#[get(\"/stream")
            .unwrap()
            .0;
        let helper = source
            .rsplit_once("async fn probe_fragmented_mp4_duration(")
            .unwrap()
            .1
            .split_once("async fn build_logical_stream_response(")
            .unwrap()
            .0;
        assert!(
            helper.contains("fmp4_duration_from_index("),
            "Telegram's document duration is absent for fragmented uploads; read the tail index"
        );
        assert!(
            helper.contains("TAIL_INDEX_WINDOW"),
            "the tail probe must stay bounded so cold playback does not wait for a full download"
        );
        assert!(
            helper.contains("tail_part_ranges("),
            "stacked videos must read the tail index from the final part, not the first"
        );
        assert!(
            builder.contains("probe_fragmented_mp4_duration("),
            "the stream response must use the tail index before sending fMP4 headers"
        );
    }

    #[test]
    fn fragmented_duration_probe_result_is_reused_for_later_ranges() {
        let key = "test-fragmented-duration-cache-key";
        assert_eq!(super::cached_fmp4_duration(key), None);
        super::remember_fmp4_duration(key, Some(9713.375));
        assert_eq!(super::cached_fmp4_duration(key), Some(Some(9713.375)));

        let miss = "test-regular-mp4-no-tail-index";
        super::remember_fmp4_duration(miss, None);
        assert_eq!(
            super::cached_fmp4_duration(miss),
            Some(None),
            "a failed tail probe must not be repeated for every range request"
        );
    }

    #[test]
    fn single_document_http_stream_uses_error_propagating_range_guard() {
        // Integration contract: the regular document/photo HTTP response
        // must use the same byte-bounded, fallible stream path as logical
        // multi-part media, not treat an incomplete Telegram read as EOF.
        let source = include_str!("server.rs");
        let direct = source
            .rsplit_once("pub fn build_media_response(")
            .unwrap()
            .1
            .split_once("struct LogicalStreamMedia")
            .unwrap()
            .0;
        assert!(
            direct.contains("logical_stream::bounded_chunks("),
            "single-document stream must propagate download errors and short bodies"
        );
    }
}

#[cfg(test)]
mod disposition_tests {
    use super::attachment_content_disposition;
    use actix_web::http::header::HeaderValue;

    #[test]
    fn ordinary_download_name_retains_compatible_ascii_fallback() {
        let header = attachment_content_disposition("report (final).pdf");
        assert_eq!(
            header,
            "attachment; filename=\"report (final).pdf\"; filename*=UTF-8''report%20%28final%29.pdf"
        );
        HeaderValue::from_str(&header).unwrap();
    }

    #[test]
    fn malicious_and_utf8_filenames_cannot_inject_response_headers() {
        let filename = "report\"; filename=evil\r\nX-Forged:yes/\\doc.txt";
        let header = attachment_content_disposition(filename);
        HeaderValue::from_str(&header).unwrap();
        assert!(header.starts_with("attachment; filename=\""));
        assert!(!header.contains('\r'));
        assert!(!header.contains('\n'));
        assert!(!header.contains("filename=evil"));
        assert!(!header.contains("X-Forged:"));
        assert!(!header.contains("/\\"));
        assert!(header.contains("filename*=UTF-8''"));
        assert!(header.contains("%22%3B"));
        assert!(header.contains("%3D"));
        assert_eq!(
            attachment_content_disposition(""),
            "attachment; filename=\"download\"; filename*=UTF-8''download"
        );

        let unicode = attachment_content_disposition("日本語.txt");
        assert!(unicode.contains("filename*=UTF-8''%E6%97%A5%E6%9C%AC%E8%AA%9E.txt"));
        HeaderValue::from_str(&unicode).unwrap();
    }
}

/// Format a filename as a safe ASCII fallback and an RFC 5987 UTF-8 value.
/// Never interpolate untrusted filenames directly into HTTP header syntax.
fn attachment_content_disposition(filename: &str) -> String {
    use std::fmt::Write;

    // Reject path separators and control characters as download-name content.
    let clean: String = filename
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '/' | '\\') {
                '_'
            } else {
                ch
            }
        })
        .collect();
    let clean = if clean.trim().is_empty() {
        "download"
    } else {
        clean.as_str()
    };

    let fallback: String = clean
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, ' ' | '.' | '_' | '-' | '(' | ')') {
                ch
            } else {
                '_'
            }
        })
        .collect();

    let mut encoded = String::with_capacity(clean.len());
    for byte in clean.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            write!(&mut encoded, "%{byte:02X}").expect("writing to String cannot fail");
        }
    }
    format!("attachment; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
}

/// Extra headers to inject into streaming responses (e.g. Cache-Control, Content-Disposition).
pub struct StreamingExtras {
    pub extra_headers: Vec<(&'static str, String)>,
    pub log_label: &'static str,
}

// Telegram document sizes are signed. A negative value is invalid
// metadata, not a multi-exabyte HTTP Content-Length or video part size.
fn checked_stream_document_size<T: TryInto<u64>>(size: T) -> Result<u64, &'static str> {
    size.try_into()
        .map_err(|_| "Invalid Telegram document size")
}

// Grammers indexes 64 KiB chunks with a signed 32-bit offset. Never wrap
// a large HTTP byte-range seek into an unrelated download chunk.
fn checked_cdn_seek_chunk_index(offset: u64) -> Result<i32, &'static str> {
    i32::try_from(offset / 65_536)
        .map_err(|_| "Requested media offset exceeds Telegram download limits")
}

/// Build a streaming HTTP response for a Telegram media file with optional byte-range support.
/// This is the single shared implementation used by the streaming server, REST API, and share routes.
pub fn build_media_response(
    client: &grammers_client::Client,
    media: &Media,
    req: &actix_web::HttpRequest,
    mime: &str,
    filename: Option<&str>,
    extras: StreamingExtras,
) -> HttpResponse {
    let size = match media {
        Media::Document(d) => match checked_stream_document_size(d.size()) {
            Ok(size) => Some(size),
            Err(message) => return HttpResponse::BadGateway().body(message),
        },
        // Telegram photos don't expose one stable document size through this
        // media abstraction. Stream them chunked instead of advertising
        // Content-Length: 0, which makes browsers treat the response as empty.
        Media::Photo(_) => None,
        _ => None,
    };

    // Parse a single HTTP byte range. Invalid/unsatisfiable ranges must return
    // 416 rather than silently falling back to a full 200 response; PDF.js and
    // media elements rely on this distinction while seeking.
    let mut start_byte = 0u64;
    let mut end_byte = size.map(|value| value.saturating_sub(1)).unwrap_or(0);
    let mut is_range = false;

    if let (Some(total_size), Some(range_header)) =
        (size, req.headers().get(actix_web::http::header::RANGE))
    {
        let range_str = match range_header.to_str() {
            Ok(value) => value,
            Err(_) => {
                return HttpResponse::RangeNotSatisfiable()
                    .insert_header(("Content-Range", format!("bytes */{}", total_size)))
                    .insert_header(("Accept-Ranges", "bytes"))
                    .finish();
            }
        };

        match parse_range_header(range_str, total_size) {
            Some((start, end)) => {
                start_byte = start;
                end_byte = end;
                is_range = true;
            }
            None => {
                return HttpResponse::RangeNotSatisfiable()
                    .insert_header(("Content-Range", format!("bytes */{}", total_size)))
                    .insert_header(("Accept-Ranges", "bytes"))
                    .finish();
            }
        }
    }

    let content_length = size.map(|total_size| {
        if is_range {
            end_byte - start_byte + 1
        } else {
            total_size
        }
    });

    // Chunk alignment for Telegram's upload.getFile offset requirement.
    //
    // CRITICAL: Without the `precise` flag (which grammers-client does not
    // expose), Telegram may route the request through a CDN that rounds the
    // offset down to a CDN chunk boundary (commonly 512 KB = 524288 bytes).
    // If our requested offset is not aligned to this boundary, the CDN
    // silently returns data starting from the rounded-down position.
    //
    // Example: requesting offset 111935488 (213.48 × 512 KB) gets rounded
    // to 111673344 (213 × 512 KB), introducing a 262 KB shift. This
    // misalignment accumulates across successive Range requests and
    // eventually corrupts the MP4 box parsing (triggering the "ORrI" error).
    //
    // Fix: always align to 512 KB boundaries, then slice off the leading
    // bytes to serve the exact byte range the client requested.
    let mut download_iter = client.iter_download(media);
    let mut bytes_to_skip: usize = 0;

    if start_byte > 0 {
        /// MTProto chunk size (must be divisible by grammers' MIN_CHUNK_SIZE).
        /// 65536 is safe — it is the default and widely tested.
        const CHUNK_SIZE: i32 = 65536;
        /// Telegram CDN alignment boundary. 512 KB is the largest observed
        /// CDN chunk size; aligning to this boundary prevents ANY rounding.
        const CDN_ALIGNMENT: u64 = 524288; // 512 KB

        // 1) Round the requested start down to a CDN-safe boundary.
        let cdn_aligned_start = (start_byte / CDN_ALIGNMENT) * CDN_ALIGNMENT;

        // 2) Compute how many 64 KB chunks to skip to reach that boundary.
        let chunk_index = match checked_cdn_seek_chunk_index(cdn_aligned_start) {
            Ok(index) => index,
            Err(message) => return HttpResponse::BadGateway().body(message),
        };

        // Always set chunk size for predictable download behaviour.
        download_iter = download_iter.chunk_size(CHUNK_SIZE);
        if chunk_index > 0 {
            download_iter = download_iter.skip_chunks(chunk_index);
        }

        // 3) Leading bytes between the CDN-aligned offset and the client's
        //    actual requested start must be discarded.
        bytes_to_skip = (start_byte - cdn_aligned_start) as usize;

        // Safety: cdn_aligned_start ≤ start_byte by construction.
        debug_assert!(
            cdn_aligned_start <= start_byte,
            "CDN alignment invariant violated: aligned {} > requested {}",
            cdn_aligned_start,
            start_byte
        );

        log::debug!(
            "Range alignment: requested={}, cdn_aligned={}, chunk_index={}, bytes_to_skip={}",
            start_byte,
            cdn_aligned_start,
            chunk_index,
            bytes_to_skip,
        );
    }

    // Convert Grammers' fallible download iterator into the same bounded
    // byte stream used by logical multi-part media. That shared path
    // propagates Telegram errors and incomplete bodies instead of treating
    // them as a clean EOF after advertising Content-Length.
    let label = extras.log_label;
    let source = futures::stream::unfold(Some(download_iter), move |download| async move {
        let mut download = download?;
        match download.next().await {
            Ok(Some(data)) => Some((Ok(data), Some(download))),
            Ok(None) => None,
            Err(error) => {
                log::error!("{} stream error: {}", label, error);
                Some((Err(error), None))
            }
        }
    });
    let stream = logical_stream::bounded_chunks(source, bytes_to_skip as u64, content_length);

    let mut resp = if is_range {
        let total_size = size.expect("range responses require a known size");
        let mut r = HttpResponse::PartialContent();
        r.insert_header((
            "Content-Range",
            format!("bytes {}-{}/{}", start_byte, end_byte, total_size),
        ));
        if let Some(content_length) = content_length {
            r.insert_header(("Content-Length", content_length.to_string()));
        }
        r
    } else {
        let mut r = HttpResponse::Ok();
        if let Some(content_length) = content_length {
            r.insert_header(("Content-Length", content_length.to_string()));
        }
        r
    };

    resp.insert_header(("Content-Type", mime.to_owned()));
    resp.insert_header(("Accept-Ranges", "bytes"));

    if let Some(fname) = filename {
        resp.insert_header(("Content-Disposition", attachment_content_disposition(fname)));
    }

    for (key, val) in &extras.extra_headers {
        resp.insert_header((*key, val.clone()));
    }
    if *req.method() == actix_web::http::Method::HEAD {
        return resp.finish();
    }
    // Keep caller-specific download/share headers intact. The authenticated
    // /stream path applies its bounded private cache policy separately.
    resp.streaming(stream)
}

type StreamMediaKey = (bool, i64, i32);

struct LogicalStreamMedia {
    parts: Vec<Media>,
    mime: String,
    key: StreamMediaKey,
}

struct CachedStreamMedia {
    parts: Vec<Media>,
    mime: String,
    created: std::time::Instant,
}

const STREAM_MEDIA_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(600);

fn stream_media_cache(
) -> &'static std::sync::Mutex<std::collections::HashMap<StreamMediaKey, CachedStreamMedia>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<StreamMediaKey, CachedStreamMedia>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn stream_parts_total(parts: &[Media]) -> Option<u64> {
    parts.iter().try_fold(0u64, |sum, part| match part {
        Media::Document(document) => u64::try_from(document.size())
            .ok()
            .and_then(|size| sum.checked_add(size)),
        _ => Some(sum),
    })
}

/// Resolving media requires a Telegram API round trip. Video players open
/// several range connections (probe, tail index, seeks) and doing that work per
/// request repeatedly trips FLOOD_WAIT, stalling playback for tens of seconds.
/// Cache the resolved document handles so only the first request after a
/// restart pays for metadata resolution.
fn cached_stream_media(
    key: StreamMediaKey,
    expected: Option<(usize, u64)>,
) -> Option<(Vec<Media>, String)> {
    let mut cache = stream_media_cache().lock().ok()?;
    cache.retain(|_, entry| entry.created.elapsed() < STREAM_MEDIA_CACHE_TTL);
    let entry = cache.get(&key)?;
    if let Some((part_count, total_size)) = expected {
        if entry.parts.len() != part_count || stream_parts_total(&entry.parts)? != total_size {
            return None;
        }
    }
    Some((entry.parts.clone(), entry.mime.clone()))
}

fn remember_stream_media(media: &LogicalStreamMedia) {
    if let Ok(mut cache) = stream_media_cache().lock() {
        if cache.len() >= 32 && !cache.contains_key(&media.key) {
            if let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, entry)| entry.created)
                .map(|(key, _)| *key)
            {
                cache.remove(&oldest);
            }
        }
        cache.insert(
            media.key,
            CachedStreamMedia {
                parts: media.parts.clone(),
                mime: media.mime.clone(),
                created: std::time::Instant::now(),
            },
        );
    }
}

pub(crate) fn invalidate_stream_media(key: StreamMediaKey) {
    if let Ok(mut cache) = stream_media_cache().lock() {
        cache.remove(&key);
    }
}

fn stream_resolve_locks() -> &'static tokio::sync::Mutex<
    std::collections::HashMap<StreamMediaKey, std::sync::Arc<tokio::sync::Mutex<()>>>,
> {
    static LOCKS: std::sync::OnceLock<
        tokio::sync::Mutex<
            std::collections::HashMap<StreamMediaKey, std::sync::Arc<tokio::sync::Mutex<()>>>,
        >,
    > = std::sync::OnceLock::new();
    LOCKS.get_or_init(Default::default)
}

/// Concurrent range requests for the same video must wait for a single resolve
/// instead of each issuing its own `messages.getMessages` call.
async fn lock_stream_media(key: StreamMediaKey) -> tokio::sync::OwnedMutexGuard<()> {
    let lock = {
        let mut locks = stream_resolve_locks().lock().await;
        if locks.len() > 64 {
            locks.retain(|_, lock| std::sync::Arc::strong_count(lock) > 1);
        }
        locks.entry(key).or_default().clone()
    };
    lock.lock_owned().await
}

async fn resolve_stream_media(
    client: &grammers_client::Client,
    peer: &grammers_client::types::Peer,
    db: &crate::db::DbConnection,
    cache: &logical_stream::PartCache,
    folder_id: Option<i64>,
    message_id: i32,
) -> Result<LogicalStreamMedia, String> {
    // Peer kind and ID keep channels and each Saved Messages account distinct.
    let peer_key = match peer {
        grammers_client::types::Peer::Channel(channel) => (true, channel.raw.id, message_id),
        grammers_client::types::Peer::User(user) => (false, user.raw.id(), message_id),
        _ => return Err("Unsupported streaming peer".to_string()),
    };
    let manifest = if let Some(backing_id) = folder_id {
        let conn = db.lock().map_err(|_| "DB poisoned".to_string())?;
        match crate::commands::logical_channels::logical_channel_id_for_backing(&conn, backing_id)?
        {
            Some(logical_id) => crate::commands::logical_files::cached_manifest_for_first_message(
                &conn,
                &logical_id,
                i64::from(message_id),
            )?,
            None => None,
        }
    } else {
        None
    };
    let expected = manifest
        .as_ref()
        .map(|manifest| (manifest.chunks.len(), manifest.total_size));
    if let Some((parts, mime)) = cached_stream_media(peer_key, expected) {
        return Ok(LogicalStreamMedia {
            parts,
            mime,
            key: peer_key,
        });
    }
    let resolve_guard = lock_stream_media(peer_key).await;
    if let Some((parts, mime)) = cached_stream_media(peer_key, expected) {
        return Ok(LogicalStreamMedia {
            parts,
            mime,
            key: peer_key,
        });
    }
    let cached = if manifest.is_none() {
        cache.get(peer_key)
    } else {
        None
    };
    let ids: Vec<i32> = if let Some(manifest) = &manifest {
        manifest
            .chunks
            .iter()
            .map(|chunk| {
                i32::try_from(chunk.message_id).map_err(|_| "Invalid stored chunk ID".to_string())
            })
            .collect::<Result<_, _>>()?
    } else if let Some(cached) = &cached {
        cached.ids.clone()
    } else {
        crate::commands::fs::resolve_parts(client, peer, message_id, true).await?
    };
    let messages = crate::commands::fs::get_messages_in_batches(client, peer, &ids)
        .await
        .map_err(|e| {
            cache.invalidate(peer_key);
            e.to_string()
        })?;
    let mut messages: std::collections::HashMap<_, _> = messages
        .into_iter()
        .flatten()
        .map(|message| (message.id(), message))
        .collect();
    let mut parts = Vec::with_capacity(ids.len());
    let mut original_name = manifest.as_ref().map(|m| m.original_name.clone());
    let mut total_size = 0u64;
    let mut metadata = Vec::with_capacity(ids.len());
    for (index, id) in ids.iter().enumerate() {
        let message = messages.remove(id).ok_or_else(|| {
            cache.invalidate(peer_key);
            format!("Stored video part {} is missing", id)
        })?;
        let media = message.media().ok_or_else(|| {
            cache.invalidate(peer_key);
            format!("Video part {} has no media", id)
        })?;
        if let Media::Document(document) = &media {
            let size = checked_stream_document_size(document.size())
                .map_err(|error| format!("Video part {id}: {error}"))?;
            let stored_name = if message.text().is_empty() {
                document.name()
            } else {
                message.text()
            };
            metadata.push((size, stored_name.to_string()));
            total_size = total_size.checked_add(size).ok_or("Video size overflow")?;
            if let Some(manifest) = &manifest {
                if manifest.chunks[index].size != size {
                    return Err(format!(
                        "Stored video part {} size does not match its manifest",
                        id
                    ));
                }
            }
            if original_name.is_none() {
                let name = if message.text().is_empty() {
                    document.name()
                } else {
                    message.text()
                };
                original_name = Some(
                    crate::commands::fs::parse_part_name(name)
                        .map(|(base, _, _, _)| base)
                        .unwrap_or(name)
                        .to_string(),
                );
            }
        } else if ids.len() > 1 || manifest.is_some() {
            return Err("Multipart video contains a non-document part".to_string());
        }
        parts.push(media);
    }
    if parts.is_empty() {
        return Err("Video message not found".to_string());
    }
    if let Some(manifest) = &manifest {
        if total_size != manifest.total_size {
            return Err("Stored video size does not match its manifest".to_string());
        }
    }
    if let Some(cached) = cached {
        if cached.metadata != metadata {
            cache.invalidate(peer_key);
            // One fresh resolution handles renamed/replaced parts without
            // leaving the browser stuck with stale part IDs.
            drop(resolve_guard);
            return Box::pin(resolve_stream_media(
                client, peer, db, cache, folder_id, message_id,
            ))
            .await;
        }
    } else if manifest.is_none() && ids.len() > 1 {
        cache.insert(peer_key, ids, metadata);
    }
    // Split documents can have an opaque Telegram MIME type. Recover the
    // original container from the manifest/name, without exposing part suffixes.
    let mime = manifest
        .as_ref()
        .and_then(|m| m.mime_type.clone())
        .filter(|m| m != "application/octet-stream")
        .or_else(|| {
            original_name
                .as_ref()
                .and_then(|name| mime_guess::from_path(name).first_raw().map(str::to_string))
        })
        .unwrap_or_else(|| mime_type_from_media(&parts[0]));
    let media = LogicalStreamMedia {
        parts,
        mime,
        key: peer_key,
    };
    remember_stream_media(&media);
    drop(resolve_guard);
    Ok(media)
}

const TAIL_INDEX_WINDOW: u64 = 8 * 1024 * 1024;
const TAIL_INDEX_CHUNK_SIZE: i32 = 512 * 1024;
static FMP4_DURATION_CACHE: OnceLock<std::sync::Mutex<HashMap<String, Option<f64>>>> =
    OnceLock::new();

/// `Some(None)` means "already probed and this file has no usable index"; it
/// must be remembered too, or every later range request would re-read 8 MiB.
fn cached_fmp4_duration(key: &str) -> Option<Option<f64>> {
    FMP4_DURATION_CACHE
        .get_or_init(Default::default)
        .lock()
        .ok()?
        .get(key)
        .copied()
}

fn remember_fmp4_duration(key: &str, duration_secs: Option<f64>) {
    if let Ok(mut cache) = FMP4_DURATION_CACHE.get_or_init(Default::default).lock() {
        cache.insert(key.to_string(), duration_secs);
    }
}

async fn probe_fragmented_mp4_duration(
    client: &grammers_client::Client,
    media: &LogicalStreamMedia,
    sizes: &[u64],
) -> Option<f64> {
    use futures::StreamExt;
    if media.parts.is_empty()
        || !media
            .parts
            .iter()
            .all(|part| matches!(part, Media::Document(_)))
    {
        return None;
    }
    let total = sizes
        .iter()
        .try_fold(0u64, |sum, size| sum.checked_add(*size))?;
    if total == 0 {
        return None;
    }
    // Most MP4 uploads are regular files whose leading moov already carries the
    // real duration. Read a small prefix first; only fragmented files need the
    // 8 MiB tail index.
    if let Some(Media::Document(document)) = media.parts.first() {
        const HEAD_PROBE: u64 = 512 * 1024;
        let mut head = Vec::new();
        let mut download = client.iter_download(document).chunk_size(HEAD_PROBE as i32);
        while (head.len() as u64) < HEAD_PROBE.min(sizes.first().copied().unwrap_or(HEAD_PROBE)) {
            match download.next().await {
                Ok(Some(bytes)) => head.extend_from_slice(&bytes),
                _ => break,
            }
        }
        if let Some(seconds) = logical_stream::mp4_duration_from_moov(&head) {
            return Some(seconds);
        }
    }
    let start = total.saturating_sub(TAIL_INDEX_WINDOW);
    let length = total - start;
    let chunk_size = TAIL_INDEX_CHUNK_SIZE as u64;
    let ranges = logical_stream::tail_part_ranges(sizes, start, length)?;
    let mut bytes = Vec::with_capacity(length as usize);
    for range in ranges {
        let skip_chunks = match i32::try_from(range.start / chunk_size) {
            Ok(value) => value,
            Err(_) => return None,
        };
        let download = client
            .iter_download(&media.parts[range.index])
            .chunk_size(TAIL_INDEX_CHUNK_SIZE)
            .skip_chunks(skip_chunks);
        let source = futures::stream::unfold(Some(download), |download| async move {
            let mut download = download?;
            match download.next().await {
                Ok(Some(bytes)) => Some((Ok(bytes), Some(download))),
                Ok(None) => None,
                Err(error) => Some((Err(error), None)),
            }
        });
        let bounded =
            logical_stream::bounded_chunks(source, range.start % chunk_size, Some(range.length));
        futures::pin_mut!(bounded);
        while let Some(chunk) = bounded.next().await {
            match chunk {
                Ok(chunk) => bytes.extend_from_slice(&chunk),
                Err(_) => return None,
            }
        }
    }
    logical_stream::fmp4_duration_from_index(&bytes)
}

/// Telegram treats a burst of parallel `getFile` calls as abuse; the resulting
/// FLOOD_WAIT stalls every player sharing the session. One process-wide permit
/// pool bounds playback fetches across all concurrent range requests.
fn stream_download_permits() -> &'static std::sync::Arc<tokio::sync::Semaphore> {
    static PERMITS: std::sync::OnceLock<std::sync::Arc<tokio::sync::Semaphore>> =
        std::sync::OnceLock::new();
    PERMITS.get_or_init(|| {
        std::sync::Arc::new(tokio::sync::Semaphore::new(STREAM_DOWNLOAD_CONCURRENCY))
    })
}

/// Reserve permits for user-facing range reads.
async fn acquire_stream_permit() -> Result<tokio::sync::OwnedSemaphorePermit, String> {
    stream_download_permits()
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| "Playback download limiter closed".to_string())
}

/// Prefetch only when there is spare capacity so it never starves an active
/// range request (which would make seeks feel stuck).
fn try_acquire_prefetch_permit() -> Option<tokio::sync::OwnedSemaphorePermit> {
    let sem = stream_download_permits();
    if sem.available_permits() < 2 {
        return None;
    }
    sem.clone().try_acquire_owned().ok()
}

/// Live playback responses. Background Telegram scans check this so a movie
/// does not compete with manifest discovery for the same account session.
static ACTIVE_PLAYBACKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub(crate) fn playback_active() -> bool {
    ACTIVE_PLAYBACKS.load(std::sync::atomic::Ordering::Relaxed) > 0
}

struct ActivePlayback;

impl ActivePlayback {
    fn begin() -> Self {
        ACTIVE_PLAYBACKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self
    }
}

impl Drop for ActivePlayback {
    fn drop(&mut self) {
        ACTIVE_PLAYBACKS.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

const STREAM_CHUNK_SIZE: u64 = 524_288;
const STREAM_DOWNLOAD_ATTEMPTS: u32 = 3;
// Bounded global concurrency: enough to keep a fast link busy, low enough to
// avoid Telegram FLOOD_WAIT (which stalls playback for tens of seconds).
// Multiple VLC range connections share this pool.
const STREAM_DOWNLOAD_CONCURRENCY: usize = 2;
const PARALLEL_STREAM_CHUNKS: usize = STREAM_DOWNLOAD_CONCURRENCY;
const PARALLEL_CACHE_CHUNKS: usize = STREAM_DOWNLOAD_CONCURRENCY;
const MAX_CACHED_READ: u64 = 4 * 1024 * 1024;
const STREAM_CHUNK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

fn stream_error(message: impl Into<String>) -> actix_web::Error {
    actix_web::error::ErrorBadGateway(message.into())
}

#[derive(Clone, Copy)]
enum StreamPriority {
    Foreground,
    Prefetch,
}

/// Fetch one Telegram-aligned piece in order, retrying transient transport
/// failures instead of terminating the HTTP body (which closes the player).
async fn fetch_stream_piece(
    client: &grammers_client::Client,
    part: &Media,
    piece_start: u64,
    piece_len: u64,
    priority: StreamPriority,
) -> Result<Vec<u8>, String> {
    let chunk_index = i32::try_from(piece_start / STREAM_CHUNK_SIZE)
        .map_err(|_| "Video offset is too large".to_string())?;
    let mut last_error: Option<String> = None;
    for attempt in 1..=STREAM_DOWNLOAD_ATTEMPTS {
        let permit = match priority {
            StreamPriority::Foreground => acquire_stream_permit().await?,
            StreamPriority::Prefetch => match try_acquire_prefetch_permit() {
                Some(permit) => permit,
                None => return Err("prefetch yielded to active playback".to_string()),
            },
        };
        let mut download = client
            .iter_download(part)
            .chunk_size(STREAM_CHUNK_SIZE as i32)
            .skip_chunks(chunk_index);
        let mut skip = piece_start % STREAM_CHUNK_SIZE;
        let mut remaining = piece_len;
        let mut data = Vec::with_capacity(piece_len as usize);
        let mut failed: Option<String> = None;
        while remaining > 0 {
            // Telegram can stall a download indefinitely (FLOOD_WAIT retries,
            // dead sockets). Never let one piece hold a stream task forever:
            // a bounded wait retries, then ends the response so the player can
            // reconnect and the permit is released.
            let chunk = tokio::time::timeout(STREAM_CHUNK_TIMEOUT, download.next()).await;
            match chunk {
                Ok(Ok(Some(bytes))) => {
                    let leading = skip.min(bytes.len() as u64) as usize;
                    skip -= leading as u64;
                    let available = bytes.len() - leading;
                    let take = remaining.min(available as u64) as usize;
                    data.extend_from_slice(&bytes[leading..leading + take]);
                    remaining -= take as u64;
                }
                Ok(Ok(None)) => break,
                Ok(Err(error)) => {
                    failed = Some(error.to_string());
                    break;
                }
                Err(_) => {
                    failed = Some("Telegram download timed out".to_string());
                    break;
                }
            }
        }
        drop(permit);
        if failed.is_none() && data.len() as u64 == piece_len {
            return Ok(data);
        }
        last_error = Some(
            failed.unwrap_or_else(|| "Media part ended before the requested range".to_string()),
        );
        if attempt < STREAM_DOWNLOAD_ATTEMPTS {
            tokio::time::sleep(std::time::Duration::from_millis(250 * u64::from(attempt))).await;
        }
    }
    Err(last_error.expect("at least one download attempt runs"))
}

async fn fill_cache_window(
    cache: Arc<logical_stream::StreamDiskCache>,
    client: grammers_client::Client,
    parts: Vec<Media>,
    sizes: Vec<u64>,
    bases: Vec<u64>,
    start: u64,
    end: u64,
) -> Result<(), String> {
    use futures::StreamExt;
    let mut cursor = start;
    while cursor < end {
        let cached = cache.cached_prefix(cursor, end - cursor).await;
        if cached > 0 {
            cursor += cached;
            continue;
        }
        let ranges = logical_stream::part_ranges(&sizes, cursor, end - 1)
            .ok_or_else(|| "Playback prefetch offset is too large".to_string())?;
        let mut pieces: Vec<(usize, u64, u64, u64)> = Vec::new();
        for fetch in ranges {
            let part_base = bases[fetch.index];
            for (piece_start, piece_len) in
                logical_stream::split_aligned_ranges(fetch.start, fetch.length, STREAM_CHUNK_SIZE)
            {
                pieces.push((fetch.index, part_base + piece_start, piece_start, piece_len));
            }
        }
        let mut pending = futures::stream::FuturesOrdered::new();
        let mut next_piece = 0usize;
        let mut advanced = false;
        loop {
            while pending.len() < PARALLEL_CACHE_CHUNKS && next_piece < pieces.len() {
                let (part_index, global_start, piece_start, piece_len) = pieces[next_piece];
                next_piece += 1;
                let piece_client = client.clone();
                let piece_part = parts[part_index].clone();
                pending.push_back(async move {
                    let bytes = fetch_stream_piece(
                        &piece_client,
                        &piece_part,
                        piece_start,
                        piece_len,
                        StreamPriority::Prefetch,
                    )
                    .await?;
                    Ok::<_, String>((global_start, bytes))
                });
            }
            match pending.next().await {
                Some(Ok((global_start, bytes))) => {
                    cache
                        .write(global_start, &bytes)
                        .await
                        .map_err(|e| e.to_string())?;
                    cursor = global_start + bytes.len() as u64;
                    advanced = true;
                }
                Some(Err(error)) => return Err(error),
                None => break,
            }
        }
        if !advanced {
            return Err("Playback prefetch cache did not advance".to_string());
        }
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "Stream response wiring keeps playback state and Windows recovery policy explicit"
)]
async fn build_logical_stream_response(
    client: &grammers_client::Client,
    media: LogicalStreamMedia,
    req: &actix_web::HttpRequest,
    cache: Option<Arc<logical_stream::StreamDiskCache>>,
    declared_duration_secs: Option<f64>,
    duration_key: &str,
    native_player_hint: bool,
    invalidate_stream_media_on_error: bool,
) -> HttpResponse {
    if media.parts.len() == 1 && !matches!(media.parts[0], Media::Document(_)) {
        return build_media_response(
            client,
            &media.parts[0],
            req,
            &media.mime,
            None,
            StreamingExtras {
                extra_headers: vec![(
                    "Cache-Control",
                    logical_stream::media_stream_cache_control(&media.mime).to_string(),
                )],
                log_label: "Stream",
            },
        );
    }
    let sizes: Vec<u64> = match media
        .parts
        .iter()
        .map(|part| match part {
            Media::Document(document) => checked_stream_document_size(document.size()),
            _ => Ok(0),
        })
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(sizes) => sizes,
        Err(message) => return HttpResponse::BadGateway().body(message),
    };
    let media_key = media.key;
    let total = sizes
        .iter()
        .try_fold(0_u64, |sum, size| sum.checked_add(*size));
    let total = match total {
        Some(total) => total,
        None => return HttpResponse::BadGateway().body("Video size overflow"),
    };
    // A cache plan from a stale file listing must never serve offsets against a
    // different remote version.
    let cache = cache.filter(|cache| cache.total() == total);
    let cache_sizes = sizes.clone();
    let client = client.clone();
    let mut part_base = 0_u64;
    let part_bases: Vec<u64> = sizes
        .iter()
        .map(|size| {
            let base = part_base;
            part_base = part_base.saturating_add(*size);
            base
        })
        .collect();

    let user_agent = req
        .headers()
        .get(actix_web::http::header::USER_AGENT)
        .and_then(|value| value.to_str().ok());
    let is_native_player = native_player_hint || logical_stream::is_native_media_player(user_agent);
    let is_head_request = *req.method() == actix_web::http::Method::HEAD;
    let duration_secs =
        if media.mime.starts_with("video/mp4") && !is_native_player && !is_head_request {
            match cached_fmp4_duration(duration_key) {
                Some(seconds) => seconds,
                None => {
                    let seconds = if logical_stream::should_probe_fmp4_duration(
                        &media.mime,
                        declared_duration_secs,
                        is_head_request,
                        is_native_player,
                    ) {
                        probe_fragmented_mp4_duration(&client, &media, &sizes).await
                    } else {
                        declared_duration_secs
                    };
                    // Cache the negative result too: a regular MP4 has no `sidx`
                    // tail index, and re-probing it on every range request stalls
                    // seeks for tens of seconds.
                    remember_fmp4_duration(duration_key, seconds);
                    seconds
                }
            }
        } else {
            // MPV/VLC can parse fragmented MP4 directly. Do not buffer or rewrite
            // their header: let the first Telegram bytes flow to the player at once.
            None
        };
    // For cached playback, cap each range response so VLC issues bounded
    // requests that complete quickly and can be served from disk on revisit.
    // Without a cache (cold play) do NOT cap: VLC uses the first response to
    // probe duration and a small cap makes it issue hundreds of follow-up
    // ranges that saturate the Telegram request budget and cause FLOOD_WAIT.
    // Cap cached range responses so the player makes bounded requests that
    // complete and get committed to disk quickly; uncached (cold) stays uncapped
    // so the player gets one continuous stream to start playback.
    let max_range_len = if cache.is_some() {
        Some(4 * 1024 * 1024)
    } else {
        None
    };
    logical_stream::range_response_with_fmp4_duration(
        &sizes,
        &media.mime,
        req,
        max_range_len,
        duration_secs,
        move |ranges| {
            async_stream::stream! {
                use futures::StreamExt;
                let _playback = ActivePlayback::begin();
                const CHUNK_SIZE: u64 = 524_288;
                const PREFETCH_SIZE: u64 = 1024 * 1024;

                // Run the actual fetch in a spawned task and drain via channel.
                // When the player seeks/closes the HTTP connection, this stream is
                // dropped, the receiver closes, and the producer stops — freeing
                // Telegram download permits immediately for the new seek.
                let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<actix_web::web::Bytes, String>>(2);
                let producer = tokio::spawn(async move {
                    macro_rules! send {
                        ($v:expr) => {
                            if tx.send($v).await.is_err() { return; }
                        };
                    }

                    if cache.is_none() {
                        // Sliding window: as soon as one Telegram window arrives the
                        // next request starts, so the connection never drains a batch
                        // and then idles waiting for the slowest piece.
                        let mut pieces: Vec<(usize, u64, u64)> = Vec::new();
                        for part_range in &ranges {
                            let pieces_in_range = logical_stream::split_aligned_ranges(
                                part_range.start,
                                part_range.length,
                                STREAM_CHUNK_SIZE,
                            );
                            for (piece_start, piece_len) in pieces_in_range {
                                pieces.push((part_range.index, piece_start, piece_len));
                            }
                        }
                        let mut pending = futures::stream::FuturesOrdered::new();
                        let mut next_piece = 0usize;
                        loop {
                            while pending.len() < PARALLEL_STREAM_CHUNKS && next_piece < pieces.len() {
                                let (part_index, piece_start, piece_len) = pieces[next_piece];
                                next_piece += 1;
                                let piece_client = client.clone();
                                let piece_part = media.parts[part_index].clone();
                                pending.push_back(async move {
                                    fetch_stream_piece(&piece_client, &piece_part, piece_start, piece_len, StreamPriority::Foreground)
                                        .await
                                        .map(actix_web::web::Bytes::from)
                                });
                            }
                            match pending.next().await {
                                Some(result) => {
                                    if result.is_err() {
                                        if invalidate_stream_media_on_error {
                                            invalidate_stream_media(media_key);
                                        }
                                        send!(result);
                                        return;
                                    }
                                    send!(result);
                                }
                                None => return,
                            }
                        }
                    }

                    let cache = cache.as_ref().expect("cache branch");
                    for range in &ranges {
                        let mut cursor = part_bases[range.index] + range.start;
                        let requested_end = cursor + range.length;
                        let range_start = cursor;
                        while cursor < requested_end {
                            if tx.is_closed() { return; }
                            let cached = cache.cached_prefix(cursor, requested_end - cursor).await;
                            if cached > 0 {
                                // One bounded read at a time: a fully cached multi-GB
                                // range must never allocate its whole length at once.
                                let wanted = cached.min(MAX_CACHED_READ);
                                match cache.read(cursor, wanted).await {
                                    Ok(bytes) => {
                                        cursor += wanted;
                                        send!(Ok(bytes));
                                        continue;
                                    }
                                    Err(error) => {
                                        log::warn!("stream cache read failed cursor={cursor} cached={wanted}: {error}");
                                        send!(Err(error.to_string()));
                                        return;
                                    }
                                }
                            }

                            let batch_end = requested_end
                                .min(cursor.saturating_add(PARALLEL_CACHE_CHUNKS as u64 * STREAM_CHUNK_SIZE));
                            let fetch_ranges = match logical_stream::part_ranges(
                                &cache_sizes,
                                cursor,
                                batch_end - 1,
                            ) {
                                Some(ranges) => ranges,
                                None => {
                                    send!(Err("Video offset is too large".to_string()));
                                    return;
                                }
                            };
                            let mut pieces: Vec<(usize, u64, u64, u64)> = Vec::new();
                            for fetch in fetch_ranges {
                                let part_base = part_bases[fetch.index];
                                let pieces_in_fetch = logical_stream::split_aligned_ranges(
                                    fetch.start,
                                    fetch.length,
                                    STREAM_CHUNK_SIZE,
                                );
                                for (piece_start, piece_len) in pieces_in_fetch {
                                    pieces.push((fetch.index, part_base + piece_start, piece_start, piece_len));
                                }
                            }
                            let mut pending = futures::stream::FuturesOrdered::new();
                            let mut next_piece = 0usize;
                            let mut advanced = false;
                            loop {
                                while pending.len() < PARALLEL_CACHE_CHUNKS && next_piece < pieces.len() {
                                    let (part_index, global_start, piece_start, piece_len) = pieces[next_piece];
                                    next_piece += 1;
                                    let piece_client = client.clone();
                                    let piece_part = media.parts[part_index].clone();
                                    pending.push_back(async move {
                                        let bytes = fetch_stream_piece(&piece_client, &piece_part, piece_start, piece_len, StreamPriority::Foreground)
                                            .await?;
                                        Ok::<_, String>((global_start, bytes))
                                    });
                                }
                                match pending.next().await {
                                    Some(Ok((global_start, bytes))) => {
                                        if tx.is_closed() { return; }
                                        if let Err(error) = cache.write(global_start, &bytes).await {
                                            log::warn!("stream cache write failed at={global_start} len={}: {error}", bytes.len());
                                            send!(Err(error.to_string()));
                                            return;
                                        }
                                        cursor = global_start + bytes.len() as u64;
                                        advanced = true;
                                        send!(Ok(actix_web::web::Bytes::from(bytes)));
                                    }
                                    Some(Err(error)) => {
                                        log::warn!("stream telegram download failed at cursor={cursor}: {error}");
                                        invalidate_stream_media(media_key);
                                        send!(Err(error.to_string()));
                                        return;
                                    }
                                    None => break,
                                }
                            }
                            if !advanced {
                                log::warn!("stream cache did not advance cursor={cursor} requested_end={requested_end}");
                                send!(Err("Playback cache did not advance".to_string()));
                                return;
                            }
                        }

                        // Warm the next chunks in the background so subsequent range
                        // requests (seeks / forward play) hit disk instead of Telegram.
                        // Only prefetch when the foreground batch finished cleanly and
                        // the client is still reading (tx not closed).
                        if !tx.is_closed() {
                        if let Some((prefetch_start, prefetch_end)) =
                            logical_stream::prefetch_window(
                                range_start,
                                range.length,
                                CHUNK_SIZE,
                                PREFETCH_SIZE,
                                total,
                            )
                        {
                            if cache.claim_prefetch(prefetch_start, prefetch_end).await {
                                let bg_cache = Arc::clone(cache);
                                let bg_client = client.clone();
                                let bg_parts = media.parts.clone();
                                let bg_sizes = cache_sizes.clone();
                                let bg_bases = part_bases.clone();
                                tokio::spawn(async move {
                                    if let Err(error) = fill_cache_window(
                                        bg_cache,
                                        bg_client,
                                        bg_parts,
                                        bg_sizes,
                                        bg_bases,
                                        prefetch_start,
                                        prefetch_end,
                                    )
                                    .await
                                    {
                                        if error != "prefetch yielded to active playback" {
                                            log::warn!("Playback cache-ahead failed: {error}");
                                        }
                                    }
                                });
                            }
                        }
                        }
                    }
                });

                struct AbortOnDrop(tokio::task::JoinHandle<()>);
                impl Drop for AbortOnDrop {
                    fn drop(&mut self) { self.0.abort(); }
                }
                let _guard = AbortOnDrop(producer);

                while let Some(item) = rx.recv().await {
                    yield item.map_err(stream_error);
                }
                // _guard aborts producer on drop (client disconnect/seek).
            }
        },
    )
}

#[actix_web::head("/stream/{folder_id}/{message_id}")]
#[expect(
    clippy::too_many_arguments,
    reason = "Actix route extracts each playback dependency as its own extractor"
)]
async fn stream_media_head(
    req: actix_web::HttpRequest,
    path: web::Path<(String, i32)>,
    query: web::Query<StreamQuery>,
    data: web::Data<Arc<TelegramState>>,
    db: web::Data<crate::db::DbConnection>,
    parts_cache: web::Data<logical_stream::PartCache>,
    token_data: web::Data<StreamTokenData>,
    cache_root: web::Data<PathBuf>,
    cache_registry: web::Data<Arc<logical_stream::StreamCacheRegistry>>,
) -> impl Responder {
    stream_media_inner(
        req,
        path,
        query,
        data,
        db,
        parts_cache,
        token_data,
        cache_root,
        cache_registry,
    )
    .await
}

#[get("/stream/{folder_id}/{message_id}")]
#[expect(
    clippy::too_many_arguments,
    reason = "Actix route extracts each playback dependency as its own extractor"
)]
async fn stream_media(
    req: actix_web::HttpRequest,
    path: web::Path<(String, i32)>,
    query: web::Query<StreamQuery>,
    data: web::Data<Arc<TelegramState>>,
    db: web::Data<crate::db::DbConnection>,
    parts_cache: web::Data<logical_stream::PartCache>,
    token_data: web::Data<StreamTokenData>,
    cache_root: web::Data<PathBuf>,
    cache_registry: web::Data<Arc<logical_stream::StreamCacheRegistry>>,
) -> impl Responder {
    stream_media_inner(
        req,
        path,
        query,
        data,
        db,
        parts_cache,
        token_data,
        cache_root,
        cache_registry,
    )
    .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "Actix route extracts each playback dependency as its own extractor"
)]
async fn stream_media_inner(
    req: actix_web::HttpRequest,
    path: web::Path<(String, i32)>,
    query: web::Query<StreamQuery>,
    data: web::Data<Arc<TelegramState>>,
    db: web::Data<crate::db::DbConnection>,
    parts_cache: web::Data<logical_stream::PartCache>,
    token_data: web::Data<StreamTokenData>,
    cache_root: web::Data<PathBuf>,
    cache_registry: web::Data<Arc<logical_stream::StreamCacheRegistry>>,
) -> HttpResponse {
    let (folder_id_str, message_id) = path.into_inner();

    // Validate session token
    match &query.token {
        Some(t) if t == &token_data.token => {
            log::debug!(
                "Stream request: Token validated successfully for msg {}",
                message_id
            );
        }
        _ => {
            log::error!(
                "Stream request failed: Invalid or missing stream token for msg {}",
                message_id
            );
            return HttpResponse::Forbidden().body("Invalid or missing stream token");
        }
    }

    log::info!(
        "stream request msg={message_id} range={} ua={} cacheKey={:?} expectedSize={:?}",
        req.headers()
            .get(actix_web::http::header::RANGE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("-"),
        req.headers()
            .get(actix_web::http::header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("-"),
        query.cache_key.as_deref(),
        query.expected_size
    );

    // Parse folder ID
    let folder_id = if folder_id_str == "me" || folder_id_str == "home" || folder_id_str == "null" {
        log::debug!("Stream request: Using root folder for msg {}", message_id);
        None
    } else {
        match folder_id_str.parse::<i64>() {
            Ok(id) => {
                log::debug!(
                    "Stream request: Parsed folder ID {} for msg {}",
                    id,
                    message_id
                );
                Some(id)
            }
            Err(_) => {
                log::error!(
                    "Stream request failed: Invalid folder ID format '{}' for msg {}",
                    folder_id_str,
                    message_id
                );
                return HttpResponse::BadRequest().body("Invalid folder ID");
            }
        }
    };

    let client_opt = { data.client.lock().await.clone() };

    if let Some(client) = client_opt {
        log::debug!(
            "Stream request: Client acquired, resolving peer for msg {}...",
            message_id
        );
        // Drive files in a reused channel use its negative view id. Windows
        // asks for those bytes as soon as the folder appears, before the
        // folder scan has loaded aliases, so the read fails and the file never
        // opens outside the app. Load the saved aliases first. Linux already
        // resolves these peers through its own mount path.
        #[cfg(target_os = "windows")]
        if folder_id.is_some_and(|id| id < 0) {
            match db.get_ref().lock() {
                Ok(conn) => {
                    if let Err(error) = crate::commands::shared_channels::refresh_aliases(&conn) {
                        log::warn!(
                            "Could not refresh shared-channel aliases before Windows playback: {error}"
                        );
                    }
                }
                Err(_) => {
                    log::warn!("Could not lock the database to refresh shared-channel aliases")
                }
            }
        }
        match resolve_peer(&client, folder_id, &data.peer_cache).await {
            Ok(peer) => {
                log::debug!(
                    "Stream request: Peer resolved, fetching message {}...",
                    message_id
                );
                match resolve_stream_media(
                    &client,
                    &peer,
                    db.get_ref(),
                    parts_cache.get_ref(),
                    folder_id,
                    message_id,
                )
                .await
                {
                    Ok(media) => {
                        // Every native playback gets the on-disk range cache when
                        // the caller knows the size; logical files add their stable
                        // identity, plain files fall back to channel + message id.
                        let cache = if let Some(expected_size) = query.expected_size {
                            match crate::commands::video_cache::stable_cache_key(
                                folder_id,
                                query.cache_key.as_deref(),
                                &message_id.to_string(),
                                "",
                            ) {
                                Ok(key) => {
                                    match cache_registry
                                        .get_or_open(cache_root.get_ref(), &key, expected_size)
                                        .await
                                    {
                                        Ok(cache) => Some(cache),
                                        Err(error) => {
                                            log::warn!(
                                                "Could not open playback stream cache: {error}"
                                            );
                                            None
                                        }
                                    }
                                }
                                Err(error) => {
                                    log::warn!("Could not derive playback cache key: {error}");
                                    None
                                }
                            }
                        } else {
                            None
                        };
                        let duration_secs = media.parts.iter().find_map(|part| match part {
                            Media::Document(document) => document.duration(),
                            _ => None,
                        });
                        let duration_key = format!("{folder_id:?}:{message_id}");
                        build_logical_stream_response(
                            &client,
                            media,
                            &req,
                            cache,
                            duration_secs,
                            &duration_key,
                            query.native.unwrap_or(false),
                            query.invalidate_on_error.unwrap_or(false),
                        )
                        .await
                    }
                    Err(error) => {
                        log::error!("Failed to resolve video {}: {}", message_id, error);
                        HttpResponse::BadGateway().body(error)
                    }
                }
            }
            Err(e) => {
                log::error!(
                    "Stream request failed: Peer resolution error for msg {}: {}",
                    message_id,
                    e
                );
                HttpResponse::BadRequest().body(format!("Peer resolution failed: {}", e))
            }
        }
    } else {
        log::error!(
            "Stream request failed: Telegram client not connected for msg {}",
            message_id
        );
        HttpResponse::ServiceUnavailable().body("Telegram client not connected")
    }
}

fn mime_type_from_media(media: &Media) -> String {
    match media {
        Media::Document(d) => d
            .mime_type()
            .unwrap_or("application/octet-stream")
            .to_string(),
        Media::Photo(_) => "image/jpeg".to_string(),
        _ => "application/octet-stream".to_string(),
    }
}

/// Reserve the exact IPv4 endpoint before any clients receive its configuration.
/// Keep the preferred port when available; another listener must never receive
/// this session's token merely because it occupied our usual port.
pub fn bind_stream_listener(port: u16) -> std::io::Result<TcpListener> {
    match TcpListener::bind(("127.0.0.1", port)) {
        Ok(listener) => Ok(listener),
        Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
            log::warn!(
                "Streaming port {} is occupied; reserving another IPv4 loopback port",
                port
            );
            TcpListener::bind(("127.0.0.1", 0))
        }
        Err(error) => Err(error),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "The loopback playback server is constructed from independent session services"
)]
pub(crate) async fn start_server(
    state: Arc<TelegramState>,
    listener: TcpListener,
    token: String,
    db_pool: crate::db::DbConnection,
    transcode_manager: Arc<TranscodeManager>,
    fmp4_remux: crate::fmp4_remux::Fmp4RemuxState,
    video_cache_root: PathBuf,
    stream_cache_registry: Arc<logical_stream::StreamCacheRegistry>,
) -> std::io::Result<actix_web::dev::Server> {
    let port = listener.local_addr()?.port();
    let state_data = web::Data::new(state);
    let token_data = web::Data::new(StreamTokenData { token });
    let db_data = web::Data::new(db_pool);
    let parts_cache = web::Data::new(logical_stream::PartCache::default());
    let transcode_data = web::Data::new(transcode_manager);
    let fmp4_data = web::Data::new(fmp4_remux);
    let cache_root = web::Data::new(video_cache_root);
    let cache_registry = web::Data::new(stream_cache_registry);

    log::info!("Starting Streaming Server on port {}", port);

    let server = HttpServer::new(move || {
        let cors = Cors::default()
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
            .allow_any_header()
            .expose_headers(["Accept-Ranges", "Content-Range", "Content-Length"]);

        App::new()
            .wrap(cors)
            .app_data(state_data.clone())
            .app_data(token_data.clone())
            .app_data(db_data.clone())
            .app_data(parts_cache.clone())
            .app_data(transcode_data.clone())
            .app_data(fmp4_data.clone())
            .app_data(cache_root.clone())
            .app_data(cache_registry.clone())
            .service(stream_media)
            .service(stream_media_head)
            .service(serve_subtitle)
            .configure(crate::share_routes::configure_share_routes)
            .configure(crate::transcode::configure_hls_routes)
            .configure(crate::fmp4_remux::configure_fmp4_routes)
    })
    .listen(listener)?
    .run();

    log::info!("Streaming Server started successfully on port {}", port);

    Ok(server)
}
