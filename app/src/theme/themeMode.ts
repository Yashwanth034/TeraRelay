export type ThemeMode = 'light' | 'dark';

interface InitialThemeOptions {
  isMobile: boolean;
  saved: string | null;
  prefersLight: boolean;
}

/** The mobile app is dark-only; desktop keeps its saved/system theme. */
export function resolveInitialTheme({ isMobile, saved, prefersLight }: InitialThemeOptions): ThemeMode {
  if (isMobile) return 'dark';
  if (saved === 'light' || saved === 'dark') return saved;
  return prefersLight ? 'light' : 'dark';
}

/** Custom themes can override desktop, but never the mobile dark-only mode. */
export function resolveActiveCustomThemeId(isMobile: boolean, id: string | null): string | null {
  return isMobile ? null : id || null;
}

/** Hide the theme switch on mobile so light mode cannot be selected there. */
export function isThemeToggleEnabled(isMobile: boolean): boolean {
  return !isMobile;
}
