import assert from 'node:assert/strict';
import test from 'node:test';

import { buildPosterItems, collectFolderFiles, posterRowLayout, stackPosterOverrides } from '../src/posterItems.ts';
import { snapshotSeed } from '../../scripts/build-poster-snapshots.mjs';

function file(id, name, overrides = {}) {
    return {
        id,
        name,
        size: 1024,
        type: 'video',
        icon_type: 'video',
        created_at: '2026-01-01T00:00:00Z',
        ...overrides,
    };
}

function folder(name, path, files = [], folders = []) {
    return {
        name,
        path,
        files,
        folders,
        file_count: files.length,
        total_bytes: files.reduce((sum, item) => sum + item.size, 0),
    };
}

test('collectFolderFiles includes nested season files exactly once', () => {
    const episodeOne = file(1, 'S01E01.mkv');
    const episodeTwo = file(2, 'S02E01.mkv');
    const root = folder('Show', 'Show', [], [
        folder('Season 1', 'Show/Season 1', [episodeOne]),
        folder('Season 2', 'Show/Season 2', [episodeTwo]),
    ]);

    assert.deepEqual(collectFolderFiles(root).map(item => item.id), [1, 2]);
});

test('buildPosterItems keeps a folder collapsed into one poster card', () => {
    const episodes = [file(1, 'S01E01.mkv'), file(2, 'S01E02.mkv')];
    const loose = file(3, 'Movie.mkv');
    const group = folder('Show', 'Show', episodes);

    const items = buildPosterItems({
        folders: [group],
        looseFiles: [loose],
        metadataByKey: {},
        artworkByKey: {},
        folderId: 7,
    });

    assert.equal(items.length, 2);
    assert.deepEqual(items.map(item => item.name), ['Show', 'Movie.mkv']);
    assert.equal(items[0].folder, group);
    assert.equal(items[0].file, undefined);
    assert.equal(items[1].file, loose);
});

test('buildPosterItems uses the first available folder poster artwork', () => {
    const first = file(1, 'S01E01.mkv', { logical_file_id: 'lf-first' });
    const second = file(2, 'S01E02.mkv', { logical_file_id: 'lf-second' });
    const group = folder('Show', 'Show', [first, second]);

    const items = buildPosterItems({
        folders: [group],
        looseFiles: [],
        metadataByKey: {
            'lf:lf-second': { mediaKey: 'tmdb-2', matchState: 'auto' },
            'lf:lf-first': { mediaKey: 'tmdb-1', matchState: 'manual' },
        },
        artworkByKey: {
            'tmdb-1:poster': 'data:image/jpeg;base64,AAAA',
            'tmdb-2:poster': 'data:image/jpeg;base64,BBBB',
        },
        folderId: 7,
    });

    assert.equal(items[0].imageUrl, 'data:image/jpeg;base64,AAAA');
});

test('buildPosterItems retains folder metadata before lazy artwork is fetched', () => {
    const episode = file(1, 'S01E01.mkv', { logical_file_id: 'lf-lazy' });
    const group = folder('Show', 'Show', [episode]);

    const [item] = buildPosterItems({
        folders: [group],
        looseFiles: [],
        metadataByKey: {
            'lf:lf-lazy': {
                mediaKey: 'lf:lf-lazy',
                matchState: 'auto',
                posterPath: '/poster.jpg',
            },
        },
        artworkByKey: {},
        folderId: 7,
    });

    assert.equal(item.metadata.mediaKey, 'lf:lf-lazy');
    assert.equal(item.imageUrl, undefined);
});

