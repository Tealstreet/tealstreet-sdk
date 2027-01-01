import { signerOf } from './invalidAccountField';

const ADDRESS = /^0x[0-9a-f]{40}$/i;

const ask = async (type: string, user: string, signal?: AbortSignal): Promise<unknown> => {
  const response = await fetch('https://api.hyperliquid.xyz/info', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ type, user }),
    signal,
  });
  if (!response.ok) throw new Error(`Hyperliquid answered ${response.status}`);
  return response.json();
};

/**
 * Whether Hyperliquid says for certain that an account's signer does not belong to its main wallet, for a form
 * while the account is being entered. The engine decides the same way for a saved one (`account_owner.rs`): anything
 * but a certain answer is `false`, and a vault or sub-account address is not asked about. Only addresses are sent.
 */
export const mainWalletMismatch = async (
  account: { exchange: string; applicationId?: string; apiKey?: string; apiSecret?: string; vault?: string },
  signal?: AbortSignal,
): Promise<boolean> => {
  if (!/^hyperliquid(spot)?$/.test(account.exchange) || account.vault?.trim()) return false;
  const wallet = account.applicationId?.trim().toLowerCase() ?? '';
  const signer = ((account.apiSecret && signerOf(account.apiSecret)) || account.apiKey?.trim() || '').toLowerCase();
  if (!ADDRESS.test(wallet) || !ADDRESS.test(signer) || wallet === signer) return false;
  try {
    const answer = (await ask('userRole', signer, signal)) as { role?: unknown; data?: { user?: unknown } } | null;
    const owner = answer?.role === 'user' ? signer : answer?.role === 'agent' ? answer.data?.user : undefined;
    if (typeof owner !== 'string' || !ADDRESS.test(owner) || owner.toLowerCase() === wallet) return false;
    // A multi-signature account reads as an ordinary one, so it is asked for by name.
    return (await ask('userToMultiSigSigners', wallet, signal)) === null;
  } catch {
    return false;
  }
};
