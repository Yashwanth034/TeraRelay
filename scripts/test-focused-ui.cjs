const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { createRequire } = require('node:module');
const root = path.resolve(__dirname, '..');
const appRequire = createRequire(path.join(root, 'app/package.json'));
const ts = appRequire('typescript');
const React = appRequire('react');
const { renderToStaticMarkup } = appRequire('react-dom/server');
const assert = require('node:assert/strict');
const ipc = {
  invoke: async () => null,
  getCurrentWindow: () => ({ listen: async () => () => {}, onResized: async () => () => {}, isFullscreen: async () => false }),
  type: () => 'linux',
  writeText: async () => {},
};
function loader(overrides = {}) {
  const cache = new Map();
  function load(file) {
    file = path.resolve(file);
    if (cache.has(file)) return cache.get(file).exports;
    const mod = { exports: {} };
    cache.set(file, mod);
    const source = ts.transpileModule(fs.readFileSync(file, 'utf8'), {
      compilerOptions: { module: ts.ModuleKind.CommonJS, jsx: ts.JsxEmit.ReactJSX, target: ts.ScriptTarget.ES2022 },
    }).outputText;
    function req(name) {
      if (name in overrides) return overrides[name];
      if (name.startsWith('@tauri-apps/')) return ipc;
      if (name.startsWith('.')) {
        const base = path.resolve(path.dirname(file), name);
        const target = [base, base + '.ts', base + '.tsx', path.join(base, 'index.ts')].find(p => fs.existsSync(p) && fs.statSync(p).isFile());
        return load(target);
      }
      return appRequire(name);
    }
    vm.runInThisContext('(function(require,module,exports){' + source + '\n})', { filename: file })(req, mod, mod.exports);
    return mod.exports;
  }
  return load;
}
const load = loader();
const utils = load(path.join(root, 'app/src/utils.ts'));
let failures = 0;
const pending = [];
function test(name, fn) {
  try {
    const result = fn();
    if (result?.then) pending.push(result.then(() => console.log('PASS ' + name), e => { failures++; console.error('FAIL ' + name + ': ' + e.message); }));
    else console.log('PASS ' + name);
  }
  catch (e) { failures++; console.error('FAIL ' + name + ': ' + e.message); }
}
const queueProps = {
  onCancelAll() {}, onCancelItem() {}, onPauseItem() {}, onResumeItem() {}, onRetryItem() {},
  onPauseGroup() {}, onResumeGroup() {}, onCancelGroup() {}, onDismissItem() {}, onDismissGroup() {},
};

test('isolated real Telegram QA keeps API hash ephemeral when secure storage is unavailable', () => {
  const authUi = fs.readFileSync(path.join(root, 'app/src/components/shared/AuthWizard.tsx'), 'utf8');
  const authRust = fs.readFileSync(path.join(root, 'app/src-tauri/src/commands/auth.rs'), 'utf8');
  assert.ok(authUi.includes("VITE_TERA_REAL_E2E_QA"), 'QA-only real Telegram login gate is missing');
  assert.ok(authUi.includes("cmd_auth_request_code_ephemeral"), 'QA login does not use the ephemeral backend command');
  assert.ok(authUi.includes("!secureStoreAvailable && !qaEphemeralCredentialsAllowed"), 'Production keyring requirement was weakened instead of adding a QA-only exception');
  assert.ok(authRust.includes("cmd_auth_request_code_ephemeral"), 'Ephemeral backend command is missing');
  assert.match(authRust, /request_login_code_inner\([\s\S]*?false\)\.await/, 'Ephemeral login must not persist the API hash');
});

test('isolated real Telegram QA can prime TDLib credentials without logging out', () => {
  const fastUi = fs.readFileSync(path.join(root, 'app/src/context/FastTransferAuthContext.tsx'), 'utf8');
  const tdlib = fs.readFileSync(path.join(root, 'app/src-tauri/src/tdlib_fast.rs'), 'utf8');
  assert.ok(fastUi.includes("VITE_TERA_REAL_E2E_QA"), 'TDLib QA credential recovery is not gated to real-E2E dev mode');
  assert.ok(fastUi.includes("cmd_fast_transfer_prepare_qa_credentials"), 'TDLib cannot accept a one-time QA API hash from the active session');
  assert.ok(fastUi.includes("api_hash"), 'TDLib QA modal has no API-hash-only step');
  assert.ok(tdlib.includes("save_qa_kernel_api_credentials"), 'TDLib QA credentials are not persisted in the kernel keyring');
});

test('Telegram API_ID_INVALID returns the auth wizard to API credentials', () => {
  const authUi = fs.readFileSync(path.join(root, 'app/src/components/shared/AuthWizard.tsx'), 'utf8');
  assert.ok(authUi.includes("message.includes('API_ID_INVALID')"), 'API_ID_INVALID is not handled explicitly');
  assert.ok(authUi.includes("setStep('setup')"), 'Invalid API credentials do not return to setup');
  assert.ok(authUi.includes('Telegram rejected this API ID / API Hash pair.'), 'Invalid API credentials lack a clear user-facing message');
});
for (const [name, bytesKey, status] of [['UploadQueue', 'uploadedBytes', 'uploading'], ['DownloadQueue', 'downloadedBytes', 'downloading']]) {
  test(name + ' does not present missing throughput updates as stopped transfer', () => {
    const component = load(path.join(root, 'app/src/components/desktop/dashboard/' + name + '.tsx'))[name];
    const html = renderToStaticMarkup(React.createElement(component, {
      ...queueProps,
      items: [{ id: 'qa', path: 'fixture.bin', filename: 'fixture.bin', folderId: null, status, progress: 20, [bytesKey]: 200, totalBytes: 1000, speedBytesPerSec: 0 }],
    }));
    assert.ok(!html.includes('>0 B/s<'), 'Active transfer renders 0 B/s');
    assert.ok(html.includes('200 B / 1 KB'), 'Confirmed file bytes changed');
  });
}
test('transfer queues expose named actions, determinate progress and completion/error announcements', () => {
  for (const [name, verb, bytesKey, fileKey, activeStatus] of [
    ['UploadQueue', 'Upload', 'uploadedBytes', 'path', 'uploading'],
    ['DownloadQueue', 'Download', 'downloadedBytes', 'filename', 'downloading'],
  ]) {
    const Component = load(path.join(root, 'app/src/components/desktop/dashboard/' + name + '.tsx'))[name];
    const filename = 'qa-accessible-transfer.bin';
    const render = (status, bytes, progress = 20) => renderToStaticMarkup(React.createElement(Component, {
      ...queueProps,
      onDismissItem() {},
      items: [{
        id: 'qa-accessible', path: filename, filename, folderId: null, status,
        progress, [bytesKey]: bytes, totalBytes: 600, speedBytesPerSec: 1, error: status === 'error' ? 'QA transfer failed' : undefined,
      }],
    }));
    for (const status of [activeStatus, 'pending', 'paused', 'pausing', 'error', 'cancelled', 'success']) {
      const html = render(status, 120);
      assert.ok(html.includes('role="list"'), name + ' list lacks its landmark');
      assert.ok(html.includes('role="listitem"'), name + ' item lacks list identity');
      const buttons = [...html.matchAll(/<button\b[^>]*>[\s\S]*?<\/button>/g)].map(match => match[0]);
      assert.ok(buttons.length > 0, name + ' ' + status + ' had no controls');
      for (const button of buttons) {
        const plainText = button.replace(/<[^>]*>/g, '').trim();
        assert.ok(button.includes('aria-label=') || plainText.length > 0,
          name + ' ' + status + ' has an unnamed keyboard action');
      }
      if (status === activeStatus || status === 'paused' || status === 'pausing') {
        assert.ok(html.includes('role="progressbar"'), name + ' lacks screen-reader progress');
        assert.ok(html.includes('aria-valuenow="20"'), name + ' misreports 120/600 bytes');
        assert.ok(html.includes('aria-valuemin="0"') && html.includes('aria-valuemax="100"'));
        assert.ok(html.includes(verb + ' progress for ' + filename));
      }
      if (status === 'error') assert.ok(html.includes('role="alert"'), name + ' does not announce errors');
      if (status === 'success' || status === 'cancelled') {
        assert.ok(html.includes('role="status"'), name + ' does not announce its terminal state');
      }
    }
  }
});

