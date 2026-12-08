import { useEffect, useRef } from 'react';
import { X } from 'lucide-react';
import { useTranslation } from 'react-i18next';

import { useUniversalSearch } from '../../../hooks/useUniversalSearch';
import type { UniversalSearchResult } from '../../../universalSearch';
import { UniversalSearchPanel } from '../../shared/UniversalSearchPanel';

interface UniversalSearchDialogProps {
  onClose: () => void;
  onSelect: (result: UniversalSearchResult) => void;
  onLocate?: (result: UniversalSearchResult) => void;
  onAddToVersionStack?: (result: UniversalSearchResult) => void;
}

export function UniversalSearchDialog({ onClose, onSelect, onLocate, onAddToVersionStack }: UniversalSearchDialogProps) {
  const { t } = useTranslation();
  const search = useUniversalSearch();
  const returnFocusRef = useRef<HTMLElement | null | undefined>(undefined);
  const onCloseRef = useRef(onClose);

  // Capture focus during render, before the panel's autoFocus moves it.
  if (returnFocusRef.current === undefined) {
    const active = document.activeElement;
    returnFocusRef.current = active instanceof HTMLElement && active !== document.body ? active : null;
  }

  useEffect(() => {
    onCloseRef.current = onClose;
  }, [onClose]);

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        event.stopPropagation();
        onCloseRef.current();
      }
    };
    document.addEventListener('keydown', onKeyDown, true);

    return () => {
      document.removeEventListener('keydown', onKeyDown, true);
      const previous = returnFocusRef.current;
      returnFocusRef.current = null;
      if (previous?.isConnected) {
        previous.focus({ preventScroll: true });
      }
    };
  }, []);

  return (
    <div
      className="tr-modal-backdrop fixed inset-0 z-[270] flex items-center justify-center p-4"
      role="presentation"
      onMouseDown={event => {
        if (event.target === event.currentTarget) onClose();
      }}
    >
      <div
        className="tr-modal tr-universal-search-dialog"
        role="dialog"
        aria-modal="true"
        aria-label={t('search.title')}
      >
        <div className="tr-modal-header flex items-center justify-between gap-4 px-5 py-4">
          <div className="min-w-0">
            <h2 className="tr-universal-search-dialog__title">{t('search.title')}</h2>
            <p className="tr-universal-search-dialog__subtitle">{t('search.subtitle')}</p>
          </div>
          <button type="button" className="tr-modal-close" onClick={onClose} aria-label={t('common.close')} title={t('common.close')}>
            <X className="h-4 w-4" aria-hidden="true" />
          </button>
        </div>
        <UniversalSearchPanel
          search={search}
          onSelect={onSelect}
          onLocate={onLocate}
          onAddToVersionStack={onAddToVersionStack}
          autoFocus
        />
      </div>
    </div>
  );
}
