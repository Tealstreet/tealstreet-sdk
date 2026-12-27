import { computeAddress } from 'ethers/transaction';

/**
 * The address of the agent key that signs for a private Hyperliquid account. The server requires it
 * beside `key`, which is the wallet the account reads.
 *
 * Undefined for any other account, and for a secret that is not a key: the server then refuses the
 * init. Never substitute the read wallet, and never log a derivation error, which can hold the key.
 */
export function hyperliquidSignerAddress(exchangeName: string, options: Record<string, unknown>): string | undefined {
  const { key, secret, publicOnly, publicDataOnly } = options;
  if (exchangeName !== 'hyperliquid' && exchangeName !== 'hyperliquidspot') return undefined;
  if (publicOnly === true || publicDataOnly === true || !key) return undefined;
  if (typeof secret !== 'string' || !/^(?:0x)?[a-fA-F0-9]{64}$/.test(secret)) return undefined;
  try {
    return computeAddress(secret.startsWith('0x') ? secret : `0x${secret}`);
  } catch {
    return undefined;
  }
}