test('folder upload UI keeps a collection compact with weighted progress and group controls', () => {
  const { UploadQueue } = load(path.join(root, 'app/src/components/desktop/dashboard/UploadQueue.tsx'));
  const shared = {
    folderId: 9100001,
    uploadGroupId: 'season-group',
    uploadGroupName: 'Season 01',
    uploadGroupFileCount: 2,
    uploadGroupTotalBytes: 300,
    uploadGroupSourceRoot: '/fixture',
    driveFolderDirectoryId: 'a'.repeat(32),
  };
  const html = renderToStaticMarkup(React.createElement(UploadQueue, {
    ...queueProps,
    items: [
      {
        ...shared, id: 'episode-01', path: '/fixture/Episode 01.mkv',
        uploadGroupRelativePath: 'Episode 01.mkv', status: 'uploading',
        totalBytes: 200, uploadedBytes: 100, progress: 50,
      },
      {
        ...shared, id: 'episode-02', path: '/fixture/Episode 02.mkv',
        uploadGroupRelativePath: 'Episode 02.mkv', status: 'paused',
        totalBytes: 100, uploadedBytes: 0, progress: 0,
      },
    ],
  }));
  assert.ok(html.includes('Season 01'), 'Collapsed collection name is missing');
  assert.ok(!html.includes('Episode 01.mkv') && !html.includes('Episode 02.mkv'),
    'Collapsed collection leaks individual episode rows into the upload dock');
  assert.ok(html.includes('100 B / 300 B'), 'Collection byte summary does not use confirmed per-file bytes');
  assert.ok(html.includes('aria-valuenow="33"'), 'Collection progress is not weighted by bytes');
  for (const label of [
    'Pause folder upload Season 01',
    'Resume folder upload Season 01',
    'Cancel folder upload Season 01',
  ]) {
    assert.ok(html.includes(label), 'Collection is missing its group action: ' + label);
  }
  assert.ok(html.includes('aria-controls="folder-upload-files-season-group"'),
    'Collection disclosure is not linked to its details list');
  assert.ok(html.includes('Folder upload'), 'Collection card is missing its explicit upload context');
  assert.ok(html.includes('View files'), 'Collection card does not invite expansion');
  assert.ok(html.includes('hidden=""'), 'The folder upload dock should start minimized to avoid covering the file list');
  assert.ok(html.includes('aria-controls="upload-queue-details"'), 'The dock disclosure does not control its details region');
  assert.ok(html.includes('border-telegram-primary/20'), 'Collection card is missing its distinct collection styling');
});

test('folder upload disclosure header is immune to compact action-button sizing', () => {
  const css = fs.readFileSync(path.join(root, 'app/src/App.css'), 'utf8');
  assert.ok(!/\.tr-transfer-item button\s*\{/.test(css),
    'An unscoped transfer-item button rule also crushes the folder upload header');
  assert.ok(!/\.tr-transfer-item button:hover\s*\{/.test(css),
    'An unscoped transfer-item hover rule also moves the folder upload header');
  assert.ok(css.includes('.tr-transfer-item button:not([aria-expanded])'),
    'Compact transfer controls must explicitly exclude expandable folder headers');
  const source = fs.readFileSync(path.join(root, 'app/src/components/desktop/dashboard/UploadQueue.tsx'), 'utf8');
  assert.match(source,
    /<button type="button"\s+className="flex min-w-0 flex-1 items-start gap-3 text-left"\s+aria-expanded=\{expanded\}/,
    'Folder card header must remain a wide flex disclosure button');
});

test('folder contents offer an on-demand scroll toggle', () => {
  const { FolderUploadContents } = load(path.join(root, 'app/src/components/desktop/dashboard/FolderUploadContents.tsx'));
  const shared = {
    uploadGroupId: 'season-group',
    uploadGroupName: 'Season 01',
    uploadGroupFileCount: 12,
  };
  const items = Array.from({ length: 12 }, (_, index) => ({
    ...shared,
    id: `episode-${index}`,
    path: `/fixture/Episode ${index + 1}.mkv`,
    uploadGroupRelativePath: `Episode ${index + 1}.mkv`,
    status: 'success',
    totalBytes: 100,
    uploadedBytes: 100,
    progress: 100,
  }));
  const noop = () => {};
  const props = {
    detailsId: 'folder-upload-files-season-group',
    groupName: 'Season 01',
    items,
    totalFiles: 12,
    onPause: noop,
    onResume: noop,
    onCancel: noop,
    onRetry: noop,
  };
  const html = renderToStaticMarkup(React.createElement(FolderUploadContents, props));
  assert.ok(html.includes('tr-folder-contents-scroll'),
    'Long folder contents do not start in a bounded scroll region');
  assert.ok(html.includes('Show all'),
    'Scrollable folder contents do not offer a Show all toggle');
  assert.ok(html.includes('aria-expanded="false"'),
    'Show all toggle does not report the constrained list state');
  assert.ok(html.includes('aria-controls="folder-upload-files-season-group-list"'),
    'Scroll toggle is not linked to the list it constrains');
  assert.ok(html.includes('tabindex="0"'),
    'Scrollable folder contents are not reachable from the keyboard');
  assert.ok(html.includes('Episode 12.mkv'),
    'The twelfth folder file is missing from the rendered scroll list');
  const short = renderToStaticMarkup(React.createElement(FolderUploadContents, {
    ...props,
    items: items.slice(0, 2),
    totalFiles: 2,
  }));
  assert.ok(!short.includes('tr-folder-contents-scroll') && !short.includes('Show all'),
    'Short folder contents should not grow a dead scrollbar or toggle');
  const css = fs.readFileSync(path.join(root, 'app/src/App.css'), 'utf8');
  assert.match(css, /\.tr-folder-contents-scroll\s*\{[^}]*max-height:/,
    'Folder contents scroll region has no height bound');
  assert.match(css, /\.tr-folder-contents-scroll\s*\{[^}]*overflow-y:\s*scroll/,
    'Folder contents scroll region must keep a visible, independently usable scrollbar');
  assert.match(css, /\.tr-folder-contents-scroll::-webkit-scrollbar\s*\{[^}]*width:/,
    'Folder contents scrollbar has no visible WebKit width');
  const dashboard = fs.readFileSync(path.join(root, 'app/src/components/desktop/DesktopDashboard.tsx'), 'utf8');
  const explorer = fs.readFileSync(path.join(root, 'app/src/components/desktop/dashboard/FileExplorer.tsx'), 'utf8');
  assert.match(dashboard, /tr-main-panel flex-1 min-h-0 flex flex-col/,
    'Main panel must constrain its flex child so the file list can scroll');
  assert.match(explorer, /tr-file-explorer tr-native-scroll min-h-0 flex-1/,
    'Main file explorer must be a bounded scroll container');
  assert.match(css, /\.tr-file-explorer\.tr-native-scroll::-webkit-scrollbar-thumb\s*\{[^}]*background:\s*var\(--color-telegram-subtext\)/,
    'Main file explorer scrollbar thumb must remain visibly distinguishable');
});

test('folder contents scroll toggle expands and re-constrains the list', () => {
  const hookStates = [];
  let hookIndex = 0;
  const hookReact = {
    useState(initial) {
      const index = hookIndex++;
      if (!(index in hookStates)) {
        hookStates[index] = typeof initial === 'function' ? initial() : initial;
      }
      return [hookStates[index], next => {
        hookStates[index] = typeof next === 'function' ? next(hookStates[index]) : next;
      }];
    },
  };
  const loadWithHooks = loader({ react: hookReact });
  const { FolderUploadContents } = loadWithHooks(
    path.join(root, 'app/src/components/desktop/dashboard/FolderUploadContents.tsx')
  );
  const items = Array.from({ length: 5 }, (_, index) => ({
    id: `episode-${index}`,
    uploadGroupId: 'season-group',
    path: `/fixture/Episode ${index}.mkv`,
    status: 'success',
    totalBytes: 100,
    uploadedBytes: 100,
    progress: 100,
  }));
  const noop = () => {};
  const props = {
    detailsId: 'folder-upload-files-season-group',
    groupName: 'Season 01',
    items,
    totalFiles: 5,
    onPause: noop,
    onResume: noop,
    onCancel: noop,
    onRetry: noop,
  };
  const render = () => {
    hookIndex = 0;
    return FolderUploadContents(props);
  };
  const findToggle = node => {
    if (!node || typeof node !== 'object') return null;
    if (Array.isArray(node)) {
      for (const child of node) {
        const found = findToggle(child);
        if (found) return found;
      }
      return null;
    }
    if (node.props) {
      if (node.type === 'button' && node.props['aria-expanded'] === false) return node;
      for (const value of Object.values(node.props)) {
        const found = findToggle(value);
        if (found) return found;
      }
    }
    return null;
  };
  let html = renderToStaticMarkup(render());
  assert.ok(html.includes('tr-folder-contents-scroll'),
    'Long folder contents must start constrained');
  const showAll = findToggle(render());
  assert.ok(showAll, 'Show all toggle is missing from the constrained list');
  showAll.props.onClick();
  html = renderToStaticMarkup(render());
  assert.ok(!html.includes('tr-folder-contents-scroll'),
    'Show all did not release the folder contents height constraint');
  assert.ok(html.includes('aria-expanded="true"'),
    'Show all toggle does not report the expanded list state');
  let restored = null;
  (function walk(node) {
    if (!node || typeof node !== 'object' || restored) return;
    if (Array.isArray(node)) return node.forEach(walk);
    if (node.props) {
      if (node.type === 'button' && node.props['aria-expanded'] === true) restored = node;
      Object.values(node.props).forEach(walk);
    }
  })(render());
  assert.ok(restored, 'Collapse-back-to-scroll toggle is missing');
  restored.props.onClick();
  html = renderToStaticMarkup(render());
  assert.ok(html.includes('tr-folder-contents-scroll') && html.includes('Show all'),
    'Scroll toggle did not re-constrain the folder contents');
});

test('individual uploads and expanded folder contents each own an inner scroll region', () => {
  const upload = fs.readFileSync(path.join(root, 'app/src/components/desktop/dashboard/UploadQueue.tsx'), 'utf8');
  const folder = fs.readFileSync(path.join(root, 'app/src/components/desktop/dashboard/FolderUploadContents.tsx'), 'utf8');
  const css = fs.readFileSync(path.join(root, 'app/src/App.css'), 'utf8');
  assert.ok(upload.includes('className="tr-transfer-list tr-upload-transfer-list p-2 space-y-2"'),
    'Individual upload rows are missing their dedicated list container');
  assert.ok(upload.includes('tabIndex={uploadRows.length > 4 ? 0 : undefined}'),
    'Long individual upload lists must be keyboard-scrollable');
  const { UploadQueue } = load(path.join(root, 'app/src/components/desktop/dashboard/UploadQueue.tsx'));
  const individualItems = Array.from({ length: 11 }, (_, index) => ({
    id: 'upload-' + index,
    path: '/fixture/Upload ' + (index + 1) + '.mkv',
    folderId: null,
    status: 'success',
    totalBytes: 100,
    uploadedBytes: 100,
    progress: 100,
  }));
  const uploadHtml = renderToStaticMarkup(React.createElement(UploadQueue, {
    ...queueProps,
    items: individualItems,
  }));
  assert.match(uploadHtml, /class="tr-transfer-list tr-upload-transfer-list[^"]*"[^>]*tabindex="0"/,
    'An 11-file queue must render its own keyboard-accessible inner scroll region');
  assert.ok(uploadHtml.includes('Upload 11.mkv'),
    'The eleventh individual upload is missing from the rendered scroll list');
  assert.match(css, /\.tr-upload-transfer-list\s*\{[^}]*max-height:[^}]*overflow-y:\s*scroll/,
    'Individual upload list must have its own bounded vertical scroller');
  assert.match(css, /\.tr-upload-transfer-list::-webkit-scrollbar\s*\{[^}]*width:\s*var\(--tr-scrollbar-size\)/,
    'Individual upload scrollbar must use the shared visible scrollbar token');
  assert.match(css, /--tr-scrollbar-size:\s*6px/,
    'Shared scrollbar token must resolve to a visible width');
  assert.ok(folder.includes("className={scrollActive ? 'tr-folder-contents-scroll' : undefined}"),
    'Expanded folder files must keep their independent scroll container');
  assert.match(css, /\.tr-folder-contents-scroll\s*\{[^}]*max-height:[^}]*overflow-y:\s*scroll/,
    'Folder contents must have a separately bounded vertical scroller');
  assert.match(css, /\.tr-folder-contents-scroll::-webkit-scrollbar\s*\{[^}]*width:\s*var\(--tr-scrollbar-size\)/,
    'Folder contents scrollbar must use the shared visible scrollbar token');
  assert.match(css, /\.tr-folder-contents-scroll::-webkit-scrollbar-thumb\s*\{[^}]*background:\s*var\(--color-telegram-subtext\)/,
    'Folder contents scrollbar thumb must be visibly distinguishable');
});

