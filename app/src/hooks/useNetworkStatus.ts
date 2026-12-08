import { useState, useEffect } from 'react';

let networkProbe: Promise<boolean> | null = null;

function checkNetworkAvailability(): Promise<boolean> {
    if (!networkProbe) {
        networkProbe = import('@tauri-apps/api/core')
            .then(({ invoke }) => invoke<boolean>('cmd_is_network_available'))
            .finally(() => { networkProbe = null; });
    }
    return networkProbe;
}

/**
 * Network detection for Tauri apps using the native Telegram TCP probe.
 *
 * Polls every 10 seconds while visible. Slow VPN probes are allowed to finish,
 * but all hook instances share one in-flight check.
 */
export function useNetworkStatus() {
    const [isOnline, setIsOnline] = useState(true);

    useEffect(() => {
        let interval: ReturnType<typeof setInterval> | null = null;
        let removeVisible = () => {};
        let disposed = false;

        const checkNetwork = async () => {
            if (disposed || document.hidden) return;
            try {
                const available = await checkNetworkAvailability();
                if (!disposed) setIsOnline(available);
            } catch {
                if (!disposed) setIsOnline(false);
            }
        };

        void checkNetwork();
        interval = setInterval(() => { void checkNetwork(); }, 10000);
        const onVisible = () => { if (!document.hidden) void checkNetwork(); };
        document.addEventListener('visibilitychange', onVisible);
        removeVisible = () => document.removeEventListener('visibilitychange', onVisible);

        return () => {
            disposed = true;
            if (interval) clearInterval(interval);
            removeVisible();
        };
    }, []);

    return isOnline;
}
