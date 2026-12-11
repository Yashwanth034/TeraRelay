import assert from 'node:assert/strict';
import test from 'node:test';

import {
  canRunUniversalSearch,
  dedupeUniversalResults,
  groupUniversalResults,
  normalizeUniversalSearchQuery,
  normalizeUniversalSearchResults,
  resolveUniversalSearchChannelId,
} from '../src/universalSearch.ts';

function result(id, name, overrides = {}) {
  return {
    file: { id, name, size: 100, folder_id: overrides.channelId === 'c2' ? 22 : 11 },
    channelId: overrides.channelId ?? 'c1',
    channelName: overrides.channelName ?? 'Channel A',
    folderPath: overrides.folderPath ?? null,
    source: overrides.source ?? 'cache',
  };
}

test('resolveUniversalSearchChannelId preserves negative Windows shared-view IDs', () => {
  const [searchResult] = normalizeUniversalSearchResults([{
    file: { id: 7, name: 'Avatar.mkv', size: 42, folder_id: 42 },
    channelId: -42,
    channelName: 'Shared Movies',
    source: 'cache',
  }]);

  assert.equal(searchResult.file.folder_id, 42);
  assert.equal(resolveUniversalSearchChannelId(searchResult.channelId), -42);
  assert.equal(resolveUniversalSearchChannelId('-42'), -42);
  assert.equal(resolveUniversalSearchChannelId(42), 42);
  assert.equal(resolveUniversalSearchChannelId(0), null);
  assert.equal(resolveUniversalSearchChannelId(null), null);
  assert.equal(resolveUniversalSearchChannelId('not-a-channel'), null);
});

test('normalizeUniversalSearchQuery trims surrounding whitespace', () => {
  assert.equal(normalizeUniversalSearchQuery('  avatar  '), 'avatar');
});

test('canRunUniversalSearch requires three characters', () => {
  assert.equal(canRunUniversalSearch('ab'), false);
  assert.equal(canRunUniversalSearch('abc'), true);
  assert.equal(canRunUniversalSearch('  ab  '), false);
});

test('dedupeUniversalResults keeps the first TeraRelay result for a duplicate identity', () => {
  const first = result(2, 'Avatar.mkv', { folderPath: 'Movies' });
  const duplicate = result(2, 'Avatar.mkv', { folderPath: 'Archive' });

  assert.deepEqual(dedupeUniversalResults([first, duplicate]), [first]);
});

test('groupUniversalResults groups by channel and sorts exact matches first', () => {
  const results = [
    result(3, 'Avatar 2.mkv', { channelName: 'Movies', folderPath: 'Sequels' }),
    result(2, 'My Avatar.mkv', { channelName: 'Movies', folderPath: 'Favorites' }),
    result(1, 'Avatar', { channelName: 'Movies', folderPath: 'Root' }),
    result(4, 'Avatar Notes.txt', { channelId: 'c2', channelName: 'Archive' }),
  ];

  const groups = groupUniversalResults(results, 'avatar');

  assert.deepEqual(groups.map(group => group.channelName), ['Archive', 'Movies']);
  assert.deepEqual(groups[1].results.map(item => item.file.name), [
    'Avatar',
    'Avatar 2.mkv',
    'My Avatar.mkv',
  ]);
});

test('normalizeUniversalSearchResults ignores Telegram-source payloads', () => {
  const results = normalizeUniversalSearchResults([
    {
      file: { id: 7, name: 'Avatar.mkv', size: 42, folder_id: 9 },
      channelId: 9,
      channelName: 'Movies',
      source: 'cache',
    },
    {
      file: { id: 8, name: 'Avatar.mkv', size: 42, folder_id: 777 },
      channelId: 777,
      channelName: 'APKVISION.ORG',
      source: 'telegram',
    },
  ]);

  assert.equal(results.length, 1);
  assert.equal(results[0].channelName, 'Movies');
  assert.equal(results.some(item => item.source === 'telegram'), false);
});

test('normalizeUniversalSearchResults accepts the camelCase backend payload', () => {
  const results = normalizeUniversalSearchResults([
    {
      file: { id: 7, name: 'Avatar.mkv', size: 42, folder_id: 9 },
      channelId: 9,
      channelName: 'Movies',
      folderPath: 'Films/Avatar',
      source: 'cache',
    },
  ]);

  assert.equal(results[0].channelId, 9);
  assert.equal(results[0].folderPath, 'Films/Avatar');
  assert.equal(groupUniversalResults(results, 'avatar')[0].channelName, 'Movies');
});
