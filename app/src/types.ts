export interface TelegramFile {
    id: number;
    name: string;
    size: number;
    sizeStr: string; // Formatted size
    created_at?: string;
    type?: 'folder' | 'file'; // implied icon_type
    folder_id?: number | null;
    /** Logical file stored across multiple Telegram documents; shown as one file in TeraRelay. */
    is_split?: boolean;
    /** Stable manifest-backed file identity. Present for modern TeraRelay channel files. */
    logical_file_id?: string;
    /** Version stack represented by this row/card. */
    stack_id?: string;
    /** User-facing stack name; `name` remains the physical primary filename. */
    stack_name?: string;
    /** Number of available versions in this stack. */
    stack_version_count?: number;
    /** Optional label for the current primary version. */
    stack_label?: string;
    /** Path inside the channel's Drive collection, e.g. `Season 01/Extras`. */
    drive_relative_path?: string;
    // Add other fields if backend sends them
}

export interface TelegramFolder {
    id: number;
    name: string;
    parent_id?: number;
    username?: string;
    /** Whether the channel has a public username set */
    is_public?: boolean;
    group_id?: number | null;
    display_order?: number;
    /** TeraRelay V1 channel role. Members are view/download-only. */
    role?: 'owner' | 'member';
}

export interface FolderGroup {
    id: number;
    name: string;
    color_hex: string;
    display_order: number;
}

export interface FolderInviteInfo {
    link: string;
    is_public: boolean;
    username?: string;
}

export interface TeraChannelInviteInfo {
    link: string;
    telegram_link: string;
    logical_id: string;
    channel_name: string;
    backing_channel_id: number;
    role: 'member';
}

export interface JoinChannelResult {
    folder: TelegramFolder;
    folders?: TelegramFolder[];
    logical_id: string;
    role: 'owner' | 'member';
    already_joined: boolean;
}

export interface LogicalChannelRecord {
    logical_id: string;
    backing_channel_id: number;
    name: string;
    role: 'owner' | 'member';
    storage_version: number;
    created_at: number;
    joined_at: number;
}

export type TransferEngine = 'boost' | 'tdlib';

export interface QueueItem {
    id: string;
    path: string;
    url?: string;
    folderId: number | null;
    status: 'pending' | 'pausing' | 'paused' | 'downloading' | 'uploading' | 'success' | 'error' | 'cancelled';
    error?: string;
    progress?: number; // 0-100
    uploadedBytes?: number;
    totalBytes?: number;
    speedBytesPerSec?: number;
    uploadPhase?: 'preparing' | 'uploading';
    tempZipPath?: string; // Legacy recovery field for uploads created by the previous ZIP-folder flow
    /** Stable group identity for a folder upload; each episode remains its own queue item. */
    uploadGroupId?: string;
    uploadGroupName?: string;
    /** Original folder-relative path, using forward slashes on every platform. */
    uploadGroupRelativePath?: string;
    uploadGroupFileCount?: number;
    uploadGroupTotalBytes?: number;
    /** Canonical source root selected for this batch; revalidated by Rust before transfer. */
    uploadGroupSourceRoot?: string;
    /** Persisted Drive directory for this file. Retried uploads reuse this location. */
    driveFolderDirectoryId?: string;
    /** Stable logical file ID persisted before the post-upload folder move. */
    driveFolderLogicalFileId?: string;
    /** Optional post-upload action: attach this upload to an existing stack. */
    versionStackId?: string;
    /** Optional post-upload action: create a stack with this existing logical file. */
    versionBaseFileId?: string;
    /** Whether the newly uploaded version should become primary. Defaults to false. */
    versionMakePrimary?: boolean;
    /** Transfer backend selected explicitly by the user. */
    transferEngine?: TransferEngine;
    /** Full-file SHA-256 computed before upload for exact duplicate detection. */
    sourceSha256?: string;
    /** Serialized source identity proving the SHA-256 still describes this file. */
    sourceIdentity?: string;
    /** Pending virtual-drive write that must be finalized after upload. */
    drivePendingId?: string;
    /** Filename shown by the mounted drive; staging paths are intentionally opaque. */
    driveFileName?: string;
    /** Optional filename override for staged/generated uploads whose local path is opaque. */
    uploadName?: string;
    /** Durable ownership metadata for a prepared Remote Import output. */
    remoteImportJobId?: string;
    remoteImportSelectionId?: string;
    remoteImportLabel?: string | null;
    remoteImportHeight?: number | null;
    /** Stable logical file ID returned after a successful prepared import upload. */
    remoteImportLogicalFileId?: string | null;
}

