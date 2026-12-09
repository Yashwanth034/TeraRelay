import assert from 'node:assert/strict';
import test from 'node:test';
import { fileNameFromPath, sanitizeFilename } from '../src/utils.ts';

test('Windows downloads prefix reserved device names without changing ordinary names', () => {
    for (const name of ['CON', 'con.mp4', 'PRN.txt', 'AUX', 'NUL.tar.gz', 'COM1.log', 'COM9', 'LPT1.csv', 'LPT9', 'CONIN$', 'CONOUT$', 'COM¹.mkv', 'LPT².mkv']) {
        assert.equal(sanitizeFilename(name, true), `_${name}`);
    }
    assert.equal(sanitizeFilename('CONCERT.mp4', true), 'CONCERT.mp4');
    assert.equal(sanitizeFilename('日本語 – O\'Brien [1080p].mkv', true), '日本語 – O\'Brien [1080p].mkv');
});

test('Windows downloads strip illegal characters and cap names at a safe component length', () => {
    assert.equal(sanitizeFilename('movie:name?.mkv', true), 'movie_name_.mkv');
    assert.ok(sanitizeFilename('x'.repeat(500), true).length <= 240);
});

test('non-Windows filenames retain their existing sanitization behavior', () => {
    assert.equal(sanitizeFilename('CON.mp4', false), 'CON.mp4');
    assert.equal(sanitizeFilename('movie:name?.mkv', false), 'movie_name_.mkv');
    assert.equal(sanitizeFilename('...'), 'file');
});


test('transfer queue labels show a filename for Windows and POSIX paths', () => {
    assert.equal(fileNameFromPath(['C:', 'Users', 'yash', 'Videos', 'Episode 01.mkv'].join(String.fromCharCode(92))), 'Episode 01.mkv');
    assert.equal(fileNameFromPath('/home/yash/Videos/Episode 01.mkv'), 'Episode 01.mkv');
    assert.equal(fileNameFromPath('C:\\'), 'C:');
    assert.equal(fileNameFromPath(undefined), 'Unnamed file');
});
