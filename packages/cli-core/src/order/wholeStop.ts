import type { ExchangeLike } from '../types';
import type { Position } from '@tealstreet/safe-cex/src/types';

/**
 * Venues whose only stop is a sized market one, and whose position size is the order size as it stands.
 * Another venue without whole-position stops keeps the shared refusal until its units are checked.
 */
const SIZED_MARKET_STOPS: ReadonlySet<string> = new Set(['derive']);

export const hasOnlySizedMarketStops = (exchange: Pick<ExchangeLike, 'name'>) => SIZED_MARKET_STOPS.has(exchange.name);

/** A whole-position stop's amount: 0, the venue's own whole stop, or what the position holds now. */
export const wholeStopAmount = (exchange: Pick<ExchangeLike, 'name'>, position: Pick<Position, 'contracts'>) =>
  hasOnlySizedMarketStops(exchange) ? Math.abs(position.contracts) : 0;

/** Added to the confirmation where the stop is sized: it does not follow a position that grows. */
export const sizedStopNote = (amount: number) =>
  amount === 0 ? '' : ` It covers the ${amount} you hold now. If you add to the position, set the stop again.`;
