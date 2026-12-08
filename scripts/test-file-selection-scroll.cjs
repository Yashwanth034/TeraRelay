const assert = require('node:assert/strict');
const { test } = require('node:test');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const ts = require('../app/node_modules/typescript');

function loadTypeScriptModule(relativePath, dependencies = {}) {
  const module = { exports: {} };
  const source = fs.readFileSync(path.join(__dirname, relativePath), 'utf8');
  const output = ts.transpileModule(source, {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
  }).outputText;
  vm.runInNewContext(output, {
    module,
    exports: module.exports,
    require: key => dependencies[key] ?? {},
  });
  return module.exports;
}

const channelFolderTree = loadTypeScriptModule('../app/src/channelFolderTree.ts');
const channelViewSort = loadTypeScriptModule('../app/src/channelViewSort.ts');
const mediaKeys = loadTypeScriptModule('../app/src/mediaKeys.ts');
const posterItems = loadTypeScriptModule('../app/src/posterItems.ts', {
  './channelFolderTree.ts': channelFolderTree,
  './mediaKeys.ts': mediaKeys,
});

// No DOM test runner is installed. Run the real components and handlers against
// a small lifecycle/geometry adapter; UI integration is verified separately.
function mount(name, imports = {}) {
  const slots = [], observers = [];
  let cursor = 0, pending = [];
  let scrollTop = 0;
  const scroller = {
    scrollHeight: 1000, clientHeight: 200,
    get scrollTop() { return scrollTop; },
    set scrollTop(value) { scrollTop = Math.max(0, Math.min(value, this.scrollHeight - this.clientHeight)); },
  };
  const element = (type, props, key) => ({ type, props: props || {}, key });
  const document = { addEventListener() {}, removeEventListener() {}, createElement: () => ({ style: {}, remove() {} }) };
  const changed = (a, b) => !a || !b || a.length !== b.length || a.some((v, i) => v !== b[i]);
  const react = {
    useState(initial) {
      const i = cursor++;
      if (!(i in slots)) slots[i] = typeof initial === 'function' ? initial() : initial;
      return [slots[i], next => { slots[i] = typeof next === 'function' ? next(slots[i]) : next; }];
    },
    useRef(initial) {
      const i = cursor++;
      if (!(i in slots)) slots[i] = { current: initial };
      return slots[i];
    },
    useMemo(factory, deps) {
      const i = cursor++;
      if (!slots[i] || changed(slots[i].deps, deps)) slots[i] = { deps, value: factory() };
      return slots[i].value;
    },
    useCallback(fn, deps) { return react.useMemo(() => fn, deps); },
    useEffect(fn, deps) {
      const i = cursor++;
      if (!slots[i] || changed(slots[i].deps, deps)) {
        const previous = slots[i];
        slots[i] = { deps, cleanup: previous?.cleanup };
        pending.push(() => { slots[i].cleanup?.(); slots[i].cleanup = fn(); });
      }
    },
    useLayoutEffect(fn, deps) { react.useEffect(fn, deps); },
  };
  const primitive = new Proxy({}, { get: (_, key) => props => element(key, props) });
  const source = fs.readFileSync(path.join(__dirname, '../app/src/components/desktop/dashboard', name + '.tsx'), 'utf8');
  const module = { exports: {} };
  const window = { innerWidth: 1200, innerHeight: 800, addEventListener() {}, removeEventListener() {}, setInterval() { return 1; }, clearInterval() {}, setTimeout() { return 1; }, clearTimeout() {}, localStorage: { getItem() { return null; }, setItem() {}, removeItem() {} } };
  class ResizeObserver {
    constructor(callback) { this.callback = callback; observers.push(this); }
    observe() {}
    disconnect() { this.disconnected = true; }
  }
  const dependencies = {
    react, 'react/jsx-runtime': { jsx: element, jsxs: element, Fragment: 'Fragment' },
    '@tanstack/react-virtual': { useVirtualizer: options => ({
      getTotalSize: () => options.count * 76,
      getVirtualItems: () => {
        const count = Math.min(options.count, 12);
        const start = options.count > 12 && scrollTop > 500 ? options.count - count : 0;
        return Array.from({ length: count }, (_, offset) => {
          const index = start + offset;
          return { index, key: options.getItemKey?.(index) ?? index, start: index * 76 };
        });
      },
      measureElement() {},
      scrollToOffset() {},
      measure() {},
    }) },
    'lucide-react': primitive, 'framer-motion': { motion: primitive },
    'react-i18next': { useTranslation: () => ({ t: key => key === 'files.select_all' ? 'Select All' : key }) },
    '@tauri-apps/api/core': { invoke: async () => ({ members: [] }) },
    '../../../context/ThemeContext': { useTheme: () => ({ theme: 'dark', toggleTheme() {} }) },
    '../../../context/SettingsContext': { useSettings: () => ({ settings: { language: 'en' } }) },
    '../../../utils': { displayFileName: value => value, formatBytes: String, isMediaFile: () => false, isPdfFile: () => false, isVideoFile: () => false, createDragGhost: () => ({ style: {}, remove() {} }) },
    '../../../filePresentation': { getPremiumFileTitle: file => file.name, getPremiumFileMeta: () => 'File' },
    '../../../channelFolderTree': channelFolderTree,
    '../../../channelViewSort': channelViewSort,
    '../../../posterItems': posterItems,
    '../../../mediaKeys': mediaKeys,
    '../../../hooks/useVideoMetadata': { useVideoMetadata: () => ({ data: null, isLoading: false }) },
    '../../../hooks/useCachedVariants': { useCachedVariants: () => ({ data: [] }) },
    sonner: { toast: { success() {}, error() {} } }, ...imports,
  };
  vm.runInNewContext(ts.transpileModule(source, {
    compilerOptions: { module: ts.ModuleKind.CommonJS, jsx: ts.JsxEmit.ReactJSX, target: ts.ScriptTarget.ES2022 },
  }).outputText, { module, exports: module.exports, require: key => dependencies[key] || primitive, window, document, ResizeObserver, Date, Set, console, getComputedStyle: () => ({ paddingLeft: '0', paddingRight: '0' }) });
  return { scroller, observers, render(props) {
    cursor = 0; pending = [];
    const tree = module.exports[name](props);
    walk(tree, node => { if (node.props.ref) node.props.ref.current =
      node.props.className?.includes('tr-channel-scroll') ? scroller : {
        getBoundingClientRect: () => ({ width: 218, height: 300 }), clientWidth: 800,
      }; });
    pending.forEach(fn => fn());
    return tree;
  } };
}
function walk(tree, visit) {
  if (Array.isArray(tree)) return tree.forEach(node => walk(node, visit));
  if (!tree || typeof tree !== 'object') return;
  visit(tree); walk(tree.props?.children, visit);
}
function nodes(tree, predicate) { const found = []; walk(tree, node => { if (predicate(node)) found.push(node); }); return found; }
function byClass(tree, name) { return nodes(tree, node => node.props.className?.split(' ').includes(name)); }
function textOf(tree) {
  if (Array.isArray(tree)) return tree.map(textOf).join('');
  return tree && typeof tree === 'object' ? textOf(tree.props?.children) : String(tree || '');
}
const file = { id: 1, name: 'a.pdf', type: 'file', size: 10, created_at: '2026-01-01T00:00:00Z' };
const props = {
  files: [file], loading: false, error: null, selectedIds: [], activeFolderId: 10,
  onFileClick() {}, onToggleSelection() {}, onDownload() {}, onDownloadAll() {}, onPreview() {},
  onDelete() {}, onRename() {}, onFileMove() {}, onManualUpload() {}, onFolderUpload() {},
};
test('library starts observing its viewport after async files arrive', () => {
  const harness = mount('FileExplorer');
  const input = { ...props, viewMode: 'grid', cardScale: 1, onCardScaleChange() {}, showFolderUpload: false };
  harness.render({ ...input, loading: true, files: [] });
  assert.equal(harness.observers.filter(o => !o.disconnected).length, 0);
  harness.render(input);
  assert.equal(harness.observers.filter(o => !o.disconnected).length, 1,
    'The loaded grid must measure and observe its real viewport');
});
test('only the visible library layout enables a virtualizer', () => {
  let options = [];
  const harness = mount('FileExplorer', { '@tanstack/react-virtual': { useVirtualizer: value => {
    options.push(value);
    return { getTotalSize: () => 0, getVirtualItems: () => [], scrollToOffset() {}, measure() {} };
  } } });
  const input = { ...props, viewMode: 'grid', cardScale: 1, onCardScaleChange() {} };
  harness.render(input);
  assert.deepEqual(options.map(o => o.enabled), [true, false]);
  options = [];
  harness.render({ ...input, viewMode: 'list' });
  assert.deepEqual(options.map(o => o.enabled), [false, true]);
});
test('changing language updates natural filename ordering without changing files', () => {
  let language = 'en';
  const harness = mount('FileExplorer', {
    '../../../context/SettingsContext': { useSettings: () => ({ settings: { language } }) },
  });
  const files = [{ ...file, id: 1, name: 'ä.txt' }, { ...file, id: 2, name: 'z.txt' }];
  const input = { ...props, files, viewMode: 'grid', cardScale: 1, onCardScaleChange() {} };
  const names = tree => nodes(tree, node => node.props.file && node.props.onContextMenu).map(node => node.props.file.name);
  assert.deepEqual(names(harness.render(input)), ['ä.txt', 'z.txt']);
  language = 'sv';
  assert.deepEqual(names(harness.render(input)), ['z.txt', 'ä.txt']);
});
test('channel has no empty selection affordance before selection starts', () => {
  assert.equal(byClass(mount('ChannelFeed').render(props), 'tr-file-select').length, 0);
});
test('selection mode allows toggling another channel file', () => {
  const toggled = [];
  const tree = mount('ChannelFeed').render({ ...props, selectedIds: [2], onToggleSelection: id => toggled.push(id) });
  const buttons = byClass(tree, 'tr-file-select');
  assert.equal(buttons.length, 1); buttons[0].props.onClick({ stopPropagation() {} });
  assert.deepEqual(toggled, [1]);
});
test('context menu Select invokes selection and closes the menu', () => {
  const calls = [];
  const tree = mount('ContextMenu').render({ x: 0, y: 0, file, onDownload() {}, onPreview() {},
    onSelect: () => calls.push('select'), onClose: () => calls.push('close') });
  const action = nodes(tree, node => node.type === 'button' && textOf(node) === 'Select')[0];
  assert.ok(action, 'Select action should be present'); action.props.onClick();
  assert.deepEqual(calls, ['select', 'close']);
});
test('context menu offers Deselect for the selected file', () => {
  const tree = mount('ContextMenu').render({ x: 0, y: 0, file, selected: true, onSelect() {}, onClose() {}, onDownload() {}, onPreview() {} });
  assert.ok(nodes(tree, node => node.type === 'button' && textOf(node) === 'Deselect').length);
});
test('grid card has no initial selection circle and exposes a three-dot menu', () => {
  let opened = 0;
  const tree = mount('FileCard').render({ file, isSelected: false, selectionMode: false, onDelete() {}, onDownload() {}, onContextMenu: () => opened++ });
  assert.equal(byClass(tree, 'tr-library-select').length, 0);
  const action = nodes(tree, node => node.props['aria-label'] === 'More actions')[0];
  assert.ok(action, 'three-dot actions button should be available');
  action.props.onClick({ stopPropagation() {} }); assert.equal(opened, 1);
});
test('Select All appears only while selection is active and runs its handler', () => {
  let selectedAll = 0;
  const harness = mount('TopBar');
  const topProps = { currentFolderName: 'Channel', selectedIds: [], onSelectAll: () => selectedAll++ };
  assert.equal(nodes(harness.render(topProps), node => textOf(node) === 'Select All').length, 0);
  const action = nodes(harness.render({ ...topProps, selectedIds: [1] }), node => textOf(node) === 'Select All' && node.props.onClick)[0];
  assert.ok(action, 'selection toolbar should expose Select All'); action.props.onClick(); assert.equal(selectedAll, 1);
});
test('channel opens at newest after loading finishes', () => {
  const harness = mount('ChannelFeed'); harness.render({ ...props, loading: true }); harness.render(props);
  assert.equal(harness.scroller.scrollTop, 800);
});
test('new files follow the bottom while the reader is at the bottom', () => {
  const harness = mount('ChannelFeed'); harness.render(props); harness.scroller.scrollHeight = 1300;
  harness.render({ ...props, files: [file, { ...file, id: 2 }] }); assert.equal(harness.scroller.scrollTop, 1100);
});
test('upward scrolling is preserved across new files and content resizing', () => {
  const harness = mount('ChannelFeed'), tree = harness.render(props);
  harness.scroller.scrollTop = 100; byClass(tree, 'tr-channel-scroll')[0].props.onScroll?.({ currentTarget: harness.scroller });
  harness.scroller.scrollHeight = 1300; harness.render({ ...props, files: [file, { ...file, id: 2 }] });
  harness.observers.filter(o => !o.disconnected).forEach(o => o.callback()); assert.equal(harness.scroller.scrollTop, 100);
});
test('a different channel starts at newest after the previous one was scrolled upward', () => {
  const harness = mount('ChannelFeed'), tree = harness.render(props);
  harness.scroller.scrollTop = 100; byClass(tree, 'tr-channel-scroll')[0].props.onScroll?.({ currentTarget: harness.scroller });
  harness.render({ ...props, activeFolderId: 20 }); assert.equal(harness.scroller.scrollTop, 800);
});
test('asynchronous stack/content growth stays at the bottom on initial open', () => {
  const harness = mount('ChannelFeed'); harness.render(props); harness.scroller.scrollHeight = 1500;
  harness.observers.filter(o => !o.disconnected).forEach(o => o.callback()); assert.equal(harness.scroller.scrollTop, 1300);
});

