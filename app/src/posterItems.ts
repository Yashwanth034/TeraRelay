import { buildChannelTimeline } from './channelFolderTree.ts';
import { mediaClientKey } from './mediaKeys.ts';
import type { ChannelFolderNode } from './channelFolderTree.ts';
import type { PosterItem } from './components/desktop/dashboard/PosterGrid.tsx';
import type { MediaMetadata, TelegramFile } from './types.ts';

interface BuildPosterItemsOptions {
    folders: ChannelFolderNode[];
    looseFiles: TelegramFile[];
    metadataByKey: Record<string, MediaMetadata>;
    artworkByKey: Record<string, string>;
    folderId: number | null;
    readOnly?: boolean;
}

/** Every file in a folder subtree, including files inside nested seasons. */
export function collectFolderFiles(folder: ChannelFolderNode): TelegramFile[] {
    return [
        ...folder.files,
        ...folder.folders.flatMap(child => collectFolderFiles(child)),
    ];
}

function metadataForFile(
    file: TelegramFile,
    folderId: number | null,
    metadataByKey: Record<string, MediaMetadata>,
): MediaMetadata | undefined {
    return metadataByKey[mediaClientKey(file, folderId)];
}

interface StackPosterOverridesOptions {
    files: TelegramFile[];
    stackFiles: TelegramFile[];
    metadataByKey: Record<string, MediaMetadata>;
    artworkByKey: Record<string, string>;
    folderId: number | null;
}

/**
 * A version stack is one poster card, but a custom poster can be attached to
 * any member of that stack. Promote the member's custom match to the stack
 * header so the shared poster is visible in the mobile poster grid.
 */
export function stackPosterOverrides({
    files,
    stackFiles,
    metadataByKey,
    artworkByKey,
    folderId,
}: StackPosterOverridesOptions): {
    metadataByKey: Record<string, MediaMetadata>;
    artworkByKey: Record<string, string>;
} {
    if (!files.some(file => file.stack_id) || !stackFiles.some(file => file.stack_id)) {
        return { metadataByKey, artworkByKey };
    }
    const nextMetadata = { ...metadataByKey };
    const nextArtwork = { ...artworkByKey };
    const membersByStackId = new Map<string, TelegramFile[]>();
    // Stack members are loaded as ordinary logical files for poster purposes so
    // custom posters attached to one version keep their own `lf:` identity.
    const memberKeyFor = (member: TelegramFile) => member.logical_file_id
        ? `lf:${member.logical_file_id}`
        : mediaClientKey({ ...member, stack_id: undefined }, folderId);
    for (const member of stackFiles) {
        if (!member.stack_id) continue;
        const members = membersByStackId.get(member.stack_id) ?? [];
        members.push(member);
        membersByStackId.set(member.stack_id, members);
    }

    for (const file of files) {
        if (!file.stack_id) continue;
        const members = membersByStackId.get(file.stack_id) ?? [];
        const customMember = members.find(member => metadataByKey[memberKeyFor(member)]?.matchState === 'custom');
        if (!customMember) continue;
        const memberKey = memberKeyFor(customMember);
        const headerKey = mediaClientKey(file, folderId);
        nextMetadata[headerKey] = metadataByKey[memberKey];
        const artwork = artworkByKey[`${memberKey}:poster`]
            || artworkByKey[`${memberKey}:posterLarge`];
        if (artwork) {
            nextArtwork[`${headerKey}:poster`] = artwork;
            nextArtwork[`${headerKey}:posterLarge`] = artwork;
        }
    }
    return { metadataByKey: nextMetadata, artworkByKey: nextArtwork };
}

/** How many poster cards fit on one virtual row for a measured container width. */
export function posterRowLayout(width: number, itemCount: number, minColumn: number, gap: number) {
    const safeWidth = Math.max(0, width);
    const columns = Math.max(1, Math.floor((safeWidth + gap) / (minColumn + gap)));
    const columnWidth = Math.max(1, (safeWidth - gap * (columns - 1)) / columns);
    // Art is 2:3, then the name row, then a gap so the next row does not touch it.
    const rowHeight = Math.ceil(columnWidth * 1.5 + 48 + gap);
    const rowCount = itemCount <= 0 ? 0 : Math.ceil(itemCount / columns);
    return { columns, columnWidth, rowHeight, rowCount };
}

function artworkForMetadata(
    metadata: MediaMetadata | undefined,
    artworkByKey: Record<string, string>,
): string | undefined {
    if (!metadata) return undefined;
    return artworkByKey[`${metadata.mediaKey}:poster`]
        || artworkByKey[`${metadata.mediaKey}:posterLarge`];
}

/**
 * Collapse each uploaded folder into a single poster card. Folder contents stay
 * available through the folder panel; only loose files get their own cards.
 */
export function buildPosterItems({
    folders,
    looseFiles,
    metadataByKey,
    artworkByKey,
    folderId,
    readOnly = false,
}: BuildPosterItemsOptions): PosterItem[] {
    const timeline = buildChannelTimeline(folders, looseFiles);

    return timeline.flatMap((entry): PosterItem[] => {
        if (entry.kind === 'folder') {
            const folder = entry.folder;
            const artworkFile = collectFolderFiles(folder).find(file => {
                const metadata = metadataForFile(file, folderId, metadataByKey);
                return Boolean(
                    artworkForMetadata(metadata, artworkByKey)
                    || metadata?.posterPath
                    || metadata?.matchState === 'custom',
                );
            });
            const folderMetadata = artworkFile
                ? metadataForFile(artworkFile, folderId, metadataByKey)
                : undefined;
            return [{
                key: `poster-folder-${entry.key}`,
                name: folder.name,
                folder,
                imageUrl: artworkForMetadata(folderMetadata, artworkByKey),
                metadata: folderMetadata,
                readOnly,
            }];
        }

        const file = entry.file;
        if (file.type === 'folder') return [];
        const metadata = metadataForFile(file, folderId, metadataByKey);
        return [{
            key: `poster-file-${entry.key}`,
            name: file.name,
            file,
            imageUrl: artworkForMetadata(metadata, artworkByKey),
            metadata,
            readOnly,
        }];
    });
}