test('channel feed padding follows the measured transfer dock height', () => {
  const { ChannelFeed } = load(path.join(root, 'app/src/components/desktop/dashboard/ChannelFeed.tsx'));
  const noop = () => {};
  const base = {
    files: [], loading: false, error: null, selectedIds: [], activeFolderId: 1,
    showFolderUpload: true, onFileClick: noop, onToggleSelection: noop,
    onDownload: noop, onPreview: noop, onDelete: noop, onRename: noop,
    onFileMove: noop, onManualUpload: noop, onFolderUpload: noop, onDownloadAll: noop,
  };
  const render = extra => renderToStaticMarkup(React.createElement(ChannelFeed, { ...base, ...extra }));
  const tall = render({ hasTransferPanel: true, transferPanelHeight: 420 });
  assert.ok(tall.includes('padding-bottom:532px'),
    'A tall transfer dock must reserve its full height plus the dock offset above the feed bottom');
  const compact = render({ hasTransferPanel: true, transferPanelHeight: 64 });
  assert.ok(compact.includes('padding-bottom:176px'),
    'A collapsed transfer dock must reserve only its measured height');
  const none = render({ hasTransferPanel: false });
  assert.ok(!none.includes('padding-bottom'),
    'The feed must not reserve transfer space when no dock is visible');
});

test('Drive metadata warning stays compact and actionable inside the upload dock', () => {
  const source = fs.readFileSync(path.join(root, 'app/src/components/desktop/dashboard/UploadQueue.tsx'), 'utf8');
  assert.ok(source.includes('tr-drive-sync-warning'),
    'Drive warning still expands into a large multi-paragraph card');
  assert.ok(!source.includes('Only cross-device metadata publication needs verification'),
    'Drive warning still repeats a long secondary explanation');
});

test('verified background Drive syncs clear stale upload warnings', () => {
  const source = fs.readFileSync(path.join(root, 'app/src/hooks/useDeviceContinuity.ts'), 'utf8');
  assert.ok(source.includes('publishVerifiedDriveSync'),
    'background continuity sync success never clears the stale upload warning');
});

test('collapsed upload summary keeps its counts on their own row', () => {
  const source = fs.readFileSync(path.join(root, 'app/src/components/desktop/dashboard/UploadQueue.tsx'), 'utf8');
  assert.ok(source.includes('tr-transfer-summary'),
    'Collapsed folder summary still competes with the Uploads title for one truncated line');
});

test('folder upload episode rows use a distinct progress card with per-file controls', () => {

  const { FolderUploadEpisodeRow } = load(path.join(root, 'app/src/components/desktop/dashboard/FolderUploadEpisodeRow.tsx'));
  const item = {
    id: 'episode-01', path: '/fixture/Episode 01.mkv',
    uploadGroupRelativePath: 'Season 01/Episode 01.mkv',
    status: 'uploading', totalBytes: 200, uploadedBytes: 100, progress: 50,
    speedBytesPerSec: 40,
  };
  const noop = () => {};
  const html = renderToStaticMarkup(React.createElement(FolderUploadEpisodeRow, {
    index: 0, item, onPause: noop, onResume: noop, onCancel: noop, onRetry: noop,
  }));
  assert.ok(html.includes('tr-folder-upload-episode'), 'Expanded folder item is not a custom episode card');
  assert.ok(html.includes('Season 01/Episode 01.mkv'), 'Episode relative path is hidden');
  assert.ok(html.includes('50%'), 'Per-file transfer progress is missing');
  assert.ok(html.includes('aria-label="Pause Season 01/Episode 01.mkv"'), 'Episode pause action is missing');
  assert.ok(html.includes('aria-label="Cancel Season 01/Episode 01.mkv"'), 'Episode cancel action is missing');
});

test('folder collections are interleaved with ordinary files by their first episode date', () => {
  const { buildChannelFolderTree, buildChannelTimeline } = load(path.join(root, 'app/src/channelFolderTree.ts'));
  const file = (id, name, date, folderPath) => ({
    id, name, size: 100, sizeStr: '100 B', type: 'file',
    created_at: date, logical_file_id: name, drive_relative_path: folderPath,
  });
  const files = [
    file(100, 'Earlier.mkv', '2026-11-08T10:00:00Z'),
    file(200, 'Episode 01.mp4', '2026-11-08T11:00:00Z', 'Season 01'),
    file(201, 'Episode 02.mp4', '2026-11-08T11:00:02Z', 'Season 01'),
    file(300, 'Later.mkv', '2026-11-08T12:00:00Z'),
  ];
  const tree = buildChannelFolderTree(files, ['Season 01'], { 'Season 01': 'drive-season-01' });
  const timeline = buildChannelTimeline(tree.folders, tree.looseFiles);
  assert.deepEqual(timeline.map(item => item.kind === 'folder' ? item.folder.name : item.file.name), [
    'Earlier.mkv', 'Season 01', 'Later.mkv',
  ], 'Folder must appear chronologically between older and newer channel files');
  assert.equal(timeline[1].kind, 'folder');
  assert.equal(timeline[1].timestamp, new Date('2026-11-08T11:00:00Z').getTime(),
    'Folder should anchor to its earliest uploaded episode');
});

test('empty folders use their persisted Drive creation time in the channel timeline', () => {
  const { buildChannelFolderTree, buildChannelTimeline } = load(path.join(root, 'app/src/channelFolderTree.ts'));
  const tree = buildChannelFolderTree([
    { id: 1, name: 'Old.mkv', size: 10, type: 'file', created_at: '2026-11-08T10:00:00Z' },
    { id: 2, name: 'New.mkv', size: 10, type: 'file', created_at: '2026-11-08T12:00:00Z' },
  ], ['Empty upload'], { 'Empty upload': 'empty-id' }, {
    'Empty upload': new Date('2026-11-08T11:00:00Z').getTime(),
  });
  const timeline = buildChannelTimeline(tree.folders, tree.looseFiles);
  assert.deepEqual(timeline.map(item => item.kind === 'folder' ? item.folder.name : item.file.name), [
    'Old.mkv', 'Empty upload', 'New.mkv',
  ]);
});

