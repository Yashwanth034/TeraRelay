import { useState, useEffect, useRef, useCallback } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { load, type Store } from '@tauri-apps/plugin-store';
import { useQueryClient } from '@tanstack/react-query';
import { toast } from 'sonner';
import { useConfirm } from '../context/ConfirmContext';
import { TelegramFile, TelegramFolder, FolderGroup, TeraChannelInviteInfo, JoinChannelResult } from '../types';
import { useNetworkStatus } from './useNetworkStatus';

// A stuck Telegram/native call must never leave the Sync spinner rotating
// forever. The underlying promise is still allowed to settle harmlessly.
async function withTimeout<T>(promise: Promise<T>, ms: number, label: string): Promise<T> {
    let timer: ReturnType<typeof setTimeout> | undefined;
    try {
        return await Promise.race([
            promise,
            new Promise<T>((_, reject) => {
                timer = setTimeout(() => reject(new Error(`${label} timed out`)), ms);
            }),
        ]);
    } finally {
        if (timer !== undefined) clearTimeout(timer);
    }
}

// Module scope survives React StrictMode double-mounts and dashboard swaps.
// Backgrounding the app must not start another sync: only a fresh process or
// an explicit reset after logout/new login may do that.
const sessionSyncState = {
    startupAttempted: false,
    startupSucceeded: false,
    recoveryRetryUsed: false,
};

export function resetSessionSyncState() {
    sessionSyncState.startupAttempted = false;
    sessionSyncState.startupSucceeded = false;
    sessionSyncState.recoveryRetryUsed = false;
}

