import {
  FileText,
  Film,
  FolderClosed,
  Image,
  Layers3,
  MapPin,
  Music2,
  RefreshCw,
  Search,
  X,
} from 'lucide-react';
import { useTranslation } from 'react-i18next';

import { getPremiumFileMeta, getPremiumFileTitle } from '../../filePresentation';
import type { UseUniversalSearchValue } from '../../hooks/useUniversalSearch';
import type { UniversalSearchResult } from '../../universalSearch';
import { formatBytes, getFileCategory } from '../../utils';

interface UniversalSearchPanelProps {
  search: UseUniversalSearchValue;
  onSelect: (result: UniversalSearchResult) => void;
  onLocate?: (result: UniversalSearchResult) => void;
  onAddToVersionStack?: (result: UniversalSearchResult) => void;
  autoFocus?: boolean;
}

function ResultIcon({ result }: { result: UniversalSearchResult }) {
  if (result.kind === 'folder') return <FolderClosed className="h-4 w-4" aria-hidden="true" />;
  const category = getFileCategory(result.file?.name ?? '');
  if (category === 'video') return <Film className="h-4 w-4" aria-hidden="true" />;
  if (category === 'image') return <Image className="h-4 w-4" aria-hidden="true" />;
  if (category === 'audio') return <Music2 className="h-4 w-4" aria-hidden="true" />;
  if (category === 'other') return <FolderClosed className="h-4 w-4" aria-hidden="true" />;
  return <FileText className="h-4 w-4" aria-hidden="true" />;
}

export function UniversalSearchPanel({
  search,
  onSelect,
  onLocate,
  onAddToVersionStack,
  autoFocus = false,
}: UniversalSearchPanelProps) {
  const { t } = useTranslation();
  const { query, normalizedQuery, status, groups } = search;

  return (
    <div className="tr-universal-search">
      <form className="tr-universal-search__field" onSubmit={event => event.preventDefault()}>
        <Search className="tr-universal-search__field-icon h-4 w-4" aria-hidden="true" />
        <input
          autoFocus={autoFocus}
          type="search"
          value={query}
          onChange={event => search.setQuery(event.target.value)}
          placeholder={t('search.placeholder')}
          aria-label={t('search.iconLabel')}
        />
        {query && (
          <button
            type="button"
            className="tr-universal-search__clear"
            onClick={search.clear}
            aria-label={t('search.clear')}
            title={t('search.clear')}
          >
            <X className="h-4 w-4" aria-hidden="true" />
          </button>
        )}
      </form>

      <div className="tr-universal-search__body" aria-live="polite">
        {status === 'loading' && (
          <div className="tr-universal-search__message">
            <span className="tr-universal-search__spinner" aria-hidden="true" />
            <span>{t('search.searching')}</span>
          </div>
        )}

        {status === 'error' && (
          <div className="tr-universal-search__message tr-universal-search__message--error" role="alert">
            <span className="tr-universal-search__message-title">{t('search.errorTitle')}</span>
            <span>{t('search.errorBody')}</span>
            <button type="button" className="tr-universal-search__retry" onClick={search.refresh}>
              <RefreshCw className="h-3.5 w-3.5" aria-hidden="true" />
              {t('search.retry')}
            </button>
          </div>
        )}

        {status === 'ready' && groups.length === 0 && (
          <div className="tr-universal-search__message">
            <span className="tr-universal-search__message-title">{t('search.emptyTitle')}</span>
            <span>{t('search.emptyBody')}</span>
          </div>
        )}

        {status === 'ready' && groups.map(group => (
          <section className="tr-universal-search__group" key={group.channelId === null ? 'personal' : String(group.channelId)}>
            <div className="tr-universal-search__group-header">
              <span className="tr-universal-search__group-rail" aria-hidden="true" />
              <h3>{group.channelName || t('search.unknownChannel')}</h3>
              <span className="tr-universal-search__count">
                {t('search.fileCount', { count: group.results.length })}
              </span>
            </div>
            <div className="tr-universal-search__rows">
              {group.results.map(result => {
                const isFolder = result.kind === 'folder';
                const title = isFolder ? (result.folderName ?? 'Folder') : getPremiumFileTitle(result.file!);
                const key = isFolder
                  ? `${group.channelId ?? 'personal'}:folder:${result.folderId ?? title}`
                  : `${group.channelId ?? 'personal'}:${result.file?.logical_file_id ?? result.file?.id}`;
                return (
                  <div
                    className="tr-universal-search__row"
                    key={key}
                  >
                    <button
                      type="button"
                      className="tr-universal-search__open"
                      onClick={() => onSelect(result)}
                      aria-label={`${title} — ${group.channelName || t('search.unknownChannel')}`}
                    >
                      <span className="tr-universal-search__row-icon"><ResultIcon result={result} /></span>
                      <span className="tr-universal-search__row-main">
                        <span className="tr-universal-search__row-title">{title}</span>
                        <span className="tr-universal-search__row-meta">
                          <span>{isFolder ? 'Folder' : getPremiumFileMeta(result.file!)}</span>
                          {result.folderPath && <><span aria-hidden="true">·</span><span className="tr-universal-search__path">{result.folderPath}</span></>}
                        </span>
                      </span>
                      {!isFolder && <span className="tr-universal-search__row-size">{formatBytes(result.file!.size)}</span>}
                    </button>
                    {!isFolder && onLocate && group.channelId !== null && (
                      <button
                        type="button"
                        className="tr-universal-search__action"
                        onClick={() => onLocate(result)}
                        title={t('search.locateInChannel')}
                        aria-label={`${t('search.locateInChannel')}: ${title}`}
                      >
                        <MapPin className="h-4 w-4" aria-hidden="true" />
                      </button>
                    )}
                    {!isFolder && onAddToVersionStack && group.channelId !== null && result.file?.logical_file_id && (
                      <button
                        type="button"
                        className="tr-universal-search__action"
                        onClick={() => onAddToVersionStack(result)}
                        title={t('search.addToVersionStack')}
                        aria-label={`${t('search.addToVersionStack')}: ${title}`}
                      >
                        <Layers3 className="h-4 w-4" aria-hidden="true" />
                      </button>
                    )}
                  </div>
                );
              })}
            </div>
          </section>
        ))}

        {status === 'ready' && groups.length > 0 && (
          <p className="tr-universal-search__footer">{t('search.resultHint', { query: normalizedQuery })}</p>
        )}
      </div>
    </div>
  );
}
