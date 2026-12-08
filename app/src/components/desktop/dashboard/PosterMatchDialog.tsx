import { useEffect, useMemo, useRef, useState } from 'react';
import { Film, ImagePlus, Loader2, Search, X } from 'lucide-react';
import { open as openFileDialog } from '@tauri-apps/plugin-dialog';
import { toast } from 'sonner';

import type { TelegramFile, TmdbSearchResult } from '../../../types';
import { useEscapeToClose } from '../../../hooks/useEscapeToClose';
import { PremiumButton } from '../../ui/PremiumPrimitives';

interface PosterMatchDialogProps {
    file: TelegramFile;
    open: boolean;
    onClose: () => void;
    onSearch: (query: string) => Promise<TmdbSearchResult[]>;
    onSelect: (result: TmdbSearchResult) => Promise<unknown>;
    onChooseCustom?: (path: string) => Promise<unknown>;
}

function seedQuery(name: string) {
    const cleaned = name
        .replace(/\.[a-z0-9]{2,4}$/i, '')
        .replace(/[._+]/g, ' ')
        .replace(/[\[\]{}()]/g, ' ')
        .split(/\s+/)
        .filter((token) => token.length > 0 && !/^\d{3,4}p$/i.test(token))
        .slice(0, 8)
        .join(' ')
        .trim();
    return cleaned || name;
}

