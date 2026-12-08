import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const read = (relative) => fs.readFileSync(path.join(root, relative), 'utf8');

test('background window skips Drive, network, and proxy polling', () => {
  const topBar = read('src/components/desktop/dashboard/TopBar.tsx');
  const continuity = read('src/hooks/useDeviceContinuity.ts');
  const network = read('src/hooks/useNetworkStatus.ts');

  assert.match(topBar, /document\.hidden/);
  assert.match(topBar, /15_000/);
  assert.match(topBar, /5000/);
  assert.match(continuity, /document\.hidden/);
  assert.match(continuity, /5_000/);
  assert.match(continuity, /15_000/);
  assert.match(network, /if \([^)]*document\.hidden\) return/);
  assert.match(network, /10000/);

  const posters = read('src/hooks/useMediaMetadata.ts');
  assert.match(posters, /if \(document\.hidden\) return/);
  assert.match(posters, /60_000/);
  assert.match(posters, /METADATA_LOOKUP_CHUNK_SIZE = 100/);
  assert.match(posters, /metadataLoadGenerationRef/);
  assert.match(posters, /const currentStoredMetadata = storedMetadata/);
  assert.doesNotMatch(posters, /storedMetadataFolderId/);
  const metadataCache = read('src/mediaMetadataCache.ts');
  assert.match(metadataCache, /MAX_CACHED_MEDIA_METADATA = 20_000/);
  assert.match(posters, /posterArtworkQueue\.cancelQueued\(artworkScope\)/);
  assert.match(posters, /posterArtworkQueue\.get\(/);
  assert.match(posters, /artworkScope/);
  const artworkQueue = read('src/posterArtworkQueue.ts');
  assert.match(artworkQueue, /new PosterArtworkQueue\(4, 256, 48 \* 1024 \* 1024\)/);
  assert.match(artworkQueue, /cancelQueued\(scope\?: string\)/);
});
