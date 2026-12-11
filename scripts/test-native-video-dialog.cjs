/* Real WebKitGTK QA for TeraRelay's current external-video-player workflow. */
const fs = require('node:fs');
const path = require('node:path');
const os = require('node:os');
const http = require('node:http');
const { createRequire } = require('node:module');
const { spawn, spawnSync } = require('node:child_process');
const assert = require('node:assert/strict');

const root = path.resolve(__dirname, '..');
const appRequire = createRequire(path.join(root, 'app/package.json'));
const esbuild = appRequire('esbuild');
const pythonCheck = spawnSync('python3', ['-c', 'import gi; gi.require_version("WebKit2", "4.1"); from gi.repository import WebKit2'], { encoding: 'utf8' });
const runtimeCheck = spawnSync('sh', ['-c', 'command -v xvfb-run && command -v xauth'], { encoding: 'utf8' });
if (pythonCheck.status !== 0 || runtimeCheck.status !== 0) {
  console.error('BLOCKED native WebKitGTK E2E: requires WebKitGTK 4.1, PyGObject, Xvfb and xauth');
  process.exit(2);
}

const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'terarelay-video-dialog-'));
const entry = `
import React from 'react';
import { createRoot } from 'react-dom/client';
import { ExternalVideoPlayerDialog } from './src/components/desktop/dashboard/ExternalVideoPlayerDialog';

const root = createRoot(document.getElementById('root'));
window.__qaCalls = [];
window.__qaToasts = [];
window.__qaClosed = 0;
window.__qaReport = { done: false, pass: false, phase: 'mounting external player dialog' };
window.addEventListener('error', event => {
  window.__qaReport = { done: true, pass: false, phase: 'window error', error: event.message, source: event.filename, line: event.lineno };
});
window.addEventListener('unhandledrejection', event => {
  window.__qaReport = { done: true, pass: false, phase: 'unhandled rejection', error: String(event.reason) };
});
function mount(id, name) {
  root.render(React.createElement(ExternalVideoPlayerDialog, {
    file: { id, name, size: 4096, type: 'video', is_split: true },
    folderId: 42,
    onClose() {
      window.__qaClosed += 1;
      root.render(React.createElement('div', { id: 'qa-dialog-closed' }, 'closed'));
    },
  }));
}
mount(71, 'native-fixture.mkv');
const waitFor = async (predicate, label) => {
  const end = performance.now() + 12000;
  while (performance.now() < end) {
    const value = predicate();
    if (value) return value;
    await new Promise(resolve => setTimeout(resolve, 40));
  }
  throw new Error('Timed out: ' + label);
};
const fail = error => {
  window.__qaReport = { done: true, pass: false, error: String(error), calls: window.__qaCalls, text: document.body.textContent.slice(0, 1000) };
};
mount(71, 'fixture.mkv');
(async () => {
  try {
    await waitFor(() => document.querySelector('[role="dialog"]'), 'external player dialog');
    const playerButtons = await waitFor(() => {
      const buttons = [...document.querySelectorAll('[role="dialog"] button')];
      return buttons.some(button => button.textContent.includes('MPV'))
        && buttons.some(button => button.textContent.includes('VLC')) ? buttons : null;
    }, 'native player list');
    const playerNames = playerButtons.map(button => button.textContent.trim());
    if (playerNames.findIndex(name => name.includes('MPV')) > playerNames.findIndex(name => name.includes('VLC'))) {
      throw new Error('MPV is not ordered before VLC in recommended player list');
    }
    const mpv = playerButtons.find(button => button.textContent.includes('MPV'));
    mpv.click();
    await waitFor(() => window.__qaCalls.some(call => call.name === 'cmd_open_video_in_external_player'), 'MPV native open command');
    const mpvCall = window.__qaCalls.find(call => call.name === 'cmd_open_video_in_external_player');
    if (JSON.stringify(mpvCall.args) !== JSON.stringify({ playerId: 'mpv', messageId: 71, folderId: 42, fileSize: 4096 })) {
      throw new Error('Incorrect MPV native command arguments: ' + JSON.stringify(mpvCall.args));
    }
    await waitFor(() => document.getElementById('qa-dialog-closed'), 'dialog close after MPV handoff');

    mount(72, 'open-with-fixture.mp4');
    await waitFor(() => [...document.querySelectorAll('[role="dialog"] button')].some(button => button.textContent.includes('Open with')), 'second chooser');
    [...document.querySelectorAll('[role="dialog"] button')].find(button => button.textContent.includes('Open with'))?.click();
    await waitFor(() => window.__qaCalls.some(call => call.name === 'cmd_list_open_with_video_apps'), 'registered app enumeration');
    const appButton = await waitFor(() => [...document.querySelectorAll('[role="dialog"] button')].find(button => button.textContent.includes('Celluloid')), 'registered Celluloid app');
    appButton.click();
    await waitFor(() => window.__qaCalls.some(call => call.name === 'cmd_open_video_with_app'), 'Open with native command');
    const appCall = window.__qaCalls.find(call => call.name === 'cmd_open_video_with_app');
    if (JSON.stringify(appCall.args) !== JSON.stringify({ appId: 'celluloid', messageId: 72, folderId: 42, fileSize: 4096 })) {
      throw new Error('Incorrect Open with native command arguments: ' + JSON.stringify(appCall.args));
    }
    await waitFor(() => document.getElementById('qa-dialog-closed'), 'dialog close after Open with handoff');

    mount(73, 'escape-fixture.mp4');
    await waitFor(() => document.querySelector('[role="dialog"]'), 'Escape test dialog');
    window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
    await waitFor(() => document.getElementById('qa-dialog-closed'), 'Escape dismissal');
    window.__qaReport = {
      done: true,
      pass: true,
      checks: ['MPV-first ordering', 'MPV native command arguments', 'Open with registered-app enumeration', 'Open with native command arguments', 'Escape dismissal'],
      calls: window.__qaCalls,
      closed: window.__qaClosed,
      toasts: window.__qaToasts,
    };
  } catch (error) {
    fail(error);
  }
})();
`;

