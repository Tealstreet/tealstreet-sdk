import type { Exchange } from '@tealstreet/safe-cex/src/exchanges/base';
import type { SpikeAccountView } from './engine';

/** Its `last` is always the mark (`Venue::last_is_trade` in the SDK), so a spike in it is not a traded move. */
const VENUES_WITHOUT_LAST_TRADE = new Set<string>(['derive']);

/** Its `last` is the mid until something streams the symbol's trades, which an open book or candle does. */
const VENUES_STREAMING_TRADES_ON_DEMAND = new Set<string>(['hyperliquid']);

export const publishesLastTrade = (venue: string): boolean => !VENUES_WITHOUT_LAST_TRADE.has(venue);
export const needsTradeStream = (venue: string): boolean => VENUES_STREAMING_TRADES_ON_DEMAND.has(venue);

/** `capabilities` answers true for every exchange until its engine's own record is loaded, so only the record counts. */
export const exchangeProvesFills = (exchange: object | null | undefined): boolean | undefined =>
  (exchange as { engineCapabilities?: { fillHistory?: boolean } } | null | undefined)?.engineCapabilities?.fillHistory;

export type SpikePositionLock = {
  readonly account: string;
  readonly symbol: string;
  readonly side: 'long' | 'short';
};

/** What the engine plans from: only the rules' own symbols, since it crosses into wasm on every price. */
export const spikeAccountView = (input: {
  readonly account: string;
  readonly exchange: Pick<Exchange, 'name'> & {
    readonly store: Partial<Pick<Exchange['store'], 'markets' | 'positions' | 'options'>>;
  };
  readonly symbols: ReadonlySet<string>;
  readonly ruleLabels: ReadonlySet<string>;
  /** The trader's position locks; empty while they are off. */
  readonly locks: readonly SpikePositionLock[];
  readonly autoStopActive: (symbol: string) => boolean;
}): SpikeAccountView => {
  const { account, exchange, symbols, ruleLabels, locks, autoStopActive } = input;
  const { markets = [], positions = [], options } = exchange.store;
  const named = markets.filter((market) => symbols.has(market.symbol));
  return {
    venue: exchange.name,
    // an empty list means "still loading", so an unknown symbol is only refused beside a market the account does list
    markets: named.length > 0 ? named : markets.slice(0, 1),
    positions: positions.filter((position) => symbols.has(position.symbol)),
    // locks are kept by label, and a rule may have been written where this account has another one
    locked: locks
      .filter((lock) => symbols.has(lock.symbol) && (lock.account === account || ruleLabels.has(lock.account)))
      .map(({ symbol, side }) => ({ symbol, side })),
    hedged: options?.isHedged === true,
    autoStopLabels: named.some((market) => autoStopActive(market.symbol)) ? [account] : [],
  };
};
