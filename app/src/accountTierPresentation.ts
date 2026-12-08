export interface TelegramAccountTier {
    is_premium: boolean | null;
    max_part_size_bytes: number;
}

export type AccountTierTone = 'primary' | 'neutral' | 'warning';

export interface AccountTierPresentation {
    label: string;
    detail: string;
    tone: AccountTierTone;
    labelKey: string;
    detailKey: string;
}

const PREMIUM: AccountTierPresentation = {
    label: 'Telegram Premium',
    detail: '4 GB per upload part',
    tone: 'primary',
    labelKey: 'common.telegram_premium',
    detailKey: 'common.upload_limit_4gb',
};

const FREE: AccountTierPresentation = {
    label: 'Telegram Free',
    detail: '2 GB per upload part',
    tone: 'neutral',
    labelKey: 'common.telegram_free',
    detailKey: 'common.upload_limit_2gb',
};

const CHECKING: AccountTierPresentation = {
    label: 'Checking Telegram plan',
    detail: '2 GB safe limit until verified',
    tone: 'warning',
    labelKey: 'common.telegram_plan_checking',
    detailKey: 'common.upload_limit_unverified',
};

const UNAVAILABLE: AccountTierPresentation = {
    label: 'Plan unavailable',
    detail: '2 GB safe limit until verified',
    tone: 'warning',
    labelKey: 'common.telegram_plan_unavailable',
    detailKey: 'common.upload_limit_unverified',
};

/**
 * Unknown or failed verification is deliberately never shown as Free/Premium.
 */
export function describeAccountTier(
    tier: TelegramAccountTier | null | undefined,
    isFetching: boolean,
    isConnected: boolean,
): AccountTierPresentation {
    if (!isConnected) return UNAVAILABLE;
    if (!tier) return isFetching ? CHECKING : UNAVAILABLE;
    if (tier.is_premium === true) return PREMIUM;
    if (tier.is_premium === false) return FREE;
    return isFetching ? CHECKING : UNAVAILABLE;
}
