#!/usr/bin/env node
//! Build channel-local TRP2 setup markers and TRP1 poster snapshots from a
//! desktop shares.db without changing that database. Requires Node 22.5+ for node:sqlite.

import { createHash } from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { pathToFileURL } from 'node:url';

export const POSTER_FORMAT = 'TRP1';
export const POSTER_SETUP_FORMAT = 'TRP2';
export const SETUP_FILE = '.terarelay-posters-setup.json';
export const SNAPSHOT_FILE = '.terarelay-posters.json';
export const MANIFEST_FILE = 'manifest.json';

export const DEFAULT_DB_PATH = '/home/yash/.local/share/io.terarelay.desktop/shares.db';
export const DEFAULT_OUT_DIR = '/tmp/opencode/poster-snapshots';

const MATCH_STATES = new Set(['auto', 'manual', 'custom']);
const MAX_ALIASES_PER_ITEM = 32;
const MAX_CUSTOM_IMAGE_BYTES = 12 * 1024 * 1024;

function isPlainObject(value) {
    return Boolean(value) && typeof value === 'object' && !Array.isArray(value);
}

function plainRow(row) {
    return { ...row };
}

function validSha256(value) {
    return typeof value === 'string' && /^[0-9a-f]{64}$/i.test(value);
}

function integerOrNull(value) {
    if (value === null || value === undefined) return null;
    const number = Number(value);
    return Number.isSafeInteger(number) ? number : null;
}

function floatOrNull(value) {
    if (value === null || value === undefined) return null;
    const number = Number(value);
    return Number.isFinite(number) ? number : null;
}

function stringOrNull(value) {
    return value === null || value === undefined ? null : String(value);
}

function genresFromJson(value) {
    if (typeof value !== 'string') return [];
    try {
        const parsed = JSON.parse(value);
        return Array.isArray(parsed) ? parsed.filter(entry => typeof entry === 'string') : [];
    } catch {
        return [];
    }
}

/** Mirror poster_sync.rs portable_aliases exactly, including sort + cap. */
export function portableAliases(aliases, folderId, sourcePeerId) {
    const result = [];
    const seen = new Set();
    const localMsgPrefix = `msg:${folderId}:`;
    const localNamePrefix = `name:${folderId}:`;
    for (const alias of aliases || []) {
        const values = [String(alias)];
        if (values[0].startsWith(localMsgPrefix)) {
            values.push(`msg:${sourcePeerId}:${values[0].slice(localMsgPrefix.length)}`);
        }
        if (values[0].startsWith(localNamePrefix)) {
            values.push(`name:${sourcePeerId}:${values[0].slice(localNamePrefix.length)}`);
        }
        for (const value of values) {
            const portable = value.startsWith('lf:')
                || value.startsWith('stack:')
                || value.startsWith('msg:')
                || value.startsWith('name:');
            if (portable && !seen.has(value)) {
                seen.add(value);
                result.push(value);
            }
        }
    }
    result.sort();
    return result.slice(0, MAX_ALIASES_PER_ITEM);
}

/**
 * serde_json writes f64 values with a decimal point (1.0), while JSON.stringify
 * writes 1. The DB stores integral ratings/confidence as REAL, so spell float
 * fields the Rust way before hashing.
 */
function jsonFloat(value) {
    const number = Number(value);
    if (!Number.isFinite(number)) return 'null';
    if (Number.isInteger(number)) {
        return Object.is(number, -0) ? '-0.0' : `${number}.0`;
    }
    return String(number).replace('e+', 'e');
}

function jsonString(value) {
    return JSON.stringify(String(value));
}

function jsonOptionalString(value) {
    return value === null || value === undefined ? 'null' : jsonString(value);
}

function jsonOptionalInteger(value) {
    return value === null || value === undefined ? 'null' : String(value);
}

function jsonStringArray(values) {
    return `[${(values || []).map(jsonString).join(',')}]`;
}

