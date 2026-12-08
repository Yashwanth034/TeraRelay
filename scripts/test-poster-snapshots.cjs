const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const test = require('node:test');
const { createHash } = require('node:crypto');
const { DatabaseSync } = require('node:sqlite');
const { pathToFileURL } = require('node:url');

const scriptPath = path.join(__dirname, 'build-poster-snapshots.mjs');

const SETUP_FILE = '.terarelay-posters-setup.json';
const SNAPSHOT_FILE = '.terarelay-posters.json';

function tempDir(prefix) {
    return fs.mkdtempSync(path.join(os.tmpdir(), prefix));
}

function pngBytes(label) {
    return Buffer.concat([
        Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
        Buffer.from(label, 'utf8'),
    ]);
}

function cacheName(mediaKey) {
    return `${createHash('sha256').update(mediaKey).digest('hex').slice(0, 32)}-poster.jpg`;
}

function fixture(options = {}) {
    const root = tempDir('poster-snapshots-fixture-');
    const dbPath = path.join(root, 'shares.db');
    const artworkCache = path.join(root, 'posters');
    const customStore = path.join(root, 'posters', 'custom');
    fs.mkdirSync(artworkCache, { recursive: true });
    fs.mkdirSync(customStore, { recursive: true });

    const db = new DatabaseSync(dbPath);
    db.exec(`
        CREATE TABLE media_metadata (
            media_key TEXT PRIMARY KEY NOT NULL,
            channel_id INTEGER,
            media_type TEXT NOT NULL DEFAULT 'movie',
            title TEXT NOT NULL,
            original_title TEXT,
            year INTEGER,
            season INTEGER,
            episode INTEGER,
            overview TEXT,
            poster_path TEXT,
            backdrop_path TEXT,
            genres_json TEXT NOT NULL DEFAULT '[]',
            runtime_minutes INTEGER,
            rating REAL,
            vote_count INTEGER,
            tmdb_id INTEGER,
            match_state TEXT NOT NULL DEFAULT 'auto',
            match_confidence REAL,
            updated_at INTEGER NOT NULL
        );
        CREATE TABLE media_metadata_aliases (
            alias TEXT PRIMARY KEY NOT NULL,
            media_key TEXT NOT NULL
        );
        CREATE TABLE media_metadata_meta (
            key TEXT PRIMARY KEY NOT NULL,
            value TEXT NOT NULL
        );
        CREATE TABLE shared_channel_views (
            channel_id INTEGER PRIMARY KEY CHECK(channel_id < 0),
            logical_id TEXT NOT NULL UNIQUE,
            storage_channel_id INTEGER NOT NULL CHECK(storage_channel_id > 0),
            name TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            deleted_at INTEGER
        );
    `);

    const insertMetadata = db.prepare(`INSERT INTO media_metadata (
        media_key, channel_id, media_type, title, original_title, year, season, episode,
        overview, poster_path, backdrop_path, genres_json, runtime_minutes, rating,
        vote_count, tmdb_id, match_state, match_confidence, updated_at
    ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`);
    const insertAlias = db.prepare('INSERT INTO media_metadata_aliases (alias, media_key) VALUES (?, ?)');
    const insertMeta = db.prepare('INSERT INTO media_metadata_meta (key, value) VALUES (?, ?)');
    const insertView = db.prepare(`INSERT INTO shared_channel_views
        (channel_id, logical_id, storage_channel_id, name, created_at, updated_at, deleted_at)
        VALUES (?, ?, ?, ?, 1, 1, NULL)`);

    insertView.run(-42, 'view-42', 777, 'Shared films');
    insertView.run(-43, 'view-43', 777, 'Shared films mirror');
    db.exec('PRAGMA journal_mode=DELETE');

    const rows = options.rows || [
        {
            media_key: 'lf:one', channel_id: -42, media_type: 'movie', title: 'One',
            original_title: 'Uno', year: 2024, overview: 'Overview', poster_path: '/one.jpg',
            genres_json: '["Drama"]', runtime_minutes: 120, rating: 1, vote_count: 80,
            tmdb_id: 11, match_state: 'manual', match_confidence: 0.96,
        },
        {
            media_key: 'lf:safe', channel_id: -43, media_type: 'tv', title: 'Safe custom',
            poster_path: '/safe.jpg', backdrop_path: '/safe-back.jpg', genres_json: '[]',
            rating: 7.85, vote_count: 5, tmdb_id: 22, match_state: 'custom',
            match_confidence: 1,
        },
        {
            media_key: 'lf:broken', channel_id: -42, media_type: 'movie', title: 'Broken custom',
            poster_path: null, genres_json: '[]', rating: null, vote_count: null,
            tmdb_id: null, match_state: 'custom', match_confidence: null,
        },
        {
            media_key: 'lf:skipped', channel_id: -42, media_type: 'movie', title: 'Unmatched',
            poster_path: null, genres_json: '[]', rating: null, vote_count: null,
            tmdb_id: null, match_state: 'none', match_confidence: null,
        },
        {
            media_key: 'lf:direct', channel_id: 888, media_type: 'tv', title: 'Direct',
            poster_path: '/direct.jpg', genres_json: '["Comedy"]', rating: 6.9,
            vote_count: 3, tmdb_id: 33, match_state: 'auto', match_confidence: 0.42,
        },
    ];
    for (const row of rows) {
        insertMetadata.run(
            row.media_key, row.channel_id, row.media_type, row.title,
            row.original_title ?? null, row.year ?? null, row.season ?? null,
            row.episode ?? null, row.overview ?? null, row.poster_path ?? null,
            row.backdrop_path ?? null, row.genres_json ?? '[]',
            row.runtime_minutes ?? null, row.rating ?? null, row.vote_count ?? null,
            row.tmdb_id ?? null, row.match_state, row.match_confidence ?? null, 1,
        );
    }

    const aliases = options.aliases || [
        ['lf:one', 'lf:one'],
        ['msg:-42:15', 'lf:one'],
        ['name:-42:One.mkv:100', 'lf:one'],
        ['stack:s1', 'lf:one'],
        ['client:local-only', 'lf:one'],
        ['lf:safe', 'lf:safe'],
        ['msg:-43:16', 'lf:safe'],
        ['lf:broken', 'lf:broken'],
        ['lf:skipped', 'lf:skipped'],
        ['lf:direct', 'lf:direct'],
        ['msg:888:22', 'lf:direct'],
    ];
    for (const [alias, mediaKey] of aliases) insertAlias.run(alias, mediaKey);

    if (options.legacyCustom) {
      insertMetadata.run(
        'lf:legacy', -42, 'movie', 'Legacy custom', null, null, null, null,
        'Overview', null, null, '[]', null, null, null, null, 'custom', 1, 1,
      );
      insertAlias.run('lf:legacy', 'lf:legacy');
      insertAlias.run('msg:-42:17', 'lf:legacy');
      fs.writeFileSync(path.join(artworkCache, cacheName('lf:legacy')), options.legacyCustom);
    }

    const safeImage = pngBytes('safe-custom-poster');
    const safeSha = createHash('sha256').update(safeImage).digest('hex');
    insertMeta.run('custom-poster:lf:safe', safeSha);
    fs.writeFileSync(path.join(artworkCache, cacheName('lf:safe')), safeImage);
    db.close();

    return { root, dbPath, artworkCache, customStore, safeImage, safeSha };
}

