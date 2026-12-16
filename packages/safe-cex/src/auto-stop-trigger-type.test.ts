import { describe, expect, it } from 'vitest';

import { getExchangeMetadata, resolveAutoStopTriggerType } from './exchangeMetadata';
import { OrderStopTriggerType } from './types';

describe('automatic stop trigger source', () => {
  it('advertises BloFin Last and Mark with Mark as the TP/SL default', () => {
    const metadata = getExchangeMetadata('blofin');
    expect(metadata.supportedTPSLTriggerTypes).toEqual([
      OrderStopTriggerType.LastPrice,
      OrderStopTriggerType.MarkPrice,
    ]);
    expect(metadata.defaultSLTriggerType).toBe(OrderStopTriggerType.MarkPrice);
    expect(metadata.defaultTPTriggerType).toBe(OrderStopTriggerType.MarkPrice);
    expect(resolveAutoStopTriggerType('blofin', 'position')).toBe(OrderStopTriggerType.MarkPrice);
    expect(resolveAutoStopTriggerType('blofin', 'entry')).toBe(OrderStopTriggerType.MarkPrice);
  });

  it('keeps Apex Omni on its Index default', () => {
    expect(resolveAutoStopTriggerType('apexomni', 'position')).toBe(OrderStopTriggerType.IndexPrice);
    expect(resolveAutoStopTriggerType('apexomni', 'entry')).toBe(OrderStopTriggerType.IndexPrice);
  });

  it('uses the venue-owned trigger when there is no configurable source', () => {
    expect(resolveAutoStopTriggerType('hyperliquid', 'position')).toBeUndefined();
    expect(resolveAutoStopTriggerType('bitget', 'entry')).toBeUndefined();
    expect(resolveAutoStopTriggerType('bitget', 'position')).toBe(OrderStopTriggerType.MarkPrice);
  });
});
