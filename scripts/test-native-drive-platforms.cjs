#!/usr/bin/env node
'use strict';

const fs = require('fs');
const path = require('path');
const assert = require('assert');

const root = path.resolve(__dirname, '..');
const read = (rel) => fs.readFileSync(path.join(root, rel), 'utf8').replace(/\r\n/g, '\n');
const exists = (rel) => fs.existsSync(path.join(root, rel));

function requireText(haystack, needle, message) {
  assert.ok(haystack.includes(needle), message || `Expected source to contain ${needle}`);
}

function rejectText(haystack, needle, message) {
  assert.ok(!haystack.includes(needle), message || `Expected source not to contain ${needle}`);
}

// Task 1 RED gate: the portable Drive core must exist independently from
// Linux FUSE / Windows CfAPI / macOS FileProvider adapter types.
assert.ok(
  exists('app/src-tauri/src/drive_fs_core.rs'),
  'portable Drive core app/src-tauri/src/drive_fs_core.rs must exist',
);

const core = read('app/src-tauri/src/drive_fs_core.rs');
requireText(core, 'pub enum DriveNodeId', 'Drive core must expose stable node identities');
requireText(core, 'pub enum DriveNodeKind', 'Drive core must expose platform-neutral node kinds');
requireText(core, 'pub enum DriveFsError', 'Drive core must expose platform-neutral errors');
requireText(core, 'pub struct DriveFsCore', 'Drive core must expose a reusable filesystem engine');
requireText(core, 'fn begin_write(', 'Drive core must expose copy-on-write editing for native providers');
requireText(core, 'fn abort_write(', 'Drive core must expose failed-write rollback for native providers');
requireText(core, 'encode_provider_identity', 'Drive core must encode provider identities');
requireText(core, 'decode_provider_identity', 'Drive core must validate/decode provider identities');
requireText(core, 'MAX_PROVIDER_IDENTITY_BYTES', 'provider identity input must be explicitly bounded');
requireText(core, 'pub fn read_versioned(', 'native providers must pin each multi-chunk read to one backing-content version');
requireText(core, 'content version changed during read', 'versioned reads must fail rather than mix two remote contents');
rejectText(core, 'fuser::', 'portable Drive core must not depend on FUSE types');
rejectText(core, 'CF_CALLBACK_', 'portable Drive core must not depend on Windows CfAPI types');
rejectText(core, 'NSFileProvider', 'portable Drive core must not depend on Apple FileProvider types');

const lib = read('app/src-tauri/src/lib.rs');
requireText(lib, 'pub mod drive_fs_core;', 'Rust crate must register the shared Drive core module');
requireText(lib, 'commands::cmd_drive_ensure_imported_layout', 'Windows post-sync folder index command must be exposed to the WebView');
requireText(lib, 'commands::cmd_drive_repair_imported_channel_folders', 'Windows folder-tombstone recovery command must be exposed to the WebView');

