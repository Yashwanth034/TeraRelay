import { invoke } from '@tauri-apps/api/core';

const FILE_PAGE_SIZE = 400;

export interface ChannelFileRecord {
    id: number;
    name: string;
    size: number;
    icon_type: string;
    folder_id: number | null;
    created_at: string;
    mime_type?: string;
    file_ext?: string;
    is_split?: boolean;
    logical_file_id?: string;
    stack_id?: string;
    stack_name?: string;
    stack_version_count?: number;
    stack_label?: string;
}

/** Poster-sync bookkeeping stays in the channel. It is not a user file. */
export function isHiddenSyncFile(name: string): boolean {
    const trimmed = name.trim();
    return trimmed.startsWith('TRP1:')
        || trimmed.startsWith('.terarelay-posters')
        || trimmed === '.terarelay-view.json'
        || trimmed === '.terarelay-shared-views.json';
}

interface FileListingPage {
    files: ChannelFileRecord[];
    offset: number;
    total: number;
}

/**
 * Read a channel in pages. Later pages are reported through `onPage` so a
 * large channel can appear before the last page arrives.
 */
export async function loadChannelFilePages<T>(
    folderId: number | null,
    mapFile: (file: ChannelFileRecord) => T,
    onPage?: (files: T[], done: boolean) => void,
): Promise<T[]> {
    const first = await invoke<FileListingPage>('cmd_get_files_page', {
        folderId,
        offset: 0,
        limit: FILE_PAGE_SIZE,
    });
    let all = first.files.filter((file) => !isHiddenSyncFile(file.name)).map(mapFile);
    let offset = first.files.length;
    const total = first.total;
    onPage?.(all.slice(), offset >= total || first.files.length === 0);
    while (offset < total) {
        const page = await invoke<FileListingPage>('cmd_get_files_page', {
            folderId,
            offset,
            limit: FILE_PAGE_SIZE,
        });
        if (page.files.length === 0) break;
        all = all.concat(page.files.filter((file) => !isHiddenSyncFile(file.name)).map(mapFile));
        offset += page.files.length;
        onPage?.(all.slice(), offset >= page.total);
    }
    return all;
}