export function useTelegramConnection(onLogoutParent: () => void) {
    const queryClient = useQueryClient();
    const { confirm } = useConfirm();

    const [folders, setFolders] = useState<TelegramFolder[]>([]);
    const [folderFileCounts, setFolderFileCounts] = useState<Record<number, number>>({});
    const [groups, setGroups] = useState<FolderGroup[]>([]);
    const [activeFolderId, setActiveFolderId] = useState<number | null>(null);
    const [store, setStore] = useState<Store | null>(null);
    const [isSyncing, setIsSyncing] = useState(false);
    const [isConnected, setIsConnected] = useState(true);

    const networkIsOnline = useNetworkStatus();
    const handleSyncFoldersRef = useRef<((silentParam?: boolean | unknown) => Promise<boolean>) | null>(null);
    const syncInFlightRef = useRef(false);
    // Remote registry/metadata work is expensive and can hang on a poor
    // Telegram connection. Run it once per session in the background so the
    // Sync spinner only covers the fast local folder refresh.
    const registryRestoreAttemptedRef = useRef(false);
    const driveMetadataAttemptedRef = useRef(false);
    const backgroundSyncStartedRef = useRef(false);
    const channelPrefetchStartedRef = useRef(false);
    const restoredLogicalFoldersRef = useRef(new Set<number>());

    // Fetch groups list from DB
    const fetchGroups = useCallback(async () => {
        try {
            const list = await invoke<FolderGroup[]>('cmd_get_groups');
            setGroups(list);
        } catch (e) {
            console.error("Failed to fetch folder groups:", e);
        }
    }, []);

    const refreshFolderFileCounts = useCallback(async (folderIds: number[]) => {
        try {
            const counts = await invoke<Record<number, number>>('cmd_get_cached_channel_file_counts', {
                folderIds,
            });
            setFolderFileCounts(counts);
            return counts;
        } catch {
            return {} as Record<number, number>;
        }
    }, []);

    useEffect(() => {
        let unlisten: (() => void) | undefined;
        let disposed = false;
        void listen<{ folder_id: number | null; files: TelegramFile[]; file_count?: number }>('files-updated', ({ payload }) => {
            if (payload.folder_id === null) return;
            setFolderFileCounts(previous => ({
                ...previous,
                [payload.folder_id as number]: payload.file_count ?? payload.files.length,
            }));
        }).then(stop => {
            if (disposed) stop();
            else unlisten = stop;
        }).catch(error => console.warn('Could not subscribe to channel file counts:', error));
        return () => {
            disposed = true;
            unlisten?.();
        };
    }, []);

    // Load persisted store and restore saved folders.
    useEffect(() => {
        const initStore = async () => {
            try {
                let _store = await load('config.json');
                const checkId = await _store.get<string>('api_id');
                if (!checkId) {
                    _store = await load('settings.json');
                }
                // Resolve the saved folder before enabling file queries. Otherwise
                // startup can scan all of Saved Messages while a channel opens.
                const savedFolder = _store.get<number | null>('activeFolderId').catch(() => null);
                let restoredFolders: TelegramFolder[];
                try {
                    const dbFolders = await invoke<TelegramFolder[]>('cmd_get_enriched_folders');
                    restoredFolders = dbFolders?.length
                        ? dbFolders
                        : await _store.get<TelegramFolder[]>('folders') || [];
                } catch {
                    restoredFolders = await _store.get<TelegramFolder[]>('folders') || [];
                }
                const savedActiveFolderId = await savedFolder;
                const savedIsValid = savedActiveFolderId != null
                    && restoredFolders.some(folder => folder.id === savedActiveFolderId);
                // Show channels immediately; counts can load in background.
                const validActiveFolderId = savedIsValid
                    ? savedActiveFolderId
                    : restoredFolders[0]?.id ?? null;

                restoredLogicalFoldersRef.current = new Set(
                    restoredFolders.filter(folder => !!folder.role).map(folder => folder.id),
                );
                setFolders(restoredFolders);
                setActiveFolderId(validActiveFolderId);
                setStore(_store);
                void fetchGroups();
                void refreshFolderFileCounts(restoredFolders.map(folder => folder.id)).then((counts) => {
                    if (savedIsValid || !restoredFolders.length) return;
                    const firstPopulated = restoredFolders.find(folder => (counts[folder.id] ?? 0) > 0);
                    if (firstPopulated && firstPopulated.id !== restoredFolders[0]?.id) {
                        setActiveFolderId((current) => current === restoredFolders[0]?.id ? firstPopulated.id : current);
                    }
                });

                if (savedActiveFolderId !== validActiveFolderId) {
                    await _store.set('activeFolderId', validActiveFolderId);
                    await _store.save();
                }
            } catch {
                // store not available
            }
        };
        initStore();
    }, [fetchGroups, refreshFolderFileCounts]);

    // One startup sync per authenticated session. Returning from the
    // background, window focus, and later network recoveries must never show
    // the Sync spinner again; only the explicit button may do that.
    useEffect(() => {
        if (!store || !isConnected) return;

        const syncAndRefresh = async (initial: boolean) => {
            if (!handleSyncFoldersRef.current || syncInFlightRef.current) return;
            const succeeded = await handleSyncFoldersRef.current(true);
            if (initial && succeeded) sessionSyncState.startupSucceeded = true;
            if (!initial) return;
            void queryClient.invalidateQueries({
                queryKey: ['files'],
                // Startup already loads the selected channel. Shared or not-yet
                // indexed channels can change scope after the registry sync.
                predicate: query => {
                    const folderId = query.queryKey[1];
                    return query.state.status === 'error'
                        || (typeof folderId === 'number'
                            && (folderId < 0 || !restoredLogicalFoldersRef.current.has(folderId)));
                },
            });
        };

        if (!sessionSyncState.startupAttempted) {
            sessionSyncState.startupAttempted = true;
            void syncAndRefresh(true);
        } else if (!sessionSyncState.startupSucceeded && !sessionSyncState.recoveryRetryUsed) {
            // Only one deferred retry after an offline/failed startup; never on
            // every reconnect or resume.
            sessionSyncState.recoveryRetryUsed = true;
            void syncAndRefresh(false);
        }
    }, [store, isConnected, queryClient]);

    useEffect(() => {
        setIsConnected(networkIsOnline);
    }, [networkIsOnline]);

    const handleLogout = async () => {
        if (!await confirm({ title: "Sign Out", message: "Are you sure you want to sign out? This will disconnect your active session.", confirmText: "Sign Out", variant: 'danger' })) return;

        try {
            try {
                await invoke('cmd_fast_transfer_logout_saved');
            } catch {
                // Primary Telegram sign-out must still continue if transfer cleanup is unavailable.
            }

            await invoke('cmd_logout');
            resetSessionSyncState();
            registryRestoreAttemptedRef.current = false;
            driveMetadataAttemptedRef.current = false;
            backgroundSyncStartedRef.current = false;
            channelPrefetchStartedRef.current = false;
            await invoke('cmd_clean_cache');
            // A new Telegram login must not momentarily show the previous
            // account's cached Premium/Free status.
            queryClient.removeQueries({ queryKey: ['telegram-account-tier'] });

            // Keep the saved Telegram API ID/hash. They identify the application,
            // not the signed-in Telegram account, so the next login should only
            // require the phone/code flow.
            if (store) {
                await store.delete('folders');
                await store.save();
            }
            onLogoutParent();
        } catch {
            toast.error("Error signing out");
            onLogoutParent();
        }
    };

    const handleSyncFolders = async (silentParam?: boolean | unknown): Promise<boolean> => {
        const silent = silentParam === true;
        if (!store || syncInFlightRef.current) return false;
        syncInFlightRef.current = true;
        setIsSyncing(true);
        let success = false;
        try {
            // Remote registry/scan/discovery commands can take tens of seconds
            // (or hang) on Telegram. Start them once in a detached task and let
            // the spinner stop as soon as the local folder DB is refreshed.
            if (!backgroundSyncStartedRef.current) {
                backgroundSyncStartedRef.current = true;
                void (async () => {
                    if (!registryRestoreAttemptedRef.current) {
                        registryRestoreAttemptedRef.current = true;
                        try {
                            await withTimeout(
                                invoke('cmd_drive_sync_shared_channel_registry'),
                                30_000,
                                'Shared-channel registry restore',
                            );
                        } catch (error) {
                            console.warn('Shared-channel registry restore failed:', error);
                        }
                    }
                    if (!driveMetadataAttemptedRef.current) {
                        driveMetadataAttemptedRef.current = true;
                        try {
                            await withTimeout(
                                invoke('cmd_drive_sync_metadata'),
                                30_000,
                                'Drive metadata sync',
                            );
                        } catch (error) {
                            console.warn('Drive metadata sync unavailable:', error);
                        }
                    }
                    try {
                        await withTimeout(invoke('cmd_scan_folders'), 120_000, 'Channel scan');
                    } catch (error) {
                        console.warn('Channel scan failed:', error);
                    }
                    // Some shared views are created locally but never published
                    // when the cloud Drive index is blocked by a collision.
                    try {
                        await withTimeout(
                            invoke('cmd_discover_shared_channels_from_storage'),
                            120_000,
                            'Shared-channel discovery',
                        );
                    } catch (error) {
                        console.warn('Shared-channel discovery failed:', error);
                    }
                    try {
                        const refreshed = await withTimeout(
                            invoke<TelegramFolder[]>('cmd_get_enriched_folders'),
                            30_000,
                            'Background folder refresh',
                        );
                        setFolders(refreshed);
                        void refreshFolderFileCounts(refreshed.map(folder => folder.id));
                    } catch (error) {
                        console.warn('Background folder refresh failed:', error);
                    }
                })();
            }
            const foundFolders = await withTimeout(
                invoke<TelegramFolder[]>('cmd_get_enriched_folders'),
                30_000,
                'Folder refresh',
            );
            setFolders(foundFolders);
            const folderIds = foundFolders.map(folder => folder.id);
            void refreshFolderFileCounts(folderIds);
            if (!channelPrefetchStartedRef.current) {
                channelPrefetchStartedRef.current = true;
                void invoke('cmd_prefetch_channel_listings', { folderIds })
                    .then(() => refreshFolderFileCounts(folderIds))
                    .catch(error => console.warn('Channel listing prefetch failed:', error));
            }
            await store.set('folders', foundFolders);
            if (activeFolderId !== null && !foundFolders.some(folder => folder.id === activeFolderId)) {
                setActiveFolderId(null);
                await store.set('activeFolderId', null);
            }
            await store.save();
            await fetchGroups();
            if (!silent) {
                toast.success("Channels refreshed. Deeper scan continues in background.");
            }
            success = true;
            return success;
        } catch (e) {
            if (!silent) {
                toast.error("Sync failed: " + e);
            }
            return false;
        } finally {
            syncInFlightRef.current = false;
            setIsSyncing(false);
        }
    };

    // Keep the ref in sync
    handleSyncFoldersRef.current = handleSyncFolders;

    const publishSharedChannelRegistry = async () => {
        try {
            await invoke('cmd_drive_sync_metadata');
        } catch (error) {
            toast.warning('Shared channel saved locally, but cross-device synchronization is still pending: ' + error);
        }
    };

    const handleCreateFolder = async (name: string, storageFolderId?: number) => {
        if (!store) return;
        try {
            const newFolder = storageFolderId === undefined
                ? await invoke<TelegramFolder>('cmd_create_folder', { name })
                : await invoke<TelegramFolder>('cmd_create_shared_folder', {
                    name, storageFolderId,
                });
            const updated = [...folders, newFolder];
            setFolders(updated);
            await store.set('folders', updated);
            await store.save();
            if (storageFolderId !== undefined) await publishSharedChannelRegistry();
            toast.success(`Channel "${name}" created.`);
        } catch (e) {
            toast.error("Failed to create folder: " + e);
            throw e;
        }
    };

    const handleFolderDelete = async (folderId: number, folderName: string) => {
        const folder = folders.find(f => f.id === folderId);
        const isMember = folder?.role === 'member';
        const isShared = folderId < 0;
        if (!await confirm({
            title: isShared ? "Remove Shared-Storage Channel" : isMember ? "Leave TeraRelay Channel" : "Delete Channel",
            message: isShared
                ? `Remove the empty shared-storage channel "${folderName}"?\nYour Telegram storage channel and other TeraRelay channels will NOT be deleted. Move or download this channel's files first.`
                : isMember
                    ? `Leave "${folderName}"?\nYou will lose access to this TeraRelay channel, but the owner's stored files will not be deleted.`
                    : `Delete "${folderName}"?\nThis will permanently delete its backing Telegram channel and stored files.`,
            confirmText: isShared ? "Remove Channel" : isMember ? "Leave Channel" : "Delete",
            variant: 'danger'
        })) return;

        try {
            await invoke('cmd_delete_folder', { folderId });
            if (isShared) await publishSharedChannelRegistry();
            const updated = folders.filter(f => f.id !== folderId);
            setFolders(updated);
            if (store) {
                await store.set('folders', updated);
                await store.save();
            }
            if (activeFolderId === folderId) setActiveFolderId(null);
            toast.success(
                isMember
                    ? `Left TeraRelay channel "${folderName}".`
                    : `Channel "${folderName}" deleted.`
            );
        } catch (e: unknown) {
            const errStr = String(e);
            if (errStr.includes("not found")) {
                if (await confirm({
                    title: "Folder Not Found",
                    message: `Folder "${folderName}" not found on Telegram (it may have been deleted externally).\nRemove from this app?`,
                    confirmText: "Remove",
                    variant: 'info'
                })) {
                    const updated = folders.filter(f => f.id !== folderId);
                    setFolders(updated);
                    if (store) {
                        await store.set('folders', updated);
                        await store.save();
                    }
                    if (activeFolderId === folderId) setActiveFolderId(null);
                }
            } else {
                toast.error(`Failed to delete folder: ${e}`);
            }
        }
    };

    const handleFolderRename = async (folderId: number, oldName: string, newNameOverride?: string) => {
        const newName = newNameOverride?.trim();
        if (!newName || newName === oldName) return;

        try {
            await invoke('cmd_rename_folder', { folderId, newName });
            if (folderId < 0) await publishSharedChannelRegistry();
            const updated = folders.map(f => f.id === folderId ? { ...f, name: newName } : f);
            setFolders(updated);
            if (store) {
                await store.set('folders', updated);
                await store.save();
            }
            toast.success(`Folder renamed to "${newName}".`);
        } catch (e) {
            toast.error("Failed to rename folder: " + e);
        }
    };

    const handleFolderToggleVisibility = async (folderId: number, makePublic: boolean, desiredUsername?: string) => {
        if (!makePublic) {
            const confirmed = await confirm({
                title: "Make Private",
                message: "Making this channel private will remove its public username. Any shared t.me links will stop working immediately.",
                confirmText: "Make Private",
                variant: 'danger'
            });
            if (!confirmed) return;
        }
        try {
            const updated = await invoke<TelegramFolder>('cmd_toggle_folder_visibility', {
                folderId,
                makePublic,
                desiredUsername: desiredUsername || null,
            });
            const newFolders = folders.map(f =>
                f.id === folderId ? { ...f, username: updated.username, is_public: updated.is_public } : f
            );
            setFolders(newFolders);
            if (store) {
                await store.set('folders', newFolders);
                await store.save();
            }
            toast.success(makePublic ? 'Channel is now public' : 'Channel is now private');
            return updated;
        } catch (e) {
            toast.error(`Failed to toggle visibility: ${e}`);
            throw e;
        }
    };

    const handleExportFolderInvite = async (folderId: number): Promise<TeraChannelInviteInfo> => {
        try {
            return await invoke<TeraChannelInviteInfo>('cmd_export_tera_channel_invite', {
                folderId,
            });
        } catch (e) {
            toast.error(`Failed to create TeraRelay channel invite: ${e}`);
            throw e;
        }
    };

    const handleJoinChannel = async (invite: string): Promise<JoinChannelResult> => {
        if (!store) throw new Error('TeraRelay settings store is not ready');
        try {
            const joined = await invoke<JoinChannelResult>('cmd_join_tera_channel', {
                invite: invite.trim(),
            });
            const joinedFolders = joined.folders?.length ? joined.folders : [joined.folder];
            const joinedIds = new Set(joinedFolders.map(folder => folder.id));

            const updated = [
                ...folders.filter(folder => !joinedIds.has(folder.id)),
                ...joinedFolders,
            ].sort((a, b) => (a.display_order ?? 0) - (b.display_order ?? 0));

            setFolders(updated);
            setActiveFolderId(joinedFolders[0].id);
            await store.set('folders', updated);
            await store.set('activeFolderId', joinedFolders[0].id);
            await store.save();
            for (const folder of joinedFolders) {
                queryClient.invalidateQueries({ queryKey: ['files', folder.id] });
            }

            toast.success(
                joinedFolders.length > 1
                    ? `Joined ${joinedFolders.length} channels.`
                    : joined.already_joined
                        ? `Channel "${joinedFolders[0].name}" is ready.`
                        : `Joined TeraRelay channel "${joinedFolders[0].name}".`
            );
            return joined;
        } catch (e) {
            toast.error(`Failed to join TeraRelay channel: ${e}`);
            throw e;
        }
    };

    const handleSetActiveFolderId = async (id: number | null) => {
        setActiveFolderId(id);
        if (store) {
            await store.set('activeFolderId', id);
            await store.save();
        }
    };

    // Group Management Actions
    const handleCreateGroup = async (name: string, colorHex: string = '#3B82F6') => {
        try {
            const id = await invoke<number>('cmd_create_group', { name, colorHex });
            const newGroup: FolderGroup = { id, name, color_hex: colorHex, display_order: groups.length };
            setGroups(prev => [...prev, newGroup]);
            toast.success(`Group "${name}" created.`);
        } catch (e) {
            toast.error("Failed to create group: " + e);
        }
    };

    const handleDeleteGroup = async (groupId: number) => {
        try {
            await invoke('cmd_delete_group', { groupId });
            setGroups(prev => prev.filter(g => g.id !== groupId));
            setFolders(prev => prev.map(f => f.group_id === groupId ? { ...f, group_id: null } : f));
            toast.success("Group deleted.");
        } catch (e) {
            toast.error("Failed to delete group: " + e);
        }
    };

    const handleUpdateGroup = async (groupId: number, name: string, colorHex: string) => {
        try {
            await invoke('cmd_update_group', { groupId, name, colorHex });
            setGroups(prev => prev.map(g => g.id === groupId ? { ...g, name, color_hex: colorHex } : g));
            toast.success("Group updated.");
        } catch (e) {
            toast.error("Failed to update group: " + e);
        }
    };

    const handleAssignFolderToGroup = async (folderId: number, groupId: number | null) => {
        try {
            await invoke('cmd_assign_folder_to_group', { channelId: folderId, groupId });
            setFolders(prev => prev.map(f => f.id === folderId ? { ...f, group_id: groupId } : f));
        } catch (e) {
            toast.error("Failed to assign folder to group: " + e);
        }
    };

    const handleReorderFolders = async (reordered: TelegramFolder[]) => {
        setFolders(reordered);
        if (store) {
            await store.set('folders', reordered);
            await store.save();
        }
        try {
            await Promise.all(
                reordered.map((folder, index) =>
                    invoke('cmd_update_folder_order', { channelId: folder.id, newOrder: index })
                )
            );
        } catch (e) {
            console.error("Failed to persist folder reordering:", e);
        }
    };

    const handleUpdateGroupOrder = async (reorderedGroups: FolderGroup[]) => {
        setGroups(reorderedGroups);
        try {
            await Promise.all(
                reorderedGroups.map((g, index) =>
                    invoke('cmd_update_group_order', { groupId: g.id, newOrder: index })
                )
            );
        } catch (e) {
            console.error("Failed to persist group order:", e);
        }
    };

    return {
        store,
        folders,
        folderFileCounts,
        groups,
        activeFolderId,
        setActiveFolderId: handleSetActiveFolderId,
        isSyncing,
        isConnected,
        handleLogout,
        handleSyncFolders,
        handleCreateFolder,
        handleFolderDelete,
        handleFolderRename,
        handleFolderToggleVisibility,
        handleExportFolderInvite,
        handleJoinChannel,
        // Group Actions
        handleCreateGroup,
        handleDeleteGroup,
        handleUpdateGroup,
        handleAssignFolderToGroup,
        handleReorderFolders,
        handleUpdateGroupOrder,
        fetchGroups
    };
}
