import { useRef, type PointerEvent } from 'react';

type SwipeAxis = 'down' | 'left' | 'right';

/**
 * Close a panel with a swipe so the X button is not the only way out.
 * Down-swipes wait until the panel's own scroller is at the top, so a
 * normal scroll does not dismiss it.
 */
export function useSwipeToClose(onClose: () => void, axis: SwipeAxis = 'down') {
    const start = useRef<{ x: number; y: number; id: number; scrollTop: number } | null>(null);

    const onPointerDown = (event: PointerEvent<HTMLElement>) => {
        if (event.pointerType === 'mouse' && event.button !== 0) return;
        const target = event.target as HTMLElement | null;
        if (target?.closest('button, a, input, textarea, select, option, label')) return;
        const panel = event.currentTarget;
        const nested = panel.querySelector<HTMLElement>('.tr-mobile-sheet__content, .tr-settings-body');
        start.current = {
            x: event.clientX,
            y: event.clientY,
            id: event.pointerId,
            scrollTop: nested?.scrollTop ?? panel.scrollTop,
        };
    };

    const onPointerUp = (event: PointerEvent<HTMLElement>) => {
        const origin = start.current;
        start.current = null;
        if (!origin || origin.id !== event.pointerId) return;
        const dx = event.clientX - origin.x;
        const dy = event.clientY - origin.y;
        if (axis === 'down' && dy > 88 && dy > Math.abs(dx) * 1.2 && origin.scrollTop <= 2) {
            onClose();
        } else if (axis === 'left' && dx < -88 && Math.abs(dx) > Math.abs(dy) * 1.2) {
            onClose();
        } else if (axis === 'right' && dx > 88 && dx > Math.abs(dy) * 1.2) {
            onClose();
        }
    };

    const onPointerCancel = () => {
        start.current = null;
    };

    return { onPointerDown, onPointerUp, onPointerCancel };
}
