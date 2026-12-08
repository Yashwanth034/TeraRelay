export const CHANNEL_VIEW_SORTS = [
    'oldest',
    'newest',
    'az',
    'za',
    'yearAsc',
    'yearDesc',
] as const;

export type ChannelViewSort = typeof CHANNEL_VIEW_SORTS[number];

export const CHANNEL_VIEW_SORT_LABELS: Record<ChannelViewSort, string> = {
    oldest: 'Old to new',
    newest: 'New to old',
    az: 'A to Z',
    za: 'Z to A',
    yearAsc: 'Year, oldest',
    yearDesc: 'Year, newest',
};

export function isChannelViewSort(value: string | null | undefined): value is ChannelViewSort {
    return CHANNEL_VIEW_SORTS.includes(value as ChannelViewSort);
}

export function yearFromName(name: string): number | null {
    const match = /(?:^|[^\d])((?:19|20)\d{2})(?:[^\d]|$)/.exec(name);
    if (!match) return null;
    const year = Number(match[1]);
    return isReleaseYear(year) ? year : null;
}

export function isReleaseYear(year: number | null | undefined): year is number {
    return typeof year === 'number' && Number.isInteger(year) && year >= 1900 && year <= 2099;
}

/** Poster or title year. A year saved on the match wins over a year guessed from the filename. */
export function releaseYearFromMetadata(year: number | null | undefined, name: string): number | null {
    if (isReleaseYear(year)) return year;
    return yearFromName(name);
}

/**
 * Year used by the year sorts. The item's own year wins. A folder with no year
 * of its own uses the earliest contained year for Year oldest and the latest
 * for Year newest. No year at all stays null so the row sorts after dated rows.
 */
export function sortReleaseYear(
    sort: ChannelViewSort,
    ownYear: number | null,
    containedYears: readonly (number | null | undefined)[] = [],
): number | null {
    if (ownYear !== null) return ownYear;
    const known = containedYears.filter(isReleaseYear);
    if (known.length === 0) return null;
    return sort === 'yearDesc' ? Math.max(...known) : Math.min(...known);
}

interface SortableEntry {
    name: string;
    timestamp: number;
    messageId: number;
    year: number | null;
}

/** Dated rows stay in year order. A missing year goes after every known year, in both directions. */
function compareReleaseYears(leftYear: number | null, rightYear: number | null, newestFirst: boolean): number {
    if (leftYear === null && rightYear === null) return 0;
    if (leftYear === null) return 1;
    if (rightYear === null) return -1;
    return newestFirst ? rightYear - leftYear : leftYear - rightYear;
}

function compareEntries(left: SortableEntry, right: SortableEntry, sort: ChannelViewSort): number {
    const byTime = left.timestamp - right.timestamp || left.messageId - right.messageId;
    const byName = left.name.localeCompare(right.name, undefined, { sensitivity: 'base', numeric: true });
    switch (sort) {
        case 'newest':
            return -byTime || byName;
        case 'az':
            return byName || byTime;
        case 'za':
            return -byName || byTime;
        case 'yearAsc':
            return compareReleaseYears(left.year, right.year, false) || byTime || byName;
        case 'yearDesc':
            return compareReleaseYears(left.year, right.year, true) || -byTime || byName;
        default:
            return byTime || byName;
    }
}

export function sortByChannelView<T>(
    items: readonly T[],
    sort: ChannelViewSort,
    describe: (item: T) => SortableEntry,
): T[] {
    return [...items].sort((left, right) => compareEntries(describe(left), describe(right), sort));
}

const overrideKey = (folderId: number) => `terarelay.channelSort.override.${folderId}`;

export function readSortOverride(folderId: number): ChannelViewSort | null {
    try {
        const value = window.localStorage.getItem(overrideKey(folderId));
        return isChannelViewSort(value) ? value : null;
    } catch {
        return null;
    }
}

export function writeSortOverride(folderId: number, sort: ChannelViewSort | null) {
    try {
        if (sort === null) window.localStorage.removeItem(overrideKey(folderId));
        else window.localStorage.setItem(overrideKey(folderId), sort);
    } catch {
        // A private browsing store can reject writes. The current view still changes.
    }
}
