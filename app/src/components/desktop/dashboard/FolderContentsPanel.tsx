import { useEffect, useMemo, useState } from 'react';
import {
    Check,
    ChevronDown,
    ChevronRight,
    Download,
    Folder,
    FolderOpen,
    Layers3,
    MoreVertical,
    Trash2,
    X,
} from 'lucide-react';

import type { ChannelFolderNode } from '../../../channelFolderTree';
import type { TelegramFile } from '../../../types';
import { buildFolderPanelEntries } from '../../../folderPanelEntries';
import { collectFolderFiles } from '../../../posterItems';
import { getPremiumFileTitle } from '../../../filePresentation';
import { displayFileName, formatBytes, isVideoFile } from '../../../utils';
import { PremiumFileThumbnail } from '../../shared/PremiumFileThumbnail';
import { RichFileMetaText } from '../../shared/RichFileMetaText';
import { StackedFileRow } from './StackedFileRow';

interface FolderContentsPanelProps {
    folder: ChannelFolderNode;
    activeFolderId: number;
    allFiles: TelegramFile[];
    selectedIds: number[];
    readOnly?: boolean;
    onClose: () => void;
    onFileClick: (event: React.MouseEvent, id: number) => void;
    onToggleSelection: (id: number) => void;
    onDownload: (id: number, name: string) => void;
    onDownloadAll: (files: TelegramFile[]) => Promise<void> | void;
    onPreview: (file: TelegramFile, orderedFiles?: TelegramFile[]) => void;
    onDetails?: (file: TelegramFile) => void;
    onDeleteFolder?: (folder: ChannelFolderNode) => void;
    onMore: (event: React.MouseEvent<HTMLButtonElement>, file: TelegramFile) => void;
}

