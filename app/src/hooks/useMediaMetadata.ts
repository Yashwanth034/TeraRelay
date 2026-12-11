import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';

import type {
    ChannelMediaMode,
    ChannelMediaSettings,
    FetchPostersResult,
    MediaMetadata,
    MediaMetadataMatch,
    MediaType,
    PosterArtworkKind,
    PosterSyncStatus,
    TelegramFile,
    TmdbSearchResult,
} from '../types';
import { isVideoFile } from '../utils';
import { mediaClientKey, toMediaFileRef } from '../mediaKeys';
import { stackPosterOverrides } from '../posterItems';
import { posterArtworkQueue } from '../posterArtworkQueue';
import { mergeMediaMetadataCache } from '../mediaMetadataCache';

export { mediaClientKey, toMediaFileRef } from '../mediaKeys';

const FETCH_CHUNK_SIZE = 100;
const METADATA_LOOKUP_CHUNK_SIZE = 100;
const EMPTY_STACK_FILES: TelegramFile[] = [];
const EMPTY_ARTWORK: Record<string, string> = {};

function metadataFingerprint(refs: ReturnType<typeof toMediaFileRef>[]): string {
    let hash = 2166136261;
    for (const ref of refs) {
        for (let index = 0; index < ref.clientKey.length; index += 1) {
            hash ^= ref.clientKey.charCodeAt(index);
            hash = Math.imul(hash, 16777619);
        }
        hash ^= 10;
        hash = Math.imul(hash, 16777619);
    }
    return `${refs.length}:${hash >>> 0}`;
}

function emptyFetchResult(): FetchPostersResult {
    return { matched: 0, skipped: 0, failed: 0, errors: [], matches: [] };
}

function chunkFiles<T>(items: T[], size: number): T[][] {
    const chunks: T[][] = [];
    for (let index = 0; index < items.length; index += size) {
        chunks.push(items.slice(index, index + size));
    }
    return chunks;
}

interface SyncState {
    folderId: number | null;
    ready: boolean;
    status: PosterSyncStatus | null;
    error: string | null;
}

export function useChannelMediaSettings(folderId: number | null, enabled: boolean) {
    const [storedSettings, setStoredSettings] = useState<{
        folderId: number;
        value: ChannelMediaSettings;
    } | null>(null);
    const currentFolderIdRef = useRef(folderId);
    const requestGenerationRef = useRef(0);
    currentFolderIdRef.current = folderId;

    const settings = storedSettings?.folderId === folderId ? storedSettings.value : null;

    const reload = useCallback(async () => {
        const requestedFolderId = folderId;
        const generation = ++requestGenerationRef.current;
        if (!enabled || requestedFolderId === null) {
            setStoredSettings(null);
            return null;
        }
        try {
            const value = await invoke<ChannelMediaSettings>('cmd_get_channel_media_settings', {
                folderId: requestedFolderId,
            });
            if (
                generation === requestGenerationRef.current
                && currentFolderIdRef.current === requestedFolderId
            ) {
                setStoredSettings({ folderId: requestedFolderId, value });
            }
            return value;
        } catch {
            if (
                generation === requestGenerationRef.current
                && currentFolderIdRef.current === requestedFolderId
            ) {
                setStoredSettings(null);
            }
            return null;
        }
    }, [enabled, folderId]);

    useEffect(() => {
        void reload();
        if (!enabled || folderId === null) return;
        const timer = window.setInterval(() => {
            if (!document.hidden) void reload();
        }, 60_000);
        return () => window.clearInterval(timer);
    }, [enabled, folderId, reload]);

    const updateSettings = useCallback(async (mode: ChannelMediaMode, autoMatch: boolean) => {
        if (folderId === null) throw new Error('Open a channel before changing poster settings.');
        const requestedFolderId = folderId;
        const next = await invoke<ChannelMediaSettings>('cmd_update_channel_media_settings', {
            folderId: requestedFolderId,
            mode,
            autoMatch,
        });
        if (currentFolderIdRef.current === requestedFolderId) {
            setStoredSettings({ folderId: requestedFolderId, value: next });
        }
        return next;
    }, [folderId]);

    return { settings, updateSettings, reload };
}

interface UseMediaMetadataOptions {
    files: TelegramFile[];
    folderId: number | null;
    enabled?: boolean;
    /** Version-stack members, so a custom poster on any version can be shown on the stack card. */
    stackFiles?: TelegramFile[];
    pollSharedUpdates?: boolean;
}