export interface FileStackMemberView {
    file: TelegramFile;
    label?: string | null;
    is_primary: boolean;
    is_anchor: boolean;
    added_at: number;
}

export interface FileStackView {
    stack_id: string;
    display_name: string;
    primary_file_id: string;
    anchor_file_id: string;
    created_at: number;
    updated_at: number;
    members: FileStackMemberView[];
}

export interface BandwidthStats {
    up_bytes: number;
    down_bytes: number;
}

export interface DownloadItem {
    id: string;
    messageId: number;
    filename: string;
    folderId: number | null;
    status: 'pending' | 'pausing' | 'paused' | 'downloading' | 'success' | 'error' | 'cancelled';
    error?: string;
    progress?: number; // 0-100
    downloadedBytes?: number;
    totalBytes?: number;
    speedBytesPerSec?: number;
    savePath?: string;
    /** Automatically chosen bulk destinations must preserve existing files. */
    noOverwrite?: boolean;
    /** Transfer backend selected explicitly by the user. */
    transferEngine?: TransferEngine;
}
export interface ShareInfo {
    id: string;
    folder_id: number | null;
    message_id: number;
    file_name: string;
    file_size: number;
    created_at: number;
    expires_at: number | null;
    revoked: boolean;
    has_password: boolean;
    link: string;
}

// ── Adaptive streaming types ─────────────────────────────────────────

export type StreamingQuality = '360p' | '480p' | '720p' | '1080p' | 'original';

export interface StreamingSettings {
    quality: StreamingQuality;
    adaptiveMode: boolean;
}

export interface VideoTrackInfo {
    id: number;
    type: 'video' | 'audio';
    width?: number;
    height?: number;
    bitrate?: number;
    codec?: string;
    duration?: number;
}

/** Bandwidth cap in kilobits per second for each quality preset. 0 = unlimited. */
export const QUALITY_THROTTLE_MAP: Record<StreamingQuality, number> = {
    '360p': 500,
    '480p': 1000,
    '720p': 2500,
    '1080p': 5000,
    'original': 0,
};

/** Thresholds for adaptive quality switching (check from highest to lowest). */
export const ADAPTIVE_THRESHOLDS: { minKbps: number; quality: StreamingQuality }[] = [
    { minKbps: 4000, quality: '1080p' },
    { minKbps: 2000, quality: '720p' },
    { minKbps: 800, quality: '480p' },
    { minKbps: 0, quality: '360p' },
];

export const QUALITY_LABELS: Record<StreamingQuality, string> = {
    '360p': '360p',
    '480p': '480p',
    '720p': '720p',
    '1080p': '1080p',
    'original': 'Original',
};

export const HLS_QUALITIES: StreamingQuality[] = ['360p', '480p', '720p', '1080p'];

// ── Transcode types (HLS backend) ────────────────────────────────────

export interface TranscodeCapabilities {
    available: boolean;
    variants: QualityVariant[];
    mode: 'hls' | 'original';
}

export interface QualityVariant {
    label: string;
    height: number;
    available: boolean;
}

export interface TranscodePrepareResult {
    job_id: string;
    status: 'started' | 'pending' | 'caching' | 'transcoding' | 'ready' | 'error' | 'cancelled';
    progress: number;
    playlist_url: string | null;
}

export interface TranscodeStatusResult {
    job_id: string;
    status: 'pending' | 'caching' | 'transcoding' | 'ready' | 'error' | 'cancelled';
    progress: number;
    error: string | null;
    playlist_url: string | null;
}

export interface MasterPlaylistInfo {
    file_key: string;
    variants: MasterVariant[];
    master_playlist_url: string | null;
}

