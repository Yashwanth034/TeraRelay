import { useCallback, useEffect, useMemo, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';

import {
  canRunUniversalSearch,
  groupUniversalResults,
  normalizeUniversalSearchQuery,
  normalizeUniversalSearchResults,
  type UniversalSearchGroup,
  type UniversalSearchResponsePayload,
  type UniversalSearchResult,
} from '../universalSearch';

export type UniversalSearchStatus = 'idle' | 'hint' | 'loading' | 'ready' | 'error';

export interface UseUniversalSearchOptions {
  debounceMs?: number;
}

export interface UseUniversalSearchValue {
  query: string;
  normalizedQuery: string;
  setQuery: (value: string) => void;
  clear: () => void;
  refresh: () => void;
  status: UniversalSearchStatus;
  results: UniversalSearchResult[];
  groups: UniversalSearchGroup[];
  liveFailed: boolean;
  error: string | null;
}

function errorMessage(cause: unknown): string {
  return cause instanceof Error ? cause.message : String(cause);
}

export function useUniversalSearch({ debounceMs = 300 }: UseUniversalSearchOptions = {}): UseUniversalSearchValue {
  const [query, setQuery] = useState('');
  const [results, setResults] = useState<UniversalSearchResult[]>([]);
  const [status, setStatus] = useState<UniversalSearchStatus>('idle');
  const [liveFailed, setLiveFailed] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [attempt, setAttempt] = useState(0);

  const normalizedQuery = useMemo(() => normalizeUniversalSearchQuery(query), [query]);
  const eligible = canRunUniversalSearch(normalizedQuery);

  useEffect(() => {
    if (!eligible) {
      setResults([]);
      setLiveFailed(false);
      setError(null);
      setStatus(normalizedQuery.length > 0 ? 'hint' : 'idle');
      return;
    }

    let cancelled = false;
    setStatus('loading');
    setError(null);
    setLiveFailed(false);

    const timer = setTimeout(async () => {
      try {
        const payload = await invoke<UniversalSearchResponsePayload>('cmd_search_universal', { query: normalizedQuery });
        if (cancelled) return;
        setResults(normalizeUniversalSearchResults(payload?.results));
        setLiveFailed(false);
        setStatus('ready');
      } catch (cause) {
        if (cancelled) return;
        setResults([]);
        setLiveFailed(false);
        setError(errorMessage(cause));
        setStatus('error');
      }
    }, debounceMs);

    return () => {
      cancelled = true;
      clearTimeout(timer);
    };
  }, [normalizedQuery, eligible, debounceMs, attempt]);

  const groups = useMemo(() => groupUniversalResults(results, normalizedQuery), [results, normalizedQuery]);

  const clear = useCallback(() => setQuery(''), []);
  const refresh = useCallback(() => setAttempt(value => value + 1), []);

  return {
    query,
    normalizedQuery,
    setQuery,
    clear,
    refresh,
    status,
    results,
    groups,
    liveFailed,
    error,
  };
}
