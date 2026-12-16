import { getDefaultStore } from 'jotai';

import { authenticatedUserIdAtom } from '@/atoms/auth.atoms';
import { AccountBindingChangedError, getAccountOwnerLifetime } from '@/order/ownerBinding';
import { world } from './world';

export {
  AccountBindingChangedError,
  captureAccountOwner,
  getAccountOwnerEpoch,
  subscribeAccountOwnerEpoch,
} from '@/order/ownerBinding';

/** The maintainer tests' binding: the world's engine while `world.current` holds. */
const binding = {
  get engine() {
    return world.engine;
  },
  get epoch() {
    return getAccountOwnerLifetime();
  },
  get owner() {
    return getDefaultStore().get(authenticatedUserIdAtom);
  },
  getEngine: () => (world.current ? world.engine : undefined),
  assertCurrent: () => {
    if (!world.current) throw new AccountBindingChangedError();
  },
  isCurrent: () => world.current,
};
export type AccountBinding = typeof binding;
export const captureAccountBinding = (..._args: unknown[]) => binding;
export const captureAccountBindingForRead = (..._args: unknown[]) => binding;
