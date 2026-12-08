import { useQuery } from '@tanstack/react-query';
import { invoke } from '@tauri-apps/api/core';

import {
    describeAccountTier,
    type TelegramAccountTier,
} from '../accountTierPresentation';

/**
 * Shared read-only Telegram plan status. Desktop Sidebar and mobile surfaces
 * use the same query key so a refresh in one place updates the other.
 */
export function useTelegramAccountTier(enabled: boolean) {
    const query = useQuery<TelegramAccountTier>({
        queryKey: ['telegram-account-tier'],
        queryFn: () => invoke<TelegramAccountTier>('cmd_telegram_account_tier'),
        enabled,
        retry: false,
        staleTime: 60_000,
        refetchInterval: 180_000,
        refetchOnWindowFocus: false,
        refetchOnMount: 'always',
    });

    const presentation = describeAccountTier(query.data, query.isFetching, enabled && !query.isError);

    return {
        ...presentation,
        isFetching: query.isFetching,
        refresh: () => { void query.refetch(); },
    };
}