test('returning to the bottom resumes following new files', () => {
  const harness = mount('ChannelFeed'), tree = harness.render(props);
  const onScroll = byClass(tree, 'tr-channel-scroll')[0].props.onScroll;
  harness.scroller.scrollTop = 100; onScroll({ currentTarget: harness.scroller });
  harness.scroller.scrollTop = 800; onScroll({ currentTarget: harness.scroller });
  harness.scroller.scrollHeight = 1400; harness.render({ ...props, files: [file, { ...file, id: 3 }] });
  assert.equal(harness.scroller.scrollTop, 1200);
});
test('large channels render a bounded number of file rows while preserving access to the newest items', () => {
  const manyFiles = Array.from({ length: 3000 }, (_, i) => ({
    ...file, id: i + 1, name: `file-${i + 1}.pdf`,
    created_at: new Date(Date.UTC(2026, 0, 1, 0, 0, i)).toISOString(),
  }));
  const harness = mount('ChannelFeed');
  const first = harness.render({ ...props, files: manyFiles });
  assert.ok(byClass(first, 'tr-file-row').length <= 12, 'initial viewport should not mount all file rows');
  assert.ok(byClass(first, 'tr-file-row').length > 0);
  const latest = harness.render({ ...props, files: manyFiles });
  assert.ok(byClass(latest, 'tr-file-row').length <= 12, 'latest viewport should stay bounded');
  assert.ok(nodes(latest, node => node.props['aria-label'] === 'More actions for file-3000.pdf').length,
    'the newest file should remain reachable after initial auto-scroll');
});

