import type { AxiosInstance } from 'axios';
import type { BaseExchange } from '../../../exchanges/base';
import type { ExchangeOptions } from '../../../types';

import { getAddress } from 'ethers';

import { installTransportAdapter, safeCexAxiosCreate } from '../../../safeCexAxiosCreate';
import { signLogin } from './derive.account';
import { DERIVE_MAINNET_REST_URL, DERIVE_TESTNET_REST_URL } from './derive.types';

export const createPublicAPI = (options: ExchangeOptions, exchange: BaseExchange): AxiosInstance => {
  const xhr = safeCexAxiosCreate(
    {
      baseURL: options.testnet ? DERIVE_TESTNET_REST_URL : DERIVE_MAINNET_REST_URL,
      headers: { 'Content-Type': 'application/json' },
    },
    options,
    exchange,
  );
  installTransportAdapter(xhr, options, exchange.name);
  return xhr;
};

/** The owner wallet in checksum form, accepted with or without `0x`; anything else unchanged. */
export const ownerWallet = (key: string | undefined): string => {
  try {
    return getAddress(key ?? '');
  } catch {
    return key ?? '';
  }
};

/** The numeric subaccount ID, or undefined when blank; refuses what native construction refuses. */
export const subaccountId = (text: string | undefined): number | undefined => {
  const trimmed = text?.trim();
  if (!trimmed) return undefined;
  if (!/^\+?\d+$/.test(trimmed)) throw new Error('Derive subaccount must be its numeric ID');
  return Number(trimmed);
};

/** Private calls carry fresh `X-Derive*` login headers signed by the session key. */
export const createPrivateAPI = (options: ExchangeOptions, exchange: BaseExchange): AxiosInstance => {
  const xhr = createPublicAPI(options, exchange);
  xhr.interceptors.request.use(async (config) => {
    const { timestamp, signature } = await signLogin(options.secret ?? '');
    config.headers.set('X-DeriveWallet', ownerWallet(options.applicationId));
    config.headers.set('X-DeriveTimestamp', timestamp);
    config.headers.set('X-DeriveSignature', signature);
    return config;
  });
  return xhr;
};

/** REST methods are POST `/<method>` with bare params; the reply is still a JSON-RPC envelope. */
export const deriveCall = async <T>(xhr: AxiosInstance, method: string, params: object): Promise<T> => {
  const response = await xhr.post<{ result?: T; error?: { code: number; message: string; data?: unknown } }>(
    `/${method}`,
    params,
  );
  const body = response.data;
  if (body?.error) throw new Error(`Derive ${method} error ${body.error.code}: ${body.error.message}`);
  if (response.status < 200 || response.status >= 300 || body?.result === undefined)
    throw new Error(`Invalid Derive ${method} response (HTTP ${response.status})`);
  return body.result;
};
