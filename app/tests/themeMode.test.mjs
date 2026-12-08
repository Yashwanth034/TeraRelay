import assert from 'node:assert/strict';
import test from 'node:test';

import {
  isThemeToggleEnabled,
  resolveActiveCustomThemeId,
  resolveInitialTheme,
} from '../src/theme/themeMode.ts';

test('mobile app stays dark despite a saved light preference', () => {
  assert.equal(resolveInitialTheme({
    isMobile: true,
    saved: 'light',
    prefersLight: true,
  }), 'dark');
});

test('desktop keeps its saved light preference', () => {
  assert.equal(resolveInitialTheme({
    isMobile: false,
    saved: 'light',
    prefersLight: true,
  }), 'light');
});

test('desktop falls back to the system preference when no theme is saved', () => {
  assert.equal(resolveInitialTheme({
    isMobile: false,
    saved: null,
    prefersLight: true,
  }), 'light');
  assert.equal(resolveInitialTheme({
    isMobile: false,
    saved: null,
    prefersLight: false,
  }), 'dark');
});

test('mobile ignores saved custom themes', () => {
  assert.equal(resolveActiveCustomThemeId(true, 'light-custom'), null);
  assert.equal(resolveActiveCustomThemeId(false, 'light-custom'), 'light-custom');
});

test('mobile has no theme toggle', () => {
  assert.equal(isThemeToggleEnabled(true), false);
  assert.equal(isThemeToggleEnabled(false), true);
});
