import type { SecondPosition } from '@tealstreet/safe-cex/src/store/secondPosition';
import type { ExchangeLike } from '../types';

import { formatAmount } from '@tealstreet/script-api-core/src/order/downSizeReduceOrder';

const sizeText = (exchange: ExchangeLike, { symbol, contracts }: SecondPosition): string =>
  formatAmount(contracts, exchange.store?.markets?.find((market) => market.symbol === symbol)?.precision?.amount ?? 0);

/** After a close: the Rust `close` says it in the same words. */
export const otherStillOpenText = (exchange: ExchangeLike, other: SecondPosition): string =>
  `Your other ${other.symbol} ${other.side} position (${other.marginType}, ${sizeText(exchange, other)}) is still open.`;

/** Beside a list of positions. */
export const alsoOpenText = (exchange: ExchangeLike, other: SecondPosition): string =>
  `You also have ${other.marginType === 'isolated' ? 'an isolated' : 'a cross'} ${other.symbol} ${other.side} position of ${sizeText(exchange, other)}. ` +
  `It isn’t in this list, and Auto SL doesn’t cover it. Manage it on the exchange.`;
