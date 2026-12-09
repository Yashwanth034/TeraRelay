import assert from 'node:assert/strict';
import test from 'node:test';

import {
    buildAudioLanguageGroups,
    describeAudioLanguageGroup,
} from '../src/mediaAudioDisplay.ts';

function track(language, index, overrides = {}) {
    return {
        index,
        kind: 'audio',
        codec: 'aac',
        language,
        title: null,
        channels: 2,
        channel_layout: 'stereo',
        ...overrides,
    };
}

test('regular channels show every detected audio language without a Telugu default', () => {
    const groups = buildAudioLanguageGroups([
        track('eng', 1),
        track('tel', 2),
        track('hin', 3),
    ]);

    assert.deepEqual(groups.map(group => group.language), ['English', 'Telugu', 'Hindi']);
    assert.equal(groups[0].trackCount, 1);
});

test('owner channels put Telugu first even when FFprobe has no Telugu tag', () => {
    const groups = buildAudioLanguageGroups([
        track('eng', 1),
        track('hin', 2),
    ], true);

    assert.deepEqual(groups.map(group => group.language), ['Telugu', 'English', 'Hindi']);
    assert.equal(groups[0].isChannelDefault, true);
    assert.equal(describeAudioLanguageGroup(groups[0]), 'Channel default');
});

test('Telugu aliases and repeated Telugu streams produce one Telugu entry', () => {
    const groups = buildAudioLanguageGroups([
        track('eng', 1),
        track('te', 2, { channel_layout: '5.1' }),
        track('TEL', 3, { codec: 'eac3', channel_layout: 'stereo' }),
    ], true);

    const telugu = groups.filter(group => group.language === 'Telugu');
    assert.equal(telugu.length, 1);
    assert.equal(telugu[0].trackCount, 2);
    assert.equal(describeAudioLanguageGroup(telugu[0]), '2 tracks · AAC, EAC3 · 5.1, Stereo');
});

test('equivalent language codes are grouped and preserve distinct track details', () => {
    const groups = buildAudioLanguageGroups([
        track('en', 1),
        track('eng', 2, { codec: 'ac3', title: 'Commentary', channel_layout: null, channels: 6 }),
    ]);

    assert.equal(groups.length, 1);
    assert.equal(groups[0].language, 'English');
    assert.equal(groups[0].trackCount, 2);
    assert.equal(describeAudioLanguageGroup(groups[0]), '2 tracks · AAC, AC3 · Stereo, 6 channels · Commentary');
});

test('untagged streams remain visible as Unknown and are not misidentified as Telugu', () => {
    const groups = buildAudioLanguageGroups([track(null, 1)]);

    assert.deepEqual(groups.map(group => group.language), ['Unknown']);
    assert.equal(groups[0].trackCount, 1);
});

test('owner channels still show the Telugu default when no audio streams are detected', () => {
    const groups = buildAudioLanguageGroups([], true);

    assert.equal(groups.length, 1);
    assert.equal(groups[0].language, 'Telugu');
    assert.equal(groups[0].trackCount, 0);
    assert.equal(describeAudioLanguageGroup(groups[0]), 'Channel default');
});
