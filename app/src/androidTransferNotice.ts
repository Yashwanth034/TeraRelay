import { formatBytes } from './utils';

export interface AndroidTransferNotice {
    active: boolean;
    title: string;
    body: string;
    progress: number;
    paused: boolean;
}

const ACTIVE = new Set(['pending', 'pausing', 'paused', 'downloading', 'uploading']);

/** One collapsed notification for the whole upload or download queue. */
export function androidTransferNotice(
    kind: 'Download' | 'Upload',
    items: Array<{
        status: string;
        name: string;
        progress?: number;
        done?: number;
        total?: number;
        speed?: number;
    }>,
): AndroidTransferNotice {
    const active = items.filter(item => ACTIVE.has(item.status));
    if (active.length === 0) {
        return { active: false, title: kind, body: '', progress: 0, paused: false };
    }
    const current = active.find(item => item.status === 'downloading' || item.status === 'uploading') ?? active[0];
    const done = Math.max(0, current.done ?? 0);
    const total = Math.max(0, current.total ?? 0);
    const left = total > done ? total - done : 0;
    const percent = typeof current.progress === 'number'
        ? Math.max(0, Math.min(100, Math.round(current.progress)))
        : -1;
    const waiting = Math.max(0, active.length - 1);
    const paused = active.every(item => item.status === 'paused' || item.status === 'pausing');
    const details = [
        current.name,
        percent >= 0 ? `${percent}%` : '',
        total > 0 ? `${formatBytes(done)} of ${formatBytes(total)}` : '',
        left > 0 ? `${formatBytes(left)} left` : '',
        current.speed ? `${formatBytes(current.speed)}/s` : '',
        waiting > 0 ? `${waiting} more file${waiting === 1 ? '' : 's'}` : '',
    ].filter(Boolean);
    return {
        active: true,
        title: active.length > 1 ? `${kind}ing ${active.length} files` : `${kind}ing`,
        body: details.join(' · '),
        progress: percent,
        paused,
    };
}
