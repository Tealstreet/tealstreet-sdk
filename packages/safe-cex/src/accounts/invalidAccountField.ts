import { getAddress } from 'ethers/address';
import { computeAddress } from 'ethers/transaction';

/** The settings a form can check before it saves; each host has its own words for them. */
export type InvalidAccountField = 'vault' | 'apiSecret' | 'apiKey';

const accepts = (check: () => unknown): boolean => {
  try {
    check();
    return true;
  } catch {
    // The error can quote the value, so it goes no further.
    return false;
  }
};

/** The address a private key signs for, as the engine reads the key. */
export const signerOf = (key: string): string | undefined => {
  const digits = /^(?:0x)?([0-9a-f]{64})$/i.exec(key)?.[1];
  if (!digits) return undefined;
  try {
    return computeAddress(`0x${digits}`);
  } catch {
    return undefined;
  }
};

/**
 * The Hyperliquid setting that needs correcting before an account is saved. A vault or private key is judged as
 * the engine does (`setup_problem.rs`): the exchange's reads accept such an account, so it loads and then has every
 * order refused. A mistyped API wallet address is named too, although the engine signs by the key alone. A missing
 * value is the form's own business. Never pass a cause on: the private key must not reach a message or a log.
 */
export const invalidAccountField = (account: {
  exchange: string;
  apiKey?: string;
  apiSecret?: string;
  vault?: string;
}): InvalidAccountField | undefined => {
  if (!/^hyperliquid(spot)?$/.test(account.exchange)) return undefined;
  const vault = account.vault?.trim();
  if (vault && !accepts(() => getAddress(vault))) return 'vault';
  const secret = account.apiSecret;
  const signer = secret ? signerOf(secret) : undefined;
  if (secret && !signer) return 'apiSecret';
  const apiWallet = account.apiKey?.trim();
  if (!apiWallet || accepts(() => getAddress(apiWallet))) return undefined;
  // Its own address in odd casing still names the right wallet, and such an account signs.
  return signer && apiWallet.toLowerCase() === signer.toLowerCase() ? undefined : 'apiKey';
};