async function scriptModule() {
    return import(pathToFileURL(scriptPath).href);
}

async function generate(options = {}) {
    const mod = await scriptModule();
    const outDir = options.outDir || tempDir('poster-snapshots-out-');
    const info = await mod.buildSnapshots({
        dbPath: options.dbPath,
        outDir,
        revision: options.revision ?? 5,
        createdAt: options.createdAt ?? 1_700_000_000,
        artworkCacheDir: options.artworkCacheDir,
        customStoreDir: options.customStoreDir,
    });
    return { mod, outDir, info };
}

function readJson(file) {
    return JSON.parse(fs.readFileSync(file, 'utf8'));
}

test('buildSnapshots emits channel-local TRP2 setup and TRP1 snapshot documents', async () => {
    const fixtureInfo = fixture();
    const { outDir, info } = await generate({
        dbPath: fixtureInfo.dbPath,
        artworkCacheDir: fixtureInfo.artworkCache,
        customStoreDir: fixtureInfo.customStore,
    });

    assert.equal(info.format, 'TRP2-build-manifest');
    assert.equal(info.storage, 'content-channel');
    const files = fs.readdirSync(path.join(outDir, 'channels', '777')).sort();
    assert.deepEqual(files, [SETUP_FILE, SNAPSHOT_FILE]);

    const setup = readJson(path.join(outDir, 'channels', '777', SETUP_FILE));
    assert.deepEqual(Object.keys(setup), [
        'format', 'posterChannelId', 'inviteLink', 'revision', 'createdAt',
        'snapshotMessageId', 'snapshotRevision', 'snapshotHash',
        'legacyPosterChannelId', 'legacyInviteLink',
    ]);
    assert.equal(setup.format, 'TRP2');
    assert.equal(setup.posterChannelId, 777);
    assert.equal(setup.inviteLink, '');
    assert.equal(setup.snapshotMessageId, null);
    assert.equal(setup.snapshotRevision, null);
    assert.equal(setup.snapshotHash, null);
    assert.equal(setup.legacyPosterChannelId, null);
    assert.equal(setup.legacyInviteLink, null);
    assert.equal(setup.revision, 5);
    assert.equal(setup.createdAt, 1_700_000_000);

    const snapshot = readJson(path.join(outDir, 'channels', '777', SNAPSHOT_FILE));
    assert.deepEqual(Object.keys(snapshot), [
        'format', 'revision', 'sourceChannelId', 'createdAt', 'contentHash', 'items',
    ]);
    assert.equal(snapshot.format, 'TRP1');
    assert.equal(snapshot.revision, 5);
    assert.equal(snapshot.sourceChannelId, 777);
    assert.equal(snapshot.createdAt, 1_700_000_000);
    assert.ok(snapshot.items.length >= 2);

    const manifest = readJson(path.join(outDir, 'manifest.json'));
    assert.equal(manifest.folderMapping['-42'].deviceFolderId, 777);
    assert.equal(manifest.folderMapping['-42'].sourceChannelId, 777);
    assert.equal(manifest.folderMapping['-43'].deviceFolderId, 777);
    assert.equal(manifest.folderMapping['888'].deviceFolderId, 888);
    assert.equal(manifest.setupFile, SETUP_FILE);
    assert.equal(manifest.snapshotFile, SNAPSHOT_FILE);
    assert.equal(manifest.counts.metadataRows, 5);
    assert.equal(manifest.counts.omittedCustomRows, 1);
});

