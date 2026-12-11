import { type as osType } from '@tauri-apps/plugin-os';
import { writeText } from '@tauri-apps/plugin-clipboard-manager';
import { toast } from 'sonner';

// ── Platform detection ────────────────────────────────────────────────
// Singleton — evaluated once at module load. Uses the Tauri OS plugin
// on native builds, falls back to navigator.userAgent in browser contexts.
export const isAndroidPlatform = ((): boolean => {
  try { return osType() === 'android'; }
  catch { return typeof navigator !== 'undefined' && /android/i.test(navigator.userAgent); }
})();

export const isIOSPlatform = ((): boolean => {
  try { return osType() === 'ios'; }
  catch { return typeof navigator !== 'undefined' && /iphone|ipad|ipod/i.test(navigator.userAgent); }
})();

export const isWindowsPlatform = ((): boolean => {
  try { return osType() === 'windows'; }
  catch { return typeof navigator !== 'undefined' && /windows/i.test(navigator.userAgent); }
})();

export const isMobilePlatform = isAndroidPlatform || isIOSPlatform;

export function formatBytes(bytes: number, decimals = 2) {
    if (!Number.isFinite(bytes) || bytes <= 0) return '0 B';
    const base = 1000;
    const dm = decimals < 0 ? 0 : decimals;
    const units = ['B', 'KB', 'MB', 'GB', 'TB', 'PB'];
    const index = Math.min(Math.floor(Math.log(bytes) / Math.log(base)), units.length - 1);
    const value = bytes / Math.pow(base, index);
    return `${Number.parseFloat(value.toFixed(dm))} ${units[index]}`;
}

export function displayFileName(name?: string) {
    const trimmed = name?.trim();
    return trimmed || 'Unnamed file';
}

export function fileNameFromPath(path?: string) {
    const value = path?.trim();
    if (!value) return 'Unnamed file';
    let end = value.length;
    while (end > 0 && (value[end - 1] === '/' || value[end - 1] === '\\')) end--;
    const normalized = value.slice(0, end);
    const separator = Math.max(normalized.lastIndexOf('/'), normalized.lastIndexOf('\\'));
    return normalized.slice(separator + 1) || value;
}

export function formatCompactTimestamp(value?: string) {
    if (!value) return '';
    const normalized = value.endsWith(' UTC')
        ? value.replace(' ', 'T').replace(' UTC', 'Z')
        : value;
    const date = new Date(normalized);
    if (Number.isNaN(date.getTime())) return '';

    const now = new Date();
    const sameDay =
        date.getFullYear() === now.getFullYear()
        && date.getMonth() === now.getMonth()
        && date.getDate() === now.getDate();

    if (sameDay) {
        return date.toLocaleTimeString([], { hour: 'numeric', minute: '2-digit' });
    }
    if (date.getFullYear() === now.getFullYear()) {
        return date.toLocaleDateString([], { month: 'short', day: 'numeric' });
    }
    return date.toLocaleDateString([], { month: 'short', day: 'numeric', year: 'numeric' });
}

// ── File type classification ────────────────────────────────────────────

const VIDEO_EXTENSIONS = [
    'mp4', 'm4v', 'mov', 'mkv', 'webm', 'ogv', 'ogg', 'avi', 'wmv', 'asf', 'flv',
    'ts', 'mts', 'm2ts', 'mpeg', 'mpg', 'mpe', 'vob', '3gp', '3g2', 'mxf', 'rm', 'rmvb', 'f4v',
] as const;
const AUDIO_EXTENSIONS = ['mp3', 'wav', 'aac', 'flac', 'm4a', 'opus'] as const;
const IMAGE_EXTENSIONS = ['jpg', 'jpeg', 'png', 'gif', 'webp', 'bmp', 'svg', 'heic', 'heif'] as const;
const DOCUMENT_EXTENSIONS = [
    'pdf', 'doc', 'docx', 'txt', 'rtf', 'md',
    'xls', 'xlsx', 'csv', 'ppt', 'pptx', 'key',
    'odt', 'ods', 'odp',
] as const;

export type FileCategory = 'all' | 'video' | 'image' | 'document' | 'audio' | 'other';

const endsWithAny = (name: string, exts: readonly string[]) => {
    const lower = name.toLowerCase();
    return exts.some(ext => lower.endsWith(ext));
};

export const isVideoFile = (name: string) => {
    const lower = name.toLowerCase();
    return VIDEO_EXTENSIONS.some(ext => lower.endsWith(`.${ext}`));
};
export const isAudioFile = (name: string) => endsWithAny(name, AUDIO_EXTENSIONS);
export const isMediaFile = (name: string) => isVideoFile(name) || isAudioFile(name);
export const isImageFile   = (name: string) => endsWithAny(name, IMAGE_EXTENSIONS);
export const isDocumentFile = (name: string) => endsWithAny(name, DOCUMENT_EXTENSIONS);
export const isPdfFile     = (name: string) => name.toLowerCase().endsWith('.pdf');

