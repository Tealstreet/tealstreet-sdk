/** The published entry: `../../src/cosigned` as it is, plus the venues this app ships. */
import type { ClientOrderIdPlaceOrderOpts, PlacedOrderRef } from '@tealstreet/safe-cex/src/exchanges/clientOrderId';
import type { PlaceOrderOpts as EngineOrder } from '@tealstreet/safe-cex/src/types';
import type { CosignedVenue } from './engine';
import type { ExchangeOptions } from './ownBuilder';

import { ExchangeError } from '@tealstreet/safe-cex-wasm/host';
import { virtualClock } from '@tealstreet/safe-cex/src/utils/virtualClock';

import {
  createCosignedClient as createClient,
  type CosignedAccount as ClientAccount,
  type CosignedAccountOptions as ClientAccountOptions,
  type CosignedClientOptions as ClientOptions,
  type CosignedExchange,
  type RemovedAlgosReport,
} from '../../src/cosigned/cosignedClient';
import { requireVenue, useVenues } from './engine';
import { hyperliquidTime } from './hyperliquidTime';
import { withOwnBuilder } from './ownBuilder';

/** The exchanges this package offers. Hyperliquid's spot markets are part of `hyperliquid`. */
export type ExchangeName = 'hyperliquid';

const OFFERED: readonly string[] = ['hyperliquid'] satisfies ExchangeName[];

/** A page in plain JavaScript can pass what the types refuse. */
function requireOffered(exchangeName: string): void {
  if (OFFERED.includes(exchangeName)) return;
  const message =
    exchangeName === 'hyperliquidspot'
      ? "Spot is part of the 'hyperliquid' exchange: add that account with enableSpotMarkets: true"
      : `This package does not offer ${exchangeName}, only ${OFFERED.join(', ')}`;
  throw new ExchangeError(message, { message, kind: 'unsupported', outcome: 'notSent' });
}

/** Each enum field takes its member or its plain string: `OrderSide.Buy` or `'buy'`. */
type WithStrings<T> = { [K in keyof T]: T[K] extends string | undefined ? T[K] | `${NonNullable<T[K]>}` : T[K] };

export type PlaceOrderOpts = WithStrings<EngineOrder>;

export type BaseExchange = CosignedExchange & {
  placeOrder(opts: PlaceOrderOpts): Promise<string[]>;
  placeOrders(orders: PlaceOrderOpts[]): Promise<string[]>;
  placeOrderWithClientOrderId(opts: WithStrings<ClientOrderIdPlaceOrderOpts>): Promise<PlacedOrderRef>;
  mintClientOrderId(opts: PlaceOrderOpts): string | undefined;
};

export interface CosignedAccountOptions extends Omit<ClientAccountOptions, 'exchangeName' | 'options'> {
  exchangeName: ExchangeName;
  /** The account's options. `secret` stays in this page. */
  options: ExchangeOptions;
}

export interface CosignedAccount extends ClientAccount {
  exchange: BaseExchange;
}

export interface CosignedClientOptions extends ClientOptions {
  /** The venues this app trades, each imported from its own subpath, e.g. `/hyperliquid`. */
  venues: readonly CosignedVenue[];
}

export interface CosignedClient {
  addAccount(account: CosignedAccountOptions): Promise<CosignedAccount>;
  /**
   * Whether an order sent now would find its connection open and signed in. It informs only: an order is
   * tried either way. Undefined until the first attempt to connect ends, and for a session whose orders
   * go straight to Hyperliquid.
   */
  readonly orderRouteOpen: boolean | undefined;
  /** Stops every account's session on the server, then closes the socket. */
  close(): void;
}

/** Opens the socket. One client per page: add every account to it. */
export function createCosignedClient({ venues, ...options }: CosignedClientOptions): CosignedClient {
  const client = createClient(options);
  useVenues(venues);
  virtualClock.setServerTimeSource(hyperliquidTime);
  return {
    async addAccount(account) {
      requireOffered(account.exchangeName);
      requireVenue(account.exchangeName);
      return client.addAccount({ ...account, options: withOwnBuilder(account.options) });
    },
    get orderRouteOpen() {
      return client.orderRouteOpen;
    },
    close: client.close,
  };
}

export type { CosignedVenue, ExchangeOptions, RemovedAlgosReport };
export type { ConnectionProblem } from '../../src/cosigned/accessTokens';
export { TokenRefusedError } from '../../src/cosigned/accessTokens';
export type {
  ApprovedHyperliquid,
  HyperliquidApiWallet,
  HyperliquidApprovalErrorCode,
  HyperliquidApprovalRequest,
  HyperliquidApprovals,
  HyperliquidTypedData,
  PreparedHyperliquidApprovals,
  PrepareHyperliquidApprovals,
} from '../../src/cosigned/hyperliquidApprovals';
export {
  HyperliquidApprovalError,
  prepareHyperliquidApprovals,
  readHyperliquidApprovals,
} from '../../src/cosigned/hyperliquidApprovals';
export type { HostSignRefusalReport } from '../../src/cosigned/signRefusal';
export { ExchangeError };
export { OrderSide, OrderStatus, OrderTimeInForce, OrderType, PositionSide } from '@tealstreet/safe-cex/src/types';
export type { Balance, Market, Order, PartialFill, Position, Ticker } from '@tealstreet/safe-cex/src/types';
