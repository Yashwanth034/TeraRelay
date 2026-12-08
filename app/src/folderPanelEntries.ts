import type { ChannelFolderNode } from './channelFolderTree.ts';
import type { TelegramFile } from './types.ts';

export type FolderPanelEntry =
    | {
        kind: 'folder';
        key: string;
        folder: ChannelFolderNode;
        depth: number;
    }
    | {
        kind: 'file';
        key: string;
        file: TelegramFile;
        depth: number;
    };

/**
 * Flatten a folder tree into the rows shown in the folder side panel. Nested
 * seasons and their episodes are expanded by default; only paths listed in
 * `collapsedPaths` hide their children.
 */
export function buildFolderPanelEntries(
    root: ChannelFolderNode,
    collapsedPaths: ReadonlySet<string> = new Set(),
): FolderPanelEntry[] {
    const entries: FolderPanelEntry[] = [];

    const visit = (folder: ChannelFolderNode, depth: number) => {
        entries.push({
            kind: 'folder',
            key: `folder:${folder.path}`,
            folder,
            depth,
        });
        if (collapsedPaths.has(folder.path)) return;

        for (const file of folder.files) {
            entries.push({
                kind: 'file',
                key: `file:${folder.path}:${file.logical_file_id || file.id}`,
                file,
                depth: depth + 1,
            });
        }
        for (const child of folder.folders) {
            visit(child, depth + 1);
        }
    };

    visit(root, 0);
    return entries;
}