/** Field order matches PosterSnapshotItem in poster_sync.rs. */
function serializeItem(item, ignoreTransportId = false) {
    const parts = [
        `"key":${jsonString(item.key)}`,
        `"aliases":${jsonStringArray(item.aliases)}`,
        `"mediaType":${jsonString(item.mediaType)}`,
        `"title":${jsonString(item.title)}`,
        `"originalTitle":${jsonOptionalString(item.originalTitle)}`,
        `"year":${jsonOptionalInteger(item.year)}`,
        `"season":${jsonOptionalInteger(item.season)}`,
        `"episode":${jsonOptionalInteger(item.episode)}`,
        `"overview":${jsonOptionalString(item.overview)}`,
        `"posterPath":${jsonOptionalString(item.posterPath)}`,
        `"backdropPath":${jsonOptionalString(item.backdropPath)}`,
        `"genres":${jsonStringArray(item.genres)}`,
        `"runtimeMinutes":${jsonOptionalInteger(item.runtimeMinutes)}`,
        `"rating":${item.rating === null || item.rating === undefined ? 'null' : jsonFloat(item.rating)}`,
        `"voteCount":${jsonOptionalInteger(item.voteCount)}`,
        `"tmdbId":${jsonOptionalInteger(item.tmdbId)}`,
        `"matchState":${jsonString(item.matchState)}`,
        `"matchConfidence":${item.matchConfidence === null || item.matchConfidence === undefined
            ? 'null' : jsonFloat(item.matchConfidence)}`,
        `"customSha256":${jsonOptionalString(item.customSha256)}`,
        `"customMessageId":${ignoreTransportId
            ? 'null' : jsonOptionalInteger(item.customMessageId)}`,
    ];
    return `{${parts.join(',')}}`;
}

export function contentHash(items) {
    const sorted = [...(items || [])].sort((left, right) => (
        left.key < right.key ? -1 : left.key > right.key ? 1 : 0
    ));
    const canonical = sorted.map(item => serializeItem(item, true)).join(',');
    return createHash('sha256').update(`[${canonical}]`).digest('hex');
}

export function posterItemFromRow(row, aliases, sourcePeerId, folderId) {
    return {
        key: String(row.media_key),
        aliases: portableAliases(aliases, folderId, sourcePeerId),
        mediaType: String(row.media_type || 'movie'),
        title: String(row.title || ''),
        originalTitle: stringOrNull(row.original_title),
        year: integerOrNull(row.year),
        season: integerOrNull(row.season),
        episode: integerOrNull(row.episode),
        overview: stringOrNull(row.overview),
        posterPath: stringOrNull(row.poster_path),
        backdropPath: stringOrNull(row.backdrop_path),
        genres: genresFromJson(row.genres_json),
        runtimeMinutes: integerOrNull(row.runtime_minutes),
        rating: floatOrNull(row.rating),
        voteCount: integerOrNull(row.vote_count),
        tmdbId: integerOrNull(row.tmdb_id),
        matchState: String(row.match_state),
        matchConfidence: floatOrNull(row.match_confidence),
        customSha256: null,
        customMessageId: null,
    };
}

function cacheName(mediaKey) {
    const digest = createHash('sha256').update(String(mediaKey)).digest('hex').slice(0, 32);
    return `${digest}-poster.jpg`;
}

function isSupportedCustomImage(bytes) {
    return bytes.length > 0
        && bytes.length <= MAX_CUSTOM_IMAGE_BYTES
        && (bytes.subarray(0, 3).equals(Buffer.from([0xff, 0xd8, 0xff]))
            || bytes.subarray(0, 8).equals(Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]))
            || bytes.subarray(0, 6).toString('ascii') === 'GIF87a'
            || bytes.subarray(0, 6).toString('ascii') === 'GIF89a'
            || (bytes.length >= 12
                && bytes.subarray(0, 4).toString('ascii') === 'RIFF'
                && bytes.subarray(8, 12).toString('ascii') === 'WEBP'));
}

