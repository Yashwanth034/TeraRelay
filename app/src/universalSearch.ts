import type { TelegramFile } from './types';

export interface UniversalSearchResult {
    kind: 'file' | 'folder';
    file: TelegramFile | null;
    folderId?: string | null;
    folderName?: string | null;
    channelId: number | string | null;
    channelName: string;
    folderPath: string | null;
    source: 'cache';
}

export interface UniversalSearchResultPayload {
    kind?: string | null;
    file?: TelegramFile | null;
    folderId?: string | null;
    folderName?: string | null;
    channelId?: number | string | null;
    channelName?: string | null;
    folderPath?: string | null;
    source?: string | null;
}

export interface UniversalSearchResponsePayload {
    results?: UniversalSearchResultPayload[] | null;
    liveFailed?: boolean | null;
}

export interface UniversalSearchGroup {
    channelId: number | string | null;
    channelName: string;
    results: UniversalSearchResult[];
}

export function normalizeUniversalSearchQuery(value: string): string {
    return value.trim();
}

export function canRunUniversalSearch(value: string): boolean {
    return normalizeUniversalSearchQuery(value).length >= 3;
}

export function resolveUniversalSearchChannelId(
    channelId: number | string | null | undefined,
): number | null {
    if (channelId === null || channelId === undefined) return null;
    const resolved = typeof channelId === 'number' ? channelId : Number(channelId);
    return Number.isSafeInteger(resolved) && resolved !== 0 ? resolved : null;
}

export function normalizeUniversalSearchResults(
    payloads: UniversalSearchResultPayload[] | null | undefined,
): UniversalSearchResult[] {
    const out: UniversalSearchResult[] = [];
    for (const payload of (payloads ?? [])) {
        const kind = payload?.kind === 'folder' ? 'folder' : 'file';
        if (kind === 'folder') {
            if (!payload?.folderId || !payload?.folderName) continue;
            out.push({
                kind: 'folder',
                file: null,
                folderId: payload.folderId,
                folderName: payload.folderName,
                channelId: payload.channelId ?? null,
                channelName: payload.channelName?.trim() || 'Unknown channel',
                folderPath: payload.folderPath?.trim() || null,
                source: 'cache',
            });
            continue;
        }
        if (!payload?.file
            || typeof payload.file.id !== 'number'
            || typeof payload.file.name !== 'string'
            || payload.source === 'telegram') continue;
        out.push({
            kind: 'file',
            file: payload.file,
            channelId: payload.channelId ?? null,
            channelName: payload.channelName?.trim() || 'Unknown channel',
            folderPath: payload.folderPath?.trim() || null,
            source: 'cache',
        });
    }
    return out;
}

function resultKey(result: UniversalSearchResult): string {
    if (result.kind === 'folder') {
        return `${result.channelId === null || result.channelId === undefined ? '' : String(result.channelId)}:folder:${result.folderId ?? ''}`;
    }
    const file = result.file!;
    const identity = file.logical_file_id ?? String(file.id);
    return `${result.channelId === null || result.channelId === undefined ? '' : String(result.channelId)}:file:${identity}`;
}

export function dedupeUniversalResults(results: UniversalSearchResult[]): UniversalSearchResult[] {
    const byKey = new Map<string, UniversalSearchResult>();
    for (const result of results) {
        const key = resultKey(result);
        const existing = byKey.get(key);
        if (!existing) {
            byKey.set(key, result);
        }
    }
    return [...byKey.values()];
}

function resultRank(result: UniversalSearchResult, query: string): number {
    const name = (result.kind === 'folder'
        ? (result.folderName ?? '')
        : (result.file?.stack_name ?? result.file?.name ?? '')).toLocaleLowerCase();
    const needle = query.toLocaleLowerCase();
    if (name === needle) return 0;
    if (name.startsWith(needle)) return 1;
    if (name.includes(needle)) return 2;
    if ((result.folderPath ?? '').toLocaleLowerCase().includes(needle)) return 3;
    if (result.channelName.toLocaleLowerCase().includes(needle)) return 4;
    return 5;
}

export function groupUniversalResults(results: UniversalSearchResult[], query: string): UniversalSearchGroup[] {
    const groups = new Map<string, UniversalSearchGroup>();
    const needle = normalizeUniversalSearchQuery(query).toLocaleLowerCase();

    for (const result of dedupeUniversalResults(results)) {
        const key = result.channelId === null || result.channelId === undefined ? '' : String(result.channelId);
        let group = groups.get(key);
        if (!group) {
            group = { channelId: result.channelId, channelName: result.channelName, results: [] };
            groups.set(key, group);
        }
        group.results.push(result);
    }

    return [...groups.values()]
        .map(group => ({
            ...group,
            results: group.results.sort((a, b) => {
                const rank = resultRank(a, needle) - resultRank(b, needle);
                if (rank !== 0) return rank;
                const an = a.kind === 'folder' ? (a.folderName ?? '') : (a.file?.stack_name ?? a.file?.name ?? '');
                const bn = b.kind === 'folder' ? (b.folderName ?? '') : (b.file?.stack_name ?? b.file?.name ?? '');
                return an.localeCompare(bn);
            }),
        }))
        .sort((a, b) => a.channelName.localeCompare(b.channelName));
}
