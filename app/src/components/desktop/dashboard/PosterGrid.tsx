import { useMemo } from 'react';
import { Download, Film, Folder, MoreVertical } from 'lucide-react';

import type { ChannelFolderNode } from '../../../channelFolderTree';
import type { MediaMetadata, PosterArtworkKind, TelegramFile } from '../../../types';
import { useLazyPosterArtwork } from '../../../hooks/useLazyPosterArtwork';
import { usePosterWindow } from '../../../posterGridWindow';

export interface PosterItem {
    key: string;
    name: string;
    file?: TelegramFile;
    folder?: ChannelFolderNode;
    imageUrl?: string;
    metadata?: MediaMetadata;
    readOnly?: boolean;
}

interface PosterGridProps {
    items: PosterItem[];
    selectedIds: number[];
    previewFiles?: TelegramFile[];
    activeCategoryLabel?: string;
    onFileClick: (event: React.MouseEvent, id: number) => void;
    onDownload: (id: number, name: string) => void;
    onDownloadFolder?: (folder: ChannelFolderNode) => void;
    onPreview: (file: TelegramFile, orderedFiles?: TelegramFile[]) => void;
    onFolderClick?: (folder: ChannelFolderNode) => void;
    onMore?: (event: React.MouseEvent, item: PosterItem) => void;
    onDragStart?: (ids: number[]) => void;
    onDragEnd?: () => void;
    getArtwork?: (mediaKey: string, kind: PosterArtworkKind) => Promise<string>;
    peekArtwork?: (mediaKey: string, kind: PosterArtworkKind) => string;
}

function PosterCardArtwork({
    item,
    getArtwork,
    peekArtwork,
}: {
    item: PosterItem;
    getArtwork?: (mediaKey: string, kind: PosterArtworkKind) => Promise<string>;
    peekArtwork?: (mediaKey: string, kind: PosterArtworkKind) => string;
}) {
    const cached = item.imageUrl
        || (item.metadata && peekArtwork ? peekArtwork(item.metadata.mediaKey, 'poster') : '');
    const artwork = useLazyPosterArtwork<HTMLDivElement>(item.metadata, cached || undefined, getArtwork);

    return (
        <div ref={artwork.ref} className="tr-poster-card__art">
            {artwork.imageUrl ? (
                <img src={artwork.imageUrl} alt="" loading="lazy" decoding="async" onError={artwork.onImageError} />
            ) : (
                <div className="tr-poster-card__placeholder" aria-hidden="true">
                    {item.folder
                        ? <Folder className="h-7 w-7" />
                        : <Film className="h-7 w-7" />}
                </div>
            )}
        </div>
    );
}

export function PosterGrid({
    items,
    selectedIds,
    previewFiles = [],
    activeCategoryLabel,
    onFileClick,
    onDownload,
    onDownloadFolder,
    onPreview,
    onFolderClick,
    onMore,
    onDragStart,
    onDragEnd,
    getArtwork,
    peekArtwork,
}: PosterGridProps) {
    const selected = useMemo(() => new Set(selectedIds), [selectedIds]);
    const posterWindow = usePosterWindow(items.length, 210, 18);

    if (items.length === 0) {
        return (
            <div className="flex min-h-[420px] flex-col items-center justify-center px-6 text-center">
                <div className="mb-4 grid h-14 w-14 place-items-center rounded-2xl border border-telegram-primary/15 bg-telegram-primary/10">
                    <Film className="h-6 w-6 text-telegram-primary" />
                </div>
                <h2 className="text-base font-semibold text-telegram-text">
                    {activeCategoryLabel ? `No ${activeCategoryLabel.toLowerCase()} here` : 'No files yet'}
                </h2>
                <p className="mt-1 max-w-sm text-sm leading-relaxed text-telegram-subtext">
                    Add files to this channel or choose a different category.
                </p>
            </div>
        );
    }

    const { columns } = posterWindow.layout;
    return (
        <div
            ref={posterWindow.hostRef}
            className="tr-poster-grid"
            role="list"
            aria-label="Poster view"
            style={{
                display: 'block',
                position: 'relative',
                height: posterWindow.ready ? posterWindow.virtualizer.getTotalSize() : undefined,
            }}
        >
            {posterWindow.virtualizer.getVirtualItems().map((virtualRow) => {
                const start = virtualRow.index * columns;
                const rowItems = items.slice(start, start + columns);
                return (
                    <div
                        key={virtualRow.key}
                        style={{
                            position: 'absolute',
                            top: 0,
                            left: 0,
                            width: '100%',
                            transform: `translateY(${virtualRow.start}px)`,
                            display: 'grid',
                            gridTemplateColumns: `repeat(${columns}, minmax(0, 1fr))`,
                            gap: 18,
                            paddingBottom: 18,
                        }}
                    >
                        {rowItems.map((item) => (
                            <PosterCard
                                key={item.key}
                                item={item}
                                selected={selected}
                                previewFiles={previewFiles}
                                getArtwork={getArtwork}
                                peekArtwork={peekArtwork}
                                onFileClick={onFileClick}
                                onDownload={onDownload}
                                onDownloadFolder={onDownloadFolder}
                                onPreview={onPreview}
                                onFolderClick={onFolderClick}
                                onMore={onMore}
                                onDragStart={onDragStart}
                                onDragEnd={onDragEnd}
                            />
                        ))}
                    </div>
                );
            })}
        </div>
    );
}