export function useMediaMetadata({
    files,
    folderId,
    enabled = true,
    stackFiles = EMPTY_STACK_FILES,
    pollSharedUpdates = true,
}: UseMediaMetadataOptions) {
    const [storedMetadata, setStoredMetadata] = useState<Record<string, MediaMetadata>>({});
    const storedMetadataRef = useRef<Record<string, MediaMetadata>>({});
    const [loading, setLoading] = useState(false);
    const [refreshing, setRefreshing] = useState(false);
    const [fetching, setFetching] = useState(false);
    const [error, setError] = useState<string | null>(null);
    const [syncState, setSyncState] = useState<SyncState>({
        folderId: null,
        ready: false,
        status: null,
        error: null,
    });
    const [syncBusy, setSyncBusy] = useState(false);

    const artworkScope = `folder:${folderId ?? 'none'}`;
    const metadataLoadGenerationRef = useRef(0);
    useEffect(() => {
        return () => posterArtworkQueue.cancelQueued(artworkScope);
    }, [artworkScope]);
    const bootstrapInFlightFoldersRef = useRef<Set<number>>(new Set());
    const bootstrapSucceededFoldersRef = useRef<Set<number>>(new Set());
    const initialPublishAttemptedFoldersRef = useRef<Set<number>>(new Set());
    const autoPublishRef = useRef<() => void>(() => {});
    const currentFolderIdRef = useRef(folderId);
    currentFolderIdRef.current = folderId;
    const publishInFlightCountRef = useRef(0);
    const autoPublishTimerRef = useRef<number | null>(null);

    const syncReady = syncState.folderId === folderId && syncState.ready;
    const syncStatus = syncState.folderId === folderId ? syncState.status : null;
    const syncError = syncState.folderId === folderId ? syncState.error : null;

    const clearArtworkFor = useCallback((mediaKey: string) => {
        const kinds: PosterArtworkKind[] = ['poster', 'posterLarge', 'backdrop', 'backdropLarge'];
        for (const kind of kinds) posterArtworkQueue.invalidate(`${mediaKey}:${kind}`);
    }, []);

    const metadataArtworkChanged = (previous: MediaMetadata | undefined, next: MediaMetadata): boolean => {
        return Boolean(previous && (
            previous.mediaKey !== next.mediaKey
            || previous.matchState !== next.matchState
            || previous.posterPath !== next.posterPath
            || previous.backdropPath !== next.backdropPath
            || previous.updatedAt !== next.updatedAt
        ));
    };

    const applyMetadataMatches = useCallback((matches: MediaMetadataMatch[]) => {
        if (matches.length === 0) return;
        for (const match of matches) {
            const previous = storedMetadataRef.current[match.clientKey];
            if (metadataArtworkChanged(previous, match.metadata)) {
                if (previous) clearArtworkFor(previous.mediaKey);
                clearArtworkFor(match.metadata.mediaKey);
            }
        }
        const next = mergeMediaMetadataCache(storedMetadataRef.current, matches);
        storedMetadataRef.current = next;
        setStoredMetadata(next);
    }, [clearArtworkFor]);

    const fileRefs = useMemo(() => {
        const refs = [
            ...files
                .filter((file) => file.type !== 'folder')
                .map((file) => toMediaFileRef(file, folderId)),
            // Stack members keep their own `lf:` identity for poster lookups,
            // even though the list UI groups them under the stack header.
            ...stackFiles
                .filter((file) => file.type !== 'folder')
                .map((file) => toMediaFileRef({ ...file, stack_id: undefined }, folderId)),
        ];
        const seen = new Set<string>();
        return refs.filter((ref) => {
            if (seen.has(ref.clientKey)) return false;
            seen.add(ref.clientKey);
            return true;
        });
    }, [files, stackFiles, folderId]);

    const fileRefsRef = useRef(fileRefs);
    fileRefsRef.current = fileRefs;
    const metadataScope = useMemo(
        () => `${folderId ?? 'none'}:${metadataFingerprint(fileRefs)}`,
        [folderId, fileRefs],
    );
    const currentStoredMetadata = storedMetadata;

    const metadataByKey = useMemo(() => stackPosterOverrides({
        files,
        stackFiles,
        metadataByKey: currentStoredMetadata,
        artworkByKey: EMPTY_ARTWORK,
        folderId,
    }).metadataByKey, [files, stackFiles, currentStoredMetadata, folderId]);

    const storeMatches = useCallback((matches: MediaMetadataMatch[]) => {
        if (matches.length === 0 || folderId === null || currentFolderIdRef.current !== folderId) return;
        applyMetadataMatches(matches);
    }, [applyMetadataMatches, folderId]);

    const peekArtwork = useCallback((mediaKey: string, kind: PosterArtworkKind) => {
        return posterArtworkQueue.peek(`${mediaKey}:${kind}`);
    }, []);

    const getArtwork = useCallback((mediaKey: string, kind: PosterArtworkKind, force = false): Promise<string> => {
        const key = `${mediaKey}:${kind}`;
        return posterArtworkQueue.get(
            key,
            () => invoke<string>('cmd_get_media_artwork', { mediaKey, kind, forceRefresh: force }),
            force,
            artworkScope,
        ).catch((cause: unknown) => {
            console.warn('TeraRelay poster artwork request failed.', { kind, error: String(cause) });
            return '';
        });
    }, [artworkScope]);

    const loadMetadata = useCallback(async () => {
        if (currentFolderIdRef.current !== folderId) return;
        const refs = fileRefsRef.current;
        const generation = ++metadataLoadGenerationRef.current;
        if (folderId === null || refs.length === 0) return;

        // Load the exact files currently shown, in bounded IPC chunks. Commit
        // each chunk immediately so visible posters do not wait for a full scan.
        for (const chunk of chunkFiles(refs, METADATA_LOOKUP_CHUNK_SIZE)) {
            const matches = await invoke<MediaMetadataMatch[]>('cmd_get_media_metadata', { files: chunk });
            if (
                generation !== metadataLoadGenerationRef.current
                || currentFolderIdRef.current !== folderId
            ) return;
            applyMetadataMatches(matches);
        }
    }, [applyMetadataMatches, folderId]);

    const refreshSyncStatus = useCallback(async () => {
        if (folderId === null) return null;
        const status = await invoke<PosterSyncStatus>('cmd_poster_sync_status', { folderId });
        setSyncState((previous) => previous.folderId === folderId
            ? { ...previous, status, error: null }
            : previous);
        return status;
    }, [folderId]);

    // Pull the owner's hidden snapshot from this content channel before local
    // metadata loads. Members already have channel access; no separate invite or API key is needed.
    const bootstrapSync = useCallback(async (force = false) => {
        if (!enabled || folderId === null) {
            setSyncState({ folderId, ready: true, status: null, error: null });
            return null;
        }
        if (bootstrapInFlightFoldersRef.current.has(folderId)) return null;
        bootstrapInFlightFoldersRef.current.add(folderId);
        setSyncState((previous) => previous.folderId === folderId
            ? previous
            : { folderId, ready: false, status: null, error: null });
        publishInFlightCountRef.current += 1;
        setSyncBusy(true);
        try {
            const status = await invoke<PosterSyncStatus>('cmd_poster_sync_bootstrap', {
                folderId,
                force,
            });
            bootstrapSucceededFoldersRef.current.add(folderId);
            setSyncState((previous) => previous.folderId === folderId
                ? { folderId, ready: true, status, error: null }
                : previous);
            return status;
        } catch (cause) {
            setSyncState((previous) => previous.folderId === folderId
                ? { ...previous, ready: true, error: String(cause) }
                : previous);
            return null;
        } finally {
            bootstrapInFlightFoldersRef.current.delete(folderId);
            publishInFlightCountRef.current = Math.max(0, publishInFlightCountRef.current - 1);
            if (publishInFlightCountRef.current === 0) setSyncBusy(false);
        }
    }, [enabled, folderId]);

    useEffect(() => {
        // A one-file details lookup must not scan the channel for shared posters.
        if (!pollSharedUpdates || !enabled || folderId === null) {
            setSyncState({ folderId, ready: true, status: null, error: null });
            return;
        }
        const pull = () => {
            if (document.hidden) return;
            void bootstrapSync().then((status) => {
                if (status?.role === 'owner' && status.itemCount > 0) {
                    autoPublishRef.current();
                }
            });
        };
        pull();
        const interval = window.setInterval(pull, 60_000);
        const onVisible = pull;
        document.addEventListener('visibilitychange', onVisible);
        return () => {
            window.clearInterval(interval);
            document.removeEventListener('visibilitychange', onVisible);
        };
    }, [bootstrapSync, enabled, folderId, pollSharedUpdates]);

    useEffect(() => {
        if (!enabled || folderId === null || fileRefs.length === 0) {
            metadataLoadGenerationRef.current += 1;
            setLoading(false);
            return;
        }
        if (!syncReady) {
            setLoading(true);
            return;
        }
        let disposed = false;
        setLoading(true);
        setError(null);
        void loadMetadata()
            .then(() => {
                if (
                    !disposed
                    && pollSharedUpdates
                    && !initialPublishAttemptedFoldersRef.current.has(folderId)
                ) {
                    initialPublishAttemptedFoldersRef.current.add(folderId);
                    autoPublishRef.current();
                }
            })
            .catch((cause: unknown) => {
                if (!disposed) setError(String(cause));
            })
            .finally(() => {
                if (!disposed) setLoading(false);
            });
        return () => { disposed = true; };
    }, [enabled, folderId, metadataScope, fileRefs.length, loadMetadata, pollSharedUpdates, syncReady, syncStatus?.revision, syncStatus?.contentHash, syncStatus?.state]);

    const publishSync = useCallback(async () => {
        if (!enabled || folderId === null) return null;
        publishInFlightCountRef.current += 1;
        setSyncBusy(true);
        try {
            const status = await invoke<PosterSyncStatus>('cmd_poster_sync_publish', { folderId });
            setSyncState((previous) => previous.folderId === folderId
                ? { ...previous, ready: true, status, error: null }
                : previous);
            return status;
        } catch (cause) {
            setSyncState((previous) => previous.folderId === folderId
                ? { ...previous, ready: true, error: String(cause) }
                : previous);
            throw cause;
        } finally {
            publishInFlightCountRef.current = Math.max(0, publishInFlightCountRef.current - 1);
            if (publishInFlightCountRef.current === 0) setSyncBusy(false);
        }
    }, [enabled, folderId]);

    const autoPublish = useCallback(async () => {
        if (!enabled || folderId === null) return;
        if (autoPublishTimerRef.current !== null) {
            window.clearTimeout(autoPublishTimerRef.current);
        }
        const targetFolderId = folderId;
        autoPublishTimerRef.current = window.setTimeout(() => {
            autoPublishTimerRef.current = null;
            if (currentFolderIdRef.current !== targetFolderId) return;
            void (async () => {
                try {
                    const status = await refreshSyncStatus();
                    if (
                        !bootstrapSucceededFoldersRef.current.has(targetFolderId)
                        || status?.role !== 'owner'
                        || status.itemCount <= 0
                    ) return;
                    if (!status.configured) {
                        await invoke('cmd_poster_sync_configure', { folderId: targetFolderId });
                    }
                    await publishSync();
                } catch (cause) {
                    setSyncState((previous) => previous.folderId === targetFolderId
                        ? { ...previous, ready: true, error: String(cause) }
                        : previous);
                }
            })();
        }, 700);
    }, [enabled, folderId, publishSync, refreshSyncStatus]);
    autoPublishRef.current = () => { void autoPublish(); };

    useEffect(() => () => {
        if (autoPublishTimerRef.current !== null) {
            window.clearTimeout(autoPublishTimerRef.current);
            autoPublishTimerRef.current = null;
        }
    }, [enabled, folderId]);

    const refresh = useCallback(async () => {
        if (!enabled || folderId === null || fileRefs.length === 0) return;
        setRefreshing(true);
        setError(null);
        try {
            await bootstrapSync();
            await loadMetadata();
        } catch (cause) {
            setError(String(cause));
        } finally {
            setRefreshing(false);
        }
    }, [enabled, folderId, fileRefs.length, bootstrapSync, loadMetadata]);

    const retrySync = useCallback(async (force = false) => {
        await bootstrapSync(force);
        await loadMetadata();
    }, [bootstrapSync, loadMetadata]);

    const setupSync = useCallback(async () => {
        if (folderId === null) throw new Error('Open a channel before setting up poster sharing.');
        publishInFlightCountRef.current += 1;
        setSyncBusy(true);
        try {
            const status = await invoke<PosterSyncStatus>('cmd_poster_sync_configure', {
                folderId,
            });
            setSyncState((previous) => previous.folderId === folderId
                ? { ...previous, ready: true, status, error: null }
                : previous);
            await publishSync();
        } finally {
            publishInFlightCountRef.current = Math.max(0, publishInFlightCountRef.current - 1);
            if (publishInFlightCountRef.current === 0) setSyncBusy(false);
        }
    }, [folderId, publishSync]);

    const fetchPosters = useCallback(async (
        overrideFiles?: TelegramFile[],
        force = false,
        auto = false,
    ): Promise<FetchPostersResult> => {
        if (!enabled || folderId === null) return emptyFetchResult();
        const targets = (overrideFiles ?? files).filter((file) => file.type !== 'folder');
        if (targets.length === 0) return emptyFetchResult();

        setFetching(true);
        setError(null);
        const combined = emptyFetchResult();
        try {
            for (const chunk of chunkFiles(targets.map((file) => toMediaFileRef(file, folderId)), FETCH_CHUNK_SIZE)) {
                const result = await invoke<FetchPostersResult>('cmd_fetch_media_posters', {
                    folderId,
                    files: chunk,
                    force,
                    auto,
                });
                combined.matched += result.matched;
                combined.skipped += result.skipped;
                combined.failed += result.failed;
                if (combined.errors.length < 20) {
                    combined.errors.push(...result.errors.slice(0, 20 - combined.errors.length));
                }
                storeMatches(result.matches);
            }
            void autoPublish().catch((cause: unknown) => setError(String(cause)));
            return combined;
        } catch (cause) {
            const message = String(cause);
            setError(message);
            combined.errors.push(message);
            return combined;
        } finally {
            setFetching(false);
        }
    }, [enabled, folderId, files, storeMatches, autoPublish]);

    const searchTmdb = useCallback(async (query: string, mediaType?: MediaType | 'all') => {
        if (!enabled) return [] as TmdbSearchResult[];
        return invoke<TmdbSearchResult[]>('cmd_search_tmdb_media', {
            query,
            mediaType: mediaType ?? 'all',
        });
    }, [enabled]);

    const setMatch = useCallback(async (file: TelegramFile, result: TmdbSearchResult) => {
        if (folderId === null) throw new Error('Open a channel before matching movie metadata.');
        const metadata = await invoke<MediaMetadata>('cmd_set_media_metadata', {
            folderId,
            file: toMediaFileRef(file, folderId),
            tmdbId: result.tmdbId,
            mediaType: result.mediaType,
        });
        clearArtworkFor(metadata.mediaKey);
        storeMatches([{ clientKey: mediaClientKey(file, folderId), metadata }]);
        void autoPublish().catch((cause: unknown) => setError(String(cause)));
        return metadata;
    }, [folderId, storeMatches, clearArtworkFor, autoPublish]);

    const setCustomPoster = useCallback(async (file: TelegramFile, path: string) => {
        if (folderId === null) throw new Error('Open a channel before setting your own poster.');
        const metadata = await invoke<MediaMetadata>('cmd_set_custom_poster', {
            folderId,
            file: toMediaFileRef(file, folderId),
            path,
        });
        clearArtworkFor(metadata.mediaKey);
        storeMatches([{ clientKey: mediaClientKey(file, folderId), metadata }]);
        void autoPublish().catch((cause: unknown) => setError(String(cause)));
        return metadata;
    }, [folderId, storeMatches, clearArtworkFor, autoPublish]);

    const clearMatch = useCallback(async (file: TelegramFile) => {
        if (folderId === null) return false;
        const removed = await invoke<boolean>('cmd_clear_media_metadata', {
            file: toMediaFileRef(file, folderId),
        });
        if (removed) {
            if (currentFolderIdRef.current !== folderId) return removed;
            const key = mediaClientKey(file, folderId);
            const metadata = metadataByKey[key];
            const next = { ...storedMetadataRef.current };
            delete next[key];
            storedMetadataRef.current = next;
            setStoredMetadata(next);
            if (metadata) clearArtworkFor(metadata.mediaKey);
            void (async () => {
                await autoPublish();
                // Re-apply the latest snapshot so a previously hidden shared
                // poster becomes visible as soon as the local override is gone.
                await retrySync(true);
            })().catch((cause: unknown) => setError(String(cause)));
        }
        return removed;
    }, [folderId, metadataByKey, clearArtworkFor, autoPublish, retrySync]);

    return {
        metadataByKey,
        artworkByKey: EMPTY_ARTWORK,
        peekArtwork,
        loading,
        refreshing,
        fetching,
        error,
        getArtwork,
        refresh,
        fetchPosters,
        searchTmdb,
        setMatch,
        setCustomPoster,
        clearMatch,
        syncReady,
        syncStatus,
        syncError,
        syncBusy,
        retrySync,
        setupSync,
        publishSync,
    };
}

export function isPosterFetchableVideo(file: TelegramFile): boolean {
    return file.type !== 'folder' && isVideoFile(file.name);
}