function verifiedCustomImage(sha256, mediaKey, customStoreDir, artworkCacheDir) {
    if (!validSha256(sha256)) return null;
    const candidates = [path.join(customStoreDir, `${sha256}.img`)];
    if (artworkCacheDir) candidates.push(path.join(artworkCacheDir, cacheName(mediaKey)));
    for (const candidate of candidates) {
        let bytes;
        try {
            bytes = fs.readFileSync(candidate);
        } catch {
            continue;
        }
        if (!isSupportedCustomImage(bytes)) continue;
        if (createHash('sha256').update(bytes).digest('hex') !== sha256.toLowerCase()) continue;
        return { sha256: sha256.toLowerCase(), bytes };
    }
    return null;
}

/**
 * Older desktop releases stored the custom bytes in the artwork cache but
 * never wrote the `custom-poster:<media_key>` meta row. Recover the hash from
 * those cached bytes instead of dropping the user's manual poster choice.
 */
function recoverLegacyCustomImage(mediaKey, artworkCacheDir) {
    if (!artworkCacheDir) return null;
    let bytes;
    try {
        bytes = fs.readFileSync(path.join(artworkCacheDir, cacheName(mediaKey)));
    } catch {
        return null;
    }
    if (!isSupportedCustomImage(bytes)) return null;
    return {
        sha256: createHash('sha256').update(bytes).digest('hex'),
        bytes,
    };
}

function allRows(db, sql, ...params) {
    return db.prepare(sql).all(...params).map(plainRow);
}

function scalar(db, sql, ...params) {
    const row = db.prepare(sql).get(...params);
    if (!row) return null;
    const values = Object.values(row);
    return values.length ? values[0] : null;
}

function writeJson(file, value) {
    fs.writeFileSync(file, JSON.stringify(value), 'utf8');
}

/**
 * Seed the frontend poster grid from a generated snapshot plus data:image
 * artwork. Both the media key and its portable aliases map to the metadata so
 * files resolved by lf:, stack:, msg: or name: all find the same poster.
 */
export function snapshotSeed(snapshot, artworkByKey = {}) {
    const metadataByKey = {};
    for (const item of snapshot?.items || []) {
        const metadata = {
            mediaKey: item.key,
            mediaType: item.mediaType,
            title: item.title,
            matchState: item.matchState,
            year: item.year ?? null,
            posterPath: item.posterPath ?? null,
            backdropPath: item.backdropPath ?? null,
        };
        for (const key of [item.key, ...(item.aliases || [])]) metadataByKey[key] = metadata;
    }
    return { metadataByKey, artworkByKey: { ...artworkByKey } };
}