export function getFileCategory(name: string): Exclude<FileCategory, 'all'> {
    if (isVideoFile(name)) return 'video';
    if (isImageFile(name)) return 'image';
    if (isDocumentFile(name)) return 'document';
    if (isAudioFile(name)) return 'audio';
    return 'other';
}
export const isZipFile     = (name: string) => name.toLowerCase().endsWith('.zip');
export const isRarFile     = (name: string) => name.toLowerCase().endsWith('.rar');
export const isSevenZFile  = (name: string) => name.toLowerCase().endsWith('.7z');
export const isArchiveFile = (name: string) => isZipFile(name) || isRarFile(name) || isSevenZFile(name);

// ── HTML file input fallback for when Tauri dialog open() fails ──────────
// Creates a hidden <input type="file"> element, triggers it, and returns
// a Promise of file paths extracted from the Tauri webview File.path property.

export interface FileDialogFallbackOptions {
  directory?: boolean;
  multiple?: boolean;
}

// ── Retry + HTML fallback wrapper for Tauri dialogs ────────────────────
// Wraps any Tauri dialog call (open/save) with automatic retry + Browser
// Picker fallback on error. Returns the dialog result, or null if cancelled
// or the error was handled (toast shown, retry invoked, etc.).

export async function pickWithFallback<T>(
    dialogFn: () => Promise<T | null>,
    onRetry: () => void,
    options: {
        errorTitle?: string;
        /** If provided, a "Browser Picker" button is shown that calls this function. */
        onBrowserPicker?: () => Promise<T | null>;
    } = {}
): Promise<T | null> {
    try {
        return await dialogFn();
    } catch (err) {
        console.error('Tauri dialog failed:', err);
        const errorTitle = options.errorTitle ?? 'Dialog failed';

        return await new Promise<T | null>((resolve) => {
            let resolved = false;
            let browserPickerClicked = false;
            const done = (val: T | null) => {
                if (resolved) return;
                resolved = true;
                resolve(val);
            };

            const toastOptions: Record<string, unknown> = {
                description: String(err),
                duration: 8000,
                action: {
                    label: 'Retry',
                    onClick: () => {
                        done(null);
                        onRetry();
                    },
                },
                onDismiss: () => {
                    if (!browserPickerClicked) done(null);
                },
                onAutoClose: () => {
                    if (!browserPickerClicked) done(null);
                },
            };

            if (options.onBrowserPicker) {
                toastOptions.cancel = {
                    label: 'Browser Picker',
                    onClick: async () => {
                        browserPickerClicked = true;
                        const result = await options.onBrowserPicker!();
                        done(result);
                    },
                };
            }

            toast.error(errorTitle, toastOptions as Parameters<typeof toast.error>[1]);
        });
    }
}

// ── Clipboard utility ────────────────────────────────────────────────
// Uses Tauri's clipboard plugin on desktop (bypasses the user-gesture
// requirement that breaks navigator.clipboard.writeText after an await).
// On platforms where the plugin isn't available, falls back to the
// Web Clipboard API.
export async function copyToClipboard(text: string): Promise<void> {
    try {
        await writeText(text);
    } catch {
        // Fallback to Web API (works on mobile or if plugin not initialized)
        await navigator.clipboard.writeText(text);
    }
}

// ── Native Share API helper ────────────────────────────────────────────
// Attempts navigator.share (Android/iOS share sheet). Falls back to
// clipboard copy if not available or if sharing fails.
export async function nativeShareOrCopy(
    name: string,
    sizeStr: string,
    link: string,
    onCopy?: (link: string) => Promise<void> | void
): Promise<void> {
    const canShare = typeof navigator !== 'undefined' && typeof navigator.share === 'function';
    if (canShare) {
        try {
            await navigator.share({
                title: `Shared file: ${name}`,
                text: `Download "${name}" (${sizeStr}) via TeraRelay`,
                url: link,
            });
            return;
        } catch (e: unknown) {
            // Cancelling the native share sheet must not silently copy a link.
            if (e && typeof e === 'object' && 'name' in e && e.name === 'AbortError') return;
        }
    }
    try {
        // A rejected clipboard permission request must never display success.
        if (onCopy) await onCopy(link);
        else await copyToClipboard(link);
        toast.success('Link copied to clipboard');
    } catch {
        toast.error('Could not copy share link. Select and copy it manually.');
    }
}