test('channel folder rows expose explicit delete actions only for writable mapped folders', () => {
  const { ChannelFolderGroups } = load(path.join(root, 'app/src/components/desktop/dashboard/ChannelFolderGroups.tsx'));
  const noop = () => {};
  const folder = {
    name: 'Season 01', path: 'Season 01', directory_id: 'drive-season-01',
    folders: [], files: [], file_count: 0, total_bytes: 0,
  };
  const props = {
    folders: [folder], allFiles: [], activeFolderId: 9100001, selectedIds: [],
    onFileClick: noop, onToggleSelection: noop, onDownload: noop,
    onDownloadAll: noop, onPreview: noop, onMore: noop,
    onDeleteFolder: noop,
  };
  const writable = renderToStaticMarkup(React.createElement(ChannelFolderGroups, props));
  assert.ok(writable.includes('Delete folder Season 01 and 0 files'),
    'Mapped folder is missing its delete control');
  const readOnly = renderToStaticMarkup(React.createElement(ChannelFolderGroups, {
    ...props, readOnly: true,
  }));
  assert.ok(!readOnly.includes('Delete folder Season 01'),
    'Read-only channel exposes a destructive folder action');
});

test('channel folder tree preserves nested folders, empty folders and file totals', () => {
  const { buildChannelFolderTree } = load(path.join(root, 'app/src/channelFolderTree.ts'));
  const file = (id, name, path, size) => ({
    id, name, size, sizeStr: size + ' B', type: 'file', logical_file_id: id,
    drive_relative_path: path,
  });
  const tree = buildChannelFolderTree([
    file('ep1', 'Episode 01.mp4', 'Season 01', 100),
    file('ep2', 'Episode 02.mp4', 'Season 01', 200),
    file('trailer', 'Trailer.mkv', 'Season 01/Extras', 300),
    file('outside', 'Loose.mp4', undefined, 50),
    file('unsafe', 'Escaped.mp4', '../outside', 20),
  ], ['Season 01', 'Season 01/Extras', 'Empty folder']);
  const season = tree.folders.find(folder => folder.name === 'Season 01');
  const empty = tree.folders.find(folder => folder.name === 'Empty folder');
  assert.ok(season, 'Season directory is missing');
  assert.equal(season.file_count, 3, 'Nested files are not included in the season total');
  assert.equal(season.total_bytes, 600, 'Nested bytes are not included in the season total');
  assert.equal(season.files.length, 2, 'Season root episodes are not retained');
  assert.equal(season.folders[0].name, 'Extras', 'Nested subfolder was flattened');
  assert.equal(season.folders[0].files[0].name, 'Trailer.mkv', 'Nested file was not placed inside Extras');
  assert.equal(empty.file_count, 0, 'Empty folders must remain visible with an accurate count');
  assert.equal(tree.looseFiles.length, 2, 'Unmapped and unsafe paths must remain at channel root');
});

function createExternalVideoDialogHarness() {
  const hookState = [];
  const effects = [];
  let cursor = 0;
  let dirty = false;
  const calls = [];
  const toasts = [];
  const fakeReact = {
    ...React,
    useState(initial) {
      const index = cursor++;
      if (!(index in hookState)) hookState[index] = typeof initial === 'function' ? initial() : initial;
      return [hookState[index], value => {
        hookState[index] = typeof value === 'function' ? value(hookState[index]) : value;
        dirty = true;
      }];
    },
    useEffect(effect) { effects.push(effect); },
  };
  const invoke = async (name, args) => {
    calls.push({ name, args });
    if (name === 'cmd_list_external_video_players') return [
      { id: 'vlc', name: 'VLC' }, { id: 'mpv', name: 'MPV' },
    ];
    if (name === 'cmd_list_open_with_video_apps') return [
      { id: 'celluloid', name: 'Celluloid' },
    ];
    return null;
  };
  const loadDialog = loader({
    react: fakeReact,
    '@tauri-apps/api/core': { invoke },
    sonner: { toast: Object.fromEntries(['success', 'error'].map(level => [level, message => toasts.push({ level, message })])) },
  });
  const Dialog = loadDialog(path.join(root, 'app/src/components/desktop/dashboard/ExternalVideoPlayerDialog.tsx')).ExternalVideoPlayerDialog;
  const props = { file: { id: 71, name: 'fixture.mkv', size: 1234, type: 'video' }, folderId: 42, onClose() { closed++; } };
  let closed = 0;
  let tree;
  function render() {
    cursor = 0;
    effects.length = 0;
    tree = Dialog(props);
    dirty = false;
    return tree;
  }
  function collect(node, result = []) {
    if (Array.isArray(node)) { for (const child of node) collect(child, result); return result; }
    if (!node || typeof node !== 'object') return result;
    if (node.type === 'button') result.push(node);
    collect(node.props?.children, result);
    return result;
  }
  function button(label) {
    return collect(tree).find(node => {
      const text = flatten(node.props.children);
      return text.includes(label);
    });
  }
  function flatten(node) {
    if (Array.isArray(node)) return node.map(flatten).join(' ');
    if (node === null || node === undefined || typeof node === 'boolean') return '';
    if (typeof node === 'string' || typeof node === 'number') return String(node);
    return flatten(node.props?.children);
  }
  return {
    calls, toasts, render, effects, button, get tree() { return tree; },
    get closed() { return closed; }, get dirty() { return dirty; },
    async flush() { for (let i = 0; i < 6; i++) await new Promise(resolve => setImmediate(resolve)); },
  };
}

test('desktop video routing keeps external players and removes embedded HLS cache UI', () => {
  const settings = fs.readFileSync(path.join(root, 'app/src/components/desktop/dashboard/SettingsModal.tsx'), 'utf8');
  const card = fs.readFileSync(path.join(root, 'app/src/components/desktop/dashboard/FileCard.tsx'), 'utf8');
  const packageJson = JSON.parse(fs.readFileSync(path.join(root, 'app/package.json'), 'utf8'));
  assert.doesNotMatch(settings, /Temporary streaming storage|cmd_get_transcode_cache_info|cmd_clear_streaming_cache|cmd_get_detailed_transcode_cache|cmd_clear_transcode_cache|transcodeCacheMaxGb/);
  assert.doesNotMatch(card, /useCachedVariants|cachedQualities/);
  assert.match(card, /useVideoMetadata/);
  assert.match(card, /VideoMetaBadge/);
  assert.equal(packageJson.dependencies?.['hls.js'], undefined);
  assert.equal(packageJson.dependencies?.mp4box, undefined);
});

test('current video preview routes split MKV files to the external player chooser', () => {
  const source = fs.readFileSync(path.join(root, 'app/src/components/desktop/DesktopDashboard.tsx'), 'utf8');
  assert.ok(source.includes("import { ExternalVideoPlayerDialog } from './dashboard/ExternalVideoPlayerDialog'"));
  assert.ok(source.includes('setExternalVideoFile(file)'));
  assert.ok(source.includes('setPlayingFile(null)'));
  assert.ok(source.includes('externalVideoFile &&'));
});

test('external video chooser sorts MPV first and hands the selected file to native playback', async () => {
  const previousWindow = global.window;
  const listeners = new Map();
  global.window = { addEventListener: (name, fn) => listeners.set(name, fn), removeEventListener: name => listeners.delete(name) };
  try {
    const h = createExternalVideoDialogHarness();
    h.render();
    for (const effect of h.effects) effect();
    await h.flush();
    h.render();
    const buttons = h.button('MPV');
    assert.ok(buttons, 'MPV was not offered by the native player chooser');
    assert.ok(h.button('VLC'), 'VLC was not offered');
    const mpv = h.button('MPV');
    await mpv.props.onClick();
    const open = h.calls.find(call => call.name === 'cmd_open_video_in_external_player');
    assert.deepEqual(open.args, {
      playerId: 'mpv',
      messageId: 71,
      folderId: 42,
      fileSize: 1234,
      logicalFileId: undefined,
    });
    assert.equal(h.closed, 1, 'Successful native player handoff did not close the chooser');
    assert.ok(h.toasts.some(item => item.level === 'success'));
  } finally {
    if (previousWindow === undefined) delete global.window; else global.window = previousWindow;
  }
});

