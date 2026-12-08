import type { MediaMetadata, MediaMetadataMatch } from './types';

export const MAX_CACHED_MEDIA_METADATA = 20_000;

export function mergeMediaMetadataCache(
    previous: Record<string, MediaMetadata>,
    matches: MediaMetadataMatch[],
): Record<string, MediaMetadata> {
    const next = { ...previous };
    for (const match of matches) {
        delete next[match.clientKey];
        next[match.clientKey] = match.metadata;
    }

    const keys = Object.keys(next);
    const overflow = keys.length - MAX_CACHED_MEDIA_METADATA;
    if (overflow > 0) {
        for (const key of keys.slice(0, overflow)) delete next[key];
    }

    return next;
}