(async () => {
  let server;
  try {
    const built = await esbuild.build({
      stdin: { contents: entry, resolveDir: path.join(root, 'app'), sourcefile: 'native-video-dialog-qa.tsx', loader: 'tsx' },
      bundle: true,
      platform: 'browser',
      format: 'iife',
      target: ['es2022'],
      write: false,
      plugins: [{
        name: 'tauri-qa-bridge',
        setup(build) {
          build.onResolve({ filter: /^@tauri-apps\/api\/core$/ }, () => ({ path: 'tauri-core-bridge', namespace: 'qa' }));
          build.onLoad({ filter: /^tauri-core-bridge$/, namespace: 'qa' }, () => ({
            loader: 'js',
            contents: `export async function invoke(name, args) {
              window.__qaCalls.push({ name, args: args ?? null });
              if (name === 'cmd_list_external_video_players') return [{ id: 'vlc', name: 'VLC' }, { id: 'mpv', name: 'MPV' }];
              if (name === 'cmd_list_open_with_video_apps') return [{ id: 'celluloid', name: 'Celluloid' }];
              return null;
            }`,
          }));
          build.onResolve({ filter: /^sonner$/ }, () => ({ path: 'sonner-bridge', namespace: 'qa' }));
          build.onLoad({ filter: /sonner-bridge/, namespace: 'qa' }, () => ({
            loader: 'js',
            contents: `export const toast = {
              success(message) { window.__qaToasts.push({ level: 'success', message }); },
              error(message) { window.__qaToasts.push({ level: 'error', message }); },
            };`,
          }));
        },
      }],
    });
    const bundle = Buffer.from(built.outputFiles[0].contents).toString('utf8');
    const html = `<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>TeraRelay Native Video Dialog QA</title></head><body><div id="root"></div><script>${bundle}</script></body></html>`;
    server = http.createServer((request, response) => {
      if (request.url === '/' || request.url === '/index.html') {
        response.writeHead(200, { 'content-type': 'text/html; charset=utf-8' });
        response.end(html);
      } else {
        response.writeHead(404); response.end('not found');
      }
    });
    await new Promise((resolve, reject) => { server.once('error', reject); server.listen(0, '127.0.0.1', resolve); });
    const address = server.address();
    const url = `http://127.0.0.1:${address.port}/`;
    const command = spawn('xvfb-run', ['-a', 'python3', path.join(root, 'scripts/test-native-webkit.py'), url], {
      env: { ...process.env, TMPDIR: tmp, TMP: tmp, TEMP: tmp, GST_AUDIO_SINK: 'fakesink', ALSOFT_DRIVERS: 'null' },
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    let stdout = '', stderr = '';
    command.stdout.on('data', data => { stdout += data; });
    command.stderr.on('data', data => { stderr += data; });
    const status = await new Promise((resolve, reject) => { command.once('error', reject); command.once('close', resolve); });
    process.stdout.write(stdout);
    if (status !== 0) throw new Error(stderr.slice(-3500) || `WebKitGTK exited with ${status}`);
    console.log('Native WebKitGTK external video dialog E2E passed.');
  } catch (error) {
    console.error('Native WebKitGTK external video dialog E2E failed:', error.stack || error);
    process.exitCode = 1;
  } finally {
    if (server) await new Promise(resolve => server.close(resolve));
    fs.rmSync(tmp, { recursive: true, force: true });
  }
})();
