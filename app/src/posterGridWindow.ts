import { useLayoutEffect, useRef, useState } from 'react';
import { useVirtualizer } from '@tanstack/react-virtual';

import { posterRowLayout } from './posterItems';

function scrollParent(node: HTMLElement | null): HTMLElement | null {
    let current = node?.parentElement ?? null;
    while (current) {
        const overflow = getComputedStyle(current).overflowY;
        if (overflow === 'auto' || overflow === 'scroll') return current;
        current = current.parentElement;
    }
    return document.scrollingElement instanceof HTMLElement ? document.scrollingElement : null;
}

/** Window a poster grid by row so only the cards near the viewport are mounted. */
export function usePosterWindow(itemCount: number, minColumn: number, gap: number, align: 'start' | 'end' = 'end') {
    const hostRef = useRef<HTMLDivElement>(null);
    const [width, setWidth] = useState(0);
    const [scrollElement, setScrollElement] = useState<HTMLElement | null>(null);

    useLayoutEffect(() => {
        const host = hostRef.current;
        if (!host) return;
        setScrollElement(scrollParent(host));
        const measure = () => setWidth(host.clientWidth);
        measure();
        const observer = new ResizeObserver(measure);
        observer.observe(host);
        return () => observer.disconnect();
        // Re-measure when the grid mounts after the channel's files arrive.
        // The first paint is often the empty state, and a one-time effect
        // would never see the poster element.
    }, [itemCount]);

    const layout = posterRowLayout(width, itemCount, minColumn, gap);
    const virtualizer = useVirtualizer({
        count: width > 0 ? layout.rowCount : 0,
        getScrollElement: () => scrollElement,
        estimateSize: () => layout.rowHeight,
        overscan: 3,
    });
    const followEnd = useRef(align === 'end');
    const ignoreScroll = useRef(false);
    const virtualizerRef = useRef(virtualizer);
    virtualizerRef.current = virtualizer;

    useLayoutEffect(() => {
        if (!scrollElement) return;
        const onScroll = () => {
            if (ignoreScroll.current) return;
            const distance = scrollElement.scrollHeight - scrollElement.scrollTop - scrollElement.clientHeight;
            followEnd.current = distance < 80;
        };
        scrollElement.addEventListener('scroll', onScroll, { passive: true });
        return () => scrollElement.removeEventListener('scroll', onScroll);
    }, [scrollElement]);

    // Desktop opens on the newest row. The phone stays at the top so the
    // category chips stay reachable. Scroll through the virtualizer itself
    // so the rows it draws are the ones actually in view. Setting scrollTop
    // before the grid has a height leaves the viewport on empty space.
    useLayoutEffect(() => {
        if (align !== 'end' || width <= 0 || layout.rowCount === 0 || !followEnd.current) return;
        ignoreScroll.current = true;
        virtualizerRef.current.scrollToIndex(layout.rowCount - 1, { align: 'end' });
        const frame = window.requestAnimationFrame(() => {
            ignoreScroll.current = false;
        });
        return () => window.cancelAnimationFrame(frame);
    }, [align, width, layout.rowCount, layout.rowHeight]);

    return { hostRef, layout, virtualizer, ready: width > 0 };
}
