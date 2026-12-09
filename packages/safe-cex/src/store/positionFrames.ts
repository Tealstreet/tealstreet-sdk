import type { Frame } from '@tealstreet/safe-cex-wasm/wire';
import type { StoreData } from '../generated/StoreData';
import type { Market, Position } from '../types';

import { positionEnums } from '@tealstreet/safe-cex-wasm/wire';
import { MarginType, PositionMode, PositionSide } from '../types';

const sides = { long: PositionSide.Long, short: PositionSide.Short };
const modes = { hedged: PositionMode.Hedged, oneway: PositionMode.OneWay };
const margins = { cross: MarginType.Cross, isolated: MarginType.Isolated };
/** The frame writes an unpublished option value as NaN; it is unknown, never zero. */
const published = (value: number): number | null => (Number.isNaN(value) ? null : value);

/** Decode the native Position contract without repairing numbers, sizes or identity. */
export function readPositionFrame(
  frame: Frame,
  store: Pick<StoreData, 'markets'>,
  markets?: readonly Market[],
): Position[] | undefined {
  const positions = frame.positions();
  if (positions) {
    const rows: Position[] = [];
    const greekTable = frame.positionGreeks?.();
    const greeksById = new Map<string, NonNullable<Position['option']>>();
    if (greekTable) {
      for (let i = 0; i < greekTable.count; i++) {
        const settlement = greekTable.settlement(i);
        greeksById.set(greekTable.positionId(i), {
          ...(greekTable.hasGreeks(i) && {
            greeks: {
              delta: published(greekTable.delta[i]),
              gamma: published(greekTable.gamma[i]),
              vega: published(greekTable.vega[i]),
              theta: published(greekTable.theta[i]),
              rho: published(greekTable.rho[i]),
              convention: greekTable.convention(i),
              units: greekTable.units(i),
            },
          }),
          markIv: published(greekTable.markIv[i]),
          maintenanceMargin: published(greekTable.maintenanceMargin[i]),
          ...(settlement && { settlement: { status: settlement, price: published(greekTable.settlementPrice[i]) } }),
        });
      }
    }
    const predictionHoldings = frame.predictionHoldings?.();
    const holdingFlags = predictionHoldings && new Map<number, number>();
    if (predictionHoldings && holdingFlags) {
      for (let i = 0; i < predictionHoldings.count; i++)
        holdingFlags.set(predictionHoldings.market[i], predictionHoldings.flags[i]);
    }
    for (let i = 0; i < positions.count; i++) {
      const enums = positionEnums(positions.enums[i]);
      const symbol = positions.symbol(i);
      const market = markets ? markets[positions.market[i]] : store.markets.find((row) => row.symbol === symbol);
      const mode = enums.positionMode === undefined ? undefined : modes[enums.positionMode];
      if (enums.side === undefined) throw new Error('missing Position side');
      const id = positions.id(i);
      const contractsNative = positions.contractsNative[i];
      const unrealizedPnlNative = positions.unrealizedPnlNative[i];
      // Native null means unknown. Preserve it without a numeric fallback.
      const liquidationPrice = positions.liquidationPrice[i];
      const notional = positions.notional[i];
      if (!Number.isNaN(notional) && !Number.isFinite(notional)) throw new Error('invalid Position notional');
      const realizedPnl = positions.realizedPnl[i];
      const marginSize = positions.marginSize[i];
      const lastUpdate = positions.lastUpdate[i];
      rows.push({
        id,
        ...(greeksById.has(id) && { option: greeksById.get(id) }),
        symbol,
        side: sides[enums.side],
        ...(market?.info?.conditionId && {
          info: {
            tokenId: market.id,
            conditionId: market.info.conditionId,
            redeemable: ((holdingFlags?.get(positions.market[i]) ?? 0) & 1) !== 0,
            mergeable: ((holdingFlags?.get(positions.market[i]) ?? 0) & 2) !== 0,
          },
        }),
        entryPrice: positions.entryPrice[i],
        notional: Number.isNaN(notional) ? null : notional,
        leverage: positions.leverage[i],
        unrealizedPnl: positions.unrealizedPnl[i],
        contracts: positions.contracts[i],
        ...((contractsNative !== undefined || unrealizedPnlNative !== undefined) && {
          extra: {
            ...(contractsNative !== undefined && { contractsNative }),
            ...(unrealizedPnlNative !== undefined && { unrealizedPnlNative }),
          },
        }),
        liquidationPrice,
        ...(mode !== undefined && { positionMode: mode }),
        ...(enums.marginType !== undefined && { marginType: margins[enums.marginType] }),
        ...(realizedPnl !== undefined && { realizedPnl }),
        ...(marginSize !== undefined && { marginSize }),
        ...(lastUpdate !== undefined && { lastUpdate }),
      });
    }
    return rows;
  }
  return undefined;
}