test('virtual channel row keys stay unique for single-version files sharing a stack id', () => {
  const channelFiles = [
    { ...file, id: 21, name: 'first.pdf', stack_id: 'shared-stack', stack_version_count: 1 },
    { ...file, id: 22, name: 'second.pdf', stack_id: 'shared-stack', stack_version_count: 1 },
  ];
  const harness = mount('ChannelFeed');
  const firstChannel = harness.render({ ...props, files: channelFiles });
  const rows = nodes(firstChannel, node => node.props['data-index'] !== undefined);
  assert.equal(rows.length, 2);
  assert.equal(new Set(rows.map(row => row.key)).size, 2, 'single-version files must have distinct keys');

  const nextChannel = harness.render({ ...props, files: channelFiles, activeFolderId: 20 });
  const nextRows = nodes(nextChannel, node => node.props['data-index'] !== undefined);
  assert.notEqual(rows[0].key, nextRows[0].key, 'channel switches must not reuse row keys');
});

test('channel three-dot menu routes Select to the file and closes', () => {
  const toggled = [];
  const harness = mount('ChannelFeed'), input = { ...props, onToggleSelection: id => toggled.push(id) };
  const tree = harness.render(input);
  const action = nodes(tree, node => node.props['aria-label'] === 'More actions for a.pdf')[0];
  action.props.onClick({ stopPropagation() {}, currentTarget: { getBoundingClientRect: () => ({ right: 100, bottom: 200 }) } });
  const menu = nodes(harness.render(input), node => node.props.file === file && node.props.onSelect)[0];
  assert.ok(menu); menu.props.onSelect(); menu.props.onClose();
  assert.deepEqual(toggled, [1]);
  assert.equal(nodes(harness.render(input), node => node.props.file === file && node.props.onSelect).length, 0);
});
test('library card selection mode and three-dot Select route to the same file', () => {
  const toggled = [];
  const harness = mount('FileExplorer', { '@tanstack/react-virtual': { useVirtualizer: options => ({
    getTotalSize: () => options.count * 48,
    getVirtualItems: () => Array.from({ length: options.count }, (_, index) => ({ index, start: index * 48 })),
    scrollToOffset() {}, measure() {},
  }) } });
  const input = { ...props, viewMode: 'grid', cardScale: 1, onToggleSelection: id => toggled.push(id) };
  const tree = harness.render(input);
  const card = nodes(tree, node => node.props.file === file && node.props.onContextMenu)[0];
  assert.equal(card.props.selectionMode, false);
  card.props.onContextMenu({ type: 'click', stopPropagation() {}, preventDefault() {}, currentTarget: { getBoundingClientRect: () => ({ right: 100, bottom: 200 }) } });
  const menu = nodes(harness.render(input), node => node.props.file === file && node.props.onSelect)[0];
  assert.ok(menu); menu.props.onSelect(); assert.deepEqual(toggled, [1]);
  const selectedCard = nodes(harness.render({ ...input, selectedIds: [2] }), node => node.props.file === file && node.props.onContextMenu)[0];
  assert.equal(selectedCard.props.selectionMode, true);
});
test('grid card preview remains independent of selection and context actions', () => {
  let previews = 0, selections = 0;
  const tree = mount('FileCard').render({
    file, isSelected: false, selectionMode: true, onDelete() {}, onDownload() {},
    onPreview: () => previews++, onToggleSelection: () => selections++,
  });
  nodes(tree, node => node.props['aria-label'] === 'Preview')[0].props.onClick({ stopPropagation() {} });
  assert.equal(previews, 1); assert.equal(selections, 0);
});