export function PosterMatchDialog({
    file,
    open,
    onClose,
    onSearch,
    onSelect,
    onChooseCustom,
}: PosterMatchDialogProps) {
    useEscapeToClose(open, onClose);
    const initialQuery = useMemo(() => seedQuery(file.stack_name || file.name), [file.name, file.stack_name]);
    const [query, setQuery] = useState(initialQuery);
    const [results, setResults] = useState<TmdbSearchResult[]>([]);
    const [loading, setLoading] = useState(false);
    const [saving, setSaving] = useState<TmdbSearchResult | null>(null);
    const [savingCustom, setSavingCustom] = useState(false);
    const [error, setError] = useState<string | null>(null);
    const initialSearchRef = useRef(false);
    const dialogRef = useRef<HTMLDivElement>(null);

    useEffect(() => {
        setQuery(initialQuery);
        setResults([]);
        setError(null);
        initialSearchRef.current = false;
    }, [initialQuery, file.id]);

    useEffect(() => {
        if (!open || initialSearchRef.current) return;
        initialSearchRef.current = true;
        void runSearch(initialQuery);
        // runSearch intentionally uses the latest callbacks; this effect is
        // keyed to opening the dialog for one file only.
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [open, initialQuery, file.id]);

    if (!open) return null;

    async function runSearch(value: string) {
        const trimmed = value.trim();
        if (trimmed.length < 2) {
            setError('Enter at least two characters to search.');
            return;
        }
        setLoading(true);
        setError(null);
        try {
            setResults(await onSearch(trimmed));
        } catch (cause) {
            setResults([]);
            setError(String(cause));
        } finally {
            setLoading(false);
        }
    }

    async function choose(result: TmdbSearchResult) {
        setSaving(result);
        setError(null);
        try {
            await onSelect(result);
            toast.success(`Matched “${file.name}” to ${result.title}.`);
            onClose();
        } catch (cause) {
            setError(String(cause));
            toast.error(`Could not save the match: ${String(cause)}`);
        } finally {
            setSaving(null);
        }
    }

    async function chooseCustom() {
        if (!onChooseCustom) return;
        setSavingCustom(true);
        setError(null);
        try {
            const selected = await openFileDialog({
                multiple: false,
                title: 'Choose your own poster',
                filters: [{
                    name: 'Poster image',
                    extensions: ['jpg', 'jpeg', 'png', 'webp', 'gif'],
                }],
            });
            if (typeof selected !== 'string') return;
            await onChooseCustom(selected);
            toast.success('Your poster is saved on this device.');
            onClose();
        } catch (cause) {
            setError(String(cause));
            toast.error(`Could not save your poster: ${String(cause)}`);
        } finally {
            setSavingCustom(false);
        }
    }

    return (
        <div className="tr-modal-backdrop fixed inset-0 z-[260] grid place-items-center p-4" onClick={onClose}>
            <div
                ref={dialogRef}
                className="tr-modal-panel tr-poster-match flex max-h-[min(86vh,760px)] w-full max-w-[760px] flex-col overflow-hidden"
                role="dialog"
                aria-modal="true"
                aria-labelledby="tr-poster-match-title"
                onClick={(event) => event.stopPropagation()}
            >
                <div className="flex shrink-0 items-start justify-between gap-4 border-b border-telegram-border px-5 py-4">
                    <div className="min-w-0">
                        <h2 id="tr-poster-match-title" className="truncate text-base font-semibold text-telegram-text">
                            Match movie or TV show
                        </h2>
                        <p className="mt-0.5 truncate text-xs text-telegram-subtext" title={file.name}>
                            {file.name}
                        </p>
                    </div>
                    <button type="button" className="tr-modal-close" onClick={onClose} aria-label="Close match dialog">
                        <X className="h-4 w-4" />
                    </button>
                </div>

                <form
                    className="flex shrink-0 gap-2 border-b border-telegram-border px-5 py-3"
                    onSubmit={(event) => {
                        event.preventDefault();
                        void runSearch(query);
                    }}
                >
                    <div className="tr-poster-match__search flex min-w-0 flex-1 items-center gap-2">
                        <Search className="h-4 w-4 shrink-0 text-telegram-subtext" aria-hidden="true" />
                        <input
                            value={query}
                            onChange={(event) => setQuery(event.target.value)}
                            placeholder="Search TMDB"
                            aria-label="Search TMDB"
                            className="min-w-0 flex-1 bg-transparent text-sm text-telegram-text outline-none placeholder:text-telegram-subtext"
                        />
                    </div>
                    <PremiumButton type="submit" variant="primary" size="sm" disabled={loading || savingCustom}>
                        {loading ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : 'Search'}
                    </PremiumButton>
                    {onChooseCustom && (
                        <PremiumButton
                            type="button"
                            variant="secondary"
                            size="sm"
                            icon={savingCustom
                                ? <Loader2 className="h-3.5 w-3.5 animate-spin" />
                                : <ImagePlus className="h-3.5 w-3.5" />}
                            onClick={() => void chooseCustom()}
                            disabled={savingCustom || saving !== null || loading}
                        >
                            My image
                        </PremiumButton>
                    )}
                </form>

                <div className="tr-native-scroll min-h-0 flex-1 overflow-y-auto px-5 py-4">
                    {error && (
                        <p className="tr-modal-note tr-modal-note--danger mb-3" role="alert">{error}</p>
                    )}
                    {!loading && !error && results.length === 0 && (
                        <p className="tr-modal-note">
                            Search by movie or show title, or choose “My image” to use a poster you downloaded.
                        </p>
                    )}
                    <div className="space-y-2">
                        {results.map((result) => (
                            <button
                                key={`${result.mediaType}:${result.tmdbId}`}
                                type="button"
                                disabled={saving !== null}
                                onClick={() => void choose(result)}
                                className="tr-poster-match__result flex w-full items-center gap-3 rounded-xl border border-telegram-border/70 bg-telegram-hover/30 p-2 text-left transition hover:border-telegram-primary/50 hover:bg-telegram-hover/60 disabled:opacity-60"
                            >
                                <div className="tr-poster-match__thumb grid h-[72px] w-12 shrink-0 place-items-center overflow-hidden rounded-lg bg-telegram-hover">
                                    {result.posterUrl ? (
                                        <img src={result.posterUrl} alt="" loading="lazy" className="h-full w-full object-cover" />
                                    ) : (
                                        <Film className="h-5 w-5 text-telegram-subtext" />
                                    )}
                                </div>
                                <div className="min-w-0 flex-1">
                                    <div className="flex min-w-0 items-center gap-2">
                                        <span className="truncate text-sm font-semibold text-telegram-text">{result.title}</span>
                                        <span className="tr-poster-match__type shrink-0 rounded px-1.5 py-0.5 text-[9px] font-bold uppercase tracking-wide">
                                            {result.mediaType}
                                        </span>
                                        {saving === result && <Loader2 className="h-3.5 w-3.5 shrink-0 animate-spin text-telegram-primary" />}
                                    </div>
                                    <div className="mt-0.5 flex items-center gap-2 text-xs text-telegram-subtext">
                                        {result.year && <span>{result.year}</span>}
                                    </div>
                                    {result.overview && (
                                        <p className="mt-1 line-clamp-2 text-xs leading-relaxed text-telegram-subtext">
                                            {result.overview}
                                        </p>
                                    )}
                                </div>
                            </button>
                        ))}
                    </div>
                </div>
            </div>
        </div>
    );
}
