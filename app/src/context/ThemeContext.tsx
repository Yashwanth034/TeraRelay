import { createContext, useContext, useState, ReactNode, useLayoutEffect, useCallback } from 'react';
import { CustomTheme, applyTheme as applyThemeToDOM, removeCustomTheme as removeCustomThemeFromDOM } from '../theme/themeEngine';
import { BUILTIN_THEMES } from '../theme/presets';
import {
  isThemeToggleEnabled,
  resolveActiveCustomThemeId,
  resolveInitialTheme,
  type ThemeMode,
} from '../theme/themeMode';
import { isMobilePlatform } from '../utils';

type Theme = ThemeMode;

interface ThemeContextType {
    theme: Theme;
    toggleTheme: () => void;
    setTheme: (theme: Theme) => void;
    // Custom theme engine
    customThemes: CustomTheme[];
    activeCustomThemeId: string | null;
    setActiveCustomTheme: (id: string | null) => void;
    addCustomTheme: (theme: CustomTheme) => void;
    deleteCustomTheme: (id: string) => void;
    updateCustomTheme: (id: string, patch: Partial<CustomTheme>) => void;
}

const ThemeContext = createContext<ThemeContextType | undefined>(undefined);

// Safe localStorage read: returns the value or null on any error
function safeTryGet(key: string): string | null {
    try {
        return localStorage.getItem(key);
    } catch {
        return null;
    }
}

// Safe localStorage write: best-effort, silently ignores errors
function safeTrySet(key: string, value: string): void {
    try {
        localStorage.setItem(key, value);
    } catch {
        // Storage unavailable — theme still works in-memory for this session
    }
}

// Get initial theme synchronously to prevent flash
function getInitialTheme(): Theme {
    if (typeof window !== 'undefined') {
        return resolveInitialTheme({
            isMobile: isMobilePlatform,
            saved: safeTryGet('theme') as Theme | null,
            prefersLight: window.matchMedia('(prefers-color-scheme: light)').matches,
        });
    }
    return resolveInitialTheme({ isMobile: isMobilePlatform, saved: null, prefersLight: false });
}

// Apply theme to DOM immediately
function applyBaseTheme(theme: Theme) {
    const root = document.documentElement;
    if (theme === 'light') {
        root.classList.add('light');
        root.classList.remove('dark');
    } else {
        root.classList.add('dark');
        root.classList.remove('light');
    }
}

// Load user-created themes from localStorage
function loadUserThemes(): CustomTheme[] {
    const raw = safeTryGet('user-themes');
    if (!raw) return [];
    try {
        return JSON.parse(raw) as CustomTheme[];
    } catch {
        return [];
    }
}

function saveUserThemes(themes: CustomTheme[]): void {
    safeTrySet('user-themes', JSON.stringify(themes));
}

// Apply theme immediately on script load (before React hydration)
if (typeof window !== 'undefined') {
    applyBaseTheme(getInitialTheme());
}

export function ThemeProvider({ children }: { children: ReactNode }) {
    const [theme, setThemeState] = useState<Theme>(getInitialTheme);
    const [userThemes, setUserThemes] = useState<CustomTheme[]>(() => loadUserThemes());
    const [activeCustomThemeId, setActiveCustomThemeIdState] = useState<string | null>(
        () => resolveActiveCustomThemeId(isMobilePlatform, safeTryGet('active-custom-theme-id'))
    );

    // All available themes: builtins + user-created
    const allThemes = [...BUILTIN_THEMES, ...userThemes];

    // Apply base theme to DOM. Mobile is dark-only, so saved light/custom
    // preferences are ignored there while desktop keeps its behavior.
    useLayoutEffect(() => {
        if (isMobilePlatform || !activeCustomThemeId) {
            removeCustomThemeFromDOM();
        }
        applyBaseTheme(isMobilePlatform ? 'dark' : theme);
        if (!isMobilePlatform) safeTrySet('theme', theme);
    }, [theme, activeCustomThemeId]);

    // Apply custom theme to DOM (desktop only).
    useLayoutEffect(() => {
        if (isMobilePlatform) {
            removeCustomThemeFromDOM();
            applyBaseTheme('dark');
            return;
        }
        if (activeCustomThemeId) {
            const found = allThemes.find(t => t.id === activeCustomThemeId);
            if (found) {
                applyThemeToDOM(found);
            } else {
                // Theme was deleted — clear
                setActiveCustomThemeIdState(null);
                safeTrySet('active-custom-theme-id', '');
                removeCustomThemeFromDOM();
                applyBaseTheme(theme);
            }
        }
    }, [activeCustomThemeId, allThemes, theme]);

    const toggleTheme = useCallback(() => {
        if (!isThemeToggleEnabled(isMobilePlatform)) return;
        if (activeCustomThemeId) {
            // Deactivate custom theme, toggle to opposite base mode
            const activeTheme = allThemes.find(t => t.id === activeCustomThemeId);
            const nextBase: Theme = activeTheme?.isDark ? 'light' : 'dark';
            setActiveCustomThemeIdState(null);
            safeTrySet('active-custom-theme-id', '');
            removeCustomThemeFromDOM();
            setThemeState(nextBase);
        } else {
            setThemeState(t => t === 'dark' ? 'light' : 'dark');
        }
    }, [activeCustomThemeId, allThemes]);

    const setTheme = useCallback((newTheme: Theme) => {
        if (!isThemeToggleEnabled(isMobilePlatform)) return;
        setThemeState(newTheme);
    }, []);

    const setActiveCustomTheme = useCallback((id: string | null) => {
        if (isMobilePlatform) return;
        setActiveCustomThemeIdState(id);
        safeTrySet('active-custom-theme-id', id || '');
        if (!id) {
            removeCustomThemeFromDOM();
            applyBaseTheme(theme);
        }
    }, [theme]);

    const addCustomTheme = useCallback((t: CustomTheme) => {
        setUserThemes(prev => {
            const next = [...prev, t];
            saveUserThemes(next);
            return next;
        });
    }, []);

    const deleteCustomTheme = useCallback((id: string) => {
        setUserThemes(prev => {
            const next = prev.filter(t => t.id !== id);
            saveUserThemes(next);
            return next;
        });
        // If the deleted theme was active, deactivate
        setActiveCustomThemeIdState(prev => {
            if (prev === id) {
                safeTrySet('active-custom-theme-id', '');
                removeCustomThemeFromDOM();
                applyBaseTheme(theme);
                return null;
            }
            return prev;
        });
    }, [theme]);

    const updateCustomTheme = useCallback((id: string, patch: Partial<CustomTheme>) => {
        setUserThemes(prev => {
            const next = prev.map(t => t.id === id ? { ...t, ...patch, id } : t);
            saveUserThemes(next);
            return next;
        });
    }, []);

    return (
        <ThemeContext.Provider value={{
            theme,
            toggleTheme,
            setTheme,
            customThemes: allThemes,
            activeCustomThemeId,
            setActiveCustomTheme,
            addCustomTheme,
            deleteCustomTheme,
            updateCustomTheme,
        }}>
            {children}
        </ThemeContext.Provider>
    );
}

export const useTheme = () => {
    const context = useContext(ThemeContext);
    if (!context) throw new Error('useTheme must be used within a ThemeProvider');
    return context;
};
