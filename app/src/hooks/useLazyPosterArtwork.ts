import { useCallback, useEffect, useRef, useState } from 'react';

import type { MediaMetadata, PosterArtworkKind } from '../types';

type PosterArtworkLoader = (
    mediaKey: string,
    kind: PosterArtworkKind,
    force?: boolean,
) => Promise<string>;

interface ArtworkState {
    identity: string;
    url: string;
}

function scrollRoot(element: HTMLElement): HTMLElement | null {
    let current = element.parentElement;
    while (current && current !== document.body) {
        const style = getComputedStyle(current);
        if (style.overflowY === 'auto' || style.overflowY === 'scroll') return current;
        current = current.parentElement;
    }
    return null;
}

export function useLazyPosterArtwork<T extends HTMLElement>(
    metadata: MediaMetadata | undefined,
    imageUrl: string | undefined,
    getArtwork: PosterArtworkLoader | undefined,
) {
    const ref = useRef<T>(null);
    const [artwork, setArtwork] = useState<ArtworkState>({ identity: '', url: '' });
    const [retryToken, setRetryToken] = useState(0);
    const [imageUrlBlocked, setImageUrlBlocked] = useState(false);
    const failuresRef = useRef({ identity: '', count: 0 });

    const mediaKey = metadata?.mediaKey ?? '';
    const identity = mediaKey
        ? `${mediaKey}|${metadata?.matchState ?? ''}|${metadata?.posterPath ?? ''}|${metadata?.updatedAt ?? 0}`
        : '';
    const currentUrl = artwork.identity === identity
        ? artwork.url
        : (imageUrlBlocked ? '' : imageUrl || '');

    useEffect(() => {
        setArtwork({ identity, url: imageUrl || '' });
        failuresRef.current = { identity, count: 0 };
        setImageUrlBlocked(false);
    }, [identity, imageUrl]);

    useEffect(() => {
        if (
            currentUrl
            || !mediaKey
            || (!metadata?.posterPath && metadata?.matchState !== 'custom')
            || !getArtwork
        ) return;

        const element = ref.current;
        if (!element) return;

        let cancelled = false;
        let nearViewport = false;
        let attempts = 0;
        let retryTimer: number | null = null;
        let observer: IntersectionObserver | null = null;

        const clearRetry = () => {
            if (retryTimer !== null) {
                window.clearTimeout(retryTimer);
                retryTimer = null;
            }
        };

        const scheduleRetry = (force: boolean) => {
            if (cancelled || !nearViewport || document.hidden || retryTimer !== null) return;
            const delay = attempts < 4
                ? [500, 1400, 3500][Math.max(0, attempts - 1)]
                : 30_000;
            retryTimer = window.setTimeout(() => {
                retryTimer = null;
                void load(force);
            }, delay);
        };

        const load = async (force: boolean) => {
            if (cancelled || !nearViewport || document.hidden || navigator.onLine === false) return;
            attempts += 1;
            try {
                const url = await getArtwork(mediaKey, 'poster', force);
                if (cancelled) return;
                if (url) {
                    setArtwork({ identity, url });
                    return;
                }
            } catch (cause) {
                console.warn('TeraRelay could not load poster artwork.', { error: String(cause) });
            }
            scheduleRetry(true);
        };

        const resume = () => {
            if (cancelled || !nearViewport || document.hidden || navigator.onLine === false) return;
            clearRetry();
            if (attempts === 0) void load(retryToken > 0);
            else scheduleRetry(true);
        };

        if (typeof IntersectionObserver === 'undefined') {
            nearViewport = true;
            void load(retryToken > 0);
        } else {
            observer = new IntersectionObserver((entries) => {
                nearViewport = entries.some((entry) => entry.isIntersecting);
                if (nearViewport) resume();
                else clearRetry();
            }, {
                root: scrollRoot(element),
                rootMargin: '360px 0px',
            });
            observer.observe(element);
        }

        window.addEventListener('online', resume);
        document.addEventListener('visibilitychange', resume);

        return () => {
            cancelled = true;
            clearRetry();
            observer?.disconnect();
            window.removeEventListener('online', resume);
            document.removeEventListener('visibilitychange', resume);
        };
    }, [currentUrl, getArtwork, identity, mediaKey, metadata?.matchState, metadata?.posterPath, retryToken]);

    const onImageError = useCallback(() => {
        if (!identity || failuresRef.current.identity !== identity) {
            failuresRef.current = { identity, count: 0 };
        }
        if (failuresRef.current.count >= 2) return;
        failuresRef.current.count += 1;
        setImageUrlBlocked(true);
        setArtwork({ identity, url: '' });
        setRetryToken((value) => value + 1);
    }, [identity]);

    return {
        ref,
        imageUrl: currentUrl,
        onImageError,
    };
}