test('external video chooser exposes registered-app fallback only on Linux', () => {
  const source = fs.readFileSync(path.join(root, 'app/src/components/desktop/dashboard/ExternalVideoPlayerDialog.tsx'), 'utf8');
  const platform = fs.readFileSync(path.join(root, 'app/src/hooks/usePlatform.ts'), 'utf8');
  assert.ok(source.includes("if (event.key === 'Escape')"), 'External video chooser does not close on Escape');
  assert.ok(source.includes("invoke<OpenWithVideoApp[]>('cmd_list_open_with_video_apps')"), 'Linux Open with does not query registered desktop applications');
  assert.ok(source.includes("invoke<void>('cmd_open_video_with_app'"), 'Linux Open with does not hand the selected application to the native backend');
  assert.ok(source.includes('Choose another installed video player'), 'Open with action has no accessible helper text');
  assert.match(source, /isLinux\s*&&\s*\(/, 'Open with action is not gated to Linux');
  assert.match(platform, /isLinux:\s*osType\s*===\s*'linux'/, 'Platform hook does not identify Linux');
});

test('external video chooser does not show the unsupported Open with action on Windows', async () => {
  const previousType = ipc.type;
  ipc.type = () => 'windows';
  try {
    const h = createExternalVideoDialogHarness();
    h.render();
    for (const effect of h.effects) effect();
    await h.flush();
    h.render();
    assert.ok(h.button('MPV'), 'Windows MPV option is missing');
    assert.ok(h.button('VLC'), 'Windows VLC option is missing');
    assert.equal(h.button('Open with…'), undefined, 'Windows shows an Open with action the backend cannot execute');
  } finally {
    ipc.type = previousType;
  }
});

test('audio MediaPlayer retains its own navigation and native playback shortcuts', () => {
  const previousWindow = global.window;
  const previousDocument = global.document;
  const listeners = [];
  const audio = { muted: false, paused: true, play() { this.paused = false; return Promise.resolve(); }, pause() { this.paused = true; } };
  global.window = { addEventListener: (name, fn) => { if (name === 'keydown') listeners.push(fn); }, removeEventListener() {} };
  global.document = { querySelector: selector => selector === 'audio' ? audio : null, fullscreenElement: null, exitFullscreen: async () => {} };
  try {
    const effects = [];
    const fakeReact = {
      ...React,
      useState: initial => [typeof initial === 'function' ? initial() : initial, () => {}],
      useRef: initial => ({ current: initial }),
      useEffect: effect => effects.push(effect),
      useCallback: fn => fn,
    };
    const player = loader({ react: fakeReact })(path.join(root, 'app/src/components/desktop/dashboard/MediaPlayer.tsx')).MediaPlayer;
    let next = 0, previous = 0, closed = 0;
    player({ file: { id: 2, name: 'fixture.mp3', size: 123, type: 'audio' }, activeFolderId: 42, onNext: () => next++, onPrev: () => previous++, onClose: () => closed++ });
    effects.forEach(effect => effect());
    const key = key => listeners.at(-1)({ key, target: { tagName: 'DIV', isContentEditable: false }, preventDefault() {} });
    key('ArrowRight'); key('j'); key('m'); key(' '); key('Escape');
    assert.equal(next, 1); assert.equal(previous, 1); assert.equal(audio.muted, true);
    assert.equal(audio.paused, false); assert.equal(closed, 1);
  } finally {
    if (previousWindow === undefined) delete global.window; else global.window = previousWindow;
    if (previousDocument === undefined) delete global.document; else global.document = previousDocument;
  }
});

test('download progress shows confirmed bytes without an independent moving overlay', () => {
  const { DownloadQueue } = load(path.join(root, 'app/src/components/desktop/dashboard/DownloadQueue.tsx'));
  const html = renderToStaticMarkup(React.createElement(DownloadQueue, {
    ...queueProps, items: [{ id: 'qa', filename: 'fixture.mkv', status: 'downloading',
      progress: 90, downloadedBytes: 100, totalBytes: 1000, speedBytesPerSec: 200 }],
  }));
  assert.ok(html.includes('width:10%'), 'Bar percentage disagrees with confirmed byte count');
  assert.ok(!html.includes('animate-progress-indeterminate'), 'Decorative animation advances independently of downloaded bytes');
});
test('version files expose explicit Add version and Manage versions actions', () => {
  const menuLoad = loader({
    'react-i18next': { useTranslation: () => ({ t: key => key }) },
  });
  const { ContextMenu } = menuLoad(path.join(root, 'app/src/components/desktop/dashboard/ContextMenu.tsx'));
  const noop = () => {};
  const base = {
    x: 10, y: 10, onClose: noop, onDownload: noop, onDelete: noop,
    onPreview: noop, onRename: noop, onMove: noop, onAddVersion: noop,
    onManageVersions: noop, folders: [], activeFolderId: 7,
  };
  const plain = renderToStaticMarkup(React.createElement(ContextMenu, {
    ...base,
    file: {
      id: 1, name: 'movie-1080p.mkv', size: 100, sizeStr: '100 B',
      type: 'file', folder_id: 7, logical_file_id: '1'.repeat(32),
    },
  }));
  assert.ok(plain.includes('Add version'), 'Unstacked logical file is missing Add version');
  assert.ok(!plain.includes('Manage versions'), 'Unstacked file unexpectedly shows Manage versions');

  const stacked = renderToStaticMarkup(React.createElement(ContextMenu, {
    ...base,
    file: {
      id: 2, name: 'movie-4k.mkv', size: 200, sizeStr: '200 B',
      type: 'file', folder_id: 7, logical_file_id: '2'.repeat(32),
      stack_id: 'a'.repeat(32), stack_name: 'Movie', stack_version_count: 2,
    },
  }));
  for (const label of ['Add version', 'Manage versions', 'Move stack', 'Rename stack', 'Delete / unstack']) {
    assert.ok(stacked.includes(label), 'Stack context menu is missing: ' + label);
  }
});

test('Add version UI offers upload-new and existing-file flows without drag stacking', () => {
  const modalLoad = loader({
    '../../../context/ConfirmContext': { useConfirm: () => ({ confirm: async () => true }) },
    '../../../hooks/useEscapeToClose': { useEscapeToClose() {} },
  });
  const { VersionStackModal } = modalLoad(path.join(root, 'app/src/components/desktop/dashboard/VersionStackModal.tsx'));
  const noop = () => {};
  const html = renderToStaticMarkup(React.createElement(VersionStackModal, {
    file: {
      id: 1, name: 'movie-1080p.mkv', size: 100, sizeStr: '100 B',
      type: 'file', folder_id: 7, logical_file_id: '1'.repeat(32),
    },
    allFiles: [{
      id: 1, name: 'movie-1080p.mkv', size: 100, sizeStr: '100 B',
      type: 'file', folder_id: 7, logical_file_id: '1'.repeat(32),
    }],
    folderId: 7, initialMode: 'add', readOnly: false,
    onClose: noop, onChanged: noop, onUploadNew: noop, onPreview: noop,
    onDownload: noop, onDownloadAll: noop,
  }));
  assert.ok(html.includes('Upload new version'), 'Upload-new version action missing');
  assert.ok(html.includes('Use existing TeraRelay file'), 'Existing-file version action missing');
  assert.ok(html.includes('Make added file primary'), 'Explicit primary choice missing');
  assert.ok(!html.includes('Drag one file'), 'Version creation regressed to drag-first UX');
});

test('version stacks stay expanded unless the user explicitly collapses them', () => {
  const feed = fs.readFileSync(path.join(root, 'app/src/components/desktop/dashboard/ChannelFeed.tsx'), 'utf8');
  const grouped = fs.readFileSync(path.join(root, 'app/src/components/desktop/dashboard/StackedFileRow.tsx'), 'utf8');

  assert.ok(feed.includes('collapsedStackIds'), 'Channel feed does not remember only explicit user collapses');
  assert.ok(feed.includes('expanded={!collapsedStackIds.has(file.stack_id)}'), 'Stack rows do not default to expanded');
  assert.ok(feed.includes('if (nextExpanded) next.delete(file.stack_id!)'), 'Explicit expand does not clear the user-collapse marker');
  assert.ok(feed.includes('else next.add(file.stack_id!)'), 'Explicit collapse does not persist the user-collapse marker');
  assert.ok(feed.includes('onExpandedChange='), 'Stack row cannot report an explicit user expand/collapse choice');
  assert.ok(grouped.includes('if (expanded && !stack && !loading)'), 'Initially expanded stacks do not load their members automatically');
  assert.ok(!grouped.includes('const [expanded, setExpanded] = useState(false)'), 'Stack row still resets itself to collapsed whenever it remounts');
});

test('stacked files use one expandable group without decorative version badges', () => {
  const feed = fs.readFileSync(path.join(root, 'app/src/components/desktop/dashboard/ChannelFeed.tsx'), 'utf8');
  const grouped = fs.readFileSync(path.join(root, 'app/src/components/desktop/dashboard/StackedFileRow.tsx'), 'utf8');
  const grid = fs.readFileSync(path.join(root, 'app/src/components/desktop/dashboard/FileCard.tsx'), 'utf8');
  const list = fs.readFileSync(path.join(root, 'app/src/components/desktop/dashboard/FileListItem.tsx'), 'utf8');
  const mobile = fs.readFileSync(path.join(root, 'app/src/components/mobile/TouchFileList.tsx'), 'utf8');
  const modal = fs.readFileSync(path.join(root, 'app/src/components/desktop/dashboard/VersionStackModal.tsx'), 'utf8');

  assert.ok(feed.includes('<StackedFileRow'), 'Channel feed does not route stacked files into the grouped card');
  assert.ok(feed.includes('file.stack_id && (file.stack_version_count ?? 0) > 1'), 'Grouped-card routing lost the stable stack guard');
  assert.ok(grouped.includes("invoke<FileStackView>('cmd_get_file_stack'"), 'Grouped card does not load the existing stack manifest');
  assert.ok(grouped.includes('tr-version-group__body'), 'Grouped card has no contained expanded body');
  assert.ok(grouped.includes('ChevronDown') && grouped.includes('ChevronRight'), 'Grouped card lost its quiet expand/collapse control');
  const parentMarkup = grouped.split('{expanded && (')[0];
  assert.ok(!parentMarkup.includes('<PremiumFileThumbnail'), 'Group parent must not duplicate a member thumbnail');
  assert.ok(!parentMarkup.includes('formatBytes(file.size)'), 'Group parent must not duplicate member size metadata');
  assert.ok(!parentMarkup.includes('getPremiumFileMeta(file)'), 'Group parent must not duplicate member quality metadata');
  assert.ok(parentMarkup.includes('onDownloadAll(current.members.map(member => member.file))'), 'Group download must reuse the existing bulk-download path');
  assert.ok(parentMarkup.includes('Download all files in'), 'Group download action should be explicit without adding visible labels');

  for (const [name, source] of [['grid', grid], ['list', list], ['mobile', mobile]]) {
    assert.ok(!source.includes('stack_version_count'), name + ' view reintroduced a rendered stack-count badge');
  }
  assert.ok(!modal.includes('<Crown'), 'Stack manager reintroduced the crown decoration');
  assert.ok(!/>\s*Primary\s*</.test(modal), 'Stack manager reintroduced a visible PRIMARY badge');
  assert.ok(!modal.includes('Timeline anchor'), 'Stack manager exposed the internal timeline-anchor label');
});

test('auto-created technical stack names are presented as clean content titles', () => {
  const { getPremiumFileTitle } = load(path.join(root, 'app/src/filePresentation.ts'));
  assert.equal(
    getPremiumFileTitle({
      id: 1,
      name: 'Interstellar.1080p.BluRay.mkv',
      stack_name: 'Interstellar.1080p.BluRay.mkv',
      size: 1,
      sizeStr: '1 B',
      type: 'file',
    }),
    'Interstellar',
  );
  assert.equal(
    getPremiumFileTitle({
      id: 2,
      name: 'Interstellar.1080p.BluRay.mkv',
      stack_name: 'Director Cut',
      size: 1,
      sizeStr: '1 B',
      type: 'file',
    }),
    'Director Cut',
    'Deliberate custom stack names must stay untouched',
  );
});

test('rich media metadata stays on-demand and enriches cached file rows', () => {
  const details = fs.readFileSync(path.join(root, 'app/src/components/desktop/dashboard/MediaDetailsPanel.tsx'), 'utf8');
  const hook = fs.readFileSync(path.join(root, 'app/src/hooks/useRichMediaMetadata.ts'), 'utf8');
  const cachedRow = fs.readFileSync(path.join(root, 'app/src/components/shared/RichFileMetaText.tsx'), 'utf8');
  const feed = fs.readFileSync(path.join(root, 'app/src/components/desktop/dashboard/ChannelFeed.tsx'), 'utf8');
  const grouped = fs.readFileSync(path.join(root, 'app/src/components/desktop/dashboard/StackedFileRow.tsx'), 'utf8');
  const menu = fs.readFileSync(path.join(root, 'app/src/components/desktop/dashboard/ContextMenu.tsx'), 'utf8');

  assert.ok(details.includes("useRichMediaMetadata("), 'File-details panel does not load rich media metadata');
  for (const label of ['Resolution', 'Dynamic range', 'Codec', 'Container', 'Duration', 'Audio', 'Subtitles', 'Channel']) {
    assert.ok(details.includes(label), 'File-details panel is missing ' + label);
  }
  assert.ok(hook.includes("enabled: eligible && enabled"), 'Metadata hook no longer has an explicit on-demand gate');
  assert.ok(cachedRow.includes("useRichMediaMetadata(file.id, folderId, file.name, false)"), 'File rows can trigger media probing instead of reading cache only');
  assert.ok(feed.includes('<RichFileMetaText'), 'Channel rows do not consume cached rich metadata');
  assert.ok(grouped.includes('<RichFileMetaText'), 'Stack member rows do not consume cached rich metadata');
  assert.ok(menu.includes('File details'), 'Context menu is missing File details');
  assert.ok(menu.includes("!file.stack_id && onDetails"), 'Group parent incorrectly exposes member-level file details');
});

test('rich media presentation keeps the main list compact', () => {
  const { getRichFileMeta, formatCompactMediaDuration, formatVideoCodec } = load(path.join(root, 'app/src/filePresentation.ts'));
  const file = {
    id: 1,
    name: 'Interstellar.2160p.HDR.mkv',
    size: 4300000000,
    sizeStr: '4.3 GB',
    type: 'file',
  };
  const metadata = {
    duration_secs: 10140,
    width: 3840,
    height: 2160,
    video_codec: 'hevc',
    video_profile: 'Main 10',
    pixel_format: 'yuv420p10le',
    dynamic_range: 'HDR10',
    container: 'MKV',
    audio_tracks: [],
    subtitle_tracks: [],
  };
  assert.equal(formatCompactMediaDuration(metadata.duration_secs), '2h 49m');
  assert.equal(formatVideoCodec(metadata.video_codec), 'HEVC');
  assert.equal(getRichFileMeta(file, metadata), '4K · HDR · HEVC · 2h 49m');
  assert.ok(getRichFileMeta(file, metadata).split(' · ').length <= 4, 'Main-list metadata became cluttered');
});

test('duplicate detection is byte-verified and filename-only matches cannot become duplicates', () => {
  const backend = fs.readFileSync(path.join(root, 'app/src-tauri/src/commands/fs.rs'), 'utf8');
  const transfers = fs.readFileSync(path.join(root, 'app/src-tauri/src/commands/transfers.rs'), 'utf8');
  const upload = fs.readFileSync(path.join(root, 'app/src/hooks/useFileUpload.ts'), 'utf8');
  const dialog = fs.readFileSync(path.join(root, 'app/src/context/UploadSuggestionContext.tsx'), 'utf8');

  assert.ok(transfers.includes('hash_file_range(path, 0, before.size)'), 'Preflight does not hash the complete source file');
  assert.ok(transfers.includes('if before != after'), 'Preflight does not reject a source that changed while hashing');
  assert.ok(backend.includes('existing_size == size') && backend.includes('whole_sha256.as_deref() == Some(source_sha256.as_str())'), 'Exact duplicate classification is not guarded by size + whole-file SHA-256');
  assert.ok(backend.includes('whole_sha256.as_deref() != Some(source_sha256.as_str())'), 'Version suggestions do not require different verified content hashes');
  assert.ok(backend.includes('whole_sha256: whole_sha256.clone()'), 'Uploaded logical manifests do not persist the whole-file hash');
  assert.ok(upload.includes("cmd_preflight_upload_candidate"), 'Normal upload path does not run duplicate/version preflight');
  assert.ok(upload.includes("sourceSha256: preflight.source_sha256"), 'Verified preflight hash is not persisted with the recoverable upload');
  assert.ok(dialog.includes('Skip duplicate') && dialog.includes('Upload anyway'), 'Exact-duplicate decision UI is incomplete');
  assert.ok(dialog.includes('Add as version') && dialog.includes('Keep separate') && dialog.includes('Cancel'), 'Possible-version decision UI is incomplete');
  assert.ok(dialog.includes('calculated from every byte'), 'UI does not explain the byte-verified duplicate check');
});

test('TDLib saved-session restore waits up to one minute before giving up', () => {
  const source = fs.readFileSync(path.join(root, 'app/src/context/FastTransferAuthContext.tsx'), 'utf8');
  assert.ok(source.includes('60_000'), 'TDLib restore window is shorter than the real saved-session settle time');
  assert.ok(source.includes('1_000'), 'TDLib restore polling is not paced at about one second');
  assert.ok(source.includes('Date.now() < restoreDeadline'), 'TDLib restore is not bounded by a real deadline');
});

test('global error toasts expose a manual dismiss button', () => {
  const app = fs.readFileSync(path.join(root, 'app/src/App.tsx'), 'utf8');
  assert.ok(/<Toaster[^>]*closeButton/.test(app), 'Sonner toasts do not expose the global close button');
});

test('failed and completed transfer cards can be dismissed manually', () => {
  const upload = fs.readFileSync(path.join(root, 'app/src/components/desktop/dashboard/UploadQueue.tsx'), 'utf8');
  const download = fs.readFileSync(path.join(root, 'app/src/components/desktop/dashboard/DownloadQueue.tsx'), 'utf8');
  const dashboard = fs.readFileSync(path.join(root, 'app/src/components/desktop/DesktopDashboard.tsx'), 'utf8');
  const uploadHook = fs.readFileSync(path.join(root, 'app/src/hooks/useFileUpload.ts'), 'utf8');
  const downloadHook = fs.readFileSync(path.join(root, 'app/src/hooks/useFileDownload.ts'), 'utf8');
  for (const [name, source] of [['upload queue', upload], ['download queue', download]]) {
    assert.ok(source.includes('onDismissItem'), name + ' has no dismiss callback');
    assert.ok(source.includes('title="Dismiss"'), name + ' has no visible dismiss button');
    assert.ok(source.includes("item.status === 'success'"), name + ' cannot dismiss completed items');
  }
  assert.ok(dashboard.includes('onDismissItem={dismissUploadItem}'), 'Upload dismiss is not wired to the dashboard');
  assert.ok(dashboard.includes('onDismissItem={dismissDownloadItem}'), 'Download dismiss is not wired to the dashboard');
  assert.ok(uploadHook.includes('const dismissItem ='), 'Upload queue cannot remove terminal items durably');
  assert.ok(downloadHook.includes('const dismissItem ='), 'Download queue cannot remove terminal items durably');
});

test('channel feed keeps compact rows while grouping uploads by day', () => {
  const source = fs.readFileSync(path.join(root, 'app/src/components/desktop/dashboard/ChannelFeed.tsx'), 'utf8');
  assert.ok(source.includes('formatChannelDay'), 'Channel feed has no upload-day formatter');
  assert.ok(source.includes('tr-channel-day-divider'), 'Channel feed has no visible day grouping divider');
  assert.ok(source.includes("return 'Today'") && source.includes("return 'Yesterday'"), 'Recent upload dates are not human-friendly');
  assert.ok(!source.includes('flex justify-center py-2'), 'Bulky centered date chips were reintroduced');
});

test('transfer chooser exposes Boost and clearly disables TDLib on unsupported platforms', () => {
  const source = fs.readFileSync(path.join(root, 'app/src/context/TransferMethodContext.tsx'), 'utf8');
  assert.ok(source.includes('TeraRelay Boost'), 'Boost choice missing');
  assert.ok(source.includes('TDLib / C++'), 'TDLib choice missing');
  assert.ok(source.includes('disabled={tdlibSupported !== true}'), 'Unsupported TDLib choice is not disabled');
  assert.ok(source.includes('Checking availability…'), 'TDLib appears selectable before platform support is confirmed');
  assert.ok(source.includes('Not available on this platform'), 'Unsupported TDLib choice has no availability explanation');
  assert.ok(source.includes("if (!supported && !isWindowsPlatform) return 'boost'"), 'Phones must retain automatic Boost while Windows shows the chooser');
  assert.ok(!source.includes('Automatic — Recommended') && !source.includes("finish('automatic')"), 'Automatic engine must not exist in V1');
});

test('Windows native file drag and drop is enabled without changing Linux configuration', () => {
  const main = JSON.parse(fs.readFileSync(path.join(root, 'app/src-tauri/tauri.conf.json'), 'utf8'));
  const windows = JSON.parse(fs.readFileSync(path.join(root, 'app/src-tauri/tauri.windows.conf.json'), 'utf8'));
  const linux = JSON.parse(fs.readFileSync(path.join(root, 'app/src-tauri/tauri.linux.conf.json'), 'utf8'));
  assert.equal(main.app.windows[0].dragDropEnabled, false, 'Shared default must remain unchanged');
  assert.equal(windows.app.windows[0].dragDropEnabled, true, 'Windows must receive native file-drop events');
  assert.equal(linux.app.windows[0].dragDropEnabled, true, 'Existing Linux native file-drop behavior must remain unchanged');
});

test('Feature A version upload remains independent from Feature B chooser', () => {
  const source = fs.readFileSync(path.join(root, 'app/src/hooks/useFileUpload.ts'), 'utf8');
  const ast = ts.createSourceFile('useFileUpload.ts', source, ts.ScriptTarget.Latest, true, ts.ScriptKind.TS);
  let body = '';
  function visit(node) {
    if (ts.isVariableDeclaration(node) && node.name.getText(ast) === 'handleVersionUpload') {
      body = node.initializer?.getText(ast) || '';
    }
    ts.forEachChild(node, visit);
  }
  visit(ast);
  assert.ok(body, 'handleVersionUpload was not found');
  assert.ok(!body.includes('chooseTransferMethod'), 'Feature B chooser leaked into Feature A version upload');
  assert.ok(!body.includes('transferEngine'), 'Feature A version upload changed its transfer contract');
});

if (process.argv.includes('--fixture')) {
  const layoutFile = process.env.TERA_QA_LAYOUT_SOURCE || 'app/src/components/desktop/DesktopDashboard.tsx';
  const source = fs.readFileSync(path.join(root, layoutFile), 'utf8');
  const dockClassMatch = source.match(/<div ref={transferDockRef} className="([^"]+)"/);
  assert.ok(dockClassMatch, 'Transfer dock layout was not found');
  const dockClass = dockClassMatch[1];
  const { ChannelFeed } = load(path.join(root, 'app/src/components/desktop/dashboard/ChannelFeed.tsx'));
  const { UploadQueue } = load(path.join(root, 'app/src/components/desktop/dashboard/UploadQueue.tsx'));
  const noop = () => {};
  const feed = React.createElement(ChannelFeed, {
    channelName: 'QA', files: [], loading: false, error: null, selectedIds: [], activeFolderId: 1,
    searchTerm: '', totalFileCount: 0, showFolderUpload: true,
    onFileClick: noop, onToggleSelection: noop, onDownload: noop, onPreview: noop,
    onDelete: noop, onRename: noop, onFileMove: noop, onManualUpload: noop, onFolderUpload: noop,
    onChannelInfo: noop, onSearchChange: noop,
  });
  const dock = React.createElement('div', { className: dockClass }, React.createElement(UploadQueue, {
    ...queueProps, items: [{ id: 'qa', path: 'fixture.bin', status: 'uploading', progress: 20, uploadedBytes: 200, totalBytes: 1000, speedBytesPerSec: 0 }],
  }));
  const css = fs.readdirSync(path.join(root, 'app/dist/assets')).filter(n => n.endsWith('.css')).map(n => fs.readFileSync(path.join(root, 'app/dist/assets', n), 'utf8')).join('\n');
  const body = renderToStaticMarkup(React.createElement('div', { style: { height: '100vh', display: 'flex', flexDirection: 'column' } }, feed, dock));
  const html = '<!doctype html><html><head><meta charset="utf-8"><style>' + css + '</style></head><body>' + body + '<script>window.addEventListener("load",()=>{const b=[...document.querySelectorAll("button")].find(e=>e.textContent.trim()==="Add folder");const r=b.getBoundingClientRect();const h=document.elementFromPoint(r.x+r.width/2,r.y+r.height/2);window.__qaReport={pass:b===h||b.contains(h),button:[r.x,r.y,r.width,r.height],hit:h?.outerHTML.slice(0,180)};});</script></body></html>';
  assert.ok(process.env.TERA_QA_UI_OUTPUT, '--fixture requires TERA_QA_UI_OUTPUT');
  fs.writeFileSync(process.env.TERA_QA_UI_OUTPUT, html);
}
test('device continuity preserves reconciliation independently from desktop mount', () => {
  const source = fs.readFileSync(path.join(root, 'app/src/hooks/useDeviceContinuity.ts'), 'utf8');
  const snapshot = source.indexOf("validateDriveSnapshot(await invoke<unknown>('cmd_drive_get_snapshot'))");
  const sync = source.indexOf("validateDriveSyncResult(await invoke<unknown>('cmd_drive_sync_metadata'))");
  const crypto = source.indexOf("validateDriveCryptoStatus(await invoke<unknown>('cmd_drive_crypto_status'))");
  const mount = source.indexOf("invoke('cmd_drive_mount')");
  const continuityStart = source.indexOf('const runInitialContinuity');
  assert.ok(snapshot >= 0 && sync > snapshot, 'Continuity must snapshot local Drive before remote reconciliation');
  assert.ok(crypto > sync, 'Continuity must inspect encryption after remote metadata is reconciled');
  assert.ok(mount >= 0 && mount < continuityStart, 'Independent provider recovery must own the initial mount');
  assert.ok(!source.slice(continuityStart).includes("invoke('cmd_drive_mount')"), 'Delayed metadata sync must not request a second mount');
  assert.ok(source.includes("invoke('cmd_drive_recover_pending')"), 'Existing pending-write recovery was dropped');
  assert.ok(source.includes('15_000'), 'Existing 15-second metadata retry interval was dropped');
  assert.ok(source.includes('if (!isMobile)'), 'Linux mount/recovery is not kept desktop-only');
  assert.ok(!source.includes('cmd_drive_crypto_setup'), 'Continuity must never create a new Drive key');
});