export function buildSnapshots({
    dbPath = DEFAULT_DB_PATH,
    outDir = DEFAULT_OUT_DIR,
    revision = Math.floor(Date.now() / 1000),
    createdAt = Math.floor(Date.now() / 1000),
    artworkCacheDir = null,
    customStoreDir = null,
} = {}) {
    const resolvedDb = path.resolve(dbPath);
    const resolvedOut = path.resolve(outDir);
    const appDataDir = path.dirname(resolvedDb);
    const resolvedCustomStore = customStoreDir
        ? path.resolve(customStoreDir)
        : path.join(appDataDir, 'posters', 'custom');
    const resolvedArtworkCache = artworkCacheDir
        ? path.resolve(artworkCacheDir)
        : path.join(path.dirname(path.dirname(appDataDir)), 'cache', 'io.terarelay.desktop', 'posters');

    fs.mkdirSync(resolvedOut, { recursive: true });

    const db = new DatabaseSync(resolvedDb, { readOnly: true });
    let metadataRows;
    let aliasesByKey;
    let metaByKey;
    let views;
    let totalRows;
    try {
        totalRows = Number(scalar(db, 'SELECT COUNT(*) FROM media_metadata'));
        metadataRows = allRows(db, `
            SELECT media_key, channel_id, media_type, title, original_title, year, season,
                   episode, overview, poster_path, backdrop_path, genres_json,
                   runtime_minutes, rating, vote_count, tmdb_id, match_state,
                   match_confidence, updated_at
            FROM media_metadata
            WHERE match_state IN ('auto', 'manual', 'custom')
            ORDER BY media_key ASC`
        ).map(plainRow);
        aliasesByKey = new Map();
        for (const row of allRows(db, 'SELECT alias, media_key FROM media_metadata_aliases ORDER BY alias ASC')) {
            const key = String(row.media_key);
            if (!aliasesByKey.has(key)) aliasesByKey.set(key, []);
            aliasesByKey.get(key).push(String(row.alias));
        }
        metaByKey = new Map(
            allRows(db, 'SELECT key, value FROM media_metadata_meta').map(row => [String(row.key), String(row.value)]),
        );
        views = new Map(
            allRows(db, `
                SELECT channel_id, storage_channel_id, name
                FROM shared_channel_views
                WHERE deleted_at IS NULL`
            ).map(row => [Number(row.channel_id), {
                deviceFolderId: Number(row.storage_channel_id),
                name: row.name == null ? null : String(row.name),
            }]),
        );
    } finally {
        db.close();
    }

    const groups = new Map();
    const folderMapping = {};
    const customImages = new Map();
    const counts = {
        metadataRows: totalRows,
        eligibleRows: metadataRows.length,
        emittedItems: 0,
        omittedCustomRows: 0,
        unresolvedRows: 0,
        duplicateKeys: 0,
    };

    for (const row of metadataRows) {
        const desktopFolderId = integerOrNull(row.channel_id);
        const view = desktopFolderId === null ? null : views.get(desktopFolderId) || null;
        const sourceChannelId = view ? view.deviceFolderId : desktopFolderId;
        if (sourceChannelId === null || sourceChannelId <= 0) {
            counts.unresolvedRows += 1;
            continue;
        }
        if (desktopFolderId !== null) {
            folderMapping[String(desktopFolderId)] = {
                desktopFolderId,
                deviceFolderId: sourceChannelId,
                sourceChannelId,
                name: view?.name ?? null,
                sharedView: Boolean(view),
                snapshotPath: path.posix.join('channels', String(sourceChannelId), SNAPSHOT_FILE),
            };
        }

        let customSha256 = null;
        if (row.match_state === 'custom') {
            const sha = metaByKey.get(`custom-poster:${row.media_key}`);
            const transport = verifiedCustomImage(
                sha, row.media_key, resolvedCustomStore, resolvedArtworkCache,
            ) || recoverLegacyCustomImage(row.media_key, resolvedArtworkCache);
            if (!transport) {
                counts.omittedCustomRows += 1;
                continue;
            }
            customSha256 = transport.sha256;
            customImages.set(transport.sha256, {
                sha256: transport.sha256,
                path: path.posix.join('custom', `${transport.sha256}.img`),
                sourceMediaKey: String(row.media_key),
                bytes: transport.bytes,
            });
        }

        const item = posterItemFromRow(
            row,
            aliasesByKey.get(String(row.media_key)) || [],
            sourceChannelId,
            desktopFolderId ?? sourceChannelId,
        );
        item.customSha256 = customSha256;
        if (!groups.has(sourceChannelId)) groups.set(sourceChannelId, []);
        groups.get(sourceChannelId).push(item);
    }

    const snapshots = [];
    for (const sourceChannelId of [...groups.keys()].sort((left, right) => left - right)) {
        const items = [];
        const seen = new Set();
        for (const item of groups.get(sourceChannelId).sort((left, right) => (
            left.key < right.key ? -1 : left.key > right.key ? 1 : 0
        ))) {
            if (seen.has(item.key)) {
                counts.duplicateKeys += 1;
                continue;
            }
            seen.add(item.key);
            items.push(item);
        }
        const content_hash = contentHash(items);
        const directory = path.join(resolvedOut, 'channels', String(sourceChannelId));
        fs.mkdirSync(directory, { recursive: true });

        const setup = {
            format: POSTER_SETUP_FORMAT,
            posterChannelId: sourceChannelId,
            inviteLink: '',
            revision,
            createdAt,
            snapshotMessageId: null,
            snapshotRevision: null,
            snapshotHash: null,
            legacyPosterChannelId: null,
            legacyInviteLink: null,
        };
        const snapshot = {
            format: POSTER_FORMAT,
            revision,
            sourceChannelId,
            createdAt: createdAt,
            contentHash: content_hash,
            items,
        };
        writeJson(path.join(directory, SETUP_FILE), setup);
        writeJson(path.join(directory, SNAPSHOT_FILE), snapshot);

        counts.emittedItems += items.length;
        snapshots.push({
            sourceChannelId,
            setupPath: path.posix.join('channels', String(sourceChannelId), SETUP_FILE),
            snapshotPath: path.posix.join('channels', String(sourceChannelId), SNAPSHOT_FILE),
            itemCount: items.length,
            contentHash: content_hash,
        });
    }

    const customImageFiles = [];
    for (const image of customImages.values()) {
        const target = path.join(resolvedOut, image.path);
        fs.mkdirSync(path.dirname(target), { recursive: true });
        fs.writeFileSync(target, image.bytes);
        customImageFiles.push({
            sha256: image.sha256,
            path: image.path,
            sourceMediaKey: image.sourceMediaKey,
        });
    }

    const manifest = {
        format: 'TRP2-build-manifest',
        storage: 'content-channel',
        generatedAt: createdAt,
        dbPath: resolvedDb,
        revision,
        setupFile: SETUP_FILE,
        snapshotFile: SNAPSHOT_FILE,
        folderMapping,
        snapshots,
        customImages: customImageFiles,
        counts,
    };
    writeJson(path.join(resolvedOut, MANIFEST_FILE), manifest);
    return manifest;
}