export function FolderContentsPanel({
    folder,
    activeFolderId,
    allFiles,
    selectedIds,
    readOnly = false,
    onClose,
    onFileClick,
    onToggleSelection,
    onDownload,
    onDownloadAll,
    onPreview,
    onDetails,
    onDeleteFolder,
    onMore,
}: FolderContentsPanelProps) {
    const [collapsedPaths, setCollapsedPaths] = useState<Set<string>>(() => new Set());
    const [collapsedStackIds, setCollapsedStackIds] = useState<Set<string>>(() => new Set());

    useEffect(() => {
        setCollapsedPaths(new Set());
        setCollapsedStackIds(new Set());
    }, [folder.path]);

    const members = useMemo(
        () => collectFolderFiles(folder).filter(file => file.type !== 'folder'),
        [folder],
    );
    const entries = useMemo(
        () => buildFolderPanelEntries(folder, collapsedPaths),
        [folder, collapsedPaths],
    );
    const selectedSet = useMemo(() => new Set(selectedIds), [selectedIds]);
    const selectionMode = selectedIds.length > 0;

    const toggleFolder = (path: string) => {
        setCollapsedPaths((current) => {
            const next = new Set(current);
            if (next.has(path)) next.delete(path);
            else next.add(path);
            return next;
        });
    };

    const renderFile = (file: TelegramFile, depth: number) => {
        const selected = selectedSet.has(file.id);
        const indent = { marginLeft: depth * 10, width: `calc(100% - ${depth * 10}px)` };

        if (file.stack_id && (file.stack_version_count ?? 0) > 1) {
            return (
                <div key={file.logical_file_id || file.id} style={indent}>
                    <StackedFileRow
                        file={file}
                        folderId={activeFolderId}
                        selected={selected}
                        selectionMode={selectionMode}
                        onToggleSelection={() => onToggleSelection(file.id)}
                        expanded={!collapsedStackIds.has(file.stack_id!)}
                        onExpandedChange={(expanded) => {
                            setCollapsedStackIds((current) => {
                                const next = new Set(current);
                                if (expanded) next.delete(file.stack_id!);
                                else next.add(file.stack_id!);
                                return next;
                            });
                        }}
                        onPreview={onPreview}
                        onDetails={onDetails}
                        onDownload={onDownload}
                        onDownloadAll={onDownloadAll}
                        onMore={onMore}
                    />
                </div>
            );
        }

        return (
            <article
                key={file.logical_file_id || file.id}
                role="listitem"
                style={indent}
                onClick={(event) => onFileClick(event, file.id)}
                onDoubleClick={() => onPreview(file, allFiles)}
                className={[
                    'tr-file-row tr-file-card group relative flex items-center gap-2.5 px-2 py-1.5 select-none',
                    selected ? 'tr-file-row--selected' : '',
                ].join(' ')}
            >
                {selectionMode && (
                    <button
                        type="button"
                        onClick={(event) => {
                            event.stopPropagation();
                            onToggleSelection(file.id);
                        }}
                        className={['tr-file-select', selected ? 'tr-file-select--active' : ''].join(' ')}
                        title={selected ? 'Deselect file' : 'Select file'}
                        aria-label={selected ? `Deselect ${displayFileName(file.name)}` : `Select ${displayFileName(file.name)}`}
                    >
                        {selected && <Check className="h-3.5 w-3.5" />}
                    </button>
                )}

                <PremiumFileThumbnail
                    file={file}
                    folderId={activeFolderId}
                    onOpen={isVideoFile(file.name) ? undefined : () => onPreview(file, allFiles)}
                />

                <button
                    type="button"
                    onClick={(event) => {
                        if (isVideoFile(file.name)) return;
                        event.stopPropagation();
                        if (onDetails) onDetails(file);
                        else onPreview(file, allFiles);
                    }}
                    className="min-w-0 flex-1 cursor-pointer text-left"
                >
                    <span className="tr-file-title block truncate text-sm font-semibold text-telegram-text"
                        title={file.stack_name || displayFileName(file.name)}>
                        {getPremiumFileTitle(file)}
                    </span>
                    <span className="tr-file-meta mt-0.5 flex items-center gap-1.5 text-[10px] text-telegram-subtext">
                        <RichFileMetaText file={file} folderId={activeFolderId} />
                        <span className="tr-file-meta-dot">•</span>
                        <span>{formatBytes(file.size)}</span>
                    </span>
                </button>

                <button
                    type="button"
                    onClick={(event) => {
                        event.stopPropagation();
                        onDownload(file.id, file.name);
                    }}
                    className="tr-file-action tr-file-action--primary grid h-7 w-7 shrink-0 place-items-center"
                    title="Download"
                    aria-label={`Download ${file.name}`}
                >
                    <Download className="h-3.5 w-3.5" />
                </button>
                <button
                    type="button"
                    onClick={(event) => {
                        event.stopPropagation();
                        onMore(event, file);
                    }}
                    className="tr-file-action grid h-7 w-7 shrink-0 place-items-center"
                    title="More actions"
                    aria-label={`More actions for ${file.stack_name || file.name}`}
                >
                    <MoreVertical className="h-3.5 w-3.5" />
                </button>
            </article>
        );
    };

    return (
        <aside className="tr-media-details tr-folder-panel" aria-label={`Folder contents for ${folder.name}`}>
            <div className="tr-media-details__head">
                <div className="min-w-0">
                    <div className="tr-media-details__eyebrow">Folder contents</div>
                    <h2 className="tr-media-details__title" title={folder.name}>{folder.name}</h2>
                </div>
                <button
                    type="button"
                    className="tr-media-details__close"
                    onClick={onClose}
                    aria-label="Close folder contents"
                    title="Close"
                >
                    <X />
                </button>
            </div>

            <div className="tr-media-details__preview">
                <div className="tr-folder-panel__icon" aria-hidden="true">
                    <Folder />
                </div>
                <div className="min-w-0">
                    <div className="tr-media-details__identity">Folder</div>
                    <div className="tr-media-details__summary">
                        {folder.file_count} {folder.file_count === 1 ? 'file' : 'files'} · {formatBytes(folder.total_bytes)}
                    </div>
                </div>
            </div>

            <section className="tr-media-details__section tr-folder-panel__section">
                <div className="tr-media-details__section-title">
                    <Layers3 />
                    Episodes & seasons
                    <div className="tr-folder-panel__section-actions">
                        <button
                            type="button"
                            onClick={() => setCollapsedPaths(new Set())}
                            title="Show every episode and season"
                        >
                            Expand all
                        </button>
                        <button
                            type="button"
                            onClick={() => setCollapsedPaths(new Set([folder.path]))}
                            title="Hide everything inside this folder"
                        >
                            Collapse all
                        </button>
                    </div>
                </div>

                {members.length === 0 ? (
                    <div className="tr-media-details__status">This folder is empty.</div>
                ) : (
                    <div
                        className="tr-folder-panel__list tr-native-scroll custom-scrollbar"
                        tabIndex={0}
                        role="list"
                        aria-label={`Files inside ${folder.name}`}
                    >
                        {entries.map((entry) => {
                            if (entry.kind === 'folder') {
                                const collapsed = collapsedPaths.has(entry.folder.path);
                                return (
                                    <div
                                        key={entry.key}
                                        className="tr-folder-panel__group"
                                        style={{ marginLeft: entry.depth * 10, width: `calc(100% - ${entry.depth * 10}px)` }}
                                    >
                                        <button
                                            type="button"
                                            className="tr-folder-panel__folder-toggle"
                                            aria-expanded={!collapsed}
                                            aria-label={`${collapsed ? 'Expand' : 'Collapse'} ${entry.folder.name}, ${entry.folder.file_count} files`}
                                            onClick={() => toggleFolder(entry.folder.path)}
                                        >
                                            {collapsed
                                                ? <ChevronRight className="h-3.5 w-3.5 shrink-0 text-telegram-subtext" />
                                                : <ChevronDown className="h-3.5 w-3.5 shrink-0 text-telegram-subtext" />}
                                            {collapsed
                                                ? <Folder className="h-4 w-4 shrink-0 text-telegram-primary" />
                                                : <FolderOpen className="h-4 w-4 shrink-0 text-telegram-primary" />}
                                            <span className="min-w-0 flex-1 truncate text-xs font-semibold text-telegram-text"
                                                title={entry.folder.name}>
                                                {entry.folder.name}
                                            </span>
                                            <span className="shrink-0 text-[10px] tabular-nums text-telegram-subtext">
                                                {entry.folder.file_count}
                                            </span>
                                        </button>
                                        {!readOnly && onDeleteFolder && entry.folder.directory_id && (
                                            <button
                                                type="button"
                                                className="tr-folder-panel__folder-delete"
                                                title="Delete this folder and all nested files"
                                                aria-label={`Delete folder ${entry.folder.name}`}
                                                onClick={() => onDeleteFolder(entry.folder)}
                                            >
                                                <Trash2 className="h-3.5 w-3.5" />
                                            </button>
                                        )}
                                    </div>
                                );
                            }

                            return renderFile(entry.file, entry.depth);
                        })}
                    </div>
                )}
            </section>

            {members.length > 0 && (
                <section className="tr-media-details__section">
                    <button
                        type="button"
                        className="tr-button tr-button--secondary tr-button--sm"
                        onClick={() => onDownloadAll(members)}
                    >
                        <Download className="h-3.5 w-3.5" />
                        Download all {members.length} {members.length === 1 ? 'file' : 'files'}
                    </button>
                </section>
            )}
        </aside>
    );
}