test('device continuity only classifies pristine remote state as a new-device restore', () => {
  const source = fs.readFileSync(path.join(root, 'app/src/deviceContinuity.ts'), 'utf8');
  assert.ok(source.includes('isPristineDriveSnapshot'), 'Pristine local Drive detection is missing');
  assert.ok(source.includes("source === 'remote'"), 'Remote sync source is not recognized');
  assert.ok(source.includes("source === 'remote-merged'"), 'Merged remote sync source is not recognized');
  assert.ok(source.includes('restoredFromRemote'), 'Continuity result does not expose remote restore state');
  assert.ok(source.includes('directoryCount'), 'Restored folder count is missing');
  assert.ok(source.includes('fileCount'), 'Restored file count is missing');
});

test('device continuity classifier executes the new-device and encryption rules', () => {
  const { classifyDeviceContinuity } = load(path.join(root, 'app/src/deviceContinuity.ts'));
  const pristine = { revision: 0, dirty: false, directories: [], files: [], pending: [] };
  const restored = { revision: 42, dirty: false, directories: [{ id: 'docs' }], files: [{ id: 'file' }], pending: [] };
  const remote = { revision: 42, dirty: false, source: 'remote' };
  const current = { revision: 42, dirty: false, source: 'current' };

  const newDevice = classifyDeviceContinuity(pristine, remote, restored, { configured: true, unlocked: false });
  assert.equal(newDevice.restoredFromRemote, true, 'Pristine remote state was not classified as a restore');
  assert.equal(newDevice.directoryCount, 1);
  assert.equal(newDevice.fileCount, 1);
  assert.equal(newDevice.needsDriveUnlock, true, 'Encrypted restored Drive did not request the existing passphrase');

  const existingDevice = classifyDeviceContinuity(restored, remote, restored, { configured: true, unlocked: true });
  assert.equal(existingDevice.restoredFromRemote, false, 'Existing local state was falsely announced as a new-device restore');

  const localOnly = classifyDeviceContinuity(pristine, current, restored, { configured: false, unlocked: false });
  assert.equal(localOnly.restoredFromRemote, false, 'Current/local metadata was falsely classified as a remote restore');
});

