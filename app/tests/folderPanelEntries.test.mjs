import assert from 'node:assert/strict';
import test from 'node:test';

import { buildFolderPanelEntries } from '../src/folderPanelEntries.ts';

function file(id, name) {
    return { id, name, size: 100, type: 'video', created_at: '2026-01-01T00:00:00Z' };
}

function folder(name, path, files = [], folders = []) {
    return { name, path, files, folders, file_count: files.length, total_bytes: 0 };
}

test('folder panel entries list nested seasons and episodes by default', () => {
    const root = folder('Show', 'Show', [file(1, 'Trailer.mkv')], [
        folder('Season 1', 'Show/Season 1', [file(2, 'S01E01.mkv'), file(3, 'S01E02.mkv')]),
        folder('Season 2', 'Show/Season 2', [file(4, 'S02E01.mkv')]),
    ]);

    const entries = buildFolderPanelEntries(root);

    assert.deepEqual(entries.map(entry => entry.kind === 'folder' ? `folder:${entry.folder.name}` : `file:${entry.file.name}`), [
        'folder:Show',
        'file:Trailer.mkv',
        'folder:Season 1',
        'file:S01E01.mkv',
        'file:S01E02.mkv',
        'folder:Season 2',
        'file:S02E01.mkv',
    ]);
    assert.deepEqual(entries.map(entry => entry.depth), [0, 1, 1, 2, 2, 1, 2]);
});

test('folder panel entries keep a collapsed folder header but hide its children', () => {
    const root = folder('Show', 'Show', [], [
        folder('Season 1', 'Show/Season 1', [file(2, 'S01E01.mkv')]),
    ]);

    const entries = buildFolderPanelEntries(root, new Set(['Show/Season 1']));

    assert.deepEqual(entries.map(entry => entry.kind === 'folder' ? entry.folder.name : entry.file.name), [
        'Show',
        'Season 1',
    ]);
});

test('folder panel entries collapse the whole tree at the root', () => {
    const root = folder('Show', 'Show', [file(1, 'Movie.mkv')]);

    const entries = buildFolderPanelEntries(root, new Set(['Show']));

    assert.deepEqual(entries.map(entry => entry.kind), ['folder']);
});
