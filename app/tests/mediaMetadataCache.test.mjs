import assert from 'node:assert/strict';
import test from 'node:test';

import { MAX_CACHED_MEDIA_METADATA, mergeMediaMetadataCache } from '../src/mediaMetadataCache.ts';

function metadata(title) {
    return {
        mediaKey: `media:${title}`,
        mediaType: 'movie',
        title,
        genres: [],
        matchState: 'auto',
        updatedAt: 1,
    };
}

test('metadata from previous channels remains available when another channel is loaded', () => {
    const firstChannel = mergeMediaMetadataCache({}, [
        { clientKey: 'msg:10:1', metadata: metadata('First Channel Movie') },
    ]);
    const secondChannel = mergeMediaMetadataCache(firstChannel, [
        { clientKey: 'msg:20:1', metadata: metadata('Second Channel Movie') },
    ]);

    assert.equal(secondChannel['msg:10:1'].title, 'First Channel Movie');
    assert.equal(secondChannel['msg:20:1'].title, 'Second Channel Movie');
});

test('metadata updates refresh recency without losing unrelated channel entries', () => {
    const initial = {
        'msg:10:1': metadata('Old'),
        'msg:20:1': metadata('Other Channel'),
    };
    const updated = mergeMediaMetadataCache(initial, [
        { clientKey: 'msg:10:1', metadata: metadata('Updated') },
    ]);

    assert.deepEqual(Object.keys(updated), ['msg:20:1', 'msg:10:1']);
    assert.equal(updated['msg:10:1'].title, 'Updated');
});

test('metadata cache has a fixed upper bound', () => {
    const initial = {};
    for (let index = 0; index < MAX_CACHED_MEDIA_METADATA; index += 1) {
        initial[`msg:1:${index}`] = metadata(`Movie ${index}`);
    }
    const bounded = mergeMediaMetadataCache(initial, [
        { clientKey: 'msg:2:1', metadata: metadata('New Channel Movie') },
    ]);

    assert.equal(Object.keys(bounded).length, MAX_CACHED_MEDIA_METADATA);
    assert.equal(bounded['msg:1:0'], undefined);
    assert.equal(bounded['msg:1:1'].title, 'Movie 1');
    assert.equal(bounded['msg:2:1'].title, 'New Channel Movie');
});
