import type { Order } from '@tealstreet/safe-cex/src/types';

import { getDefaultStore } from 'jotai';

import {
  resolveEnforcedRiskAccount,
  withEnforcedRiskDefaults,
} from '@tealstreet/script-api-core/src/order/enforcedRiskSettings';
import { appSettingsAtom } from '@/atoms/settings.atoms';
import { world } from './world';

/** The gate's settings read, as `enforcedRiskGate.ts` makes it. */
export const enforcedRiskPolicyFor = (account: string) =>
  resolveEnforcedRiskAccount(
    withEnforcedRiskDefaults(
      (getDefaultStore().get(appSettingsAtom) as { trade?: { enforcedRiskMode?: unknown } }).trade?.enforcedRiskMode,
    ),
    account,
  );

/** The web gate's own conversion, not a mock: a stub here hid the units drifting apart (TEAL-866). */
export const placementAmountOf = (order: Order, size: number): number | undefined =>
  world.placementAmountOf(order, size);

export const refuseEnforcedRisk = (message: string): never => {
  throw new Error(message);
};