test('device continuity metadata sync runs on mobile without mounting Drive', () => {
  const source = fs.readFileSync(path.join(root, 'app/src/hooks/useDeviceContinuity.ts'), 'utf8');
  assert.match(source, /cmd_drive_sync_metadata[\s\S]*15_000/, 'Authenticated clients do not retain periodic metadata sync');
  assert.match(source, /if \(!authenticated \|\| isMobile\) return;[\s\S]*cmd_drive_status[\s\S]*cmd_drive_mount/, 'Independent mount recovery is not gated to authenticated desktop clients');
  const metadataStart = source.indexOf('  useEffect(() => {\n    if (!authenticated) {');
  assert.ok(metadataStart >= 0, 'Metadata continuity must have an authentication-only entry guard');
  assert.ok(!source.slice(metadataStart).includes('authenticated || isMobile'), 'Mobile clients are excluded from metadata continuity');
});

test('App delegates Drive startup to device continuity instead of duplicating sync logic', () => {
  const source = fs.readFileSync(path.join(root, 'app/src/App.tsx'), 'utf8');
  assert.ok(source.includes('useDeviceContinuity'), 'App does not use the continuity hook');
  assert.ok(source.includes('DriveContinuityUnlock'), 'App does not render the continuity unlock experience');
  assert.ok(!source.includes('const syncDrive = async () =>'), 'Old inline Drive sync orchestration still duplicates the continuity hook');
  assert.ok(source.includes('authenticated: authStatus === "authenticated"'), 'Continuity is not bound to authenticated state');
});