function PosterCard({
    item,
    selected,
    previewFiles,
    getArtwork,
    peekArtwork,
    onFileClick,
    onDownload,
    onDownloadFolder,
    onPreview,
    onFolderClick,
    onMore,
    onDragStart,
    onDragEnd,
}: {
    item: PosterItem;
    selected: Set<number>;
    previewFiles: TelegramFile[];
    getArtwork?: (mediaKey: string, kind: PosterArtworkKind) => Promise<string>;
    peekArtwork?: (mediaKey: string, kind: PosterArtworkKind) => string;
    onFileClick: (event: React.MouseEvent, id: number) => void;
    onDownload: (id: number, name: string) => void;
    onDownloadFolder?: (folder: ChannelFolderNode) => void;
    onPreview: (file: TelegramFile, orderedFiles?: TelegramFile[]) => void;
    onFolderClick?: (folder: ChannelFolderNode) => void;
    onMore?: (event: React.MouseEvent, item: PosterItem) => void;
    onDragStart?: (ids: number[]) => void;
    onDragEnd?: () => void;
}) {
    const file = item.file;
    const folder = item.folder;
    const isFolder = !!folder;
    const isSelected = !!file && selected.has(file.id);

    return (
        <article
            role="listitem"
            className={[
                'tr-poster-card',
                isSelected ? 'tr-poster-card--selected' : '',
            ].filter(Boolean).join(' ')}
            onClick={(event) => {
                if (isFolder && folder) {
                    event.stopPropagation();
                    onFolderClick?.(folder);
                    return;
                }
                if (file) onFileClick(event, file.id);
            }}
            onDoubleClick={() => {
                if (isFolder && folder) onFolderClick?.(folder);
                else if (file) onPreview(file, previewFiles);
            }}
            draggable={!!file}
            onDragStart={(event) => {
                if (!file) return;
                event.dataTransfer.setData('application/x-telegram-file-id', String(file.id));
                event.dataTransfer.setData('application/x-telegram-file-ids', JSON.stringify([file.id]));
                event.dataTransfer.effectAllowed = 'move';
                onDragStart?.([file.id]);
            }}
            onDragEnd={() => onDragEnd?.()}
        >
            <PosterCardArtwork item={item} getArtwork={getArtwork} peekArtwork={peekArtwork} />

            <div className="tr-poster-card__footer">
                <span className="tr-poster-card__name" title={item.name}>
                    {item.name}
                </span>
                <div className="tr-poster-card__actions">
                    <button
                        type="button"
                        onClick={(event) => {
                            event.stopPropagation();
                            if (folder) onDownloadFolder?.(folder);
                            else if (file) onDownload(file.id, file.name);
                        }}
                        title={isFolder ? 'Download folder' : 'Download'}
                        aria-label={isFolder ? `Download ${item.name}` : `Download ${item.name}`}
                    >
                        <Download className="h-3.5 w-3.5" />
                    </button>
                    <button
                        type="button"
                        onClick={(event) => {
                            event.stopPropagation();
                            onMore?.(event, item);
                        }}
                        title={isFolder ? 'Open folder' : 'More actions'}
                        aria-label={isFolder ? `Open ${item.name}` : `More actions for ${item.name}`}
                    >
                        <MoreVertical className="h-3.5 w-3.5" />
                    </button>
                </div>
            </div>
        </article>
    );
}
