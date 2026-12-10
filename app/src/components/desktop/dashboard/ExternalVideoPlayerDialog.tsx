import { useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { AppWindow, ArrowLeft, Loader2, MonitorPlay, X } from 'lucide-react';
import { toast } from 'sonner';
import { usePlatform } from '../../../hooks/usePlatform';
import type { TelegramFile } from '../../../types';

interface ExternalVideoPlayer {
    id: string;
    name: string;
}

interface OpenWithVideoApp {
    id: string;
    name: string;
}

interface ExternalVideoPlayerDialogProps {
    file: TelegramFile;
    folderId: number | null;
    onClose: () => void;
}

export function ExternalVideoPlayerDialog({ file, folderId, onClose }: ExternalVideoPlayerDialogProps) {
    const { isDesktop } = usePlatform();
    const [players, setPlayers] = useState<ExternalVideoPlayer[]>([]);
    const [playersLoading, setPlayersLoading] = useState(true);
    const [showOpenWith, setShowOpenWith] = useState(false);
    const [openWithApps, setOpenWithApps] = useState<OpenWithVideoApp[]>([]);
    const [appsLoading, setAppsLoading] = useState(false);
    const [openingId, setOpeningId] = useState<string | null>(null);

    useEffect(() => {
        let active = true;
        invoke<ExternalVideoPlayer[]>('cmd_list_external_video_players')
            .then(result => {
                if (!active) return;
                const order = (id: string) => id === 'mpv' ? 0 : id === 'vlc' ? 1 : 2;
                setPlayers((Array.isArray(result) ? result : []).sort((a, b) => order(a.id) - order(b.id)));
            })
            .catch(error => {
                console.warn('Could not detect external video players:', error);
                if (active) setPlayers([]);
            })
            .finally(() => {
                if (active) setPlayersLoading(false);
            });
        return () => {
            active = false;
        };
    }, []);

    useEffect(() => {
        const handleKeyDown = (event: KeyboardEvent) => {
            if (event.key === 'Escape') {
                event.preventDefault();
                onClose();
            }
        };
        window.addEventListener('keydown', handleKeyDown);
        return () => window.removeEventListener('keydown', handleKeyDown);
    }, [onClose]);

    const openWith = async () => {
        setShowOpenWith(true);
        if (openWithApps.length > 0 || appsLoading) return;
        setAppsLoading(true);
        try {
            const result = await invoke<OpenWithVideoApp[]>('cmd_list_open_with_video_apps');
            setOpenWithApps(Array.isArray(result) ? result : []);
        } catch (error) {
            toast.error(`Could not list other video players: ${String(error)}`);
        } finally {
            setAppsLoading(false);
        }
    };

    const openInPlayer = async (playerId: string, playerName: string) => {
        if (openingId) return;
        setOpeningId(playerId);
        try {
            await invoke<void>('cmd_open_video_in_external_player', {
                playerId,
                messageId: file.id,
                folderId,
                fileSize: file.size,
                logicalFileId: file.logical_file_id,
            });
            toast.success(`Opening in ${playerName}…`);
            onClose();
        } catch (error) {
            toast.error(`Could not open ${file.name} in ${playerName}: ${String(error)}`);
        } finally {
            setOpeningId(null);
        }
    };

    const openInOtherApp = async (app: OpenWithVideoApp) => {
        if (openingId) return;
        setOpeningId(app.id);
        try {
            await invoke<void>('cmd_open_video_with_app', {
                appId: app.id,
                messageId: file.id,
                folderId,
                fileSize: file.size,
                logicalFileId: file.logical_file_id,
            });
            toast.success(`Opening in ${app.name}…`);
            onClose();
        } catch (error) {
            toast.error(`Could not open ${file.name} in ${app.name}: ${String(error)}`);
        } finally {
            setOpeningId(null);
        }
    };

    return (
        <div
            className="tr-modal-backdrop fixed inset-0 z-[270] grid place-items-center p-4"
            onClick={onClose}
        >
            <section
                className="tr-modal flex max-h-[min(82vh,620px)] w-full max-w-[440px] flex-col overflow-hidden"
                role="dialog"
                aria-modal="true"
                aria-labelledby="tr-external-video-title"
                onClick={event => event.stopPropagation()}
            >
                <header className="flex shrink-0 items-start justify-between gap-3 border-b border-telegram-border px-5 py-4">
                    <div className="flex min-w-0 items-start gap-2.5">
                        {showOpenWith && (
                            <button
                                type="button"
                                className="tr-modal-close -ml-1"
                                onClick={() => setShowOpenWith(false)}
                                aria-label="Back to player options"
                            >
                                <ArrowLeft className="h-4 w-4" />
                            </button>
                        )}
                        <div className="min-w-0">
                            <h2 id="tr-external-video-title" className="text-base font-semibold text-telegram-text">
                                {showOpenWith ? 'Open with…' : 'Choose video player'}
                            </h2>
                            <p className="mt-0.5 truncate text-xs text-telegram-subtext" title={file.name}>
                                {file.name}
                            </p>
                        </div>
                    </div>
                    <button type="button" className="tr-modal-close" onClick={onClose} aria-label="Close player selection">
                        <X className="h-4 w-4" />
                    </button>
                </header>

                <div className="tr-native-scroll min-h-0 flex-1 overflow-y-auto p-3">
                    {showOpenWith ? (
                        <>
                            {appsLoading ? (
                                <div className="flex items-center justify-center gap-2 px-4 py-8 text-sm text-telegram-subtext">
                                    <Loader2 className="h-4 w-4 animate-spin" />
                                    Finding installed video players…
                                </div>
                            ) : openWithApps.length === 0 ? (
                                <p className="px-4 py-8 text-center text-sm text-telegram-subtext">
                                    No other video players are registered for video files.
                                </p>
                            ) : (
                                <div className="space-y-1">
                                    {openWithApps.map(app => (
                                        <button
                                            key={app.id}
                                            type="button"
                                            className="tr-modal-option flex w-full items-center gap-3 px-3 py-3 text-left transition-colors disabled:pointer-events-none disabled:opacity-60"
                                            disabled={openingId !== null}
                                            onClick={() => void openInOtherApp(app)}
                                        >
                                            <AppWindow className="h-5 w-5 shrink-0 text-telegram-subtext" />
                                            <span className="min-w-0 flex-1 truncate text-sm font-medium text-telegram-text">
                                                {app.name}
                                            </span>
                                            {openingId === app.id && <Loader2 className="h-4 w-4 animate-spin text-telegram-subtext" />}
                                        </button>
                                    ))}
                                </div>
                            )}
                        </>
                    ) : (
                        <div className="space-y-1">
                            {playersLoading ? (
                                <div className="flex items-center justify-center gap-2 px-4 py-8 text-sm text-telegram-subtext">
                                    <Loader2 className="h-4 w-4 animate-spin" />
                                    Checking installed players…
                                </div>
                            ) : players.map((player, index) => (
                                <button
                                    key={player.id}
                                    type="button"
                                    className="tr-modal-option flex w-full items-center gap-3 px-3 py-3 text-left transition-colors disabled:pointer-events-none disabled:opacity-60"
                                    disabled={openingId !== null}
                                    onClick={() => void openInPlayer(player.id, player.name)}
                                >
                                    <MonitorPlay className="h-5 w-5 shrink-0 text-telegram-subtext" />
                                    <span className="min-w-0 flex-1">
                                        <span className="block text-sm font-medium text-telegram-text">{player.name}</span>
                                        {index === 0 && (
                                            <span className="mt-0.5 block text-xs text-telegram-subtext">Recommended</span>
                                        )}
                                    </span>
                                    {openingId === player.id && <Loader2 className="h-4 w-4 animate-spin text-telegram-subtext" />}
                                </button>
                            ))}
                            {isDesktop && (
                                <button
                                    type="button"
                                    className="tr-modal-option flex w-full items-center gap-3 px-3 py-3 text-left transition-colors disabled:pointer-events-none disabled:opacity-60"
                                    disabled={openingId !== null}
                                    onClick={() => void openWith()}
                                >
                                    <AppWindow className="h-5 w-5 shrink-0 text-telegram-subtext" />
                                    <span className="min-w-0 flex-1">
                                        <span className="block text-sm font-medium text-telegram-text">Open with…</span>
                                        <span className="mt-0.5 block text-xs text-telegram-subtext">Choose another installed video player</span>
                                    </span>
                                </button>
                            )}
                        </div>
                    )}
                </div>
            </section>
        </div>
    );
}
