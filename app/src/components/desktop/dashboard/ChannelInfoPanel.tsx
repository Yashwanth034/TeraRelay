import { useEffect, useMemo, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { useQuery } from '@tanstack/react-query';
import {
    ChevronDown,
    Clapperboard,
    FileAudio,
    FileImage,
    FileText,
    Files,
    FileVideo,
    RefreshCw,
    Share2,
    Sparkles,
    UserPlus,
    Users,
    X,
} from 'lucide-react';
import { ChannelMediaSettings, PosterSyncStatus, TelegramFile } from '../../../types';
import { FileCategory, getFileCategory } from '../../../utils';
import { useEscapeToClose } from '../../../hooks/useEscapeToClose';
import { useSwipeToClose } from '../../../hooks/useSwipeToClose';
import { toast } from 'sonner';

interface TeraChannelMember {
    display_name: string;
    username?: string | null;
}

interface ChannelInfoPanelProps {
    open: boolean;
    channelId: number;
    channelName: string;
    role: 'owner' | 'member';
    files: TelegramFile[];
    activeCategory: FileCategory;
    onSelectCategory: (category: FileCategory) => void;
    showCategoryFilters?: boolean;
    onInvite?: () => void;
    onClose: () => void;
    postersEnabled?: boolean;
    mediaSettings?: ChannelMediaSettings | null;
    onMediaSettingsChange?: (mode: ChannelMediaSettings['mode'], autoMatch: boolean) => Promise<ChannelMediaSettings>;
    onFetchPosters?: () => void;
    postersBusy?: boolean;
    posterSyncStatus?: PosterSyncStatus | null;
    posterSyncError?: string | null;
    posterSyncBusy?: boolean;
    onPosterSyncSetup?: () => Promise<void>;
    onPosterSyncPublish?: () => Promise<void>;
    onPosterSyncRetry?: () => void;
}

const categoryRows: Array<{
    key: Exclude<FileCategory, 'all'>;
    label: string;
    icon: typeof FileVideo;
}> = [
    { key: 'video', label: 'Videos', icon: FileVideo },
    { key: 'image', label: 'Images', icon: FileImage },
    { key: 'document', label: 'Documents', icon: FileText },
    { key: 'audio', label: 'Audio', icon: FileAudio },
    { key: 'other', label: 'Other', icon: Files },
];

export function ChannelInfoPanel({
    open,
    channelId,
    channelName,
    role,
    files,
    activeCategory,
    onSelectCategory,
    showCategoryFilters = true,
    onInvite,
    onClose,
    postersEnabled = false,
    mediaSettings,
    onMediaSettingsChange,
    onFetchPosters,
    postersBusy = false,
    posterSyncStatus,
    posterSyncError,
    posterSyncBusy = false,
    onPosterSyncSetup,
    onPosterSyncPublish,
    onPosterSyncRetry,
}: ChannelInfoPanelProps) {
    const [showAllMembers, setShowAllMembers] = useState(false);
    const [mediaBusy, setMediaBusy] = useState(false);
    const panelRef = useRef<HTMLElement>(null);
    useEscapeToClose(open, onClose);
    const swipe = useSwipeToClose(onClose, 'right');

    const trapPanelTab = (event: React.KeyboardEvent<HTMLElement>) => {
        if (event.key !== 'Tab') return;
        const panel = panelRef.current;
        if (!panel) return;
        const focusable = Array.from(panel.querySelectorAll<HTMLElement>(
            'button:not([disabled]), input:not([disabled]), select:not([disabled]), textarea:not([disabled]), a[href], [tabindex]:not([tabindex="-1"])',
        )).filter(element => element.getClientRects().length > 0);
        if (focusable.length === 0) {
            event.preventDefault();
            panel.focus();
            return;
        }
        const first = focusable[0];
        const last = focusable[focusable.length - 1];
        const active = document.activeElement;
        if (event.shiftKey && (active === first || !panel.contains(active))) {
            event.preventDefault();
            last.focus();
        } else if (!event.shiftKey && (active === last || !panel.contains(active))) {
            event.preventDefault();
            first.focus();
        }
    };

    useEffect(() => {
        if (open) setShowAllMembers(false);
    }, [open, channelId]);

    const membersQuery = useQuery({
        queryKey: ['channel-members', channelId],
        queryFn: () => invoke<TeraChannelMember[]>('cmd_get_tera_channel_members', { folderId: channelId }),
        enabled: open,
        staleTime: 60_000,
        retry: 1,
    });

    const counts = useMemo(() => {
        const result: Record<Exclude<FileCategory, 'all'>, number> = {
            video: 0,
            image: 0,
            document: 0,
            audio: 0,
            other: 0,
        };
        for (const file of files) {
            result[getFileCategory(file.name)] += 1;
        }
        return result;
    }, [files]);

    const changeMediaSetting = async (
        mode: ChannelMediaSettings['mode'],
        autoMatch: boolean,
    ) => {
        if (!onMediaSettingsChange || mediaBusy) return;
        setMediaBusy(true);
        try {
            await onMediaSettingsChange(mode, autoMatch);
        } catch (cause) {
            toast.error(`Could not update poster settings: ${String(cause)}`);
        } finally {
            setMediaBusy(false);
        }
    };

    const setupPosterSync = async () => {
        if (!onPosterSyncSetup || posterSyncBusy) return;
        try {
            await onPosterSyncSetup();
            toast.success('Poster sharing enabled in this channel.');
        } catch (cause) {
            toast.error(`Could not set up poster sharing: ${String(cause)}`);
        }
    };

    const publishPosterSync = async () => {
        if (!onPosterSyncPublish || posterSyncBusy) return;
        try {
            await onPosterSyncPublish();
            toast.success('Posters published for every member.');
        } catch (cause) {
            toast.error(`Could not publish posters: ${String(cause)}`);
        }
    };

    if (!open) return null;

    const members = membersQuery.data ?? [];
    const visibleMembers = showAllMembers ? members : members.slice(0, 4);
    const canExpandMembers = members.length > 4;

    const selectCategory = (category: FileCategory) => {
        onSelectCategory(category);
        onClose();
    };

    return (
        <div className="tr-side-panel-backdrop fixed inset-0 z-[230] flex justify-end" onClick={onClose}>
            <aside
                {...swipe}
                ref={panelRef}
                tabIndex={-1}
                onKeyDown={trapPanelTab}
                className="tr-side-panel w-full max-w-[390px]"
                onClick={(event) => event.stopPropagation()}
                role="dialog"
                aria-modal="true"
                aria-labelledby="tr-channel-info-title"
            >
                <div className="tr-side-panel__header sticky top-0 z-10 flex items-center justify-between px-5 py-4">
                    <div className="min-w-0">
                        <h2 id="tr-channel-info-title" className="truncate text-base font-semibold text-telegram-text">{channelName}</h2>
                        <p className="mt-0.5 text-xs font-medium text-telegram-subtext">
                            {role === 'owner' ? 'Owner' : 'Member'}
                        </p>
                    </div>
                    <button
                        type="button"
                        onClick={onClose}
                        className="tr-modal-close"
                        aria-label="Close channel info"
                        autoFocus
                    >
                        <X className="h-4 w-4" />
                    </button>
                </div>

                <div className="space-y-6 p-5">
                    <section>
                        <div className="mb-3 flex items-center gap-2">
                            <Users className="h-4 w-4 text-telegram-subtext" />
                            <h3 className="text-sm font-semibold text-telegram-text">
                                Members{membersQuery.isSuccess ? ' · ' + members.length : ''}
                            </h3>
                        </div>

                        {membersQuery.isLoading ? (
                            <div className="space-y-2">
                                {[0, 1, 2].map((key) => (
                                    <div key={key} className="h-11 animate-pulse rounded-xl bg-telegram-hover/60" />
                                ))}
                            </div>
                        ) : membersQuery.isError ? (
                            <div className="tr-modal-note">
                                Member list isn’t available for this account.
                            </div>
                        ) : members.length === 0 ? (
                            <div className="tr-modal-note">
                                No members found.
                            </div>
                        ) : (
                            <div className="space-y-1">
                                {visibleMembers.map((member, index) => (
                                    <div
                                        key={(member.username ?? member.display_name) + '-' + index}
                                        className="tr-side-panel-row flex min-w-0 items-center gap-3 px-2.5 py-2"
                                    >
                                        <div className="grid h-9 w-9 shrink-0 place-items-center rounded-full bg-telegram-primary/10 text-sm font-semibold text-telegram-primary">
                                            {member.display_name.trim().charAt(0).toUpperCase() || '?'}
                                        </div>
                                        <div className="min-w-0">
                                            <div className="truncate text-sm font-medium text-telegram-text">
                                                {member.display_name}
                                            </div>
                                            {member.username && (
                                                <div className="truncate text-xs text-telegram-subtext">
                                                    @{member.username}
                                                </div>
                                            )}
                                        </div>
                                    </div>
                                ))}

                                {canExpandMembers && (
                                    <button
                                        type="button"
                                        onClick={() => setShowAllMembers((value) => !value)}
                                        className="mt-1 flex w-full items-center justify-center gap-1.5 rounded-xl py-2 text-xs font-medium text-telegram-primary transition hover:bg-telegram-hover"
                                    >
                                        {showAllMembers ? 'Show less' : 'Show more · ' + (members.length - 4)}
                                        <ChevronDown className={'h-3.5 w-3.5 transition-transform ' + (showAllMembers ? 'rotate-180' : '')} />
                                    </button>
                                )}
                            </div>
                        )}
                    </section>

                    {showCategoryFilters && (
                        <section>
                            <button
                                type="button"
                                onClick={() => selectCategory('all')}
                                className={'tr-side-panel-row mb-1 flex w-full items-center justify-between px-3 py-2.5 text-left ' + (activeCategory === 'all' ? 'tr-side-panel-row--active' : '')}
                            >
                                <span className="flex items-center gap-2 text-sm font-semibold text-telegram-text">
                                    <Files className="h-4 w-4 text-telegram-subtext" />
                                    Files
                                </span>
                                <span className="text-xs font-medium text-telegram-subtext">{files.length}</span>
                            </button>

                            <div className="space-y-1">
                                {categoryRows.map(({ key, label, icon: Icon }) => (
                                    <button
                                        key={key}
                                        type="button"
                                        onClick={() => selectCategory(key)}
                                        className={'tr-side-panel-row flex w-full items-center justify-between px-3 py-2.5 text-left ' + (activeCategory === key ? 'tr-side-panel-row--active' : '')}
                                    >
                                        <span className="flex items-center gap-2 text-sm text-telegram-text">
                                            <Icon className="h-4 w-4 text-telegram-subtext" />
                                            {label}
                                        </span>
                                        <span className="text-xs font-medium text-telegram-subtext">{counts[key]}</span>
                                    </button>
                                ))}
                            </div>
                        </section>
                    )}

                    {postersEnabled && role === 'owner' && (
                        <section className="space-y-3 border-t border-telegram-border pt-4">
                            <div className="flex items-center gap-2">
                                <Clapperboard className="h-4 w-4 text-telegram-subtext" />
                                <h3 className="text-sm font-semibold text-telegram-text">Movie posters</h3>
                            </div>
                            <p className="text-xs leading-relaxed text-telegram-subtext">
                                Poster metadata and custom images are stored as technical messages in this Telegram channel and excluded from TeraRelay’s file list. Your media files are never changed.
                            </p>

                            <label className="block">
                                <span className="mb-1 block text-xs font-medium text-telegram-subtext">Channel type</span>
                                <select
                                    value={mediaSettings?.mode ?? 'mixed'}
                                    disabled={mediaBusy || !mediaSettings}
                                    onChange={(event) => {
                                        const mode = event.target.value as ChannelMediaSettings['mode'];
                                        void changeMediaSetting(
                                            mode,
                                            mode === 'personal' ? false : (mediaSettings?.autoMatch ?? true),
                                        );
                                    }}
                                    className="tr-modal-input w-full"
                                    aria-label="Channel movie poster mode"
                                >
                                    <option value="movies">Movies &amp; TV</option>
                                    <option value="mixed">Mixed</option>
                                    <option value="personal">Personal</option>
                                </select>
                            </label>

                            <label className="tr-setting-row flex items-center justify-between gap-3 p-3">
                                <span className="min-w-0">
                                    <span className="block text-sm font-medium text-telegram-text">Fetch posters automatically</span>
                                    <span className="block text-xs text-telegram-subtext">
                                        Runs for Movies &amp; TV and Mixed channels. Personal channels stay untouched.
                                    </span>
                                </span>
                                <input
                                    type="checkbox"
                                    checked={mediaSettings?.autoMatch ?? false}
                                    disabled={mediaBusy || !mediaSettings || mediaSettings?.mode === 'personal'}
                                    onChange={(event) => {
                                        void changeMediaSetting(
                                            mediaSettings?.mode ?? 'movies',
                                            event.target.checked,
                                        );
                                    }}
                                    className="h-4 w-4 shrink-0 accent-current text-telegram-primary"
                                    aria-label="Fetch posters automatically"
                                />
                            </label>

                            <button
                                type="button"
                                disabled={postersBusy || !onFetchPosters}
                                onClick={onFetchPosters}
                                className="tr-button tr-button--secondary tr-button--sm w-full"
                            >
                                {postersBusy ? <RefreshCw className="h-3.5 w-3.5 animate-spin" /> : <Sparkles className="h-3.5 w-3.5" />}
                                Fetch posters for this channel
                            </button>

                            <div className="space-y-2 rounded-lg border border-telegram-border p-3">
                                <div className="flex items-center gap-2">
                                    <Share2 className="h-4 w-4 text-telegram-subtext" />
                                    <h4 className="text-xs font-semibold text-telegram-text">Share with members</h4>
                                </div>
                                {posterSyncStatus?.configured ? (
                                    <>
                                        <p className="text-xs leading-relaxed text-telegram-subtext">
                                            {posterSyncBusy
                                                ? 'Publishing the latest posters…'
                                                : posterSyncStatus.state === 'partial'
                                                ? 'Some custom poster images are unavailable on this device; TeraRelay will retry automatically.'
                                                : (posterSyncError || posterSyncStatus.lastError)
                                                    ? 'The latest poster changes could not be published.'
                                                    : posterSyncStatus.channelLocal
                                                        ? (posterSyncStatus.state === 'synced'
                                                            ? `Synced at revision ${posterSyncStatus.revision} · ${posterSyncStatus.itemCount} poster${posterSyncStatus.itemCount === 1 ? '' : 's'}.`
                                                            : `Sharing enabled in this channel · ${posterSyncStatus.itemCount} poster${posterSyncStatus.itemCount === 1 ? '' : 's'}.`)
                                                        : 'Legacy poster storage detected. Publishing will migrate posters into this channel.'}
                                        </p>
                                        <button
                                            type="button"
                                            disabled={posterSyncBusy || !onPosterSyncPublish}
                                            onClick={() => void publishPosterSync()}
                                            className="tr-button tr-button--secondary tr-button--sm w-full"
                                        >
                                            {posterSyncBusy ? <RefreshCw className="h-3.5 w-3.5 animate-spin" /> : <Sparkles className="h-3.5 w-3.5" />}
                                            {posterSyncStatus.channelLocal
                                                ? 'Publish current posters'
                                                : 'Migrate & publish posters'}
                                        </button>
                                    </>
                                ) : (
                                    <>
                                        <p className="text-xs leading-relaxed text-telegram-subtext">
                                            No extra Telegram channel or invite is needed. TeraRelay stores the shared poster snapshot and custom poster images here, where members already have access.
                                        </p>
                                        <button
                                            type="button"
                                            disabled={posterSyncBusy || !onPosterSyncSetup}
                                            onClick={() => void setupPosterSync()}
                                            className="tr-button tr-button--primary tr-button--sm w-full"
                                        >
                                            {posterSyncBusy ? <RefreshCw className="h-3.5 w-3.5 animate-spin" /> : <Share2 className="h-3.5 w-3.5" />}
                                            Enable poster sharing
                                        </button>
                                    </>
                                )}
                                {(posterSyncError || posterSyncStatus?.lastError) && (
                                    <p className={posterSyncStatus?.state === 'partial' ? 'text-xs text-amber-400' : 'text-xs text-red-400'} role="alert">
                                        {posterSyncError || posterSyncStatus?.lastError}
                                    </p>
                                )}
                            </div>
                        </section>
                    )}

                    {postersEnabled && role === 'member' && posterSyncStatus?.configured && (
                        <section className="space-y-2 border-t border-telegram-border pt-4">
                            <div className="flex items-center gap-2">
                                <Share2 className="h-4 w-4 text-telegram-subtext" />
                                <h3 className="text-sm font-semibold text-telegram-text">Shared posters</h3>
                            </div>
                            <p className="text-xs leading-relaxed text-telegram-subtext">
                                {posterSyncStatus.state === 'partial'
                                    ? 'Some custom poster images are unavailable on this device; TeraRelay will retry automatically.'
                                    : (posterSyncError || posterSyncStatus.lastError)
                                        ? 'Could not refresh shared posters. Existing posters remain available; retry to check for updates.'
                                        : posterSyncStatus.state === 'synced'
                                            ? `Up to date at revision ${posterSyncStatus.revision}.`
                                            : 'Waiting for the owner to publish the latest posters.'}
                            </p>
                            {(posterSyncError || posterSyncStatus.lastError) && (
                                <p className={posterSyncStatus.state === 'partial' ? 'text-xs text-amber-400' : 'text-xs text-red-400'} role="alert">
                                    {posterSyncError || posterSyncStatus.lastError}
                                </p>
                            )}
                            <button
                                type="button"
                                disabled={posterSyncBusy || !onPosterSyncRetry}
                                onClick={onPosterSyncRetry}
                                className="tr-button tr-button--secondary tr-button--sm w-full"
                            >
                                {posterSyncBusy ? <RefreshCw className="h-3.5 w-3.5 animate-spin" /> : <RefreshCw className="h-3.5 w-3.5" />}
                                Refresh shared posters
                            </button>
                        </section>
                    )}

                    {role === 'owner' && onInvite && (
                        <section className="border-t border-telegram-border pt-4">
                            <button
                                type="button"
                                onClick={onInvite}
                                className="tr-button tr-button--primary tr-button--md w-full"
                            >
                                <UserPlus className="h-4 w-4" />
                                Invite member
                            </button>
                        </section>
                    )}
                </div>
            </aside>
        </div>
    );
}