const mount = read('app/src-tauri/src/drive_mount.rs');
requireText(mount, 'The native Explorer Drive is disabled on Windows', 'Windows native Explorer Drive must be disabled');
requireText(mount, '"unsupported"', 'Windows Drive status must report unsupported');
const windowsMountMatch = mount.match(/#\[cfg\(target_os = "windows"\)\]\s*#\[tauri::command\]\s*pub fn cmd_drive_mount\([\s\S]*?\n\}/);
assert.ok(windowsMountMatch, 'Windows mount command must remain a platform-specific stub');
const windowsMount = windowsMountMatch[0];
rejectText(windowsMount, 'unregister_known_sync_root', 'Windows startup must not unregister a Cloud Files root');
rejectText(windowsMount, 'drive_windows::connect', 'Windows startup must not connect a Cloud Files provider');
const windowsRecoveryMatch = mount.match(/#\[cfg\(target_os = "windows"\)\]\s*#\[tauri::command\]\s*pub fn cmd_drive_recover_pending\([\s\S]*?\n\}/);
assert.ok(windowsRecoveryMatch, 'Windows pending-write recovery command must remain available');
requireText(windowsRecoveryMatch[0], 'build_drive_fs_core', 'Windows must keep in-app pending-write recovery');
requireText(windowsRecoveryMatch[0], '.recover_pending()', 'Windows pending writes must be recovered without Explorer');
rejectText(windowsRecoveryMatch[0], 'ensure_imported_layout', 'Windows must not create fallback root entries before remote metadata sync');
rejectText(windowsRecoveryMatch[0], 'drive_windows', 'pending-write recovery must not call the retired Explorer provider');
requireText(mount, 'impl DriveFsBackend for TeraRelayFs', 'Linux Drive engine must implement the shared Drive backend contract');
requireText(mount, 'DriveFsCore::new', 'Linux FUSE adapter must be constructed through the shared Drive core');
requireText(mount, 'DriveNodeId::Pending(id) => drive_pending_by_id(conn, id)', 'portable Pending identities must resolve by their exact pending ID');
requireText(mount, 'crate::drive_lookup::pending_for_file(conn, id)', 'portable File identities must resolve their pending overlay before the remote file');
requireText(mount, 'Node::Pending(pending) => DriveNodeMetadata {', 'pending files must have explicit portable metadata mapping');
requireText(mount, '.unwrap_or_else(|| pending.id.clone())', 'pending files must expose a stable base/new file id before and after finalization');

// Windows Explorer Drive is retired without touching the Linux or macOS adapters.
rejectText(lib, 'drive_windows', 'the retired Windows Cloud Files provider must be fully removed from the Rust crate');
assert.ok(!exists('app/src-tauri/src/drive_windows.rs'), 'retired Windows Cloud Files provider source must be removed');
requireText(lib, 'pub mod drive_provider_ipc;', 'macOS File Provider remains registered');
requireText(lib, 'pub mod drive_posix;', 'portable and Linux Drive code remains available');
const continuity = read('app/src/hooks/useDeviceContinuity.ts');
requireText(continuity, 'if (isWindowsPlatform) return;', 'Windows must skip native Drive auto-mount polling');
requireText(continuity, "invoke<unknown>('cmd_drive_get_snapshot')", 'Windows must retain Telegram-backed folder metadata continuity');
requireText(continuity, "invoke<unknown>('cmd_drive_sync_metadata')", 'Windows must retain cloud metadata sync');
requireText(continuity, "invoke<number>('cmd_drive_repair_imported_channel_folders')", 'Windows must recover imported folder tombstones only after cloud metadata reconciliation');
requireText(continuity, "invoke('cmd_drive_ensure_imported_layout')", 'Windows must initialize its in-app channel folder index after remote metadata sync');
const repairIndex = continuity.indexOf("invoke<number>('cmd_drive_repair_imported_channel_folders')");
const importIndex = continuity.indexOf("invoke('cmd_drive_ensure_imported_layout')");
assert.ok(
  repairIndex >= 0 && importIndex > repairIndex,
  'Windows must restore folders hidden by stale tombstones before creating fallback imports',
);
const initialContinuity = continuity.slice(
  continuity.indexOf('const runInitialContinuity'),
  continuity.indexOf('const runPeriodicSync'),
);
assert.ok(
  initialContinuity.indexOf('await repairWindowsChannelFolders()')
    < initialContinuity.indexOf("invoke<unknown>('cmd_drive_sync_metadata')"),
  'Windows must repair known local folder tombstones before publishing its local manifest',
);
assert.ok(
  initialContinuity.indexOf("invoke<unknown>('cmd_drive_sync_metadata')")
    < initialContinuity.indexOf('await ensureWindowsImportedLayout(syncResult.source)'),
  'Windows startup must reconcile remote folder placements before fallback imports',
);
const topBar = read('app/src/components/desktop/dashboard/TopBar.tsx');
requireText(topBar, "import { isWindowsPlatform } from '../../../utils';", 'TopBar must use native platform detection');
const settingsModal = read('app/src/components/desktop/dashboard/SettingsModal.tsx');
requireText(settingsModal, "if (os !== 'linux') return;", 'Windows must not show the native Drive autostart control');
rejectText(settingsModal, 'you sign in to Windows', 'Windows Drive autostart messaging must be removed');
requireText(topBar, '!isWindowsPlatform && (', 'Windows must not display native Drive controls');
requireText(topBar, 'onShowMoveModal', 'normal folder move UI must remain available');
requireText(topBar, 'onDownloadFolder', 'normal folder download UI must remain available');

// Installers only remove the obsolete Explorer shortcut. They never unregister
// Cloud Files, because unregistering can delete dehydrated placeholder data.
const nsisExplorer = read('app/src-tauri/windows/nsis/legacy-drive-cleanup.nsh');
requireText(nsisExplorer, 'NSIS_HOOK_POSTINSTALL', 'NSIS install must clean obsolete Explorer integration');
requireText(nsisExplorer, 'NSIS_HOOK_PREUNINSTALL', 'NSIS uninstall must clean obsolete Explorer integration');
requireText(nsisExplorer, 'DeleteRegKey', 'NSIS cleanup must remove only the old Explorer namespace registry key');
rejectText(nsisExplorer, 'WriteReg', 'NSIS must not recreate the Explorer Drive shortcut');
rejectText(nsisExplorer, '--unregister-drive-sync-root', 'NSIS must never unregister Cloud Files');
rejectText(nsisExplorer, 'ExecWait', 'NSIS must not execute the destructive Cloud Files unregister command');
assert.ok(!exists('app/src-tauri/windows/fragments/explorer-drive.wxs'), 'obsolete WiX Explorer Drive fragment must be removed');
const rustMain = read('app/src-tauri/src/main.rs');
requireText(rustMain, '--unregister-drive-sync-root', 'legacy uninstall flag must remain safely recognized');
rejectText(rustMain, 'unregister_known_sync_root', 'legacy uninstall flag must never unregister the sync root');
const cargo = read('app/src-tauri/Cargo.toml');
requireText(cargo, 'target_os = "windows"', 'Cargo manifest must retain Windows-specific dependencies');
requireText(cargo, 'windows = {', 'Windows download output must retain the windows crate');
rejectText(cargo, 'Win32_Storage_CloudFilters', 'Windows Cloud Files API dependency must be removed');
rejectText(cargo, 'notify = ', 'Windows Drive filesystem watcher dependency must be removed');
rejectText(cargo.toLowerCase(), 'winfsp', 'Windows must not depend on WinFsp');
requireText(cargo, 'objc2-file-provider', 'macOS host must use native FileProvider bindings');
requireText(cargo, 'block2', 'macOS host FileProvider completion handlers must use Objective-C blocks');

// Task 4 RED gate: macOS must ship a native replicated File Provider extension
// with an authenticated local bridge, not macFUSE.
for (const rel of [
  'app/src-tauri/src/drive_provider_ipc.rs',
  'app/src-tauri/macos-file-provider/Package.swift',
  'app/src-tauri/macos-file-provider/Sources/TeraRelayFileProvider/FileProviderExtension.swift',
  'app/src-tauri/macos-file-provider/Sources/TeraRelayFileProvider/FileProviderEnumerator.swift',
  'app/src-tauri/macos-file-provider/Sources/TeraRelayFileProvider/FileProviderItem.swift',
  'app/src-tauri/macos-file-provider/Sources/TeraRelayFileProvider/BridgeClient.swift',
  'app/src-tauri/macos-file-provider/Info.plist',
  'app/src-tauri/macos-file-provider/TeraRelayFileProvider.entitlements',
  'scripts/build-macos-file-provider.sh',
  'scripts/prepare-macos-file-provider.mjs',
]) {
  assert.ok(exists(rel), `${rel} must exist for the macOS File Provider`);
}
const macPrepare = read('scripts/prepare-macos-file-provider.mjs');
requireText(macPrepare, "process.platform !== 'darwin'", 'macOS bundle preparation must skip safely on Windows/Linux');
requireText(macPrepare, "spawnSync('/bin/bash'", 'macOS bundle preparation must invoke the real build only on macOS');
const macBuild = read('scripts/build-macos-file-provider.sh');
requireText(macBuild, 'TERARELAY_MACOS_SWIFT_TRIPLE', 'macOS File Provider build must support explicit target architecture');
requireText(macBuild, '--triple', 'SwiftPM File Provider build must cross-compile for the selected app target');
const ipc = read('app/src-tauri/src/drive_provider_ipc.rs');
requireText(ipc, 'PROTOCOL_VERSION', 'provider IPC must be versioned');
requireText(ipc, 'MAX_REQUEST_BYTES', 'provider IPC requests must be bounded');
requireText(ipc, 'pub const MAX_REQUEST_BYTES: usize = 8 * 1024 * 1024;', 'macOS IPC request framing must fit one base64-encoded 4 MiB write chunk');
requireText(ipc, '127.0.0.1', 'provider IPC must bind to loopback only');
requireText(ipc, 'capability', 'provider IPC must authenticate with a capability');
requireText(ipc, 'NSFileProviderManager::addDomain_completionHandler', 'main macOS app must register the File Provider domain directly');
requireText(ipc, 'NSFileProviderWorkingSetContainerItemIdentifier', 'main macOS app must signal the replicated working set');
requireText(ipc, 'NSFileManager::defaultManager', 'macOS host must resolve the App Group container through Foundation');
requireText(ipc, 'containerURLForSecurityApplicationGroupIdentifier', 'macOS host must ask the system for the App Group container URL');
rejectText(ipc, '.join(\"Group Containers\")', 'macOS host must not manually construct the App Group container path');
requireText(ipc, 'PROVIDER_HOST_LOCK_FILE', 'macOS bridge must define a cross-process host lock in the App Group');
requireText(ipc, 'MAX_CONCURRENT_CLIENTS', 'macOS bridge must bound concurrent File Provider requests');
requireText(ipc, 'try_reserve_client', 'macOS bridge must reserve bounded client slots atomically');
requireText(ipc, 'MAX_LIST_PAGE_ITEMS', 'macOS bridge directory responses must be page bounded');
requireText(ipc, 'next_cursor', 'macOS bridge list responses must expose a continuation cursor');
requireText(ipc, 'terarelay-file-provider-client', 'macOS bridge must handle accepted File Provider requests concurrently');
requireText(ipc, 'if !thread_running.load(Ordering::SeqCst) {', 'macOS bridge shutdown wake connection must not spawn a 30-second client worker');
requireText(ipc, 'std::fs::remove_file(&endpoint_path)', 'macOS bridge startup failure must remove the endpoint it published before worker spawn');
const ipcStart = ipc.indexOf('pub(crate) fn start(');
const ipcFirstContainer = ipc.indexOf('    let container = group_container()?;', ipcStart);
assert.ok(ipcStart >= 0 && ipcFirstContainer > ipcStart, 'macOS IPC start reuse branch must be inspectable');
const ipcReuseBody = ipc.slice(ipcStart, ipcFirstContainer);
requireText(ipcReuseBody, 'if let Some(server) = slot.as_ref()', 'running macOS bridge reuse must read the in-memory server state');
requireText(ipcReuseBody, 'port: server.port', 'running macOS bridge reuse must reconstruct the endpoint from the live listener');
requireText(ipcReuseBody, 'private_write(&endpoint_path, &endpoint_bytes)?', 'running macOS bridge reuse must repair a missing/corrupt endpoint atomically');
rejectText(ipcReuseBody, 'std::fs::read(&endpoint_path)', 'running macOS bridge reuse must not trust stale endpoint-file contents');
requireText(ipc, 'libc::flock', 'macOS bridge must prevent a second host from replacing the shared endpoint');
requireText(ipc, 'LOCK_NB', 'macOS bridge host lock must fail fast instead of blocking app startup');
requireText(ipc, 'O_NOFOLLOW', 'macOS App Group state files must reject symlink targets');
requireText(ipc, 'create_new(true)', 'macOS private state replacement must use an exclusive temporary file');
requireText(ipc, 'std::fs::rename(&temporary_path, path)', 'macOS endpoint/capability writes must publish atomically in the App Group');
requireText(ipc, 'PermissionsExt', 'macOS private state files must repair strict Unix permissions');
requireText(ipc, '0o600', 'macOS endpoint/capability state must remain private to the user');
rejectText(ipc, '.truncate(true)', 'macOS File Provider state must never expose a partially truncated endpoint/capability file');
rejectText(ipc, 'Command::new', 'macOS File Provider control must not depend on a standalone helper process');
const swiftExtension = read('app/src-tauri/macos-file-provider/Sources/TeraRelayFileProvider/FileProviderExtension.swift');
requireText(swiftExtension, 'NSFileProviderReplicatedExtension', 'macOS must use replicated File Provider');
requireText(swiftExtension, 'NSFileProviderEnumerating', 'macOS File Provider must enumerate items/changes');
requireText(swiftExtension, '.mayAlreadyExist', 'macOS File Provider must make replayed creates idempotent');
rejectText(swiftExtension, '.versionOutOfDate', 'macOS File Provider must not use an unavailable Apple SDK error case');
requireText(swiftExtension, '.versionNoLongerAvailable', 'macOS File Provider must reject stale requested and mutation base versions using the supported SDK error');
requireText(swiftExtension, 'if #available(macOS 12.3, *)', 'macOS 12.0 compatibility must guard the versionNoLongerAvailable error introduced in 12.3');
requireText(swiftExtension, 'throw self.staleVersionError()', 'stale version failures must use the minimum-OS-compatible error path');
requireText(swiftExtension, 'BridgeClient.maxContentChunkBytes', 'macOS File Provider transfers must remain bounded');
requireText(swiftExtension, 'NSFileProviderManager(for:', 'File Provider downloads must resolve the active domain manager');
requireText(swiftExtension, 'temporaryDirectoryURL()', 'File Provider downloads must use the system same-volume temporary directory');
requireText(swiftExtension, 'contentVersion: wire.contentVersion', 'macOS multi-chunk fetch must pin reads to the enumerated backing-content version');
rejectText(swiftExtension, 'FileManager.default.temporaryDirectory', 'File Provider must not return a generic temporary-directory file to fetchContents');
rejectText(swiftExtension.toLowerCase(), 'macfuse', 'macOS provider must not use macFUSE');
const swiftEnumerator = read('app/src-tauri/macos-file-provider/Sources/TeraRelayFileProvider/FileProviderEnumerator.swift');
requireText(swiftEnumerator, 'isWorkingSet', 'macOS enumerator must distinguish the replicated working set from normal directories');
requireText(swiftEnumerator, 'maxWorkingSetDepth', 'working-set recursion must be depth bounded');
requireText(swiftEnumerator, 'maxWorkingSetItems', 'working-set recursion must be item bounded');
requireText(swiftEnumerator, 'expectedRevision', 'working-set enumeration must stay on one metadata revision');
requireText(swiftEnumerator, 'bridge.fileProviderIdentifier(wire.id)', 'working set must recursively enumerate nested directories');
requireText(swiftEnumerator, 'nextCursor', 'Finder enumeration must consume bounded bridge list pages');
requireText(swiftEnumerator, 'while cursor != nil', 'Finder enumeration must stream all bridge pages instead of requiring one oversized response');
rejectText(swiftEnumerator, '.load(as: UInt64.self)', 'sync-anchor decoding must not use alignment-sensitive Data.load');
const swiftBridge = read('app/src-tauri/macos-file-provider/Sources/TeraRelayFileProvider/BridgeClient.swift');
const swiftItem = read('app/src-tauri/macos-file-provider/Sources/TeraRelayFileProvider/FileProviderItem.swift');
requireText(swiftBridge, 'maxRequestFrameBytes = 8 * 1024 * 1024', 'Swift IPC request framing must fit one base64-encoded 4 MiB write chunk');
rejectText(swiftBridge, 'private let decoder = JSONDecoder()', 'concurrent File Provider requests must not share mutable JSON decoder state');
requireText(swiftBridge, 'JSONDecoder().decode(BridgeEndpoint.self', 'endpoint decoding must use request-local decoder state');
requireText(swiftBridge, 'JSONDecoder().decode(BridgeResponse.self', 'response decoding must use request-local decoder state');
requireText(swiftBridge, 'payload.count <= Self.maxRequestFrameBytes', 'Swift bridge must enforce the shared bounded request frame');
requireText(swiftBridge, 'SO_NOSIGPIPE', 'macOS bridge sockets must suppress SIGPIPE when the host closes a connection');
requireText(swiftBridge, 'Darwin.setsockopt(descriptor, SOL_SOCKET, SO_NOSIGPIPE', 'macOS bridge must configure SO_NOSIGPIPE on every client socket');
rejectText(swiftBridge, 'SO_RCVTIMEO', 'macOS bridge must not impose a fixed receive deadline on real Telegram-backed File Provider writes');
requireText(swiftBridge, 'SO_SNDTIMEO', 'macOS bridge should still bound local request-frame sends');
requireText(swiftBridge, 'content_version', 'Swift bridge read requests must send the expected backing-content version');
requireText(swiftBridge, 'guard let written = response.written else', 'macOS bridge writes must fail closed when the Rust host omits the accepted byte count');
rejectText(swiftBridge, 'response.written ?? UInt64(data.count)', 'macOS bridge writes must never assume a missing host byte count means full success');
requireText(ipc, 'read_versioned', 'macOS Rust bridge must reject content changes during a multi-chunk fetch');
requireText(ipc, 'content_version', 'macOS bridge items must carry immutable backing-content identity');
requireText(swiftBridge, 'contentVersion', 'Swift bridge must decode backing-content identity');
requireText(swiftItem, 'wire.contentVersion', 'File Provider content version must bind to backing-content identity');
const contentVersionStart = swiftItem.indexOf('let content = versionData(');
const contentVersionEnd = swiftItem.indexOf('return NSFileProviderItemVersion', contentVersionStart);
assert.ok(contentVersionStart >= 0 && contentVersionEnd > contentVersionStart, 'File Provider content-version block must be inspectable');
const contentVersionBody = swiftItem.slice(contentVersionStart, contentVersionEnd);
rejectText(contentVersionBody, 'wire.updatedAtMs', 'metadata-only timestamp changes must not invalidate File Provider contentVersion');
requireText(swiftItem, 'wire.parent', 'File Provider metadata version must bind to parent identity');
requireText(swiftItem, 'wire.name', 'File Provider metadata version must bind to filename');
rejectText(swiftBridge, '.load(as: UInt32.self)', 'IPC frame decoding must not use alignment-sensitive Data.load');
requireText(ipc, '"lookup" =>', 'macOS bridge must support idempotent create lookup');
requireText(ipc, '"abortWrite" =>', 'macOS bridge must expose copy-on-write rollback');
requireText(swiftBridge, 'func abortWrite(', 'macOS Swift bridge must expose write rollback');
requireText(swiftExtension, 'bridge.abortWrite(identifier)', 'failed or cancelled Finder writes must roll back pending Drive state');
requireText(swiftExtension, 'options.contains(.recursive)', 'macOS File Provider must honor recursive Finder directory deletion');
requireText(swiftExtension, 'unappliedFields(', 'macOS File Provider must report metadata fields it does not persist');
requireText(swiftExtension, '.subtracting(applied)', 'macOS File Provider must not falsely acknowledge unsupported metadata fields');
requireText(swiftBridge, 'func removeRecursively(', 'Swift bridge must expose recursive directory removal');
requireText(ipc, '"removeRecursive" =>', 'Rust File Provider bridge must expose bounded recursive removal');
requireText(core, 'pub fn remove_recursive(', 'shared Drive core must provide bounded recursive removal without changing Linux rmdir semantics');
const modifyStart = swiftExtension.indexOf('func modifyItem(');
const modifyEnd = swiftExtension.indexOf('func deleteItem(', modifyStart);
assert.ok(modifyStart >= 0 && modifyEnd > modifyStart, 'macOS modifyItem body must be inspectable');
const modifyBody = swiftExtension.slice(modifyStart, modifyEnd);
assert.ok(
  modifyBody.indexOf('bridge.beginWrite(identifier)') >= 0 &&
  modifyBody.indexOf('bridge.beginWrite(identifier)') < modifyBody.indexOf('bridge.rename('),
  'multi-field Finder edits must start copy-on-write before rename/reparent',
);
requireText(modifyBody, 'pendingWriteAwaitingUpload', 'rename failure after beginWrite must roll back the pending replacement');
requireText(ipc, '"abortWrite" =>', 'macOS bridge must expose pending-write rollback');
requireText(swiftBridge, 'func abortWrite', 'Swift bridge must expose pending-write rollback');
requireText(swiftExtension, 'bridge.abortWrite(identifier)', 'File Provider failed/cancelled writes must roll back pending state');

const providerPlist = read('app/src-tauri/macos-file-provider/Info.plist');
requireText(providerPlist, 'com.apple.fileprovider-nonui', 'File Provider extension point must be declared');
requireText(providerPlist, 'NSExtensionFileProviderDocumentGroup', 'File Provider document group must be declared');
requireText(providerPlist, 'group.io.terarelay.drive', 'File Provider must use the TeraRelay App Group');
const providerEntitlements = read('app/src-tauri/macos-file-provider/TeraRelayFileProvider.entitlements');
requireText(providerEntitlements, 'com.apple.security.app-sandbox', 'File Provider extension must be sandboxed');
requireText(providerEntitlements, 'com.apple.security.application-groups', 'File Provider must have App Group access');
requireText(providerEntitlements, 'com.apple.security.network.client', 'File Provider must be allowed to call the loopback bridge');
rejectText(providerEntitlements, 'com.apple.developer.fileprovider.testing-mode', 'production extension must not ship testing-mode entitlement');

const tauriConfig = JSON.parse(read('app/src-tauri/tauri.conf.json'));
assert.strictEqual(
  tauriConfig.bundle.windows.nsis.installerHooks,
  'windows/nsis/legacy-drive-cleanup.nsh',
  'NSIS bundle must retain safe cleanup of the legacy Explorer shortcut',
);
assert.ok(!('wix' in tauriConfig.bundle.windows), 'Tauri must not ship the obsolete Windows Explorer Drive WiX fragment');
assert.strictEqual(
  tauriConfig.build.beforeBundleCommand,
  'node ../scripts/prepare-macos-file-provider.mjs',
  'Tauri bundling must use a cross-platform macOS File Provider gate',
);
assert.strictEqual(
  tauriConfig.bundle.macOS.files['PlugIns/TeraRelayFileProvider.appex'],
  'macos-file-provider/build/TeraRelayFileProvider.appex',
  'Tauri must embed the File Provider extension under Contents/PlugIns',
);
const releaseWorkflow = read('.github/workflows/release.yml');
requireText(
  releaseWorkflow,
  'node scripts/test-native-drive-platforms.cjs',
  'desktop release must run the native-drive contract before bundling',
);

const appEntitlements = read('app/src-tauri/entitlements.plist');
requireText(appEntitlements, 'group.io.terarelay.drive', 'main macOS app must share the File Provider App Group');

rejectText(lib, 'drive_windows', 'Windows Cloud Files provider must not be compiled or referenced');
requireText(lib, 'pub mod drive_provider_ipc;', 'macOS File Provider bridge must remain registered');
requireText(mount, '"unsupported"', 'Windows native Drive must report unsupported');
requireText(mount, '"macos-file-provider"', 'Drive status must identify macOS File Provider');
rejectText(mount, 'crate::drive_windows::connect(', 'Windows must not connect the retired CfAPI provider');
requireText(mount, 'crate::drive_provider_ipc::start(', 'macOS mount command must start the File Provider bridge');
const cargoWindows = cargo.slice(cargo.indexOf("[target.'cfg(target_os = \"windows\")'.dependencies]"));
rejectText(cargoWindows, 'Win32_Storage_CloudFilters', 'Windows Cloud Files API dependency must be removed');
rejectText(cargoWindows, 'notify = ', 'Windows Drive filesystem watcher dependency must be removed');
requireText(cargoWindows, 'Win32_System_Threading', 'Windows download staging process checks must retain their required API');
requireText(cargoWindows, 'Win32_System_Ioctl', 'Windows sparse download staging must retain its required API');

console.log('native-drive platform contract: PASS');