test('portable aliases rewrite shared folder ids and drop local-only aliases', async () => {
    const mod = await scriptModule();
    const aliases = mod.portableAliases(
        ['msg:-42:15', 'name:-42:One.mkv:100', 'lf:one', 'stack:s1', 'client:local-only'],
        -42,
        777,
    );
    assert.ok(aliases.includes('msg:-42:15'));
    assert.ok(aliases.includes('msg:777:15'));
    assert.ok(aliases.includes('name:777:One.mkv:100'));
    assert.ok(aliases.includes('lf:one'));
    assert.ok(aliases.includes('stack:s1'));
    assert.ok(!aliases.some(alias => alias.startsWith('client:')));
});

test('content hash follows canonical item shape and excludes transport message ids', async () => {
    const fixtureInfo = fixture();
    const { outDir, info } = await generate({
        dbPath: fixtureInfo.dbPath,
        artworkCacheDir: fixtureInfo.artworkCache,
        customStoreDir: fixtureInfo.customStore,
    });
    const snapshot = readJson(path.join(outDir, 'channels', '777', SNAPSHOT_FILE));
    const mod = await scriptModule();

    assert.equal(mod.contentHash(snapshot.items), snapshot.contentHash);
    const withTransportIds = snapshot.items.map(item => ({
        ...item,
        customMessageId: 4242,
    }));
    assert.equal(mod.contentHash(withTransportIds), snapshot.contentHash);
    const tampered = snapshot.items.map((item, index) => (
        index === 0 ? { ...item, title: `${item.title} changed` } : item
    ));
    assert.notEqual(mod.contentHash(tampered), snapshot.contentHash);
    assert.ok(info.snapshots.some(entry => entry.contentHash === snapshot.contentHash));
});