test('continuity unlock uses only the existing Drive passphrase path', () => {
  const source = fs.readFileSync(path.join(root, 'app/src/components/shared/DriveContinuityUnlock.tsx'), 'utf8');
  assert.ok(source.includes("validateDriveCryptoStatus(response)")
    && source.includes("invoke<unknown>('cmd_drive_crypto_unlock'"),
    'Unlock dialog must verify native crypto status after existing unlock command');
  assert.ok(!source.includes('cmd_drive_crypto_setup'), 'New-device restore must never create a replacement encryption key');
  assert.ok(source.includes('Later'), 'Unlock dialog cannot be safely dismissed');
  assert.ok(source.includes('type="password"'), 'Drive passphrase field is not protected as a password input');
  assert.ok(source.includes("setPassphrase('')"), 'Passphrase is not cleared after use/dismissal');
});

test('continuity failures cannot masquerade as a pristine or unencrypted new device', () => {
  const source = fs.readFileSync(path.join(root, 'app/src/hooks/useDeviceContinuity.ts'), 'utf8');
  assert.ok(source.includes('revision: -1, dirty: true'), 'Failed local snapshot still looks pristine and can create a false restore classification');
  assert.ok(source.includes('securityError'), 'Drive crypto-status failure is silently treated as an unencrypted Drive');
  assert.ok(source.includes('Could not read Drive encryption status'), 'Secure-storage failure does not remain visible in continuity state');
});

test('App surfaces secure-storage continuity failures instead of silently continuing', () => {
  const source = fs.readFileSync(path.join(root, 'app/src/App.tsx'), 'utf8');
  assert.ok(source.includes('continuity.securityError'), 'App never surfaces a continuity secure-storage failure');
  assert.ok(source.includes('secure Drive key storage could not be checked'), 'Secure-storage warning does not explain the degraded state');
});

test('periodic continuity sync never overlaps a slow Telegram reconciliation', () => {
  const source = fs.readFileSync(path.join(root, 'app/src/hooks/useDeviceContinuity.ts'), 'utf8');
  assert.ok(source.includes('let periodicSyncInFlight = false'), 'Continuity polling has no effect-local in-flight guard');
  assert.ok(source.includes('if (periodicSyncInFlight) return'), 'A slow sync can overlap the next interval tick');
  assert.ok(source.includes('periodicSyncInFlight = true'), 'Periodic sync never acquires its in-flight guard');
  assert.ok(source.includes('periodicSyncInFlight = false'), 'Periodic sync can leave its in-flight guard stuck');
});

test('continuity cancellation cannot leave a late signed-out desktop mount active', () => {
  const source = fs.readFileSync(path.join(root, 'app/src/hooks/useDeviceContinuity.ts'), 'utf8');
  assert.match(source, /if \(disposed \|\| inFlight\) return;/, 'Cancelled independent recovery can still start a desktop mount');
  assert.match(source, /validateNativeDriveMountStatus\(await invoke<unknown>\('cmd_drive_status'\)\);\s*if \(disposed\) return;/,
    'Late provider status can still start a cancelled mount');
  assert.match(source, /if \(!status.supported\) \{[\s\S]*?return;[\s\S]*?if \(status.mounted \|\| status.mounting \|\| status.native_recovery \|\| mountHandedToNative\) \{[\s\S]*?return;/,
    'Recovery must not duplicate a mount already supported/owned natively');
  assert.match(source, /await invoke\('cmd_drive_mount'\);\s*mountHandedToNative = true;\s*if \(disposed && shouldDetachNativeDriveRef\.current\) \{\s*await invoke\('cmd_drive_unmount'\)/,
    'A mount that completes after resolved sign-out is not immediately undone');
});

test('native Drive lifetime is not owned by WebView effect cleanup', () => {
  const source = fs.readFileSync(path.join(root, 'app/src/hooks/useDeviceContinuity.ts'), 'utf8');
  assert.ok(source.includes('authResolved && !authenticated && !isMobile'), 'Resolved signed-out state does not explicitly detach desktop Drive');
  const cleanupStart = source.lastIndexOf('return () => {');
  const cleanupEnd = source.indexOf('};\n  }, [authenticated, authResolved, isMobile]);', cleanupStart);
  assert.ok(cleanupStart >= 0 && cleanupEnd > cleanupStart, 'Continuity effect cleanup could not be inspected');
  const cleanup = source.slice(cleanupStart, cleanupEnd);
  assert.ok(!cleanup.includes('cmd_drive_unmount'), 'WebView/effect teardown still owns native Drive unmounting');
  const appSource = fs.readFileSync(path.join(root, 'app/src/App.tsx'), 'utf8');
  assert.match(appSource, /authResolved:\s*authStatus === "authenticated" \|\| authStatus === "unauthenticated"/,
    'Continuity must treat saved-session recovery as unresolved, never as a signed-out Drive detachment');
});

test('cancelled continuity cannot mutate the next session crypto decision', () => {
  const source = fs.readFileSync(path.join(root, 'app/src/hooks/useDeviceContinuity.ts'), 'utf8');
  const safeCryptoChecks = source.match(/crypto = validateDriveCryptoStatus\(await invoke<unknown>\('cmd_drive_crypto_status'\)\);\s*if \(disposed\) return;/g) || [];
  assert.ok(safeCryptoChecks.length >= 2, 'An old async crypto check can still mutate startup state after its effect was cancelled');
});

test('cancelled initial snapshot cannot overwrite a newer continuity baseline', () => {
  const source = fs.readFileSync(path.join(root, 'app/src/hooks/useDeviceContinuity.ts'), 'utf8');
  assert.match(source, /before = validateDriveSnapshot\(await invoke<unknown>\('cmd_drive_get_snapshot'\)\);\s*if \(disposed\) return;\s*initialSnapshotRef\.current = before;/,
    'A stale startup snapshot can overwrite the next session baseline');
});

test('successful continuity reconciliation advances the restore baseline', () => {
  const source = fs.readFileSync(path.join(root, 'app/src/hooks/useDeviceContinuity.ts'), 'utf8');
  const updates = source.match(/initialSnapshotRef\.current = after;/g) || [];
  assert.ok(updates.length >= 2, 'Initial and periodic successful reconciliation must both advance the baseline');
});

test('continuity retries the startup unlock decision after secure storage recovers', () => {
  const source = fs.readFileSync(path.join(root, 'app/src/hooks/useDeviceContinuity.ts'), 'utf8');
  assert.ok(source.includes('startupCryptoCheckPendingRef'), 'A failed startup crypto check is forgotten');
  assert.ok(source.includes('allowStartupUnlock'), 'Periodic sync cannot distinguish startup recovery from a later manual Drive lock');
  assert.ok(source.includes('allowStartupUnlock && assessment.needsDriveUnlock'), 'Recovered secure storage never re-opens the existing-passphrase unlock path');
});

Promise.all(pending).then(() => { process.exitCode = failures ? 1 : 0; });
