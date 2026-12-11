import { useState, useEffect, useCallback, useRef, useMemo } from 'react';
import { AnimatePresence } from 'framer-motion';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { invoke } from '@tauri-apps/api/core';
import { isHiddenSyncFile, loadChannelFilePages, type ChannelFileRecord } from '../../loadChannelFiles';
import { listen } from '@tauri-apps/api/event';
import { toast } from 'sonner';

import { TelegramFile, ShareInfo, TmdbSearchResult } from '../../types';
import type { ChannelFolderNode } from '../../channelFolderTree';
import { formatBytes, getFileCategory, isMediaFile, isVideoFile, isPdfFile, isArchiveFile, nativeShareOrCopy, copyToClipboard, type FileCategory } from '../../utils';
import { getPremiumFileTitle } from '../../filePresentation';
import { isChannelViewSort, readSortOverride, writeSortOverride, type ChannelViewSort } from '../../channelViewSort';

// Components
import { Sidebar } from './dashboard/Sidebar';
import { TopBar } from './dashboard/TopBar';
import { FileExplorer } from './dashboard/FileExplorer';
import { ChannelFeed } from './dashboard/ChannelFeed';
import { UploadQueue } from './dashboard/UploadQueue';
import { DownloadQueue } from './dashboard/DownloadQueue';
import { MoveToFolderModal } from './dashboard/MoveToFolderModal';
import { PreviewModal } from './dashboard/PreviewModal';
import { MediaPlayer } from './dashboard/MediaPlayer';
import { ExternalVideoPlayerDialog } from './dashboard/ExternalVideoPlayerDialog';
import { ExternalDropBlocker } from './dashboard/ExternalDropBlocker';
import { PdfViewer } from './dashboard/PdfViewer';
import { ArchiveViewerModal } from './dashboard/ArchiveViewerModal';
import { SettingsModal } from './dashboard/SettingsModal';
import { ShareDialog } from './dashboard/ShareDialog';
import { RenameFolderModal } from './dashboard/RenameFolderModal';
import { RenameFileModal } from './dashboard/RenameFileModal';
import { VersionStackModal } from './dashboard/VersionStackModal';
import { RemoteUploadModal } from './dashboard/RemoteUploadModal';
import { RemoteImportQueue } from './dashboard/RemoteImportQueue';
import { JoinChannelModal } from './dashboard/JoinChannelModal';
import { ChannelInfoPanel } from './dashboard/ChannelInfoPanel';
import { ContextMenu } from './dashboard/ContextMenu';
import { MediaDetailsPanel } from './dashboard/MediaDetailsPanel';
import { FolderContentsPanel } from './dashboard/FolderContentsPanel';
import { PosterMatchDialog } from './dashboard/PosterMatchDialog';
import { UniversalSearchDialog } from './dashboard/UniversalSearchDialog';
import { Link, Copy, Check, X, Loader2, Share2 } from 'lucide-react';

// Hooks
import { useTelegramConnection } from '../../hooks/useTelegramConnection';
import { useFileOperations } from '../../hooks/useFileOperations';
import { useFileUpload } from '../../hooks/useFileUpload';
import { useRemoteImport } from '../../hooks/useRemoteImport';
import { useRemoteImportBatch } from '../../hooks/useRemoteImportBatch';
import { useFileDownload } from '../../hooks/useFileDownload';
import { useKeyboardShortcuts } from '../../hooks/useKeyboardShortcuts';
import { useSettings } from '../../context/SettingsContext';
import { useConfirm } from '../../context/ConfirmContext';
import { resolveUniversalSearchChannelId, type UniversalSearchResult } from '../../universalSearch';
import {
    isPosterFetchableVideo,
    mediaClientKey,
    useChannelMediaSettings,
    useMediaMetadata,
} from '../../hooks/useMediaMetadata';