test('custom rows without a verifiable image are omitted, not emitted with a broken hash', async () => {
    const fixtureInfo = fixture();
    const { outDir } = await generate({
        dbPath: fixtureInfo.dbPath,
        artworkCacheDir: fixtureInfo.artworkCache,
        customStoreDir: fixtureInfo.customStore,
    });
    const snapshot = readJson(path.join(outDir, 'channels', '777', SNAPSHOT_FILE));
    const keys = snapshot.items.map(item => item.key);
    assert.ok(!keys.includes('lf:broken'));
    assert.ok(keys.includes('lf:safe'));

    const safe = snapshot.items.find(item => item.key === 'lf:safe');
    assert.equal(safe.customSha256, fixtureInfo.safeSha);
    assert.equal(safe.customMessageId, null);
    assert.deepEqual(fs.readFileSync(path.join(outDir, 'custom', `${fixtureInfo.safeSha}.img`)), fixtureInfo.safeImage);

    const manifest = readJson(path.join(outDir, 'manifest.json'));
    assert.equal(manifest.counts.omittedCustomRows, 1);
    assert.ok(manifest.customImages.some(entry => entry.sha256 === fixtureInfo.safeSha));
});

test('legacy custom posters recover their hash from cached artwork', async () => {
    const legacyImage = pngBytes('legacy-custom-poster-without-meta');
    const legacySha = createHash('sha256').update(legacyImage).digest('hex');
    const fixtureInfo = fixture({ legacyCustom: legacyImage });
    const { outDir, info } = await generate({
        dbPath: fixtureInfo.dbPath,
        artworkCacheDir: fixtureInfo.artworkCache,
        customStoreDir: fixtureInfo.customStore,
    });
    const snapshot = readJson(path.join(outDir, 'channels', '777', SNAPSHOT_FILE));
    const legacy = snapshot.items.find(item => item.key === 'lf:legacy');
    assert.ok(legacy, 'Legacy custom row was dropped instead of recovered from cached artwork');
    assert.equal(legacy.matchState, 'custom');
    assert.equal(legacy.customSha256, legacySha);
    assert.deepEqual(fs.readFileSync(path.join(outDir, 'custom', `${legacySha}.img`)), legacyImage);
    assert.equal(info.counts.omittedCustomRows, 1);
});

test('snapshots are grouped by resolved source channel, not by desktop folder id', async () => {
    const fixtureInfo = fixture();
    const { outDir } = await generate({
        dbPath: fixtureInfo.dbPath,
        artworkCacheDir: fixtureInfo.artworkCache,
        customStoreDir: fixtureInfo.customStore,
    });
    const manifest = readJson(path.join(outDir, 'manifest.json'));
    assert.deepEqual(manifest.snapshots.map(entry => entry.sourceChannelId).sort(), [777, 888]);
    const direct = readJson(path.join(outDir, 'channels', '888', SNAPSHOT_FILE));
    assert.equal(direct.sourceChannelId, 888);
    assert.deepEqual(direct.items.map(item => item.key), ['lf:direct']);
});
