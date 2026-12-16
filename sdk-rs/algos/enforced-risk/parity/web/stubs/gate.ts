import { getDefaultStore } from 'jotai';

import {
  resolveEnforcedRiskAccount,
  withEnforcedRiskDefaults,
} from '@tealstreet/script-api-core/src/order/enforcedRiskSettings';
import { appSettingsAtom } from '@/atoms/settings.atoms';

/** The gate's settings read, as `enforcedRiskGate.ts` makes it. */
export const enforcedRiskPolicyFor = (account: string) =>
  resolveEnforcedRiskAccount(
    withEnforcedRiskDefaults(
      (getDefaultStore().get(appSettingsAtom) as { trade?: { enforcedRiskMode?: unknown } }).trade?.enforcedRiskMode,
    ),
    account,
  );

/** As the maintainer tests mock it: the size passes through (cases keep `remainingNative` equal to `remaining`). */
export const placementAmountOf = (_order: unknown, size: number): number => size;

export const refuseEnforcedRisk = (message: string): never => {
  throw new Error(message);
};
