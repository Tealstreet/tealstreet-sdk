import type { Market, OrderSide } from '@tealstreet/safe-cex/src/types';
import type { TwapOptions } from '@tealstreet/safe-cex/src/webworker/twap/TwapOptions';
import type { TwapTaskParams } from '../../types';

/**
 * The one seam from a CLI TWAP task to the safe-cex runtime. Task duration is
 * ms; TwapOptions.duration is minutes (TwapInstance multiplies by 60_000). Merge
 * 43fb0925c dropped this helper and every CLI TWAP waited ~20 days per slice.
 */
export function twapTaskParamsToOptions(
  params: TwapTaskParams,
  ctx: { accountName: string; market: Market; side: OrderSide },
): TwapOptions {
  return {
    accountName: ctx.accountName,
    activeMarket: ctx.market,
    size: params.totalSize,
    duration: params.duration / 60_000,
    ordersCount: params.slices,
    side: ctx.side,
    chaserDelay: 1000,
    reduceOnly: params.reduceOnly ?? false,
    randomnessPercentage: 0,
    useLimitOrders: false,
    useChaserOrders: params.useChaserOrders ?? false,
    timeoutPct: params.timeoutPct,
    timeoutAction: params.timeoutAction,
    failAction: params.failAction,
    origin: 'cli',
  };
}
