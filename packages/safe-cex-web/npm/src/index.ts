/** The published entry: `../../src/cosigned` as it is, plus the venues this app ships. */
import type { CosignedVenue } from './engine';

import {
  createCosignedClient as createClient,
  type CosignedAccount,
  type CosignedAccountOptions,
  type CosignedClientOptions as ClientOptions,
} from '../../src/cosigned/cosignedClient';
import { requireVenue, useVenues } from './engine';

export interface CosignedClientOptions extends ClientOptions {
  /** The venues this app trades, each imported from its own subpath, e.g. `/hyperliquid`. */
  venues: readonly CosignedVenue[];
}

export interface CosignedClient {
  addAccount(account: CosignedAccountOptions): Promise<CosignedAccount>;
  /** Stops every account's session on the server, then closes the socket. */
  close(): void;
}

/** Opens the socket. One client per page: add every account to it. */
export function createCosignedClient({ venues, ...options }: CosignedClientOptions): CosignedClient {
  useVenues(venues);
  const client = createClient(options);
  return {
    async addAccount(account) {
      requireVenue(account.exchangeName);
      return client.addAccount(account);
    },
    close: client.close,
  };
}

export type { CosignedAccount, CosignedAccountOptions, CosignedVenue };
export { ExchangeError } from '@tealstreet/safe-cex-wasm/host';
export { OrderSide, OrderStatus, OrderTimeInForce, OrderType, PositionSide } from '@tealstreet/safe-cex/src/types';
export type { Balance, Market, Order, PlaceOrderOpts, Position, Ticker } from '@tealstreet/safe-cex/src/types';
