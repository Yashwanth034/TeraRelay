import type { MediaFileRefPayload, TelegramFile } from './types';

export function mediaClientKey(file: TelegramFile, folderId: number | null): string {
    if (file.stack_id) return `stack:${file.stack_id}`;
    if (file.logical_file_id) return `lf:${file.logical_file_id}`;
    if (folderId !== null && file.id) return `msg:${folderId}:${file.id}`;
    return `file:${file.id}:${file.name}:${file.size}`;
}

export function toMediaFileRef(file: TelegramFile, folderId: number | null): MediaFileRefPayload {
    return {
        clientKey: mediaClientKey(file, folderId),
        logicalFileId: file.logical_file_id ?? null,
        stackId: file.stack_id ?? null,
        folderId: folderId ?? file.folder_id ?? null,
        messageId: file.id || null,
        name: file.name,
        size: file.size,
    };
}
