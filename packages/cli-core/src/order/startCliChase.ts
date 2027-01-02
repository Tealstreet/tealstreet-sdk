import type { ExchangeLike } from '../types';
import type { Exchange } from '@tealstreet/safe-cex/src/exchanges/base';
import type { OrderSide } from '@tealstreet/safe-cex/src/types';
import type { ChaserTerminate } from '@tealstreet/safe-cex/src/webworker/chaserOrder/ChaserOrderOptions';

import { ChaserOrderInstance } from '@tealstreet/safe-cex/src/webworker/chaserOrder/ChaserOrderInstance';
import { chaserOrderManagerInstance } from '@tealstreet/safe-cex/src/webworker/chaserOrder/ChaserOrderManager';
import { gateCliAlgoStart } from './enforcedRisk/gate';
import { isOptionMarket, optionRefusal } from './optionMarket';

export const refuseOptionChase = (exchange: ExchangeLike, symbol: string): void => {
  if (isOptionMarket(exchange.store?.markets?.find((market) => market.symbol === symbol)))
    throw new Error(optionRefusal('Chase', symbol));
};

/** Starts a chase, typed or a rule's, and returns its id. Enforced risk mode gates the whole chase here (Sam, 2026-12-13). */
export const startCliChase = (
  exchange: ExchangeLike,
  chase: {
    readonly symbol: string;
    readonly side: OrderSide;
    readonly nativeSize: number;
    readonly reduceOnly: boolean;
    readonly terminate?: ChaserTerminate;
    /** Echoed on its `chaser:complete`. */
    readonly clientId?: string;
  },
): string => {
  const { symbol, side, nativeSize, reduceOnly, terminate, clientId } = chase;
  refuseOptionChase(exchange, symbol);
  const size = gateCliAlgoStart(exchange, { symbol, side, nativeSize, reduceOnly, kind: 'chase' });
  // The legacy chaser consumes the full runtime exchange behind this command port.
  const instance = new ChaserOrderInstance(exchange as Exchange, {
    symbol,
    size,
    side,
    maxAttempts: 1000,
    reduceOnly,
    delay: 1_000,
    origin: 'cli',
    ...(terminate ? { terminate } : {}),
    ...(clientId ? { clientId } : {}),
  });
  chaserOrderManagerInstance.add(instance);
  return instance.id;
};