test('seeded snapshot metadata and artwork produce data:image poster cards', () => {
    const snapshot = {
        items: [{
            key: 'lf:seeded',
            aliases: ['lf:seeded', 'msg:777:15'],
            mediaType: 'movie',
            title: 'Seeded',
            matchState: 'auto',
        }],
    };
    const seed = snapshotSeed(snapshot, {
        'lf:seeded:poster': 'data:image/png;base64,AAAA',
    });
    const loose = file(15, 'Seeded.mkv', { logical_file_id: 'seeded' });

    const [item] = buildPosterItems({
        folders: [],
        looseFiles: [loose],
        metadataByKey: seed.metadataByKey,
        artworkByKey: seed.artworkByKey,
        folderId: 777,
    });

    assert.match(item.imageUrl, /^data:image\//);
});

test('seeded custom poster metadata renders exactly like an automatic match', () => {
    const snapshot = {
        items: [{
            key: 'lf:custom',
            aliases: ['lf:custom', 'msg:777:19'],
            mediaType: 'movie',
            title: 'Manually added poster',
            matchState: 'custom',
            customSha256: 'a'.repeat(64),
        }],
    };
    const seed = snapshotSeed(snapshot, {
        'lf:custom:poster': 'data:image/jpeg;base64,CUSTOM',
    });
    const loose = file(19, 'Manually added poster.mkv', { logical_file_id: 'custom' });

    const [item] = buildPosterItems({
        folders: [],
        looseFiles: [loose],
        metadataByKey: seed.metadataByKey,
        artworkByKey: seed.artworkByKey,
        folderId: 777,
    });

    assert.equal(item.metadata.matchState, 'custom');
    assert.equal(item.imageUrl, 'data:image/jpeg;base64,CUSTOM');
});

test('stack poster card uses a custom poster from a version member', () => {
    const header = file(10, 'Varudu', { logical_file_id: 'lf-stack', stack_id: 'stack-varudu' });
    const primary = file(11, 'Varudu.mkv', { logical_file_id: 'lf-primary', stack_id: 'stack-varudu' });
    const alternate = file(12, 'Varudu.avi', { logical_file_id: 'lf-custom', stack_id: 'stack-varudu' });
    const overrides = stackPosterOverrides({
        files: [header],
        stackFiles: [primary, alternate],
        metadataByKey: {
            'stack:stack-varudu': { mediaKey: 'stack:stack-varudu', matchState: 'auto', posterPath: '/auto.jpg' },
            'lf:lf-custom': { mediaKey: 'lf:lf-custom', matchState: 'custom' },
        },
        artworkByKey: {
            'stack:stack-varudu:poster': 'data:image/jpeg;base64,AUTO',
            'lf:lf-custom:poster': 'data:image/jpeg;base64,CUSTOM',
        },
        folderId: 7,
    });

    assert.equal(overrides.metadataByKey['stack:stack-varudu'].matchState, 'custom');
    assert.equal(overrides.artworkByKey['stack:stack-varudu:poster'], 'data:image/jpeg;base64,CUSTOM');

    const [item] = buildPosterItems({
        folders: [],
        looseFiles: [header],
        metadataByKey: { 'stack:stack-varudu': overrides.metadataByKey['stack:stack-varudu'] },
        artworkByKey: overrides.artworkByKey,
        folderId: 7,
    });
    assert.equal(item.imageUrl, 'data:image/jpeg;base64,CUSTOM');
});

test('stack poster card keeps its own artwork when no member has a custom poster', () => {
    const header = file(13, 'Pushpa', { logical_file_id: 'lf-stack-2', stack_id: 'stack-pushpa' });
    const member = file(14, 'Pushpa.mkv', { logical_file_id: 'lf-member-2', stack_id: 'stack-pushpa' });
    const overrides = stackPosterOverrides({
        files: [header],
        stackFiles: [member],
        metadataByKey: {
            'stack:stack-pushpa': { mediaKey: 'stack:stack-pushpa', matchState: 'auto', posterPath: '/auto.jpg' },
            'lf:lf-member-2': { mediaKey: 'lf:lf-member-2', matchState: 'auto', posterPath: '/member.jpg' },
        },
        artworkByKey: { 'stack:stack-pushpa:poster': 'data:image/jpeg;base64,AUTO' },
        folderId: 7,
    });

    assert.equal(overrides.metadataByKey['stack:stack-pushpa'].matchState, 'auto');
    assert.equal(overrides.artworkByKey['stack:stack-pushpa:poster'], 'data:image/jpeg;base64,AUTO');
});

test('buildPosterItems keeps loose file names and shared state', () => {
    const loose = file(9, 'Original.Name.2026.1080p.mkv');

    const [item] = buildPosterItems({
        folders: [],
        looseFiles: [loose],
        metadataByKey: {},
        artworkByKey: {},
        folderId: 7,
        readOnly: true,
    });

    assert.equal(item.name, 'Original.Name.2026.1080p.mkv');
    assert.equal(item.readOnly, true);
});

test('poster rows stay a handful of cards wide for a large library', () => {
    const narrow = posterRowLayout(480, 100_000, 210, 14);
    assert.equal(narrow.columns, 2);
    assert.equal(narrow.rowCount, 50_000);

    const wide = posterRowLayout(1180, 100_000, 210, 14);
    assert.equal(wide.columns, 5);
    assert.equal(wide.rowCount, 20_000);
    assert.ok(wide.rowHeight > 200);
});
