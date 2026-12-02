import type { AxiosInstance } from 'axios';
import type { BaseExchange } from '../../../exchanges/base';
import type { ExchangeOptions } from '../../../types';

import { installTransportAdapter, safeCexAxiosCreate } from '../../../safeCexAxiosCreate';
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