export function Dashboard({ onLogout }: { onLogout: () => void }) {
    const queryClient = useQueryClient();


    const {
        store, folders, groups, activeFolderId, setActiveFolderId, isSyncing, isConnected,
        handleLogout, handleSyncFolders, handleCreateFolder, handleFolderDelete,
        handleFolderRename, handleFolderToggleVisibility, handleExportFolderInvite, handleJoinChannel,
        handleCreateGroup, handleDeleteGroup, handleUpdateGroup, handleAssignFolderToGroup,
        handleReorderFolders, handleUpdateGroupOrder
    } = useTelegramConnection(onLogout);


    const { settings, updateSetting } = useSettings();
    const { confirm } = useConfirm();
    const viewMode = settings.viewMode;
    const setViewMode = (mode: 'grid' | 'list') => updateSetting('viewMode', mode);

    const [previewFile, setPreviewFile] = useState<TelegramFile | null>(null);
    const [selectedIds, setSelectedIds] = useState<number[]>([]);
    const [showMoveModal, setShowMoveModal] = useState(false);
    const [showSettings, setShowSettings] = useState(false);
    const [showUniversalSearch, setShowUniversalSearch] = useState(false);
    const [pendingUniversalAction, setPendingUniversalAction] = useState<{
        file: TelegramFile;
        folderId: number;
        action: 'locate' | 'addVersion';
    } | null>(null);
    const [locateRequest, setLocateRequest] = useState<{ fileId: number; requestId: number } | null>(null);
    const locateRequestSequenceRef = useRef(0);
    const universalActionRetryRef = useRef<string | null>(null);
    const [cardScale, setCardScale] = useState(1.0);
    const internalDragRef = useRef<number[] | null>(null);
    const transferDockRef = useRef<HTMLDivElement | null>(null);
    const [transferPanelHeight, setTransferPanelHeight] = useState(0);

    const setInternalDragIds = (ids: number[] | null) => {
        internalDragRef.current = ids;
    };
    const [showRemoteUpload, setShowRemoteUpload] = useState(false);
    const [remoteImportView, setRemoteImportView] = useState<{ jobId?: string; batchId?: string }>({});
    const [playingFile, setPlayingFile] = useState<TelegramFile | null>(null);
    const [externalVideoFile, setExternalVideoFile] = useState<TelegramFile | null>(null);
    const [pdfFile, setPdfFile] = useState<TelegramFile | null>(null);
    const [archiveViewFile, setArchiveViewFile] = useState<TelegramFile | null>(null);
    const [shareFile, setShareFile] = useState<TelegramFile | null>(null);
    const [bulkShareLinks, setBulkShareLinks] = useState<Array<{ file: TelegramFile; link: string }> | null>(null);
    const [bulkShareLoading, setBulkShareLoading] = useState(false);
    const [bulkShareCopied, setBulkShareCopied] = useState<Set<string>>(new Set());
    const [previewContextFiles, setPreviewContextFiles] = useState<TelegramFile[]>([]);
    const [previewContextIndex, setPreviewContextIndex] = useState(-1);
    const [renameFolder, setRenameFolder] = useState<{ id: number; name: string } | null>(null);
    const [showJoinChannel, setShowJoinChannel] = useState(false);
    const joinChannelReturnFocusRef = useRef<HTMLElement | null>(null);
    const openJoinChannel = () => {
        const active = document.activeElement;
        joinChannelReturnFocusRef.current = active instanceof HTMLElement && active !== document.body ? active : null;
        setShowJoinChannel(true);
    };
    const closeJoinChannel = () => {
        setShowJoinChannel(false);
        const previousFocus = joinChannelReturnFocusRef.current;
        joinChannelReturnFocusRef.current = null;
        if (previousFocus?.isConnected) {
            requestAnimationFrame(() => {
                if (previousFocus.isConnected) previousFocus.focus({ preventScroll: true });
            });
        }
    };
    const [showChannelInfo, setShowChannelInfo] = useState(false);
    const channelInfoReturnFocusRef = useRef<HTMLElement | null>(null);
    const openChannelInfo = () => {
        channelInfoReturnFocusRef.current = document.activeElement instanceof HTMLElement ? document.activeElement : null;
        setShowChannelInfo(true);
    };
    const closeChannelInfo = () => {
        setShowChannelInfo(false);
        const previousFocus = channelInfoReturnFocusRef.current;
        channelInfoReturnFocusRef.current = null;
        if (previousFocus?.isConnected) {
            requestAnimationFrame(() => {
                if (previousFocus.isConnected) previousFocus.focus({ preventScroll: true });
            });
        }
    };
    const [channelFileCategory, setChannelFileCategory] = useState<FileCategory>('all');
    const [moveFileTarget, setMoveFileTarget] = useState<TelegramFile | null>(null);
    const [renameFileTarget, setRenameFileTarget] = useState<TelegramFile | null>(null);
    const [versionTarget, setVersionTarget] = useState<{ file: TelegramFile; mode: 'manage' | 'add' } | null>(null);
    const [detailsFile, setDetailsFile] = useState<TelegramFile | null>(null);
    const [folderPanel, setFolderPanel] = useState<ChannelFolderNode | null>(null);
    const [panelContextMenu, setPanelContextMenu] = useState<{
        x: number;
        y: number;
        file: TelegramFile;
    } | null>(null);
    const [matchTarget, setMatchTarget] = useState<TelegramFile | null>(null);
    const autoMatchAttemptedRef = useRef<Set<string>>(new Set());
    const autoMatchChannelRef = useRef<number | null>(null);
    const autoMatchInFlightRef = useRef(false);

    const activeChannel = activeFolderId === null
        ? null
        : folders.find(f => f.id === activeFolderId) || null;
    const currentFolderName = activeChannel?.name || "Personal Vault";
    const activeChannelReadOnly = activeChannel?.role === 'member';

    const {
        data: allFiles = [],
        isLoading,
        isFetching,
        error,
        refetch: refetchChannelFiles,
    } = useQuery({
        queryKey: ['files', activeFolderId],
        staleTime: 30_000,
        queryFn: () => loadChannelFilePages(activeFolderId, (file) => ({
            ...file,
            sizeStr: formatBytes(file.size),
            type: (file.icon_type as TelegramFile['type']) || 'file',
        }), (files, done) => {
            if (!done) queryClient.setQueryData(['files', activeFolderId], files);
        }),
        enabled: !!store,
    });

    const { data: driveChannelPaths, isLoading: isDrivePathsLoading, isError: isDrivePathsError } = useQuery<{
        directories: string[];
        directory_ids: Record<string, string>;
        directory_created_at: Record<string, number>;
        file_paths: Record<string, string>;
    }>({
        queryKey: ['drive-channel-file-paths', activeFolderId],
        queryFn: () => invoke<{
            directories: string[];
            directory_ids: Record<string, string>;
            directory_created_at: Record<string, number>;
            file_paths: Record<string, string>;
        }>(
            'cmd_drive_get_channel_file_paths',
            { folderId: activeFolderId },
        ),
        enabled: !!store && activeFolderId !== null,
        staleTime: 15_000,
    });
    const channelFiles = useMemo(() => {
        if (activeFolderId === null) return allFiles;
        const paths = driveChannelPaths?.file_paths ?? {};
        return allFiles.map(file => ({
            ...file,
            drive_relative_path: file.logical_file_id ? paths[file.logical_file_id] : undefined,
        }));
    }, [activeFolderId, allFiles, driveChannelPaths]);

    // Apply the background Telegram reconciliation directly to React Query so
    // stale-while-refresh listings update without another blocking IPC call.
    useEffect(() => {
        let unlisten: (() => void) | undefined;
        let disposed = false;
        void listen<{
            folder_id: number | null;
            files: ChannelFileRecord[];
            file_count?: number;
            paged?: boolean;
        }>('files-updated', ({ payload }) => {
            queryClient.invalidateQueries({ queryKey: ['drive-channel-file-paths', payload.folder_id] });
            const apply = (files: ChannelFileRecord[]) => queryClient.setQueryData(
                ['files', payload.folder_id],
                files.map(file => ({
                    ...file,
                    sizeStr: formatBytes(file.size),
                    type: (file.icon_type as TelegramFile['type']) || 'file',
                })),
            );
            if (payload.paged) {
                void loadChannelFilePages(payload.folder_id, (file) => file, (files, done) => {
                    if (done) apply(files);
                });
                return;
            }
            apply(payload.files.filter(file => !isHiddenSyncFile(file.name)));
        }).then(stop => {
            if (disposed) stop();
            else unlisten = stop;
        }).catch(error => console.warn('Could not subscribe to channel file refresh:', error));
        return () => {
            disposed = true;
            unlisten?.();
        };
    }, [queryClient]);

    useEffect(() => {
        let unlisten: (() => void) | undefined;
        let disposed = false;
        void listen('drive-metadata-updated', () => {
            void queryClient.invalidateQueries({ queryKey: ['drive-channel-file-paths'] });
        }).then(stop => {
            if (disposed) stop();
            else unlisten = stop;
        }).catch(error => console.warn('Could not subscribe to Drive metadata refresh:', error));
        return () => {
            disposed = true;
            unlisten?.();
        };
    }, [queryClient]);

    // A channel file scan lazily indexes Telegram manifests. Refresh the folder
    // index once the listing is ready so remote placements can be resolved.
    const refreshedDrivePathsFolderRef = useRef<number | null>(null);
    useEffect(() => {
        if (activeFolderId === null || isLoading || isFetching || error) return;
        if (refreshedDrivePathsFolderRef.current === activeFolderId) return;
        refreshedDrivePathsFolderRef.current = activeFolderId;
        void queryClient.invalidateQueries({
            queryKey: ['drive-channel-file-paths', activeFolderId],
        });
    }, [activeFolderId, isLoading, isFetching, error, queryClient]);

    // Keep file-array identity stable during transfer progress and unrelated UI updates.
    // The file explorer sorts/virtualizes this array; recreating it on every
    // dashboard render causes avoidable O(n log n) work and thumbnail updates.
    const displayedFiles = useMemo<TelegramFile[]>(() => {
        if (activeFolderId === null || channelFileCategory === 'all') return channelFiles;
        return channelFiles.filter((file: TelegramFile) =>
            getFileCategory(file.name) === channelFileCategory
        );
    }, [activeFolderId, channelFiles, channelFileCategory]);

    const activeCategoryLabel: Record<FileCategory, string | undefined> = {
        all: undefined,
        video: 'Videos',
        image: 'Images',
        document: 'Documents',
        audio: 'Audio',
        other: 'Other',
    };

    const postersEnabled = settings.postersEnabled && activeFolderId !== null;
    const channelViewMode: 'list' | 'posters' = settings.posterGridView ? 'posters' : 'list';
    const setChannelViewMode = useCallback((mode: 'list' | 'posters') => {
        updateSetting('posterGridView', mode === 'posters');
    }, [updateSetting]);
    const { settings: channelMediaSettings, updateSettings: updateChannelMediaSettings, reload: reloadChannelMediaSettings } =
        useChannelMediaSettings(activeFolderId, activeFolderId !== null);
    const sharedSort: ChannelViewSort = isChannelViewSort(channelMediaSettings?.viewSort)
        ? channelMediaSettings.viewSort
        : 'oldest';
    const [sortOverride, setSortOverride] = useState<{
        folderId: number;
        sort: ChannelViewSort | null;
    } | null>(null);
    useEffect(() => {
        setSortOverride(activeFolderId === null
            ? null
            : { folderId: activeFolderId, sort: readSortOverride(activeFolderId) });
    }, [activeFolderId]);
    const activeSortOverride = sortOverride?.folderId === activeFolderId
        ? sortOverride.sort
        : null;
    const channelViewSort = (!activeChannelReadOnly ? sharedSort : (activeSortOverride ?? sharedSort));
    const handleChannelViewSort = useCallback(async (sort: ChannelViewSort) => {
        if (activeFolderId === null) return;
        if (!activeChannelReadOnly) {
            await invoke('cmd_set_channel_view_sort', { folderId: activeFolderId, sort });
            writeSortOverride(activeFolderId, null);
            setSortOverride({ folderId: activeFolderId, sort: null });
            await reloadChannelMediaSettings();
            return;
        }
        const next = sort === sharedSort ? null : sort;
        writeSortOverride(activeFolderId, next);
        setSortOverride({ folderId: activeFolderId, sort: next });
    }, [activeChannelReadOnly, activeFolderId, reloadChannelMediaSettings, sharedSort]);
    const posterMedia = useMediaMetadata({
        files: postersEnabled ? displayedFiles : [],
        folderId: activeFolderId,
        enabled: postersEnabled,
    });

    const {
        uploadQueue,
        driveSyncWarning,
        driveSyncRetryBusy,
        retryDriveMetadataSync,
        handleManualUpload,
        handleFolderUpload,
        handleVersionUpload,
        handleDropUpload,
        enqueuePreparedImports,
        cancelAll: cancelUploads,
        cancelItem: cancelUploadItem,
        pauseItem: pauseUploadItem,
        resumeItem: resumeUploadItem,
        pauseGroup: pauseUploadGroup,
        resumeGroup: resumeUploadGroup,
        cancelGroup: cancelUploadGroup,
        retryItem: retryUploadItem,
        dismissItem: dismissUploadItem,
        dismissGroup: dismissUploadGroup,
    } = useFileUpload(activeFolderId, store, allFiles);
    const remoteImport = useRemoteImport(activeFolderId, store, enqueuePreparedImports, cancelUploadItem);
    const {
        jobs: remoteImportJobs,
        analyzeSource: analyzeRemoteImport,
        startImport: startRemoteImport,
    } = remoteImport;
    const remoteImportBatch = useRemoteImportBatch(
        activeFolderId,
        store,
        remoteImport,
        cancelUploadItem,
        retryUploadItem,
    );
    const {
        downloadQueue,
        queueDownload,
        queueBulkDownload,
        cancelAll: cancelDownloads,
        cancelItem: cancelDownloadItem,
        pauseItem: pauseDownloadItem,
        resumeItem: resumeDownloadItem,
        retryItem: retryDownloadItem,
        dismissItem: dismissDownloadItem,
    } = useFileDownload(store);

    const hasTransferPanel = uploadQueue.length > 0 || downloadQueue.length > 0
        || remoteImportJobs.length > 0 || driveSyncWarning !== null;
    // The transfer dock overlays the channel feed on small windows. Reserve
    // its real height instead of a fixed guess so the newest file rows and
    // their actions stay reachable.
    useEffect(() => {
        const node = transferDockRef.current;
        if (!node || typeof ResizeObserver === 'undefined') return;
        const update = () => {
            if (node.isConnected) setTransferPanelHeight(Math.ceil(node.getBoundingClientRect().height));
        };
        update();
        const observer = new ResizeObserver(update);
        observer.observe(node);
        return () => observer.disconnect();
    }, [hasTransferPanel]);

    const {
        handleDelete, handleDeleteFolder, handleBulkDelete, handleBulkDownload,
        handleBulkMove, handleDownloadFolder

    } = useFileOperations(activeFolderId, selectedIds, setSelectedIds, displayedFiles, queueBulkDownload);

    // Bulk share: generate links for all selected non-folder files
    const handleBulkShare = useCallback(async () => {
        if (activeChannelReadOnly) {
            toast.error('Members can download files but cannot create share links.');
            return;
        }
        const shareFiles = displayedFiles.filter(f => selectedIds.includes(f.id) && f.type !== 'folder' && !f.is_split);
        if (shareFiles.length === 0) {
            toast.info('No shareable files selected (folders cannot be shared)');
            return;
        }
        setBulkShareLinks([]);
        setBulkShareLoading(true);
        setBulkShareCopied(new Set());
        try {
            const results = await Promise.all(
                shareFiles.map(async (file) => {
                    try {
                        const info = await invoke<ShareInfo>('cmd_create_share', {
                            folderId: activeFolderId,
                            messageId: file.id,
                            fileName: file.name,
                            fileSize: file.size,
                            password: null,
                            expiryHours: 24,
                        });
                        return { file, link: info.link };
                    } catch (e) {
                        toast.error(`Failed to share ${file.name}: ${e}`);
                        return null;
                    }
                })
            );
            const valid = results.filter((r): r is { file: TelegramFile; link: string } => r !== null);
            if (valid.length > 0) {
                setBulkShareLinks(valid);
                setSelectedIds([]);
            } else {
                setBulkShareLinks(null);
                toast.error('Failed to generate any share links');
            }
        } finally {
            setBulkShareLoading(false);
        }
    }, [activeChannelReadOnly, activeFolderId, displayedFiles, selectedIds]);

    const handleCopyBulkLink = useCallback(async (link: string) => {
        await copyToClipboard(link);
        setBulkShareCopied(prev => new Set(prev).add(link));
        setTimeout(() => setBulkShareCopied(prev => {
            const next = new Set(prev);
            next.delete(link);
            return next;
        }), 2000);
    }, []);


    const handleSelectAll = useCallback(() => {
        setSelectedIds(displayedFiles.map(f => f.id));
    }, [displayedFiles]);

    useEffect(() => {
        if (autoMatchChannelRef.current !== activeFolderId) {
            autoMatchChannelRef.current = activeFolderId;
            autoMatchAttemptedRef.current.clear();
        }
    }, [activeFolderId]);

    useEffect(() => {
        if (!postersEnabled || activeFolderId === null || activeChannelReadOnly) return;
        if (!posterMedia.syncReady || posterMedia.syncError) return;
        if (isLoading || posterMedia.loading || autoMatchInFlightRef.current) return;
        if (channelMediaSettings?.mode === 'personal' || !channelMediaSettings?.autoMatch) return;

        const candidates = displayedFiles
            .filter((file) => isPosterFetchableVideo(file))
            .filter((file) => {
                const key = mediaClientKey(file, activeFolderId);
                return !posterMedia.metadataByKey[key] && !autoMatchAttemptedRef.current.has(key);
            })
            .slice(0, 25);
        if (candidates.length === 0) return;

        for (const file of candidates) {
            autoMatchAttemptedRef.current.add(mediaClientKey(file, activeFolderId));
        }
        autoMatchInFlightRef.current = true;
        void posterMedia.fetchPosters(candidates, false, true)
            .then((result) => {
                if (result.matched > 0) {
                    toast.success(`Added local posters for ${result.matched} new file${result.matched === 1 ? '' : 's'}.`);
                }
                if (result.failed > 0 && result.errors.length > 0) {
                    toast.warning(result.errors[0]);
                }
            })
            .finally(() => { autoMatchInFlightRef.current = false; });
    }, [
        activeChannelReadOnly,
        activeFolderId,
        channelMediaSettings?.autoMatch,
        channelMediaSettings?.mode,
        displayedFiles,
        isLoading,
        posterMedia.fetchPosters,
        posterMedia.loading,
        posterMedia.metadataByKey,
        posterMedia.syncError,
        posterMedia.syncReady,
        postersEnabled,
    ]);

    const handlePosterSyncSetup = useCallback(async () => {
        if (activeFolderId === null) return;
        await posterMedia.setupSync();
    }, [activeFolderId, posterMedia.setupSync]);

    const handlePosterSyncPublish = useCallback(async () => {
        if (activeFolderId === null) return;
        await posterMedia.publishSync();
    }, [activeFolderId, posterMedia.publishSync]);

    const handlePosterSyncRetry = useCallback(() => {
        void posterMedia.retrySync(true);
    }, [posterMedia.retrySync]);

    const handleFetchPosters = useCallback(async () => {
        if (activeFolderId === null) return;
        if (channelMediaSettings?.mode === 'personal') {
            toast.error('Switch this channel out of Personal mode before fetching posters.');
            return;
        }
        const result = await posterMedia.fetchPosters(displayedFiles, true);
        if (result.failed > 0 || result.errors.length > 0) {
            toast.warning(result.errors[0] || `${result.failed} file(s) could not be matched.`);
        } else {
            toast.success(`Local posters ready. ${result.matched} matched, ${result.skipped} already matched or skipped.`);
        }
    }, [activeFolderId, channelMediaSettings?.mode, displayedFiles, posterMedia.fetchPosters]);

    const handleMatchSubmit = useCallback(async (result: TmdbSearchResult) => {
        if (!matchTarget || activeFolderId === null) return;
        await posterMedia.setMatch(matchTarget, result);
        setMatchTarget(null);
    }, [activeFolderId, matchTarget, posterMedia.setMatch]);

    const handleCustomPosterSubmit = useCallback(async (path: string) => {
        if (!matchTarget || activeFolderId === null) return;
        await posterMedia.setCustomPoster(matchTarget, path);
        setMatchTarget(null);
    }, [activeFolderId, matchTarget, posterMedia.setCustomPoster]);

    const handleClearPosterMatch = useCallback((file: TelegramFile) => {
        void posterMedia.clearMatch(file).then((removed) => {
            if (removed) toast.success('Local match and poster removed.');
        }).catch((cause: unknown) => {
            toast.error(`Could not remove the match: ${String(cause)}`);
        });
    }, [posterMedia.clearMatch]);

    const handleKeyboardDelete = useCallback(() => {
        if (activeChannelReadOnly) return;
        if (selectedIds.length > 0) {
            handleBulkDelete();
        }
    }, [activeChannelReadOnly, selectedIds, handleBulkDelete]);

    const handleEscape = useCallback(() => {
        lastClickedIndexRef.current = -1;
        setSelectedIds([]);
        setShowUniversalSearch(false);
        setPreviewFile(null);
        setPlayingFile(null);
        setExternalVideoFile(null);
        setPdfFile(null);
        setArchiveViewFile(null);
        setVersionTarget(null);
        setDetailsFile(null);
        setFolderPanel(null);
        setPanelContextMenu(null);
    }, []);

    const handleOpenSearch = useCallback(() => {
        setShowUniversalSearch(true);
    }, []);

    const handleEnter = useCallback(() => {
        if (selectedIds.length === 1) {
            const selected = displayedFiles.find(f => f.id === selectedIds[0]);
            if (selected) {
                if (selected.type === 'folder') {
                    setActiveFolderId(selected.id);
                } else {
                    handlePreview(selected, displayedFiles);
                }
            }
        }
    }, [selectedIds, displayedFiles, setActiveFolderId]);


    useEffect(() => {
        lastClickedIndexRef.current = -1;
        setSelectedIds([]);
        setShowMoveModal(false);
        setShowUniversalSearch(false);
        setPreviewFile(null);
        setPlayingFile(null);
        setExternalVideoFile(null);
        setPdfFile(null);
        setPreviewContextFiles([]);
        setPreviewContextIndex(-1);
        setArchiveViewFile(null);
        setShowChannelInfo(false);
        setDetailsFile(null);
        setFolderPanel(null);
        setPanelContextMenu(null);
        setMatchTarget(null);
        setChannelFileCategory('all');
    }, [activeFolderId]);



    const lastClickedIndexRef = useRef<number>(-1);

    const clearSelection = useCallback(() => {
        lastClickedIndexRef.current = -1;
        setSelectedIds([]);
        setDetailsFile(null);
        setFolderPanel(null);
    }, []);

    const handleFileClick = (e: React.MouseEvent, id: number) => {
        e.stopPropagation();
        const currentIndex = displayedFiles.findIndex(f => f.id === id);
        const file = currentIndex >= 0 ? displayedFiles[currentIndex] : null;

        if (file && isVideoFile(file.name) && !e.shiftKey && !e.metaKey && !e.ctrlKey) return;

        if (e.shiftKey && lastClickedIndexRef.current >= 0) {
            const start = Math.min(lastClickedIndexRef.current, currentIndex);
            const end = Math.max(lastClickedIndexRef.current, currentIndex);
            const rangeIds = displayedFiles.slice(start, end + 1).map(f => f.id);
            setSelectedIds(rangeIds);
            setDetailsFile(null);
            setFolderPanel(null);
        } else if (e.metaKey || e.ctrlKey) {
            lastClickedIndexRef.current = currentIndex;
            setSelectedIds(ids => ids.includes(id) ? ids.filter(i => i !== id) : [...ids, id]);
            setDetailsFile(null);
            setFolderPanel(null);
        } else {
            lastClickedIndexRef.current = currentIndex;
            setSelectedIds([id]);
            setDetailsFile(
                file && file.type !== 'folder' && !file.stack_id && !isVideoFile(file.name)
                    ? file
                    : null,
            );
            setFolderPanel(null);
        }
    }

    const handleShowDetails = useCallback((file: TelegramFile) => {
        if (file.type === 'folder') return;
        if (file.stack_id) {
            toast.info('Choose a version inside this stack to inspect its media details.');
            return;
        }
        setDetailsFile(file);
        setFolderPanel(null);
    }, []);

    const handleFolderOpen = useCallback((folder: ChannelFolderNode) => {
        setFolderPanel(folder);
        setDetailsFile(null);
    }, []);

    const handleToggleSelection = useCallback((id: number) => {
        setSelectedIds(ids => ids.includes(id) ? ids.filter(i => i !== id) : [...ids, id]);
    }, []);

    const handleFileMove = useCallback((file: TelegramFile) => {
        setMoveFileTarget(file);
        setShowMoveModal(true);
    }, []);

    const handleVersions = useCallback((file: TelegramFile, mode: 'manage' | 'add' = 'manage') => {
        if (activeFolderId === null || !file.logical_file_id) {
            toast.info('File Versions are available for manifest-backed files inside TeraRelay channels.');
            return;
        }
        setVersionTarget({ file, mode });
    }, [activeFolderId]);

    const handleVisibleDelete = useCallback((id: number) => {
        const file = displayedFiles.find(candidate => candidate.id === id);
        if (file?.stack_id) {
            handleVersions(file, 'manage');
            toast.info('Choose “Remove stack only”, “Delete version”, or “Delete all versions” from Manage versions.');
            return;
        }
        void handleDelete(id);
    }, [displayedFiles, handleDelete, handleVersions]);

    const handleRename = useCallback((file: TelegramFile) => {
        if (file.stack_id) {
            handleVersions(file, 'manage');
            return;
        }
        setRenameFileTarget(file);
    }, [handleVersions]);

    const handleRenameSubmit = useCallback(async (newName: string) => {
        if (!renameFileTarget) return;
        try {
            await invoke('cmd_rename_file', {
                messageId: renameFileTarget.id,
                folderId: activeFolderId,
                newName,
            });
            queryClient.invalidateQueries({ queryKey: ['files', activeFolderId] });
            toast.success(`Renamed to "${newName}"`);
        } catch (e) {
            toast.error(`Failed to rename: ${e}`);
            throw e;
        }
    }, [renameFileTarget, activeFolderId, queryClient]);

    const handleKeyboardDownload = useCallback(() => {
        if (selectedIds.length > 0) {
            handleBulkDownload();
        }
    }, [selectedIds, handleBulkDownload]);

    const handleKeyboardShare = useCallback(() => {
        if (activeChannelReadOnly) return;
        if (selectedIds.length > 0) {
            handleBulkShare();
        }
    }, [activeChannelReadOnly, selectedIds, handleBulkShare]);

    const handleKeyboardRename = useCallback(() => {
        if (activeChannelReadOnly) return;
        if (selectedIds.length === 1) {
            const selected = displayedFiles.find(f => f.id === selectedIds[0]);
            if (selected && selected.type !== 'folder') {
                handleRename(selected);
            }
        }
    }, [activeChannelReadOnly, selectedIds, displayedFiles, handleRename]);

    useKeyboardShortcuts({
        onSelectAll: handleSelectAll,
        onDelete: handleKeyboardDelete,
        onEscape: handleEscape,
        onSearch: handleOpenSearch,
        onEnter: handleEnter,
        onDownload: handleKeyboardDownload,
        onShare: handleKeyboardShare,
        onRename: handleKeyboardRename,
        enabled: !previewFile && !playingFile && !externalVideoFile && !pdfFile && !archiveViewFile && !showMoveModal && !versionTarget && !showUniversalSearch
    });

    const handlePreview = (file: TelegramFile, orderedFiles?: TelegramFile[]) => {
        if (file.is_split && !isVideoFile(file.name)) {
            // Other split previews still require reconstruction before opening.
            toast.info('This file is stored in multiple parts. Download it to open it.');
            return;
        }
        const contextFiles = (orderedFiles || displayedFiles).filter((f) => f.type !== 'folder');
        const contextIndex = contextFiles.findIndex((f) => f.id === file.id);

        setPreviewContextFiles(contextFiles);
        setPreviewContextIndex(contextIndex);

        const isVideo = isVideoFile(file.name);
        const isMedia = isMediaFile(file.name);
        const isPdf = isPdfFile(file.name);
        const isArchive = isArchiveFile(file.name);

        if (isVideo) {
            setDetailsFile(null);
            setExternalVideoFile(file);
            setPreviewFile(null);
            setPlayingFile(null);
            setPdfFile(null);
            setArchiveViewFile(null);
        } else if (isArchive) {
            setExternalVideoFile(null);
            setArchiveViewFile(file);
            setPreviewFile(null);
            setPlayingFile(null);
            setPdfFile(null);
        } else if (isMedia) {
            setExternalVideoFile(null);
            setPlayingFile(file);
            setPreviewFile(null);
            setPdfFile(null);
            setArchiveViewFile(null);
        } else if (isPdf) {
            setExternalVideoFile(null);
            setPdfFile(file);
            setPreviewFile(null);
            setPlayingFile(null);
            setArchiveViewFile(null);
        } else {
            setExternalVideoFile(null);
            setPreviewFile(file);
            setPlayingFile(null);
            setPdfFile(null);
            setArchiveViewFile(null);
        }
    };

    const handleUniversalSearchSelect = (result: UniversalSearchResult) => {
        setShowUniversalSearch(false);
        setSelectedIds([]);
        if (result.kind === 'folder') {
            // Folder result: open the folder's channel context when available.
            if (result.channelId !== null && result.channelId !== undefined) {
                const folderId = typeof result.channelId === 'number' ? result.channelId : Number(result.channelId);
                if (Number.isSafeInteger(folderId) && folderId > 0) setActiveFolderId(folderId);
            }
            return;
        }
        if (!result.file) return;
        setActiveFolderId(result.file.folder_id ?? null);
        handlePreview(result.file, [result.file]);
    };

    const handleUniversalSearchAction = (
        result: UniversalSearchResult,
        action: 'locate' | 'addVersion',
    ) => {
        const resultChannelId = resolveUniversalSearchChannelId(result.channelId);
        if (result.kind === 'folder' || !result.file) {
            // Folder results don't have a file target to locate/add as version.
            if (resultChannelId !== null) {
                setShowUniversalSearch(false);
                setActiveFolderId(resultChannelId);
            }
            return;
        }
        // Locate must use the channel/view that produced the search result.
        // On Windows shared channels this is the negative view ID, not the
        // positive Telegram storage peer ID stored on the file metadata.
        const folderId = action === 'locate'
            ? resultChannelId
            : result.file.folder_id ?? resultChannelId;
        if (typeof folderId !== 'number' || !Number.isSafeInteger(folderId) || folderId === 0) return;

        if (action === 'addVersion' && folders.find(folder => folder.id === folderId)?.role === 'member') {
            toast.info('Version stacks can only be changed by the channel owner.');
            return;
        }

        setShowUniversalSearch(false);
        setSelectedIds([]);
        setChannelFileCategory('all');
        setChannelViewMode('list');
        universalActionRetryRef.current = null;
        setPendingUniversalAction({ file: result.file, folderId, action });
        setActiveFolderId(folderId);
    };

    useEffect(() => {
        if (!pendingUniversalAction
            || activeFolderId !== pendingUniversalAction.folderId
            || isLoading
            || isFetching
            || error) return;

        const target = pendingUniversalAction.file;
        const currentFile = (target.logical_file_id
            ? allFiles.find(file => file.logical_file_id === target.logical_file_id)
            : undefined) ?? allFiles.find(file => file.id === target.id);

        if (!currentFile) {
            const retryKey = `${pendingUniversalAction.folderId}:${target.logical_file_id || target.id}`;
            if (universalActionRetryRef.current !== retryKey) {
                universalActionRetryRef.current = retryKey;
                void refetchChannelFiles();
                return;
            }
            toast.error('That search result is no longer present in the channel. Refresh the channel and search again.');
            universalActionRetryRef.current = null;
            setPendingUniversalAction(null);
            return;
        }

        universalActionRetryRef.current = null;
        setPendingUniversalAction(null);
        if (pendingUniversalAction.action === 'locate') {
            setLocateRequest({
                fileId: currentFile.id,
                requestId: ++locateRequestSequenceRef.current,
            });
        } else {
            handleVersions(currentFile, 'add');
        }
    }, [
        pendingUniversalAction,
        activeFolderId,
        isLoading,
        isFetching,
        error,
        allFiles,
        refetchChannelFiles,
        handleVersions,
    ]);

    const navigatePreview = useCallback((step: 1 | -1) => {
        if (previewContextFiles.length === 0) return;

        const currentFileId = previewFile?.id ?? playingFile?.id ?? pdfFile?.id ?? archiveViewFile?.id;
        if (!currentFileId) return;

        const currentIndex = previewContextFiles.findIndex((f) => f.id === currentFileId);
        if (currentIndex === -1) return;

        const nextIndex = (currentIndex + step + previewContextFiles.length) % previewContextFiles.length;
        const nextFile = previewContextFiles[nextIndex];
        if (!nextFile) return;

        setPreviewContextIndex(nextIndex);

        const isVideo = isVideoFile(nextFile.name);
        const isMedia = isMediaFile(nextFile.name);
        const isPdf = isPdfFile(nextFile.name);
        const isArchive = isArchiveFile(nextFile.name);

        if (isVideo) {
            setExternalVideoFile(nextFile);
            setPreviewFile(null);
            setPlayingFile(null);
            setPdfFile(null);
            setArchiveViewFile(null);
        } else if (isArchive) {
            setExternalVideoFile(null);
            setArchiveViewFile(nextFile);
            setPreviewFile(null);
            setPlayingFile(null);
            setPdfFile(null);
        } else if (isMedia) {
            setExternalVideoFile(null);
            setPlayingFile(nextFile);
            setPreviewFile(null);
            setPdfFile(null);
            setArchiveViewFile(null);
        } else if (isPdf) {
            setExternalVideoFile(null);
            setPdfFile(nextFile);
            setPreviewFile(null);
            setPlayingFile(null);
            setArchiveViewFile(null);
        } else {
            setExternalVideoFile(null);
            setPreviewFile(nextFile);
            setPlayingFile(null);
            setPdfFile(null);
            setArchiveViewFile(null);
        }
    }, [previewContextFiles, previewFile, playingFile, pdfFile, archiveViewFile]);

    const handleNextPreview = useCallback(() => {
        navigatePreview(1);
    }, [navigatePreview]);

    const handlePrevPreview = useCallback(() => {
        navigatePreview(-1);
    }, [navigatePreview]);

    const previewNeighborFiles = useCallback(() => {
        if (previewContextFiles.length === 0) {
            return { nextFile: null as TelegramFile | null, prevFile: null as TelegramFile | null };
        }

        const currentFileId = previewFile?.id ?? playingFile?.id ?? pdfFile?.id ?? archiveViewFile?.id;
        if (!currentFileId) {
            return { nextFile: null as TelegramFile | null, prevFile: null as TelegramFile | null };
        }

        const currentIdx = previewContextFiles.findIndex((f) => f.id === currentFileId);
        if (currentIdx === -1) {
            return { nextFile: null as TelegramFile | null, prevFile: null as TelegramFile | null };
        }

        const nextIdx = (currentIdx + 1) % previewContextFiles.length;
        const prevIdx = (currentIdx - 1 + previewContextFiles.length) % previewContextFiles.length;

        return {
            nextFile: previewContextFiles[nextIdx] || null,
            prevFile: previewContextFiles[prevIdx] || null,
        };
    }, [previewContextFiles, previewFile, playingFile, pdfFile, archiveViewFile]);

    const handleDropOnFolder = async (e: React.DragEvent, targetFolderId: number | null) => {
        e.preventDefault();
        e.stopPropagation();

        // Read multi-ID drag data (new format) or fall back to single-ID (legacy)
        let idsToMove: number[] | null = null;
        const rawIds = e.dataTransfer.getData("application/x-telegram-file-ids");
        if (rawIds) {
            try { idsToMove = JSON.parse(rawIds); } catch { /* ignore parse errors */ }
        }
        if (!idsToMove || idsToMove.length === 0) {
            const singleId = e.dataTransfer.getData("application/x-telegram-file-id");
            if (singleId) idsToMove = [parseInt(singleId)];
        }
        if (!idsToMove || idsToMove.length === 0) {
            idsToMove = internalDragRef.current;
        }
        if (!idsToMove || idsToMove.length === 0) return;

        if (activeFolderId === targetFolderId) {
            toast.info('File is already in this folder');
            return;
        }

        if (idsToMove.length >= 10) {
            const confirmed = await confirm({
                title: 'Bulk Move Confirmation',
                message: `You are about to move ${idsToMove.length} files. Are you sure?`,
                confirmText: `Move ${idsToMove.length} Files`,
                variant: 'info',
            });
            if (!confirmed) return;
        }

        try {
            await invoke('cmd_move_files', {
                messageIds: idsToMove,
                sourceFolderId: activeFolderId,
                targetFolderId: targetFolderId
            });
            // Clean up stale thumbnail and preview cache entries for the old message IDs
            await Promise.all(idsToMove.flatMap(id => [
                invoke('cmd_delete_image_thumbnail', { messageId: id, folderId: activeFolderId }).catch(() => {}),
                invoke('cmd_delete_preview_for_message', { messageId: id, folderId: activeFolderId }).catch(() => {}),
            ]));

            queryClient.invalidateQueries({ queryKey: ['files', activeFolderId] });
            setSelectedIds([]);
            toast.success(`Moved ${idsToMove.length} file(s).`);
            setInternalDragIds(null);
        } catch {
            toast.error(`Failed to move file(s).`);
        }
    }

    const handleRootDragOver = (e: React.DragEvent) => {
        // Accept our internal file drags (custom MIME type) so drops work anywhere
        const isInternalDrag = internalDragRef.current !== null ||
            e.dataTransfer.types.includes("application/x-telegram-file-id") ||
            e.dataTransfer.types.includes("application/x-telegram-file-ids");
        if (isInternalDrag) {
            e.preventDefault();
            e.stopPropagation();
            e.dataTransfer.dropEffect = 'move';
        }
    };

    const handleRootDragEnter = (e: React.DragEvent) => {
        const isInternalDrag = internalDragRef.current !== null ||
            e.dataTransfer.types.includes("application/x-telegram-file-id") ||
            e.dataTransfer.types.includes("application/x-telegram-file-ids");
        if (isInternalDrag) {
            e.preventDefault();
            e.stopPropagation();
            e.dataTransfer.dropEffect = 'move';
        }
    };

    const previewNeighbors = previewNeighborFiles();

    return (
        <div
            className="terarelay-shell flex h-screen w-full overflow-hidden bg-telegram-bg relative"
            onDragOver={handleRootDragOver}
            onDragEnter={handleRootDragEnter}
        >

            <ExternalDropBlocker
                onFilesDropped={handleDropUpload}
                onUploadClick={handleManualUpload}
                disabled={activeChannelReadOnly}
            />
            <AnimatePresence>
                {showMoveModal && (
                    <MoveToFolderModal
                        folders={folders}
                        fileName={moveFileTarget ? (moveFileTarget.stack_id ? getPremiumFileTitle(moveFileTarget) : moveFileTarget.name) : undefined}
                        allowPersonalVault={!moveFileTarget?.stack_id}
                        writableOnly={!!moveFileTarget?.stack_id}
                        onClose={() => { setShowMoveModal(false); setMoveFileTarget(null); }}
                        onSelect={async (targetFolderId: number | null) => {
                            if (moveFileTarget) {
                                try {
                                    if (moveFileTarget.stack_id) {
                                        if (activeFolderId === null || targetFolderId === null) {
                                            toast.error('Version stacks can currently move only between TeraRelay channels.');
                                            return;
                                        }
                                        await invoke('cmd_move_file_stack', {
                                            stackId: moveFileTarget.stack_id,
                                            sourceFolderId: activeFolderId,
                                            targetFolderId,
                                        });
                                        await Promise.all([
                                            queryClient.invalidateQueries({ queryKey: ['files', activeFolderId] }),
                                            queryClient.invalidateQueries({ queryKey: ['files', targetFolderId] }),
                                        ]);
                                        toast.success(`Moved stack "${getPremiumFileTitle(moveFileTarget)}"`);
                                    } else {
                                        await invoke('cmd_move_files', {
                                            messageIds: [moveFileTarget.id],
                                            sourceFolderId: activeFolderId,
                                            targetFolderId,
                                        });
                                        await Promise.all([
                                            invoke('cmd_delete_image_thumbnail', { messageId: moveFileTarget.id, folderId: activeFolderId }).catch(() => {}),
                                            invoke('cmd_delete_preview_for_message', { messageId: moveFileTarget.id, folderId: activeFolderId }).catch(() => {}),
                                        ]);
                                        queryClient.invalidateQueries({ queryKey: ['files', activeFolderId] });
                                        toast.success(`Moved "${moveFileTarget.name}"`);
                                    }
                                    setMoveFileTarget(null);
                                    setShowMoveModal(false);
                                } catch (error) {
                                    toast.error(`Failed to move: ${error}`);
                                }
                            } else {
                                await handleBulkMove(targetFolderId, () => setShowMoveModal(false));
                            }
                        }}
                        activeFolderId={activeFolderId}
                        key="move-modal"
                    />
                )}
                {externalVideoFile && (
                    <ExternalVideoPlayerDialog
                        file={externalVideoFile}
                        folderId={externalVideoFile.folder_id ?? activeFolderId}
                        onClose={() => setExternalVideoFile(null)}
                        key={`external-video-${externalVideoFile.id}`}
                    />
                )}
                {playingFile && (
                    <MediaPlayer
                        file={playingFile}
                        onClose={() => setPlayingFile(null)}
                        onNext={handleNextPreview}
                        onPrev={handlePrevPreview}
                        currentIndex={previewContextIndex}
                        totalItems={previewContextFiles.length}
                        activeFolderId={activeFolderId}
                        key="media-player"
                    />
                )}
                {pdfFile && (
                    <PdfViewer
                        file={pdfFile}
                        onClose={() => setPdfFile(null)}
                        onNext={handleNextPreview}
                        onPrev={handlePrevPreview}
                        currentIndex={previewContextIndex}
                        totalItems={previewContextFiles.length}
                        activeFolderId={activeFolderId}
                        key="pdf-viewer"
                    />
                )}
                {showRemoteUpload && activeFolderId !== null && !activeChannelReadOnly && (
                    <RemoteUploadModal
                        isOpen={showRemoteUpload}
                        initialJobId={remoteImportView.jobId}
                        initialBatchId={remoteImportView.batchId}
                        onClose={() => setShowRemoteUpload(false)}
                        activeFolderId={activeFolderId}
                        currentChannelName={currentFolderName}
                        jobs={remoteImportJobs}
                        onAnalyze={analyzeRemoteImport}
                        onImport={startRemoteImport}
                        onBatchSettled={() => queryClient.invalidateQueries({ queryKey: ['files', activeFolderId] })}
                        remoteImportBatch={remoteImportBatch}
                        key="remote-upload-modal"
                    />
                )}
            </AnimatePresence>

            <Sidebar
                folders={folders}
                groups={groups}
                activeFolderId={activeFolderId}
                setActiveFolderId={setActiveFolderId}
                onDrop={handleDropOnFolder}
                onDelete={handleFolderDelete}
                onRename={(id, name) => setRenameFolder({ id, name })}
                onCopyInvite={async (id, name) => {
                    try {
                        const info = await handleExportFolderInvite(id);
                        await copyToClipboard(info.telegram_link || info.link);
                        toast.success(`Invite link copied for "${name}".`);
                    } catch {
                        // The invite hook already reports the failure.
                    }
                }}
                onToggleVisibility={async (id, _name, isPublic) => {
                    try {
                        await handleFolderToggleVisibility(id, !isPublic);
                        queryClient.invalidateQueries({ queryKey: ['folders'] });
                    } catch { /* toast handled in hook */ }
                }}
                onCreate={handleCreateFolder}
                onJoinChannel={openJoinChannel}
                isSyncing={isSyncing}
                isConnected={isConnected}
                onSync={handleSyncFolders}
                onLogout={handleLogout}
                onAssignFolderToGroup={handleAssignFolderToGroup}
                onReorderFolders={handleReorderFolders}
                onUpdateGroupOrder={handleUpdateGroupOrder}
                onCreateGroup={handleCreateGroup}
                onUpdateGroup={handleUpdateGroup}
                onDeleteGroup={handleDeleteGroup}
            />

            <main className="tr-main-panel flex-1 min-h-0 flex flex-col">
                <TopBar
                    currentFolderName={currentFolderName}
                    selectedIds={selectedIds}
                    onShowMoveModal={() => setShowMoveModal(true)}
                    onBulkDownload={handleBulkDownload}
                    onBulkDelete={handleBulkDelete}
                    onBulkShare={handleBulkShare}
                    onDownloadFolder={handleDownloadFolder}
                    onClearSelection={clearSelection}
                    onSelectAll={handleSelectAll}
                    viewMode={viewMode}
                    setViewMode={setViewMode}
                    onOpenSearch={handleOpenSearch}
                    onSettingsClick={() => setShowSettings(true)}
                    onRemoteUploadClick={() => { setRemoteImportView({}); setShowRemoteUpload(true); }}
                    readOnly={activeChannelReadOnly}
                    channelMode={activeFolderId !== null}
                    channelFileCount={activeFolderId !== null ? allFiles.length : undefined}
                    channelCategoryLabel={activeFolderId !== null && channelFileCategory !== 'all' ? activeCategoryLabel[channelFileCategory] : undefined}
                    onChannelInfo={activeFolderId !== null ? openChannelInfo : undefined}
                    postersEnabled={postersEnabled}
                    channelViewMode={channelViewMode}
                    setChannelViewMode={setChannelViewMode}
                    onFetchPosters={() => void handleFetchPosters()}
                    postersBusy={posterMedia.fetching}
                    viewSort={channelViewSort}
                    onViewSort={(sort) => { void handleChannelViewSort(sort); }}
                />
                {activeFolderId !== null ? (
                    <ChannelFeed
                        hasTransferPanel={hasTransferPanel}
                        transferPanelHeight={transferPanelHeight}
                        files={displayedFiles}
                        driveDirectoryPaths={driveChannelPaths?.directories ?? []}
                        driveDirectoryIdsByPath={driveChannelPaths?.directory_ids ?? {}}
                        driveDirectoryCreatedAtByPath={driveChannelPaths?.directory_created_at ?? {}}
                        driveDirectoryLoadError={activeFolderId !== null && isDrivePathsError}
                        loading={isLoading || (activeFolderId !== null && isDrivePathsLoading)}
                        error={error}
                        selectedIds={selectedIds}
                        activeFolderId={activeFolderId}
                        readOnly={activeChannelReadOnly}
                        postersEnabled={postersEnabled}
                        posterView={postersEnabled && channelViewMode === 'posters'}
                        viewSort={channelViewSort}
                        metadataByKey={posterMedia.metadataByKey}
                        artworkByKey={posterMedia.artworkByKey}
                        getArtwork={posterMedia.getArtwork}
                        peekArtwork={posterMedia.peekArtwork}
                        onMatch={(file) => setMatchTarget(file)}
                        onClearMatch={handleClearPosterMatch}
                        onFolderOpen={handleFolderOpen}
                        locateRequest={locateRequest}
                        onDragStart={setInternalDragIds}
                        onDragEnd={() => setTimeout(() => setInternalDragIds(null), 50)}
                        onFileClick={handleFileClick}
                        onToggleSelection={handleToggleSelection}
                        onDelete={handleVisibleDelete}
                        onDeleteFolder={handleDeleteFolder}
                        onDownload={(id, name) => queueDownload(id, name, activeFolderId)}
                        onDownloadAll={(members) => queueBulkDownload(members, activeFolderId)}
                        onPreview={handlePreview}
                        onDetails={handleShowDetails}
                        onManualUpload={handleManualUpload}
                        onFolderUpload={handleFolderUpload}
                        activeCategoryLabel={channelFileCategory !== 'all' ? activeCategoryLabel[channelFileCategory] : undefined}
                        showFolderUpload={true}
                        onDrop={handleDropOnFolder}
                        onShare={(f) => {
                            if (f.is_split) {
                                toast.info('Large logical files are shared at the channel level for now.');
                                return;
                            }
                            setShareFile(f);
                        }}
                        onAddVersion={(f) => handleVersions(f, 'add')}
                        onManageVersions={(f) => handleVersions(f, 'manage')}
                        folders={folders}
                        onRename={handleRename}
                        onFileMove={handleFileMove}
                    />
                ) : (
                    <FileExplorer
                        folders={folders}
                        files={displayedFiles}
                        loading={isLoading}
                        error={error}
                        viewMode={viewMode}
                        selectedIds={selectedIds}
                        activeFolderId={activeFolderId}
                        onFileClick={handleFileClick}
                        onDelete={handleDelete}
                        onDownload={(id, name) => queueDownload(id, name, activeFolderId)}
                        onPreview={handlePreview}
                        onDetails={handleShowDetails}
                        onManualUpload={handleManualUpload}
                        onFolderUpload={handleFolderUpload}
                        showFolderUpload={activeFolderId !== null}
                        onToggleSelection={handleToggleSelection}
                        onDrop={handleDropOnFolder}
                        onDragStart={(ids) => setInternalDragIds(ids)}
                        onDragEnd={() => setTimeout(() => setInternalDragIds(null), 50)}
                        onShare={(f) => {
                            if (f.is_split) {
                                toast.info('Split files cannot be shared. Download to get the full file.');
                                return;
                            }
                            setShareFile(f);
                        }}
                        onRename={handleRename}
                        onFileMove={handleFileMove}
                        cardScale={cardScale}
                        onCardScaleChange={setCardScale}
                    />
                )}
            </main>

            {detailsFile && (
                <MediaDetailsPanel
                    file={detailsFile}
                    folderId={detailsFile.folder_id ?? activeFolderId}
                    folderName={
                        folders.find(folder => folder.id === (detailsFile.folder_id ?? activeFolderId))?.name
                        || currentFolderName
                    }
                    onClose={() => setDetailsFile(null)}
                    onPreview={() => handlePreview(detailsFile, [detailsFile])}
                    postersEnabled={settings.postersEnabled}
                    channelMode={activeFolderId !== null}
                    readOnly={activeChannelReadOnly}
                    assumeTeluguAudio={activeFolderId !== null && activeChannel?.role === 'owner'}
                    onMatch={activeChannelReadOnly ? undefined : (file) => setMatchTarget(file)}
                />
            )}

            {folderPanel && activeFolderId !== null && (
                <FolderContentsPanel
                    folder={folderPanel}
                    activeFolderId={activeFolderId}
                    allFiles={displayedFiles as TelegramFile[]}
                    selectedIds={selectedIds}
                    readOnly={activeChannelReadOnly}
                    onClose={() => setFolderPanel(null)}
                    onFileClick={handleFileClick}
                    onToggleSelection={handleToggleSelection}
                    onDownload={(id, name) => queueDownload(id, name, activeFolderId)}
                    onDownloadAll={(members) => queueBulkDownload(members, activeFolderId)}
                    onPreview={handlePreview}
                    onDetails={handleShowDetails}
                    onDeleteFolder={handleDeleteFolder}
                    onMore={(event, file) => {
                        const rect = event.currentTarget.getBoundingClientRect();
                        setPanelContextMenu({
                            x: Math.min(rect.right, window.innerWidth - 8),
                            y: rect.bottom + 4,
                            file,
                        });
                    }}
                />
            )}

            {panelContextMenu && activeFolderId !== null && (
                <ContextMenu
                    x={panelContextMenu.x}
                    y={panelContextMenu.y}
                    file={panelContextMenu.file}
                    onClose={() => setPanelContextMenu(null)}
                    selected={selectedIds.includes(panelContextMenu.file.id)}
                    onSelect={() => handleToggleSelection(panelContextMenu.file.id)}
                    onDownload={() => {
                        queueDownload(panelContextMenu.file.id, panelContextMenu.file.name, activeFolderId);
                        setPanelContextMenu(null);
                    }}
                    onDelete={!activeChannelReadOnly ? () => {
                        handleVisibleDelete(panelContextMenu.file.id);
                        setPanelContextMenu(null);
                    } : undefined}
                    onPreview={() => {
                        handlePreview(panelContextMenu.file, displayedFiles as TelegramFile[]);
                        setPanelContextMenu(null);
                    }}
                    onDetails={() => {
                        handleShowDetails(panelContextMenu.file);
                        setPanelContextMenu(null);
                    }}
                    onShare={!activeChannelReadOnly ? () => {
                        setShareFile(panelContextMenu.file);
                        setPanelContextMenu(null);
                    } : undefined}
                    onRename={!activeChannelReadOnly ? () => {
                        handleRename(panelContextMenu.file);
                        setPanelContextMenu(null);
                    } : undefined}
                    onMove={!activeChannelReadOnly ? () => {
                        handleFileMove(panelContextMenu.file);
                        setPanelContextMenu(null);
                    } : undefined}
                    onAddVersion={!activeChannelReadOnly && panelContextMenu.file.logical_file_id ? () => {
                        handleVersions(panelContextMenu.file, 'add');
                        setPanelContextMenu(null);
                    } : undefined}
                    onManageVersions={panelContextMenu.file.stack_id ? () => {
                        handleVersions(panelContextMenu.file, 'manage');
                        setPanelContextMenu(null);
                    } : undefined}
                    onMatch={!activeChannelReadOnly && postersEnabled ? () => {
                        setMatchTarget(panelContextMenu.file);
                        setPanelContextMenu(null);
                    } : undefined}
                    onClearMatch={!activeChannelReadOnly && postersEnabled ? () => {
                        handleClearPosterMatch(panelContextMenu.file);
                        setPanelContextMenu(null);
                    } : undefined}
                    hasPosterMatch={postersEnabled && Boolean(
                        posterMedia.metadataByKey[mediaClientKey(panelContextMenu.file, activeFolderId)],
                    )}
                    folders={folders}
                    activeFolderId={activeFolderId}
                />
            )}

            {versionTarget && activeFolderId !== null && (
                <VersionStackModal
                    file={versionTarget.file}
                    allFiles={allFiles as TelegramFile[]}
                    folderId={activeFolderId}
                    initialMode={versionTarget.mode}
                    readOnly={activeChannelReadOnly}
                    onClose={() => setVersionTarget(null)}
                    onChanged={async () => {
                        await queryClient.invalidateQueries({ queryKey: ['files', activeFolderId] });
                    }}
                    onUploadNew={handleVersionUpload}
                    onPreview={(member) => {
                        setVersionTarget(null);
                        handlePreview(member, [member]);
                    }}
                    onDownload={(member) => queueDownload(member.id, member.name, activeFolderId)}
                    onDownloadAll={(members) => queueBulkDownload(members, activeFolderId)}
                    onMoveStack={!activeChannelReadOnly ? (stackFile) => {
                        setVersionTarget(null);
                        handleFileMove(stackFile);
                    } : undefined}
                />
            )}

            {matchTarget && activeFolderId !== null && postersEnabled && (
                <PosterMatchDialog
                    file={matchTarget}
                    open
                    onClose={() => setMatchTarget(null)}
                    onSearch={(query) => posterMedia.searchTmdb(query)}
                    onSelect={handleMatchSubmit}
                    onChooseCustom={handleCustomPosterSubmit}
                />
            )}

            {previewFile && (
                <PreviewModal
                    file={previewFile}
                    activeFolderId={activeFolderId}
                    onClose={() => setPreviewFile(null)}
                    onNext={handleNextPreview}
                    onPrev={handlePrevPreview}
                    currentIndex={previewContextIndex}
                    totalItems={previewContextFiles.length}
                    nextFile={previewNeighbors.nextFile}
                    prevFile={previewNeighbors.prevFile}
                />
            )}

            {archiveViewFile && (
                <ArchiveViewerModal
                    file={archiveViewFile}
                    activeFolderId={activeFolderId}
                    folders={folders}
                    onClose={() => setArchiveViewFile(null)}
                    onNext={handleNextPreview}
                    onPrev={handlePrevPreview}
                    currentIndex={previewContextIndex}
                    totalItems={previewContextFiles.length}
                    nextFile={previewNeighbors.nextFile}
                    prevFile={previewNeighbors.prevFile}
                />
            )}


            {hasTransferPanel && (
                <div ref={transferDockRef} className="fixed bottom-24 right-4 z-[100] flex max-h-[min(55vh,calc(100vh-8rem))] w-[min(380px,calc(100vw-2rem))] max-w-[calc(100vw-2rem)] flex-col gap-2 overflow-y-auto overscroll-contain">
                    <RemoteImportQueue
                        jobs={remoteImportJobs}
                        batches={remoteImportBatch.batches}
                        uploadItems={uploadQueue}
                        onReview={(jobId, batchId) => {
                            const job = remoteImport.getRemoteImportJob(jobId);
                            if (!job) return;
                            setActiveFolderId(job.folderId);
                            setRemoteImportView({ jobId: batchId ? undefined : jobId, batchId });
                            setShowRemoteUpload(true);
                        }}
                        onCancel={async (jobId, batchId) => {
                            if (batchId) return remoteImportBatch.cancelBatch(batchId);
                            return remoteImport.cancelJob(jobId);
                        }}
                        onDismiss={async (jobId, batchId) => {
                            const batch = remoteImportBatch.batches.find(value => value.id === batchId);
                            if (batch?.phase === 'cancelled' && remoteImport.getRemoteImportJob(jobId)?.phase === 'waiting-for-selection') {
                                await remoteImport.cancelJob(jobId);
                            }
                            await remoteImport.dismissJob(jobId, { retainJournal: Boolean(batchId) });
                        }}
                        onRetry={async (jobId, batchId) => {
                            if (batchId) {
                                const entry = remoteImportBatch.batches.find(batch => batch.id === batchId)?.entries.find(value => value.jobId === jobId);
                                if (entry) await remoteImportBatch.retryBatchEntry(batchId, entry.id);
                                return;
                            }
                            const job = remoteImport.getRemoteImportJob(jobId);
                            const failed = job?.uploadQueueIds.filter(id => ['error', 'cancelled'].includes(job.uploadOutcomes?.[id]?.status ?? '')) ?? [];
                            if (failed.length) {
                                await remoteImport.resetRemoteImportUploadOutcomes(jobId, failed);
                                for (const id of failed) retryUploadItem(id);
                            } else {
                                await remoteImport.retryJob(jobId);
                            }
                        }}
                    />
                    <UploadQueue
                        items={uploadQueue}
                        driveSyncWarning={driveSyncWarning}
                        driveSyncRetryBusy={driveSyncRetryBusy}
                        onRetryDriveSync={retryDriveMetadataSync}
                        onCancelAll={cancelUploads}
                        onCancelItem={cancelUploadItem}
                        onPauseItem={pauseUploadItem}
                        onResumeItem={resumeUploadItem}
                        onRetryItem={retryUploadItem}
                        onDismissItem={dismissUploadItem}
                        onPauseGroup={pauseUploadGroup}
                        onResumeGroup={resumeUploadGroup}
                        onCancelGroup={cancelUploadGroup}
                        onDismissGroup={dismissUploadGroup}
                    />
                    <DownloadQueue
                        items={downloadQueue}
                        onCancelAll={cancelDownloads}
                        onCancelItem={cancelDownloadItem}
                        onPauseItem={pauseDownloadItem}
                        onResumeItem={resumeDownloadItem}
                        onRetryItem={retryDownloadItem}
                        onDismissItem={dismissDownloadItem}
                    />
                </div>
            )}

            {activeChannel && activeFolderId !== null && (
                <ChannelInfoPanel
                    open={showChannelInfo}
                    channelId={activeFolderId}
                    channelName={currentFolderName}
                    role={activeChannel.role ?? 'owner'}
                    files={allFiles}
                    activeCategory={channelFileCategory}
                    onSelectCategory={setChannelFileCategory}
                    onClose={closeChannelInfo}
                    postersEnabled={postersEnabled}
                    mediaSettings={channelMediaSettings}
                    onMediaSettingsChange={updateChannelMediaSettings}
                    onFetchPosters={() => void handleFetchPosters()}
                    postersBusy={posterMedia.fetching}
                    posterSyncStatus={posterMedia.syncStatus}
                    posterSyncError={posterMedia.syncError}
                    posterSyncBusy={posterMedia.syncBusy}
                    onPosterSyncSetup={activeChannelReadOnly ? undefined : handlePosterSyncSetup}
                    onPosterSyncPublish={activeChannelReadOnly ? undefined : handlePosterSyncPublish}
                    onPosterSyncRetry={handlePosterSyncRetry}
                    onInvite={activeChannelReadOnly ? undefined : async () => {
                        try {
                            const info = await handleExportFolderInvite(activeFolderId);
                            await copyToClipboard(info.telegram_link || info.link);
                            toast.success(`Invite link copied for "${currentFolderName}".`);
                        } catch {
                            // Backend/hook already reports the failure.
                        }
                    }}
                />
            )}

            <JoinChannelModal
                open={showJoinChannel}
                onClose={closeJoinChannel}
                onJoin={async (invite) => {
                    await handleJoinChannel(invite);
                    queryClient.invalidateQueries({ queryKey: ['files'] });
                }}
            />

            <SettingsModal
                isOpen={showSettings}
                onClose={() => setShowSettings(false)}
                canManagePosters={folders.some(folder => folder.role === 'owner')}
            />


            {shareFile && !activeChannelReadOnly && (
                <ShareDialog
                    file={shareFile}
                    folderId={activeFolderId}
                    onClose={() => setShareFile(null)}
                />
            )}

            {renameFolder && (
                <RenameFolderModal
                    folderId={renameFolder.id}
                    currentName={renameFolder.name}
                    onRename={handleFolderRename}
                    onClose={() => setRenameFolder(null)}
                />
            )}

            {renameFileTarget && (
                <RenameFileModal
                    fileName={renameFileTarget.name}
                    onRename={handleRenameSubmit}
                    onClose={() => setRenameFileTarget(null)}
                />
            )}

            {/* Bulk Share Results Modal */}
            {bulkShareLinks && (
                <div
                    className="tr-modal-backdrop fixed inset-0 z-[200] flex items-center justify-center p-4"
                    onClick={() => setBulkShareLinks(null)}
                >
                    <div
                        className="tr-modal w-full max-w-[520px] max-h-[70vh] overflow-hidden flex flex-col animate-in fade-in zoom-in-95 duration-150"
                        role="dialog"
                        aria-modal="true"
                        aria-labelledby="tr-bulk-share-links-title"
                        onClick={e => e.stopPropagation()}
                    >
                        <div className="tr-modal-header p-4 flex items-center justify-between">
                            <h3 id="tr-bulk-share-links-title" className="text-telegram-text font-medium flex items-center gap-2">
                                <Link className="w-5 h-5 text-telegram-primary" />
                                {bulkShareLinks.length} Share Link{bulkShareLinks.length !== 1 ? 's' : ''}
                            </h3>
                            <button type="button" aria-label="Close share links" autoFocus onClick={() => setBulkShareLinks(null)} className="tr-modal-close">
                                <X className="w-5 h-5" />
                            </button>
                        </div>

                        {bulkShareLoading ? (
                            <div className="flex flex-col items-center justify-center py-16 space-y-3">
                                <Loader2 className="w-8 h-8 text-telegram-primary animate-spin" />
                                <p className="text-sm text-telegram-subtext">Generating share links...</p>
                            </div>
                        ) : (
                            <div className="flex-1 overflow-y-auto p-4 space-y-2 min-h-0">
                                {bulkShareLinks.map(({ file, link }) => {
                                    const isCopied = bulkShareCopied.has(link);
                                    return (
                                        <div
                                            key={file.id}
                                            className="tr-modal-note space-y-2"
                                        >
                                            <p className="text-xs font-semibold text-telegram-text truncate">{file.name}</p>
                                            <div className="flex gap-2">
                                                <input
                                                    type="text"
                                                    readOnly
                                                    value={link}
                                                    aria-label={`Share link for ${file.name}`}
                                                    className="tr-modal-input flex-1 px-2.5 py-2 text-xs select-all truncate"
                                                />
                                                <button
                                                    type="button"
                                                    aria-label={isCopied ? `Copied share link for ${file.name}` : `Copy share link for ${file.name}`}
                                                    onClick={() => { void handleCopyBulkLink(link).catch(() => toast.error('Could not copy share link. Select and copy it manually.')); }}
                                                    className={`px-2.5 py-1.5 rounded-lg border flex items-center justify-center transition-all flex-shrink-0 ${
                                                        isCopied
                                                            ? 'bg-emerald-500 border-emerald-500 text-white'
                                                            : 'bg-telegram-hover border-telegram-border text-telegram-text hover:bg-white/10'
                                                    }`}
                                                >
                                                    {isCopied ? <Check className="w-3.5 h-3.5" /> : <Copy className="w-3.5 h-3.5" />}
                                                </button>
                                                {typeof navigator !== 'undefined' && typeof navigator.share === 'function' && (
                                                    <button
                                                        type="button"
                                                        aria-label={`Share link for ${file.name} with another app`}
                                                        onClick={() => { void nativeShareOrCopy(file.name, file.sizeStr, link, handleCopyBulkLink); }}
                                                        className="px-2.5 py-1.5 rounded-lg bg-telegram-primary/20 hover:bg-telegram-primary/30 text-telegram-primary border border-telegram-primary/30 transition-all flex items-center justify-center flex-shrink-0"
                                                    >
                                                        <Share2 className="w-3.5 h-3.5" />
                                                    </button>
                                                )}
                                            </div>
                                        </div>
                                    );
                                })}
                            </div>
                        )}

                        <button
                            type="button"
                            onClick={() => setBulkShareLinks(null)}
                            className="tr-button tr-button--secondary tr-button--md m-4 mt-0"
                        >
                            Done
                        </button>
                    </div>
                </div>
            )}

            {showUniversalSearch && (
                <UniversalSearchDialog
                    onClose={() => setShowUniversalSearch(false)}
                    onSelect={handleUniversalSearchSelect}
                    onLocate={result => handleUniversalSearchAction(result, 'locate')}
                    onAddToVersionStack={result => handleUniversalSearchAction(result, 'addVersion')}
                />
            )}
        </div>
    );
}
