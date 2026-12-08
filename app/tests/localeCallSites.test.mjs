import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const read = (relative) => fs.readFileSync(path.join(root, relative), 'utf8');

test('share, delete, and revoke buttons use catalog keys', () => {
  const share = read('src/components/desktop/dashboard/ShareDialog.tsx');
  const settings = read('src/components/desktop/dashboard/SettingsModal.tsx');
  const english = JSON.parse(read('src/i18n/locales/en.json'));

  assert.match(share, /t\('settings\.copy_share_link'\)/);
  assert.doesNotMatch(share, /t\('common\.copy_share_link'\)/);
  assert.equal(english.settings.copy_share_link, 'Copy share link');

  assert.match(settings, /t\('files\.delete'\)/);
  assert.doesNotMatch(settings, /t\('common\.delete'\)/);
  assert.equal(english.files.delete, 'Delete');

  assert.match(settings, /t\('settings\.revoke_link'\)/);
  assert.doesNotMatch(settings, /t\('settings\.revoke'\)/);
  assert.equal(english.settings.revoke_link, 'Revoke link');
});
