import { buildExchangeAccountConfig } from '@tealstreet/safe-cex/src/accounts/buildExchangeAccountConfig';
import { DemoAccountError, freeDemoAccountName, mintDemoKey } from '@tealstreet/safe-cex/src/accounts/demoAccount';
import { getAuthState, getProxyTokenFromConfig } from './auth';
import { BRAND } from './brand';
import { describeCause } from './error-cause';
import { addAccount, listAccounts, loadConfig, setDefaultAccount, updateAccount } from './config';
import { assertStorageSession, getStorageEpoch } from './storage-context';

const DEMO_EXCHANGE = 'paper';
const TIMEOUT_MS = 15_000;

export type OpenedDemoAccount =
  { ok: true; name: string; created: boolean; isDefault: boolean } | { ok: false; error: string };

/**
 * Mints the demo key with the CLI login and saves it. The service answers the same
 * account for the same login, so a demo account already saved keeps its name.
 * Never throws: a throw here reached only the log, and the command exited 0 in silence.
 */
export async function openDemoAccount(options: { setDefault?: boolean } = {}): Promise<OpenedDemoAccount> {
  try {
    return await mintAndSave(options);
  } catch (error) {
    return { ok: false, error: describeCause(error) };
  }
}

async function mintAndSave({ setDefault = false }: { setDefault?: boolean }): Promise<OpenedDemoAccount> {
  const epoch = getStorageEpoch();
  let key;
  try {
    key = await mintDemoKey({
      getToken: async () => (getAuthState().state === 'signed_in' && getProxyTokenFromConfig()) || '',
      fetchImpl: (url, init) => fetch(url, { ...init, signal: AbortSignal.timeout(TIMEOUT_MS) }),
    });
  } catch (error) {
    if (!(error instanceof DemoAccountError)) throw error;
    const next = error.reason === 'signed-out' ? `Run: ${BRAND.binName} login` : 'Try again later.';
    return { ok: false, error: `${error.message}. ${next}` };
  }
  // The key belongs to the login that asked; never save it under another one.
  assertStorageSession(epoch);

  const accounts = listAccounts();
  const existing = accounts.find((account) => account.exchange === DEMO_EXCHANGE);
  const name = existing?.name ?? freeDemoAccountName(accounts.map((account) => account.name));
  if (existing) updateAccount(name, key);
  else addAccount(buildExchangeAccountConfig({ name, exchange: DEMO_EXCHANGE, ...key }));
  if (setDefault) setDefaultAccount(name);
  return { ok: true, name, created: !existing, isDefault: loadConfig().defaultAccount === name };
}
