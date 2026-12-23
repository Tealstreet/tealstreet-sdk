import { StoreData, Writable } from '../../types';
import { BasePostprocessor } from './BasePostprocessor';

/**
 * Enriches direct TWAP limit orders so UI consumers can avoid manual edits on
 * orders still controlled by a running TWAP instance.
 */
export class TwapOrderEnrichmentPostprocessor extends BasePostprocessor {
  process(store: Writable<StoreData>): void {
    const twapByOrderId: Record<string, { id: string }> = {};

    for (const twap of store.activeTWAPs) {
      const ids = (twap as { currentOrderIds?: string[] }).currentOrderIds;
      if (!ids || ids.length === 0) continue;
      for (let i = 0; i < ids.length; i++) {
        twapByOrderId[ids[i]] = twap;
      }
    }

    if (Object.keys(twapByOrderId).length === 0) return;
    // FrameStore keeps order rows across frames (TEAL-388): replace them, never write into them.
    store.orders = store.orders.map((order) => {
      const ownerTwap = twapByOrderId[order.id];
      if (!ownerTwap) return order;
      return { ...order, extra: { ...order.extra, isFromTwap: true, twapId: ownerTwap.id } as typeof order.extra };
    });
  }
}