export function showFileDialogFallback(options: FileDialogFallbackOptions = {}): Promise<string[]> {
  return new Promise((resolve) => {
    const input = document.createElement('input');
    input.type = 'file';
    input.multiple = options.multiple ?? true;

    if (options.directory) {
      input.setAttribute('webkitdirectory', '');
      input.setAttribute('directory', '');
    }

    let focusTimeout: ReturnType<typeof setTimeout> | undefined;
    let resolved = false;

    // Clean up all listeners, timeouts, and DOM elements
    const cleanup = () => {
      window.removeEventListener('focus', onFocus);
      if (focusTimeout) clearTimeout(focusTimeout);
      input.remove();
    };

    // Resolve once and clean up (prevents double-resolve from onchange + focus paths)
    const finish = (paths: string[]) => {
      if (resolved) return;
      resolved = true;
      cleanup();
      resolve(paths);
    };

    input.onchange = () => {
      const paths: string[] = [];
      if (input.files) {
        for (let i = 0; i < input.files.length; i++) {
          const path = (input.files[i] as any).path as string | undefined;
          if (path && typeof path === 'string' && path.length > 0) {
            paths.push(path);
          }
        }
      }
      finish(paths);
    };

    // Detect cancellation by watching for window focus return.
    // When a native file dialog closes (select or cancel), the window regains focus.
    const onFocus = () => {
      window.removeEventListener('focus', onFocus);
      focusTimeout = setTimeout(() => {
        // If input is still in the DOM, onchange never fired → user cancelled
        if (input.parentNode) {
          finish([]);
        }
      }, 300);
    };
    window.addEventListener('focus', onFocus);

    // Append to body (hidden) and click to trigger the native dialog
    input.style.display = 'none';
    document.body.appendChild(input);
    input.click();
  });
}

export function sanitizeFilename(name: string, windows = isWindowsPlatform): string {
    let safe = name
        .replace(/[<>:"/\\|?*\x00-\x1F]/g, '_')
        .trim()
        .replace(/^\.+|\.+$/g, '');
    if (!safe) return 'file';

    if (windows) {
        let bounded = '';
        let utf16Length = 0;
        for (const character of safe) {
            if (utf16Length + character.length > 240) break;
            bounded += character;
            utf16Length += character.length;
        }
        safe = bounded.replace(/[ .]+$/g, '') || 'file';
        const deviceStem = safe.split('.', 1)[0].replace(/[ .]+$/g, '');
        if (/^(?:CON|PRN|AUX|NUL|CONIN\$|CONOUT\$|COM[1-9¹²³]|LPT[1-9¹²³])$/i.test(deviceStem)) {
            safe = `_${safe}`;
        }
    }
    return safe;
}

// ── Drag ghost utility ────────────────────────────────────────────────
// Creates a mini card-like element for use with dataTransfer.setDragImage()
// during HTML5 drag operations. Uses inline styles (not Tailwind classes)
// since dynamic elements aren't scanned by the JIT compiler.

export function createDragGhost(name: string, isFolder?: boolean, count?: number): HTMLElement {
    const ghost = document.createElement('div');
    ghost.style.position = 'fixed';
    ghost.style.left = '-9999px';
    ghost.style.top = '-9999px';
    ghost.style.pointerEvents = 'none';
    ghost.style.zIndex = '9999';
    ghost.style.display = 'flex';
    ghost.style.alignItems = 'center';
    ghost.style.gap = '8px';
    ghost.style.padding = '8px 12px';
    ghost.style.background = 'rgba(30,30,35,0.95)';
    ghost.style.border = '1px solid rgba(0,136,204,0.4)';
    ghost.style.borderRadius = '8px';
    ghost.style.boxShadow = '0 4px 16px rgba(0,0,0,0.3)';
    ghost.style.maxWidth = '220px';

    // Icon indicator
    const icon = document.createElement('span');
    icon.style.flexShrink = '0';
    icon.style.fontSize = '16px';
    icon.textContent = isFolder ? '📁' : '📄';
    ghost.appendChild(icon);

    // Filename
    const label = document.createElement('span');
    label.style.fontSize = '12px';
    label.style.fontWeight = '500';
    label.style.color = '#e4e4e7';
    label.style.whiteSpace = 'nowrap';
    label.style.overflow = 'hidden';
    label.style.textOverflow = 'ellipsis';
    label.textContent = name;
    ghost.appendChild(label);

    // Count badge — shown when moving multiple files
    if (count && count > 1) {
        const badge = document.createElement('span');
        badge.style.flexShrink = '0';
        badge.style.marginLeft = '2px';
        badge.style.padding = '2px 6px';
        badge.style.background = 'rgba(0,136,204,0.85)';
        badge.style.color = '#fff';
        badge.style.fontSize = '10px';
        badge.style.fontWeight = '700';
        badge.style.borderRadius = '10px';
        badge.style.lineHeight = '1.2';
        badge.style.minWidth = '18px';
        badge.style.textAlign = 'center';
        badge.textContent = String(count);
        ghost.appendChild(badge);
    }

    document.body.appendChild(ghost);
    return ghost;
}