export interface MasterVariant {
    bandwidth: number;
    resolution: string;
    quality: string;
    playlist_path: string;
}

export interface CacheEntry {
    file_key: string;
    quality: string;
    size_bytes: number;
    playlist_exists: boolean;
}

export interface DetailedCacheInfo {
    entries: CacheEntry[];
    total_bytes: number;
    max_bytes: number;
}

export type TranscodeJobPhase = 'idle' | 'preparing' | 'caching' | 'transcoding' | 'ready' | 'failed';

// ── Rust command return types ────────────────────────────────────────

export interface ArchiveEntry {
    filename: string;
    size: number;
    compressed_size: number;
    is_dir: boolean;
}

export interface VideoMetadata {
    duration_secs: number | null;
    video_codec: string | null;
    has_audio: boolean;
    track_count: number;
    width: number | null;
    height: number | null;
}

export interface MediaTrackInfo {
    index: number;
    kind: 'audio' | 'subtitle';
    codec: string;
    language: string | null;
    title: string | null;
    channels: number | null;
    channel_layout?: string | null;
}

export interface MediaTrackProbe {
    audio_tracks: MediaTrackInfo[];
    subtitle_tracks: MediaTrackInfo[];
    duration_secs?: number | null;
    start_time_secs?: number | null;
}

export interface RichMediaMetadata {
    duration_secs: number | null;
    width: number | null;
    height: number | null;
    video_codec: string | null;
    video_profile: string | null;
    pixel_format: string | null;
    dynamic_range: string | null;
    container: string | null;
    audio_tracks: MediaTrackInfo[];
    subtitle_tracks: MediaTrackInfo[];
}

// ── Local movie/TV poster metadata ───────────────────────────────────

/** A stable, local-only reference sent to the poster commands. No Telegram write. */
export interface MediaFileRefPayload {
    clientKey: string;
    logicalFileId?: string | null;
    stackId?: string | null;
    folderId?: number | null;
    messageId?: number | null;
    name: string;
    size: number;
}

export type MediaType = 'movie' | 'tv';

export interface MediaMetadata {
    mediaKey: string;
    mediaType: MediaType;
    title: string;
    originalTitle?: string | null;
    year?: number | null;
    season?: number | null;
    episode?: number | null;
    overview?: string | null;
    posterPath?: string | null;
    backdropPath?: string | null;
    genres: string[];
    runtimeMinutes?: number | null;
    rating?: number | null;
    voteCount?: number | null;
    tmdbId?: number | null;
    matchState: 'auto' | 'manual' | 'custom';
    matchConfidence?: number | null;
    updatedAt: number;
}

export interface MediaMetadataMatch {
    clientKey: string;
    metadata: MediaMetadata;
}

export type ChannelMediaMode = 'movies' | 'mixed' | 'personal';

export interface ChannelMediaSettings {
    channelId: number;
    mode: ChannelMediaMode;
    autoMatch: boolean;
    viewSort?: string;
}

export interface FetchPostersResult {
    matched: number;
    skipped: number;
    failed: number;
    errors: string[];
    matches: MediaMetadataMatch[];
}

export interface TmdbKeyStatus {
    available: boolean;
    hasKey: boolean;
    source: 'env' | 'keyring' | 'none';
}

export interface TmdbSearchResult {
    tmdbId: number;
    mediaType: MediaType;
    title: string;
    originalTitle?: string | null;
    year?: number | null;
    overview?: string | null;
    posterUrl?: string | null;
    backdropUrl?: string | null;
    rating?: number | null;
    voteCount?: number | null;
}

export type PosterArtworkKind = 'poster' | 'posterLarge' | 'backdrop' | 'backdropLarge';

/** Shared poster snapshot state stored in the content channel's hidden Telegram messages. */
export interface PosterSyncStatus {
    configured: boolean;
    enabled: boolean;
    role: string;
    sourceChannelId: number;
    posterChannelId?: number | null;
    channelLocal: boolean;
    revision: number;
    contentHash?: string | null;
    itemCount: number;
    state: string;
    lastError?: string | null;
    lastSyncedAt?: number | null;
}
