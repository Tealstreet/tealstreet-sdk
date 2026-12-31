import { getAddress } from 'ethers/address';
import { computeAddress } from 'ethers/transaction';

/** The settings a form can check before it saves; each host has its own words for them. */
export type InvalidAccountField = 'vault' | 'apiSecret';

const accepts = (check: () => unknown): boolean => {
  try {
    check();
    return true;
  } catch {
    // The error can quote the value, so it goes no further.
    return false;
  }
};

/**
 * The Hyperliquid setting nothing could be signed with, as the engine judges it (`setup_problem.rs`).
 * Hyperliquid's reads accept such an account, so without this it is saved, loads, and then has every
 * order refused. A missing value is the form's own business. Never pass a result's cause on: the
 * private key must not reach a message or a log.
 */
export const invalidAccountField = (account: {
  exchange: string;
  apiSecret?: string;
  vault?: string;
}): InvalidAccountField | undefined => {
  if (!/^hyperliquid(spot)?$/.test(account.exchange)) return undefined;
  const vault = account.vault?.trim();
  if (vault && !accepts(() => getAddress(vault))) return 'vault';
  const secret = account.apiSecret;
  if (!secret) return undefined;
  const digits = /^(?:0x)?([0-9a-f]{64})$/i.exec(secret)?.[1];
  return digits && accepts(() => computeAddress(`0x${digits}`)) ? undefined : 'apiSecret';
};