function parseArgs(argv) {
    const options = {};
    for (let index = 0; index < argv.length; index += 1) {
        const token = argv[index];
        if (token === '--help' || token === '-h') {
            options.help = true;
            continue;
        }
        if (!token.startsWith('--')) throw new Error(`Unknown argument: ${token}`);
        const separator = token.indexOf('=');
        const name = separator === -1 ? token.slice(2) : token.slice(2, separator);
        const value = separator === -1 ? argv[++index] : token.slice(separator + 1);
        if (value === undefined || value.startsWith('--')) {
            throw new Error(`Missing value for --${name}`);
        }
        options[name] = value;
    }
    return options;
}

const USAGE = `Usage: node scripts/build-poster-snapshots.mjs [options]

  --db <path>                 Desktop shares.db (default: ${DEFAULT_DB_PATH})
  --out <dir>                 Output directory (default: ${DEFAULT_OUT_DIR})
  --revision <number>         Snapshot revision (default: current unix seconds)
  --created-at <unix>         TRP1 createdAt (default: current unix seconds)
  --artwork-cache <dir>       Desktop artwork cache for custom image recovery
  --custom-store <dir>        Desktop durable custom poster store
  -h, --help                  Show this help

Reads the desktop database in read-only mode; writes only under --out.`;

function main() {
    const options = parseArgs(process.argv.slice(2));
    if (options.help) {
        process.stdout.write(`${USAGE}\n`);
        return;
    }
    const numberOption = (name, fallback) => {
        if (options[name] === undefined) return fallback;
        const value = Number(options[name]);
        if (!Number.isSafeInteger(value)) throw new Error(`--${name} must be an integer`);
        return value;
    };
    const manifest = buildSnapshots({
        dbPath: options.db || DEFAULT_DB_PATH,
        outDir: options.out || DEFAULT_OUT_DIR,
        revision: numberOption('revision', Math.floor(Date.now() / 1000)),
        createdAt: numberOption('created-at', Math.floor(Date.now() / 1000)),
        artworkCacheDir: options['artwork-cache'] || null,
        customStoreDir: options['custom-store'] || null,
    });
    process.stdout.write(`${JSON.stringify({ manifestPath: path.join(path.resolve(options.out || DEFAULT_OUT_DIR), MANIFEST_FILE), counts: manifest.counts, snapshots: manifest.snapshots }, null, 2)}\n`);
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
    try {
        main();
    } catch (error) {
        process.stderr.write(`poster snapshot build failed: ${error.message}\n`);
        process.exitCode = 1;
    }
}
