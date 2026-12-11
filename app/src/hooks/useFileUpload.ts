import { useEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { open } from '@tauri-apps/plugin-dialog';
import { listen, UnlistenFn } from '@tauri-apps/api/event';
import { useQueryClient } from '@tanstack/react-query';
import { toast } from 'sonner';
import { QueueItem, TelegramFile, TransferEngine } from '../types';
import { isAndroidPlatform, isIOSPlatform, showFileDialogFallback, pickWithFallback, formatBytes } from '../utils';
import { androidTransferNotice } from '../androidTransferNotice';

import { useFastTransferAuth } from '../context/FastTransferAuthContext';
import { useTransferMethod } from '../context/TransferMethodContext';
import { useUploadSuggestion, type UploadPreflightResult } from '../context/UploadSuggestionContext';
import type { Store } from '@tauri-apps/plugin-store';
import { normalizeUploadQueue, useRecoverableTransferQueue } from '../transferQueue';
import { nextSequentialTransfer } from '../sequentialTransferQueue';
import { validateDriveSyncResult } from '../deviceContinuity';
import { subscribeToVerifiedDriveSync } from '../driveSyncSignal';
import {
    recordRemoteImportUploadOutcome,
    type PreparedImportInput,
    type RemoteImportUploadOutcome,
} from '../remoteImport';

interface ProgressPayload {
    id: string;
    percent: number;
    uploaded_bytes: number;
    total_bytes: number;
    speed_bytes_per_sec: number;
}

interface RemoteProgressPayload {
    id: string;
    phase: 'downloading' | 'uploading';
    percent: number;
    speed: number;
    uploaded_bytes: number;
    total_bytes: number;
}

interface UploadPhasePayload {
    id: string;
    phase: 'preparing' | 'uploading';
}

interface DriveStagedPayload {
    pending_id: string;
    path: string;
    folder_id: number;
    file_name: string;
}

interface DrivePendingCancelledPayload {
    pending_id: string;
}

interface DriveSnapshotPayload {
    pending: Array<{
        id: string;
        display_name: string;
        staging_path: string;
        backing_channel_id: number;
    }>;
}

interface UploadFileResult {
    message: string;
    logical_file_id?: string | null;
}

export interface VersionUploadTarget {
    stackId?: string;
    baseFileId?: string;
    makePrimary?: boolean;
}

export function useFileUpload(
    activeFolderId: number | null,
    store: Store | null,
    knownFiles: TelegramFile[] = [],
) {
    const queryClient = useQueryClient();
    // App.tsx sets this runtime flag only after Vite confirms an explicit
    // dev-only Feature A QA build. Undefined is always treated as production.
    const qaFeatureATest =
        (globalThis as typeof globalThis & { __TERARELAY_QA_FEATURE_A__?: boolean })
            .__TERARELAY_QA_FEATURE_A__ === true;
    const { queue: uploadQueue, setQueue: setUploadQueue, queueRef, initialized, durable, persist } =
        useRecoverableTransferQueue('upload', store, normalizeUploadQueue);
    const cancelledRef = useRef<Set<string>>(new Set());
    const pausedRef = useRef<Set<string>>(new Set());
    const activeIdsRef = useRef<Set<string>>(new Set());
    const driveSyncNoticeRef = useRef({ latestRequest: 0, warningShown: false, mounted: true });
    const driveSyncRetryInFlightRef = useRef(false);
    const driveSyncRequestsRef = useRef({ pending: false, running: false, manualRetry: false });
    const syncedFolderGroupsRef = useRef(new Set<string>());
    const [driveSyncWarning, setDriveSyncWarning] = useState<string | null>(null);
    const [driveSyncRetryBusy, setDriveSyncRetryBusy] = useState(false);
    useEffect(() => {
        driveSyncNoticeRef.current.mounted = true;
        const unsubscribe = subscribeToVerifiedDriveSync(() => {
            if (!driveSyncNoticeRef.current.mounted) return;
            ++driveSyncNoticeRef.current.latestRequest;
            driveSyncNoticeRef.current.warningShown = false;
            setDriveSyncWarning(null);
        });
        return () => {
            driveSyncNoticeRef.current.mounted = false;
            unsubscribe();
        };
    }, []);

    // Folder uploads move files into the Drive index one episode at a time.
    // Publishing metadata while those moves are still running can only be
    // invalidated by the next episode, so every caller is parked until the
    // whole group is terminal.
    const hasUnsettledFolderUpload = () => queueRef.current.some(item =>
        item.uploadGroupId && !['success', 'error', 'cancelled'].includes(item.status)
    );
    const hideDriveSyncWarning = () => {
        driveSyncNoticeRef.current.warningShown = false;
        setDriveSyncWarning(null);
    };

    // Coalesce repeated callers into one serial sync worker. A stale-snapshot
    // rejection is retried with backoff; concurrent requests never race one
    // another or overwrite newer local Drive metadata.
    const requestDriveMetadataPublication = (manualRetry = false) => {
        if (manualRetry) {
            if (driveSyncRetryInFlightRef.current) return;
            driveSyncRetryInFlightRef.current = true;
            setDriveSyncRetryBusy(true);
        }
        const requests = driveSyncRequestsRef.current;
        requests.pending = true;
        requests.manualRetry ||= manualRetry;
        if (requests.running) return;
        if (hasUnsettledFolderUpload()) {
            // An expected dirty index is not a warning while uploads are
            // still moving files; the settle effect below publishes once.
            hideDriveSyncWarning();
            return;
        }
        requests.running = true;

        void (async () => {
            let staleSnapshotRetries = 0;
            try {
                while (requests.pending) {
                    requests.pending = false;
                    const isManualRetry = requests.manualRetry;
                    requests.manualRetry = false;
                    const request = ++driveSyncNoticeRef.current.latestRequest;
                    try {
                        const raw = await invoke<unknown>('cmd_drive_sync_metadata');
                        const result = validateDriveSyncResult(raw);
                        if (requests.pending) continue;
                        const notice = driveSyncNoticeRef.current;
                        if (!notice.mounted || request !== notice.latestRequest) continue;
                        if (!result.dirty && result.source !== 'qa-local') {
                            notice.warningShown = false;
                            setDriveSyncWarning(null);
                            if (isManualRetry) toast.success('Drive metadata synchronization verified.');
                            continue;
                        }
                        if (hasUnsettledFolderUpload()) {
                            requests.pending = true;
                            requests.manualRetry ||= isManualRetry;
                            break;
                        }
                        const warning = result.source === 'qa-local'
                            ? 'Drive files are saved locally in QA mode; Telegram metadata is not synchronized.'
                            : 'Drive files are saved locally, but metadata is still waiting for Telegram sync.';
                        setDriveSyncWarning(warning);
                        if (!notice.warningShown) {
                            notice.warningShown = true;
                            toast.warning(warning + ' Use Sync on the Drive toolbar.');
                        }
                    } catch (error) {
                        if (requests.pending) continue;
                        const notice = driveSyncNoticeRef.current;
                        if (!notice.mounted || request !== notice.latestRequest) continue;
                        const message = (error instanceof Error ? error.message : String(error))
                            .replace(/\s+/g, ' ').trim();
                        const staleSnapshot = message.includes('Drive metadata changed during sync');
                        if (hasUnsettledFolderUpload()) {
                            // The folder changed the manifest while Telegram
                            // I/O was running. Park the request; the settle
                            // effect republishes the final snapshot.
                            requests.pending = true;
                            requests.manualRetry ||= isManualRetry;
                            break;
                        }
                        if (staleSnapshot && staleSnapshotRetries < 4) {
                            staleSnapshotRetries += 1;
                            requests.pending = true;
                            requests.manualRetry ||= isManualRetry;
                            await new Promise<void>(resolve => window.setTimeout(
                                resolve,
                                Math.min(3200, 400 * 2 ** (staleSnapshotRetries - 1)),
                            ));
                            continue;
                        }
                        const detail = message.length > 240 ? `${message.slice(0, 237)}…` : (message || 'unknown error');
                        console.warn('[Drive] Metadata synchronization failed:', error);
                        const warning = 'Drive files are saved locally, but Telegram metadata synchronization is unverified: ' + detail;
                        setDriveSyncWarning(warning);
                        if (!notice.warningShown) {
                            notice.warningShown = true;
                            toast.warning(warning + ' Retry Sync on the Drive toolbar.');
                        }
                    }
                }
            } finally {
                requests.running = false;
                if (driveSyncRetryInFlightRef.current) {
                    driveSyncRetryInFlightRef.current = false;
                    if (driveSyncNoticeRef.current.mounted) setDriveSyncRetryBusy(false);
                }
                if (requests.pending && !hasUnsettledFolderUpload()) requestDriveMetadataPublication();
            }
        })();
    };

    // A folder changes the Drive manifest many times while its files are
    // attached. Publish once when every episode reaches a terminal state, so
    // the sync snapshot cannot be invalidated by the next episode's move.
    useEffect(() => {
        const groups = new Map<string, QueueItem[]>();
        for (const item of uploadQueue) {
            if (!item.uploadGroupId) continue;
            const members = groups.get(item.uploadGroupId) ?? [];
            members.push(item);
            groups.set(item.uploadGroupId, members);
        }
        let needsPublication = false;
        let hasUnsettledFolder = false;
        for (const [groupId, members] of groups) {
            const settled = members.every(item =>
                item.status === 'success' || item.status === 'error' || item.status === 'cancelled'
            );
            if (!settled) {
                hasUnsettledFolder = true;
                syncedFolderGroupsRef.current.delete(groupId);
                continue;
            }
            if (!syncedFolderGroupsRef.current.has(groupId)) {
                syncedFolderGroupsRef.current.add(groupId);
                needsPublication = true;
            }
        }
        if (hasUnsettledFolder) {
            // Metadata is expected to be dirty while a folder's episodes are
            // still being indexed. Hiding the warning avoids flashing a stale
            // failure that the settle publication is about to resolve.
            hideDriveSyncWarning();
        }
        if (needsPublication && !hasUnsettledFolder && !qaFeatureATest) {
            requestDriveMetadataPublication();
        }
    }, [uploadQueue]);
    const { ensureFastTransferReady } = useFastTransferAuth();
    const { chooseTransferMethod } = useTransferMethod();
    const { reviewUploadSuggestion } = useUploadSuggestion();

    // Listen for progress events from Rust
    useEffect(() => {
        let unlistenProgress: UnlistenFn | undefined;
        let unlistenRemote: UnlistenFn | undefined;
        let unlistenPhase: UnlistenFn | undefined;

        listen<ProgressPayload>('upload-progress', (event) => {
            setUploadQueue(q => q.map(i =>
                i.id === event.payload.id ? {
                    ...i,
                    progress: event.payload.percent,
                    uploadedBytes: event.payload.uploaded_bytes,
                    totalBytes: event.payload.total_bytes,
                    // Rust already reports a rolling real-byte transfer rate.
                    // Do not average it again in the UI.
                    speedBytesPerSec: event.payload.speed_bytes_per_sec,
                } : i
            ));
        }).then(fn => { unlistenProgress = fn; });

        listen<RemoteProgressPayload>('remote-upload-progress', (event) => {
            setUploadQueue(q => q.map(i =>
                i.id === event.payload.id && activeIdsRef.current.has(i.id) &&
                (i.status === 'uploading' || i.status === 'downloading') ? {
                    ...i,
                    status: event.payload.phase,
                    progress: event.payload.percent,
                    speedBytesPerSec: event.payload.speed,
                    uploadedBytes: event.payload.uploaded_bytes,
                    totalBytes: event.payload.total_bytes,
                } : i
            ));
        }).then(fn => { unlistenRemote = fn; });

        listen<UploadPhasePayload>('upload-phase', (event) => {
            setUploadQueue(q => q.map(i =>
                i.id === event.payload.id ? {
                    ...i,
                    uploadPhase: event.payload.phase,
                    ...(event.payload.phase === 'preparing' ? { speedBytesPerSec: undefined } : {}),
                } : i
            ));
        }).then(fn => { unlistenPhase = fn; });

        return () => {
            unlistenProgress?.();
            unlistenRemote?.();
            unlistenPhase?.();
        };
    }, []);

    // Desktop TeraRelay Drive writes land in a bounded staging area first. The
    // native filesystem provider emits a durable pending ID on close; feed that exact
    // record into the normal recoverable upload queue so app restarts, pause,
    // cancel, SHA-256 duplicate detection and transfer progress keep working.
    useEffect(() => {
        if (!initialized || isAndroidPlatform || isIOSPlatform) return;

        let disposed = false;
        let unlistenStaged: UnlistenFn | undefined;
        let unlistenCancelled: UnlistenFn | undefined;

        const enqueueDriveUpload = (payload: DriveStagedPayload) => {
            if (disposed) return;
            // New synthetic writes have no assigned Telegram storage. Keep their
            // real local staging bytes readable, just like QA replacement edits;
            // a mock upload cannot provide remote content after finalization.
            if (qaFeatureATest && payload.folder_id === 0) return;
            setUploadQueue(queue => {
                if (queue.some(item => item.drivePendingId === payload.pending_id)) {
                    return queue;
                }
                const item: QueueItem = {
                    id: `drive-${payload.pending_id}`,
                    path: payload.path,
                    folderId: payload.folder_id,
                    // Drive writes must never interrupt Nemo with a transfer
                    // chooser. Boost reuses the existing Grammers session and
                    // needs no second login.
                    transferEngine: 'boost',
                    status: 'pending',
                    drivePendingId: payload.pending_id,
                    driveFileName: payload.file_name,
                };
                return [...queue, item];
            });
        };

        void listen<DriveStagedPayload>('drive-upload-staged', event => {
            enqueueDriveUpload(event.payload);
        }).then(unlisten => {
            if (disposed) unlisten();
            else unlistenStaged = unlisten;
        });

        void listen<DrivePendingCancelledPayload>('drive-upload-cancelled', event => {
            const pendingId = event.payload.pending_id;
            const active = queueRef.current.find(item => item.drivePendingId === pendingId);
            if (active && activeIdsRef.current.has(active.id)) {
                cancelledRef.current.add(active.id);
                void invoke('cmd_cancel_transfer', { transferId: active.id }).catch(() => {});
            }
            setUploadQueue(queue => queue.filter(item => item.drivePendingId !== pendingId));
        }).then(unlisten => {
            if (disposed) unlisten();
            else unlistenCancelled = unlisten;
        });

        // The isolated QA harness intentionally keeps the original whole-file
        // staging path because it has no real Telegram session. Production
        // mounted-drive writes are finalized by Rust in bounded chunks and must
        // never be re-enqueued as a second whole-file frontend upload.
        const qaDriveUploadFallback = qaFeatureATest;
        if (qaDriveUploadFallback) {
            void invoke<DriveSnapshotPayload>('cmd_drive_get_snapshot')
                .then(snapshot => {
                    for (const pending of snapshot.pending) {
                        enqueueDriveUpload({
                            pending_id: pending.id,
                            path: pending.staging_path,
                            folder_id: pending.backing_channel_id,
                            file_name: pending.display_name,
                        });
                    }
                })
                .catch(error => {
                    console.warn('[Drive] Could not recover QA mounted-drive writes:', error);
                });
        }

        return () => {
            disposed = true;
            unlistenStaged?.();
            unlistenCancelled?.();
        };
    }, [initialized, setUploadQueue]);

    // One upload file at a time, in its original queue order. The reservation
    // stays held until Telegram work, finalization and persistence all settle.
    // Already saved "6 concurrent uploads" preferences cannot bypass this rule.
    useEffect(() => {
        if (!initialized || !durable) return;
        const next = nextSequentialTransfer(uploadQueue, activeIdsRef.current);
        if (next) void processItem(next);
    }, [uploadQueue, initialized, durable]);

    // Manage Android Foreground Service for persistent uploads
    useEffect(() => {
        if (!isAndroidPlatform) return;

        const notice = androidTransferNotice('Upload', uploadQueue.map(item => ({
            status: item.status,
            name: item.uploadGroupRelativePath || item.driveFileName || item.path.split(/[/\\]/).pop() || 'file',
            progress: item.progress,
            done: item.uploadedBytes,
            total: item.totalBytes,
            speed: item.speedBytesPerSec,
        })));
        invoke('cmd_set_upload_foreground', {
            active: notice.active,
            title: notice.title,
            body: notice.body,
            progress: notice.progress,
            paused: notice.paused,
        }).catch(() => {});
    }, [uploadQueue, initialized]);

    /** Clean up temp zip file if the item was created from a folder */
    const cleanupTempZip = async (item: QueueItem) => {
        if (item.tempZipPath) {
            try {
                await invoke('cmd_delete_temp_zip', { path: item.tempZipPath });
            } catch {
                // Best-effort cleanup
            }
        }
    };

    const cleanupTransferPartials = async (item: QueueItem) => {
        await invoke<number>('cmd_cleanup_transfer_partials', {
            transferId: item.id,
            destination: item.path || undefined,
        });
    };

    const persistRemoteImportOutcome = async (
        item: QueueItem,
        outcome: Omit<RemoteImportUploadOutcome, 'queueId' | 'selectionId' | 'label' | 'height'>,
    ) => {
        if (!item.remoteImportJobId || !item.remoteImportSelectionId) return;
        await recordRemoteImportUploadOutcome(store, item.remoteImportJobId, {
            queueId: item.id,
            selectionId: item.remoteImportSelectionId,
            label: item.remoteImportLabel,
            height: item.remoteImportHeight,
            ...outcome,
        });
    };

    const processItem = async (item: QueueItem) => {
        if (activeIdsRef.current.has(item.id)) return;
        // Reserve synchronously, before any save/auth await can trigger another render.
        activeIdsRef.current.add(item.id);
        let started = false;
        let completed = false;
        let workingItem = item;
        try {
            await persist();
            const queued = queueRef.current.find(i => i.id === item.id);
            if (queued?.status !== 'pending') return;
            workingItem = queued;
            started = true;

            // TeraRelay-channel uploads get one full-file SHA-256 before any bytes
            // are sent. The source identity travels with that hash so Rust can
            // reject a changed file instead of trusting a stale fingerprint.
            if (
                !workingItem.url
                && workingItem.folderId !== null
                && !isAndroidPlatform
                && !isIOSPlatform
                && !workingItem.driveFolderLogicalFileId
                && (!workingItem.sourceSha256 || !workingItem.sourceIdentity)
            ) {
                const preflight = await invoke<UploadPreflightResult>('cmd_preflight_upload_candidate', {
                    path: workingItem.path,
                    folderId: workingItem.folderId,
                });

                if (preflight.exact_duplicate) {
                    if (workingItem.drivePendingId) {
                        // A mounted-drive copy of bytes we already own should
                        // create another normal filesystem entry without
                        // uploading those bytes again. entry_id is independent
                        // from logical_file_id, so this is a real copy/alias in
                        // the virtual tree rather than accidentally moving the
                        // existing path.
                        await invoke('cmd_drive_finalize_upload', {
                            pendingId: workingItem.drivePendingId,
                            logicalFileId: preflight.exact_duplicate.logical_file_id,
                        });
                        requestDriveMetadataPublication();
                        const next = queueRef.current.filter(i => i.id !== workingItem.id);
                        setUploadQueue(next);
                        await persist(next);
                        toast.success(`${workingItem.driveFileName || preflight.file_name} added to TeraRelay Drive`);
                        return;
                    }

                    const decision = await reviewUploadSuggestion({
                        kind: 'duplicate',
                        incomingName: preflight.file_name,
                        incomingSize: preflight.size,
                        candidate: preflight.exact_duplicate,
                    });
                    if (decision !== 'upload_anyway') {
                        await persistRemoteImportOutcome(workingItem, {
                            status: 'skipped',
                            logicalFileId: preflight.exact_duplicate.logical_file_id,
                        });
                        const next = queueRef.current.filter(i => i.id !== workingItem.id);
                        setUploadQueue(next);
                        await persist(next);
                        toast.info('Duplicate upload skipped');
                        return;
                    }
                } else if (!workingItem.versionStackId && !workingItem.versionBaseFileId && !workingItem.drivePendingId && !workingItem.remoteImportJobId) {
                    const versionMatch = preflight.similar_files
                        .map(candidate => ({
                            candidate,
                            file: knownFiles.find(file =>
                                file.logical_file_id === candidate.logical_file_id
                            ),
                        }))
                        .find(match => !!match.file);

                    if (versionMatch?.file) {
                        const decision = await reviewUploadSuggestion({
                            kind: 'version',
                            incomingName: preflight.file_name,
                            incomingSize: preflight.size,
                            candidate: versionMatch.candidate,
                            stackName: versionMatch.file.stack_name,
                        });

                        if (decision === 'cancel') {
                            const next = queueRef.current.filter(i => i.id !== workingItem.id);
                            setUploadQueue(next);
                            await persist(next);
                            return;
                        }

                        if (decision === 'add_version') {
                            if (versionMatch.file.stack_id) {
                                workingItem = {
                                    ...workingItem,
                                    versionStackId: versionMatch.file.stack_id,
                                    versionBaseFileId: undefined,
                                };
                            } else {
                                workingItem = {
                                    ...workingItem,
                                    versionBaseFileId: versionMatch.candidate.logical_file_id,
                                    versionStackId: undefined,
                                };
                            }
                        }
                    }
                }

                workingItem = {
                    ...workingItem,
                    sourceSha256: preflight.source_sha256,
                    sourceIdentity: preflight.source_identity,
                };
                const next = queueRef.current.map(current =>
                    current.id === workingItem.id ? workingItem : current
                );
                setUploadQueue(next);
                // The fingerprint and any selected post-upload stack action are
                // recovery metadata. Commit them before transport starts.
                await persist(next);
            }

            const initialStatus = workingItem.url ? 'downloading' : 'uploading';
            setUploadQueue(q => q.map(i => i.id === workingItem.id ? {
                ...i,
                status: initialStatus,
                error: undefined,
                progress: 0,
                speedBytesPerSec: undefined,
                uploadPhase: workingItem.url ? undefined : 'uploading',
            } : i));

            if (workingItem.remoteImportLogicalFileId) {
                await persistRemoteImportOutcome(workingItem, {
                    status: 'success',
                    logicalFileId: workingItem.remoteImportLogicalFileId,
                });
                completed = true;
            } else if (workingItem.url) {
                await invoke('cmd_upload_from_url', {
                    url: workingItem.url,
                    folderId: workingItem.folderId,
                    transferId: workingItem.id,
                });
            } else {
                let uploadResult: UploadFileResult;
                if (workingItem.driveFolderLogicalFileId) {
                    // The Telegram upload already succeeded before a previous
                    // folder-index move failed. Retry only that metadata step.
                    uploadResult = {
                        message: 'Telegram upload already completed',
                        logical_file_id: workingItem.driveFolderLogicalFileId,
                    };
                    completed = true;
                } else {
                    const transferEngine = workingItem.transferEngine;
                    // New Boost transfers bypass TDLib entirely. Legacy queue items
                    // intentionally have no engine field: keep their historic
                    // readiness behavior and let Rust choose the old platform path.
                    if (transferEngine !== 'boost' && !qaFeatureATest) {
                        const ready = await ensureFastTransferReady();
                        if (!ready) throw new Error('TDLIB_SETUP_CANCELLED');
                    }
                    if (cancelledRef.current.has(workingItem.id) || pausedRef.current.has(workingItem.id)) {
                        throw new Error('Transfer cancelled');
                    }

                    uploadResult = await invoke<UploadFileResult>('cmd_upload_file', {
                        path: workingItem.path,
                        folderId: workingItem.folderId,
                        transferId: workingItem.id,
                        transferEngine,
                        sourceSha256: workingItem.sourceSha256,
                        sourceIdentity: workingItem.sourceIdentity,
                        uploadName: workingItem.uploadName,
                        folderUploadRoot: workingItem.uploadGroupSourceRoot,
                        driveFolderDirectoryId: workingItem.driveFolderDirectoryId,
                    });
                    completed = true;

                    if (workingItem.driveFolderDirectoryId && uploadResult.logical_file_id) {
                        // Persist the stable logical file ID before changing its
                        // Drive location. A retry then skips byte upload entirely.
                        workingItem = {
                            ...workingItem,
                            driveFolderLogicalFileId: uploadResult.logical_file_id,
                        };
                        const durableUpload = queueRef.current.map(current =>
                            current.id === workingItem.id ? workingItem : current
                        );
                        setUploadQueue(durableUpload);
                        await persist(durableUpload);
                    }
                }

                if (workingItem.remoteImportJobId && workingItem.remoteImportSelectionId) {
                    if (!uploadResult.logical_file_id) {
                        throw new Error('Upload completed, but Remote Import did not receive a stable logical file ID');
                    }
                    workingItem = {
                        ...workingItem,
                        remoteImportLogicalFileId: uploadResult.logical_file_id,
                    };
                    const durableUpload = queueRef.current.map(current =>
                        current.id === workingItem.id ? workingItem : current
                    );
                    setUploadQueue(durableUpload);
                    await persist(durableUpload);
                    await persistRemoteImportOutcome(workingItem, {
                        status: 'success',
                        logicalFileId: uploadResult.logical_file_id,
                    });
                }

                if (workingItem.drivePendingId) {
                    if (!uploadResult.logical_file_id) {
                        throw new Error('Upload completed, but TeraRelay Drive did not receive a stable logical file ID');
                    }
                    await invoke('cmd_drive_finalize_upload', {
                        pendingId: workingItem.drivePendingId,
                        logicalFileId: uploadResult.logical_file_id,
                    });
                    // Local filesystem state is already durable. Cross-device
                    // metadata publication is retried by the background Drive
                    // sync loop if Telegram is temporarily unavailable.
                    requestDriveMetadataPublication();
                }

                if (workingItem.driveFolderDirectoryId) {
                    if (!workingItem.driveFolderLogicalFileId || workingItem.folderId === null) {
                        throw new Error('Upload completed, but the folder destination could not be verified');
                    }
                    await invoke('cmd_drive_move_uploaded_file_to_directory', {
                        folderId: workingItem.folderId,
                        logicalFileId: workingItem.driveFolderLogicalFileId,
                        directoryId: workingItem.driveFolderDirectoryId,
                    });
                    if (workingItem.driveFolderLogicalFileId && workingItem.uploadGroupName) {
                        const relativePath = workingItem.uploadGroupRelativePath || '';
                        const separator = relativePath.lastIndexOf('/');
                        const relativeDirectory = separator >= 0 ? relativePath.slice(0, separator) : '';
                        const parts = [workingItem.uploadGroupName, ...relativeDirectory.split('/').filter(Boolean)];
                        const fileDirectoryPath = parts.join('/');
                        queryClient.setQueryData<{ directories: string[]; file_paths: Record<string, string> }>(
                            ['drive-channel-file-paths', workingItem.folderId],
                            current => {
                                const paths = new Set(current?.directories ?? []);
                                for (let index = 1; index <= parts.length; index++) {
                                    paths.add(parts.slice(0, index).join('/'));
                                }
                                return {
                                    directories: [...paths],
                                    file_paths: {
                                        ...(current?.file_paths ?? {}),
                                        [workingItem.driveFolderLogicalFileId!]: fileDirectoryPath,
                                    },
                                };
                            },
                        );
                    }
                    void queryClient.invalidateQueries({
                        queryKey: ['drive-channel-file-paths', workingItem.folderId],
                    });
                    // Folder groups publish one final manifest after all of
                    // their files have completed, failed, or been cancelled.
                }

                // Version grouping is deliberately a post-upload metadata step.
                // If it fails, the uploaded file remains intact and visible as a
                // normal file; retrying the queue must never upload duplicate bytes.
                if (workingItem.versionStackId || workingItem.versionBaseFileId) {
                    if (workingItem.folderId === null || !uploadResult.logical_file_id) {
                        toast.error('Upload completed, but this file could not be attached as a version. It remains safely available as a normal file.');
                    } else {
                        try {
                            if (workingItem.versionStackId) {
                                await invoke('cmd_add_file_to_stack', {
                                    folderId: workingItem.folderId,
                                    stackId: workingItem.versionStackId,
                                    fileId: uploadResult.logical_file_id,
                                    makePrimary: workingItem.versionMakePrimary === true,
                                });
                            } else if (workingItem.versionBaseFileId) {
                                await invoke('cmd_create_file_stack', {
                                    folderId: workingItem.folderId,
                                    baseFileId: workingItem.versionBaseFileId,
                                    versionFileId: uploadResult.logical_file_id,
                                    primaryFileId: workingItem.versionMakePrimary === true
                                        ? uploadResult.logical_file_id
                                        : workingItem.versionBaseFileId,
                                });
                            }
                            toast.success('New version added');
                        } catch (stackError) {
                            toast.error(`Upload completed, but version grouping failed: ${stackError}. The file remains separate and safe.`);
                        }
                    }
                }
            }

            completed = true;
            if (cancelledRef.current.has(workingItem.id)) {
                cancelledRef.current.delete(workingItem.id);
                await persist();
                const current = queueRef.current.find(i => i.id === workingItem.id);
                if (!current || current.status === 'cancelled') await cleanupTempZip(workingItem);
            } else {
                pausedRef.current.delete(workingItem.id);
                setUploadQueue(q => q.map(i => i.id === workingItem.id
                    ? { ...i, status: 'success', progress: 100 }
                    : i));
                // Keep the source until removing recoverable work has really committed.
                await persist();
                await cleanupTempZip(workingItem);
                if (workingItem.uploadGroupId) {
                    const groupId = workingItem.uploadGroupId;
                    window.setTimeout(() => {
                        const group = queueRef.current.filter(candidate => candidate.uploadGroupId === groupId);
                        if (group.length > 0 && group.every(candidate => candidate.status === 'success')) {
                            const next = queueRef.current.filter(candidate => candidate.uploadGroupId !== groupId);
                            setUploadQueue(next);
                            void persist(next).catch(error => {
                                setUploadQueue(current => {
                                    const missing = group.filter(item => !current.some(candidate => candidate.id === item.id));
                                    return missing.length ? [...current, ...missing] : current;
                                });
                                toast.error(`Could not clear completed folder upload: ${error}`);
                            });
                        }
                    }, 5000);
                } else {
                    window.setTimeout(() => {
                        setUploadQueue(q => q.filter(i => !(i.id === workingItem.id && i.status === 'success')));
                    }, 5000);
                }
                queryClient.invalidateQueries({ queryKey: ['files', workingItem.folderId] });
            }
        } catch (e) {
            if (!started) {
                toast.error(`Could not save upload queue: ${e}`);
            } else if (pausedRef.current.has(workingItem.id)) {
                pausedRef.current.delete(workingItem.id);
                setUploadQueue(q => q.map(i => i.id === workingItem.id ? {
                    ...i, status: 'paused', speedBytesPerSec: 0,
                } : i));
            } else if (cancelledRef.current.has(workingItem.id)) {
                try {
                    await cleanupTransferPartials(workingItem);
                } catch (cleanupError) {
                    toast.error(`Upload cancelled, but temporary files could not be removed: ${String(cleanupError)}`);
                }
                cancelledRef.current.delete(workingItem.id);
                try {
                    await persistRemoteImportOutcome(workingItem, { status: 'cancelled' });
                    await persist();
                    const current = queueRef.current.find(i => i.id === workingItem.id);
                    if (!current || current.status === 'cancelled') await cleanupTempZip(workingItem);
                } catch (saveError) {
                    setUploadQueue(q => q.map(i => i.id === workingItem.id ? {
                        ...i, status: 'error', error: `Could not save cancellation: ${saveError}`, speedBytesPerSec: 0,
                    } : i));
                }
            } else {
                const errMsg = completed
                    ? `Telegram upload finished, but finalization or queue persistence needs attention: ${e}`
                    : String(e);
                if (!completed && errMsg.includes('TDLIB_SETUP_CANCELLED')) {
                    setUploadQueue(q => q.map(i => i.id === workingItem.id ? {
                        ...i, status: 'paused',
                        error: 'Transfer setup was cancelled. Resume when you are ready to finish setup.',
                        speedBytesPerSec: 0,
                    } : i));
                } else if (!completed && errMsg.includes('Transfer cancelled')
                    && queueRef.current.find(i => i.id === workingItem.id)?.status === 'pending') {
                    // Stale cancellation from a pause/resume or retry. The new
                    // worker owns this transfer id now.
                } else if (!completed && errMsg.includes('Transfer cancelled')) {
                    await persistRemoteImportOutcome(workingItem, { status: 'cancelled' }).catch(() => {});
                    setUploadQueue(q => q.map(i => i.id === workingItem.id
                        ? { ...i, status: 'cancelled', speedBytesPerSec: 0 }
                        : i));
                } else {
                    if (!completed) {
                        await persistRemoteImportOutcome(workingItem, {
                            status: 'error',
                            error: errMsg,
                        }).catch(() => {});
                    }
                    setUploadQueue(q => q.map(i => i.id === workingItem.id ? {
                        ...i, status: 'error', error: errMsg, speedBytesPerSec: 0,
                    } : i));
                    if (workingItem.url && (errMsg.includes('FILE_TOO_BIG') || errMsg.includes('too large') || errMsg.includes('2 GB') || errMsg.includes('2GB'))) {
                        toast.error('Upload failed: URL uploads are limited to 2 GB.');
                    } else {
                        const displayPath = workingItem.url || workingItem.path;
                        toast.error(`Upload failed for ${displayPath.split('/').pop()}: ${errMsg}`);
                    }
                }
                // Failed and auth-cancelled uploads retain folder ZIPs for Retry/restart.
            }
        } finally {
            activeIdsRef.current.delete(workingItem.id);
            setUploadQueue(q => [...q]);
        }
    };

    /** Queues a set of file paths for upload using one explicitly chosen engine. */
    const queueFiles = async (paths: string[], selectedEngine?: TransferEngine) => {
        if (!paths || paths.length === 0) return;
        const transferEngine = selectedEngine ?? await chooseTransferMethod('upload');
        if (!transferEngine) return;
        const newItems: QueueItem[] = paths.map((path: string) => ({
            id: Math.random().toString(36).substr(2, 9),
            path,
            folderId: activeFolderId,
            transferEngine,
            status: 'pending' as const,
        }));
        setUploadQueue(prev => [...prev, ...newItems]);
        toast.info(`Queued ${paths.length} file${paths.length !== 1 ? 's' : ''} for upload`);
    };

    /**
     * Hand already-acquired Remote Import outputs to the normal resilient upload
     * queue. They are local files now, never legacy URL uploads. One transfer
     * engine choice applies to the whole import batch.
     */
    const enqueuePreparedImports = async (inputs: PreparedImportInput[], options?: { isCancelled: () => boolean }): Promise<string[]> => {
        if (!inputs.length || options?.isCancelled()) return [];
        const transferEngine = await chooseTransferMethod('upload');
        if (!transferEngine || options?.isCancelled()) return [];

        const newItems: QueueItem[] = inputs.map(input => ({
            id: `remote-${Math.random().toString(36).slice(2, 11)}`,
            path: input.path,
            folderId: input.folderId,
            transferEngine,
            status: 'pending',
            uploadName: input.uploadName,
            remoteImportJobId: input.remoteImportJobId,
            remoteImportSelectionId: input.remoteImportSelectionId,
            remoteImportLabel: input.remoteImportLabel,
            remoteImportHeight: input.remoteImportHeight,
        }));

        const previous = queueRef.current;
        const next = [...previous, ...newItems];
        setUploadQueue(next);
        try {
            await persist(next);
        } catch (error) {
            setUploadQueue(previous);
            await persist(previous).catch(() => {});
            throw error;
        }
        if (options?.isCancelled()) {
            for (const item of newItems) cancelItem(item.id);
        }
        toast.info(`Queued ${newItems.length} remote import${newItems.length === 1 ? '' : 's'} for upload`);
        return newItems.map(item => item.id);
    };

    const performManualUpload = async () => {
        const paths = await pickWithFallback(
            async () => {
                const selected = await open({ multiple: true, directory: false });
                if (!selected) return null;
                return Array.isArray(selected) ? selected : [selected];
            },
            () => performManualUpload(),
            {
                errorTitle: 'File picker failed',
                onBrowserPicker: async () => {
                    const fallbackPaths = await showFileDialogFallback({ directory: false, multiple: true });
                    return fallbackPaths.length > 0 ? fallbackPaths : null;
                },
            },
        );
        if (paths && paths.length > 0) {
            await queueFiles(paths);
        }
    };

    const handleManualUpload = performManualUpload;

    /**
     * Upload exactly one file as a new version. The normal resilient upload
     * queue/TDLib path is reused; only the post-upload metadata action differs.
     */
    const handleVersionUpload = async (target: VersionUploadTarget) => {
        if (activeFolderId === null) {
            toast.info('File Versions are available inside TeraRelay channels.');
            return;
        }
        if ((!target.stackId && !target.baseFileId) || (target.stackId && target.baseFileId)) {
            toast.error('Invalid version target');
            return;
        }

        const selected = await pickWithFallback(
            async () => {
                const value = await open({ multiple: false, directory: false, title: 'Choose New Version' });
                if (!value) return null;
                return Array.isArray(value) ? value[0] || null : value;
            },
            () => handleVersionUpload(target),
            {
                errorTitle: 'File picker failed',
                onBrowserPicker: async () => {
                    const paths = await showFileDialogFallback({ directory: false, multiple: false });
                    return paths[0] || null;
                },
            },
        );
        if (!selected) return;

        const item: QueueItem = {
            id: Math.random().toString(36).substr(2, 9),
            path: selected,
            folderId: activeFolderId,
            status: 'pending',
            versionStackId: target.stackId,
            versionBaseFileId: target.baseFileId,
            versionMakePrimary: target.makePrimary === true,
        };
        setUploadQueue(prev => [...prev, item]);
        toast.info('New version queued for upload');
    };

    /** Queue files dropped from the OS file manager (drag-and-drop upload) */
    const handleDropUpload = (paths: string[]) => {
        if (!paths || paths.length === 0) return;
        void queueFiles(paths);
    };

    const performFolderUpload = async () => {
        if (activeFolderId === null) {
            toast.error('Open a TeraRelay channel before uploading a folder so its episodes can be placed in a real Drive folder.');
            return;
        }
        if (isIOSPlatform) {
            toast.info('iOS does not provide a reliable folder picker here. Select individual files instead.');
            await performManualUpload();
            return;
        }

        const folderPath = await pickWithFallback(
            async () => {
                const selected = await open({ multiple: false, directory: true, title: 'Select Folder to Upload' });
                if (!selected) return null;
                const fp = Array.isArray(selected) ? selected[0] : selected;
                return fp || null;
            },
            () => performFolderUpload(),
            {
                errorTitle: 'Folder picker failed',
                onBrowserPicker: async () => {
                    toast.info('The browser picker cannot provide a verified folder path here. Retry the native folder picker, or use Add files for a manual selection.');
                    return null;
                },
            },
        );
        if (!folderPath) return;

        try {
            const folder = await invoke<{
                folder_name: string;
                source_root: string;
                files: Array<{ path: string; relative_path: string; name: string; size: number }>;
                directories: string[];
                total_size: number;
            }>('cmd_list_folder_upload_files', { folderPath });

            if (folder.files.length === 0) {
                const created = await invoke<Array<{ relative_path: string; directory_id: string }>>(
                    'cmd_drive_prepare_folder_upload',
                    {
                        folderId: activeFolderId,
                        folderName: folder.folder_name,
                        relativeDirectories: folder.directories,
                        relativeFiles: folder.files.map(file => file.relative_path),
                    },
                );
                queryClient.setQueryData<{ directories: string[]; file_paths: Record<string, string> }>(
                    ['drive-channel-file-paths', activeFolderId],
                    current => {
                        const paths = new Set(current?.directories ?? []);
                        paths.add(folder.folder_name);
                        for (const directory of created) {
                            const parts = [folder.folder_name, ...directory.relative_path.split('/').filter(Boolean)];
                            for (let index = 1; index <= parts.length; index++) {
                                paths.add(parts.slice(0, index).join('/'));
                            }
                        }
                        return { directories: [...paths], file_paths: current?.file_paths ?? {} };
                    },
                );
                void queryClient.invalidateQueries({ queryKey: ['drive-channel-file-paths', activeFolderId] });
                if (!qaFeatureATest) requestDriveMetadataPublication();
                toast.success(`Created empty Drive folder "${folder.folder_name}" (${Math.max(0, created.length - 1)} subfolders)`);
                return;
            }
            if (folder.files.length > 10_000 || !Number.isSafeInteger(folder.total_size) || folder.total_size < 0) {
                throw new Error('Folder upload inventory exceeded safe limits');
            }

            const transferEngine = await chooseTransferMethod('upload');
            if (!transferEngine) return;

            const directories = await invoke<Array<{ relative_path: string; directory_id: string }>>(
                'cmd_drive_prepare_folder_upload',
                {
                    folderId: activeFolderId,
                    folderName: folder.folder_name,
                    relativeDirectories: folder.directories,
                    relativeFiles: folder.files.map(file => file.relative_path),
                },
            );
            queryClient.setQueryData<{ directories: string[]; file_paths: Record<string, string> }>(
                ['drive-channel-file-paths', activeFolderId],
                current => {
                    const paths = new Set(current?.directories ?? []);
                    paths.add(folder.folder_name);
                    for (const directory of directories) {
                        const parts = [folder.folder_name, ...directory.relative_path.split('/').filter(Boolean)];
                        for (let index = 1; index <= parts.length; index++) {
                            paths.add(parts.slice(0, index).join('/'));
                        }
                    }
                    return { directories: [...paths], file_paths: current?.file_paths ?? {} };
                },
            );
            void queryClient.invalidateQueries({ queryKey: ['drive-channel-file-paths', activeFolderId] });
            const directoryByPath = new Map(directories.map(directory => [
                directory.relative_path,
                directory.directory_id,
            ] as const));
            if (!directoryByPath.has('')) throw new Error('TeraRelay Drive did not return the collection folder identity');

            const groupId = crypto.randomUUID();
            const newItems: QueueItem[] = folder.files.map(file => {
                const separator = file.relative_path.lastIndexOf('/');
                const parentPath = separator < 0 ? '' : file.relative_path.slice(0, separator);
                const directoryId = directoryByPath.get(parentPath);
                if (!directoryId) {
                    throw new Error(`TeraRelay Drive did not create the folder for "${file.relative_path}"`);
                }
                return {
                    id: crypto.randomUUID(),
                    path: file.path,
                    uploadName: file.name,
                    folderId: activeFolderId,
                    transferEngine,
                    status: 'pending',
                    uploadGroupId: groupId,
                    uploadGroupName: folder.folder_name,
                    uploadGroupRelativePath: file.relative_path,
                    uploadGroupFileCount: folder.files.length,
                    uploadGroupTotalBytes: folder.total_size,
                    uploadGroupSourceRoot: folder.source_root,
                    driveFolderDirectoryId: directoryId,
                    // Persist the known file size before the worker starts so
                    // the collection can show truthful byte-weighted progress
                    // immediately and after a queue recovery.
                    totalBytes: file.size,
                    uploadedBytes: 0,
                    progress: 0,
                };
            });

            const previous = queueRef.current;
            const next = [...previous, ...newItems];
            setUploadQueue(next);
            try {
                await persist(next);
            } catch (error) {
                setUploadQueue(previous);
                await persist(previous).catch(() => {});
                throw error;
            }

            toast.success(
                `Queued "${folder.folder_name}" as ${newItems.length} individual files (${formatBytes(folder.total_size)}). Open its folder in TeraRelay Drive to browse and play episodes.`,
            );
        } catch (error) {
            console.error('[Upload] Folder upload preparation failed:', error);
            toast.error(`Could not prepare folder upload: ${String(error)}`);
        }
    };



    const handleFolderUpload = performFolderUpload;

    const finishCancellation = async (items: QueueItem[]) => {
        try {
            for (const item of items) {
                await persistRemoteImportOutcome(item, { status: 'cancelled' });
            }
            await persist();
            for (const item of items) {
                // Active workers clean only after the backend has released its handles.
                // A manual Retry can supersede this cancellation while its save waits.
                const current = queueRef.current.find(i => i.id === item.id);
                if (!activeIdsRef.current.has(item.id) && (!current || current.status === 'cancelled')) {
                    await cleanupTempZip(item);
                    await cleanupTransferPartials(item);
                }
            }
        } catch (e) {
            // A failed removal must keep its source and an actionable entry in memory.
            setUploadQueue(q => {
                const ids = new Set(items.map(item => item.id));
                const kept = q.map(item => ids.has(item.id) ? {
                    ...item, status: 'error' as const, error: `Could not save cancellation: ${e}`,
                } : item);
                for (const item of items) {
                    if (!kept.some(i => i.id === item.id)) {
                        kept.push({ ...item, status: 'error', error: `Could not save cancellation: ${e}` });
                    }
                }
                return kept;
            });
            toast.error(`Could not save upload cancellation: ${e}`);
        }
    };

    const cancelAll = () => {
        const items = queueRef.current.filter(i =>
            i.status === 'pending' || i.status === 'uploading' || i.status === 'downloading' ||
            i.status === 'pausing' || i.status === 'paused');
        for (const item of items) {
            if (activeIdsRef.current.has(item.id)) {
                pausedRef.current.delete(item.id);
                cancelledRef.current.add(item.id);
                invoke('cmd_cancel_transfer', { transferId: item.id }).catch(() => {});
            }
        }
        setUploadQueue(q => q
            .filter(i => i.status !== 'pending' || !!i.uploadGroupId)
            .map(i => (i.status === 'uploading' || i.status === 'downloading' || i.status === 'pausing' || i.status === 'paused'
                || (i.status === 'pending' && !!i.uploadGroupId))
                ? { ...i, status: 'cancelled' as const, speedBytesPerSec: 0 }
                : i));
        void finishCancellation(items);
        toast.info('All uploads cancelled');
    };

    const cancelItem = (id: string) => {
        const item = queueRef.current.find(i => i.id === id);
        if (!item || !['pending', 'uploading', 'downloading', 'pausing', 'paused'].includes(item.status)) return;
        if (activeIdsRef.current.has(id)) {
            pausedRef.current.delete(id);
            cancelledRef.current.add(id);
            invoke('cmd_cancel_transfer', { transferId: id }).catch(() => {});
        }
        setUploadQueue(q => item.status === 'pending' && !item.uploadGroupId
            ? q.filter(i => i.id !== id)
            : q.map(i => i.id === id ? { ...i, status: 'cancelled' as const, speedBytesPerSec: 0 } : i));
        void finishCancellation([item]);
    };

    useEffect(() => {
        const onAction = (event: Event) => {
            const action = (event as CustomEvent<string>).detail;
            if (action === 'pause') {
                setUploadQueue(q => q.map(item => {
                    if (item.status === 'uploading' || item.status === 'downloading') {
                        pausedRef.current.add(item.id);
                        invoke('cmd_cancel_transfer', { transferId: item.id }).catch(() => {});
                        return { ...item, status: 'pausing' as const, speedBytesPerSec: 0 };
                    }
                    if (item.status === 'pending') return { ...item, status: 'paused' as const, speedBytesPerSec: 0 };
                    return item;
                }));
            } else if (action === 'resume') {
                setUploadQueue(q => q.map(item => {
                    if (item.status !== 'paused' && item.status !== 'pausing') return item;
                    pausedRef.current.delete(item.id);
                    cancelledRef.current.delete(item.id);
                    return { ...item, status: 'pending' as const, error: undefined, speedBytesPerSec: 0 };
                }));
            }
        };
        window.addEventListener('terarelay-transfer-action', onAction);
        return () => window.removeEventListener('terarelay-transfer-action', onAction);
    }, []);

    const pauseItem = (id: string) => {
        setUploadQueue(q => {
            const item = q.find(i => i.id === id);
            if (item?.status !== 'uploading' && item?.status !== 'downloading') return q;
            pausedRef.current.add(id);
            invoke('cmd_cancel_transfer', { transferId: id }).catch(() => {});
            return q.map(i => i.id === id
                ? { ...i, status: 'pausing' as const, speedBytesPerSec: 0 }
                : i);
        });
    };

    const resumeItem = (id: string) => {
        pausedRef.current.delete(id);
        cancelledRef.current.delete(id);
        setUploadQueue(q => q.map(i =>
            i.id === id && (i.status === 'paused' || i.status === 'pausing')
                ? { ...i, status: 'pending' as const, error: undefined, speedBytesPerSec: 0 }
                : i
        ));
    };

    const pauseGroup = (groupId: string) => {
        const members = queueRef.current.filter(item => item.uploadGroupId === groupId);
        const targets = members.filter(item =>
            item.status === 'pending' || item.status === 'uploading' || item.status === 'downloading'
        );
        if (targets.length === 0) return;

        // A folder may have one active file and many pending files. Stop the
        // active transport, then park every pending sibling so the sequential
        // queue cannot start the next episode while the collection is paused.
        for (const item of targets) {
            if (activeIdsRef.current.has(item.id)) {
                pausedRef.current.add(item.id);
                void invoke('cmd_cancel_transfer', { transferId: item.id }).catch(() => {});
            }
        }
        const targetIds = new Set(targets.map(item => item.id));
        setUploadQueue(q => q.map(item => {
            if (!targetIds.has(item.id)) return item;
            return {
                ...item,
                status: item.status === 'uploading' || item.status === 'downloading'
                    ? 'pausing' as const
                    : 'paused' as const,
                speedBytesPerSec: 0,
            };
        }));
    };

    const resumeGroup = (groupId: string) => {
        const pausedIds = new Set(queueRef.current
            .filter(item => item.uploadGroupId === groupId
                && (item.status === 'paused' || item.status === 'pausing'))
            .map(item => item.id));
        if (pausedIds.size === 0) return;
        for (const id of pausedIds) {
            pausedRef.current.delete(id);
            cancelledRef.current.delete(id);
        }
        setUploadQueue(q => q.map(item => pausedIds.has(item.id)
            ? { ...item, status: 'pending' as const, error: undefined, speedBytesPerSec: 0 }
            : item
        ));
    };

    const cancelGroup = (groupId: string) => {
        const targets = queueRef.current.filter(item =>
            item.uploadGroupId === groupId &&
            ['pending', 'pausing', 'paused', 'uploading', 'downloading'].includes(item.status)
        );
        if (targets.length === 0) return;

        for (const item of targets) {
            pausedRef.current.delete(item.id);
            if (activeIdsRef.current.has(item.id)) {
                cancelledRef.current.add(item.id);
                void invoke('cmd_cancel_transfer', { transferId: item.id }).catch(() => {});
            }
        }
        const targetIds = new Set(targets.map(item => item.id));
        setUploadQueue(q => q.map(item => targetIds.has(item.id)
            ? { ...item, status: 'cancelled' as const, speedBytesPerSec: 0 }
            : item
        ));
        void finishCancellation(targets);
        toast.info(`Cancelled ${targets.length} files in the folder upload`);
    };

    const retryItem = (id: string) => {
        pausedRef.current.delete(id);
        cancelledRef.current.delete(id);
        setUploadQueue(q => q.map(i =>
            i.id === id && (i.status === 'error' || i.status === 'cancelled')
                ? {
                    ...i,
                    status: 'pending' as const,
                    error: undefined,
                    progress: undefined,
                    uploadedBytes: undefined,
                    totalBytes: undefined,
                    speedBytesPerSec: undefined,
                    uploadPhase: undefined,
                }
                : i
        ));
    };

    const dismissItem = (id: string) => {
        const item = queueRef.current.find(i => i.id === id);
        if (!item || !['success', 'error', 'cancelled'].includes(item.status)) return;
        const next = queueRef.current.filter(i => i.id !== id);
        setUploadQueue(next);
        void persist(next)
            .then(async () => {
                await cleanupTempZip(item);
                await cleanupTransferPartials(item);
            })
            .catch(error => {
                setUploadQueue(current => current.some(i => i.id === id) ? current : [...current, item]);
                toast.error(`Could not dismiss upload: ${error}`);
            });
    };

    const dismissGroup = (groupId: string) => {
        const group = queueRef.current.filter(item => item.uploadGroupId === groupId);
        if (group.length === 0 || group.some(item =>
            item.status !== 'success' && item.status !== 'error' && item.status !== 'cancelled'
        )) return;
        const next = queueRef.current.filter(item => item.uploadGroupId !== groupId);
        setUploadQueue(next);
        void persist(next).then(async () => {
            for (const item of group) await cleanupTransferPartials(item);
        }).catch(error => {
            setUploadQueue(current => {
                const missing = group.filter(item => !current.some(candidate => candidate.id === item.id));
                return missing.length ? [...current, ...missing] : current;
            });
            toast.error(`Could not dismiss folder upload: ${error}`);
        });
    };

    const handleUrlUpload = (url: string, folderId: number | null) => {
        if (!url || !url.trim()) return;
        let filename: string;
        try {
            filename = new URL(url).pathname.split('/').pop() || 'remote_file';
        } catch {
            filename = url.split('/').pop() || 'remote_file';
        }
        const item: QueueItem = {
            id: Math.random().toString(36).substr(2, 9),
            path: filename,
            url: url.trim(),
            folderId: folderId,
            status: 'pending' as const,
        };
        setUploadQueue(prev => [...prev, item]);
        toast.info(`Queued remote upload from URL`);
    };

    return {
        uploadQueue,
        driveSyncWarning,
        driveSyncRetryBusy,
        retryDriveMetadataSync: () => requestDriveMetadataPublication(true),
        setUploadQueue,
        handleManualUpload,
        handleFolderUpload,
        handleVersionUpload,
        handleDropUpload,
        handleUrlUpload,
        enqueuePreparedImports,
        cancelAll,
        cancelItem,
        pauseItem,
        resumeItem,
        pauseGroup,
        resumeGroup,
        cancelGroup,
        retryItem,
        dismissItem,
        dismissGroup,
    };
}
