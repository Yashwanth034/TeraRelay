import type { MediaTrackInfo } from './types';

export interface AudioLanguageGroup {
    key: string;
    language: string;
    trackCount: number;
    codecs: string[];
    channelLayouts: string[];
    titles: string[];
    isChannelDefault: boolean;
}

interface LanguageDisplayNames {
    of(code: string): string | undefined;
}

type IntlWithDisplayNames = typeof Intl & {
    DisplayNames?: new (
        locales: string | string[],
        options: { type: 'language' },
    ) => LanguageDisplayNames;
};

const DisplayNames = (Intl as IntlWithDisplayNames).DisplayNames;
const englishLanguageNames = DisplayNames
    ? new DisplayNames(['en'], { type: 'language' })
    : null;

const fallbackLanguageNames: Record<string, string> = {
    ara: 'Arabic',
    ar: 'Arabic',
    chi: 'Chinese',
    zho: 'Chinese',
    zh: 'Chinese',
    deu: 'German',
    ger: 'German',
    de: 'German',
    eng: 'English',
    en: 'English',
    fra: 'French',
    fre: 'French',
    fr: 'French',
    hin: 'Hindi',
    hi: 'Hindi',
    ita: 'Italian',
    it: 'Italian',
    jpn: 'Japanese',
    ja: 'Japanese',
    kan: 'Kannada',
    kn: 'Kannada',
    kor: 'Korean',
    ko: 'Korean',
    mal: 'Malayalam',
    ml: 'Malayalam',
    mar: 'Marathi',
    mr: 'Marathi',
    por: 'Portuguese',
    pt: 'Portuguese',
    rus: 'Russian',
    ru: 'Russian',
    spa: 'Spanish',
    es: 'Spanish',
    tam: 'Tamil',
    ta: 'Tamil',
    tel: 'Telugu',
    te: 'Telugu',
};

function languageInfo(language?: string | null) {
    const code = language?.trim().toLowerCase().split(/[-_]/, 1)[0];
    if (!code || code === 'und' || code === 'unknown') {
        return { key: 'unknown', language: 'Unknown' };
    }

    let displayName: string | undefined;
    try {
        displayName = englishLanguageNames?.of(code);
    } catch {
        displayName = undefined;
    }

    const languageName = displayName && !['root', 'unknown language'].includes(displayName.toLowerCase())
        ? displayName
        : fallbackLanguageNames[code] || code.toUpperCase();

    return {
        key: languageName.toLocaleLowerCase('en'),
        language: languageName,
    };
}

function addUnique(values: string[], value?: string | null) {
    const normalized = value?.trim();
    if (!normalized) return;
    if (!values.some(existing => existing.toLocaleLowerCase('en') === normalized.toLocaleLowerCase('en'))) {
        values.push(normalized);
    }
}

function channelLayout(track: MediaTrackInfo) {
    const layout = track.channel_layout?.trim();
    if (layout) {
        return layout.replace(/\b[a-z]/g, character => character.toUpperCase());
    }
    return track.channels ? `${track.channels} channels` : null;
}

export function buildAudioLanguageGroups(
    tracks: readonly MediaTrackInfo[],
    assumeTeluguDefault = false,
): AudioLanguageGroup[] {
    const groups = new Map<string, AudioLanguageGroup>();

    for (const track of tracks) {
        const info = languageInfo(track.language);
        let group = groups.get(info.key);
        if (!group) {
            group = {
                key: info.key,
                language: info.language,
                trackCount: 0,
                codecs: [],
                channelLayouts: [],
                titles: [],
                isChannelDefault: false,
            };
            groups.set(info.key, group);
        }

        group.trackCount += 1;
        addUnique(group.codecs, track.codec?.toUpperCase());
        addUnique(group.channelLayouts, channelLayout(track));
        addUnique(group.titles, track.title);
    }

    if (assumeTeluguDefault && !groups.has('telugu')) {
        groups.set('telugu', {
            key: 'telugu',
            language: 'Telugu',
            trackCount: 0,
            codecs: [],
            channelLayouts: [],
            titles: [],
            isChannelDefault: true,
        });
    }

    const result = [...groups.values()];
    if (assumeTeluguDefault) {
        result.sort((left, right) => Number(right.key === 'telugu') - Number(left.key === 'telugu'));
    }
    return result;
}

export function describeAudioLanguageGroup(group: AudioLanguageGroup) {
    const details: string[] = [];

    if (group.isChannelDefault) {
        details.push('Channel default');
    } else if (group.trackCount > 1) {
        details.push(`${group.trackCount} tracks`);
    }

    if (group.codecs.length) details.push(group.codecs.join(', '));
    if (group.channelLayouts.length) details.push(group.channelLayouts.join(', '));
    if (group.titles.length) details.push(group.titles.join(', '));

    if (details.length) return details.join(' · ');
    return `${group.trackCount} track${group.trackCount === 1 ? '' : 's'}`;
}
