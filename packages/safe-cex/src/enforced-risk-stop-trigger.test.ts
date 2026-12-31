import type { ExchangeName } from './types';

import { describe, expect, it } from 'vitest';

import { exchangeMetadata, getExchangeMetadata, resolveEnforcedRiskStopTrigger } from './exchangeMetadata';
import { OrderStopTriggerType } from './types';

describe('enforced-risk stop trigger', () => {
  const markVenues = (Object.keys(exchangeMetadata) as ExchangeName[]).filter((venue) =>
    exchangeMetadata[venue].supportedTPSLTriggerTypes.includes(OrderStopTriggerType.MarkPrice),
  );
  it.each([...new Set([...markVenues, 'blofin', 'bitget', 'bitgetinverse', 'bitgetusdc'] as ExchangeName[])])(
    'uses mark on %s even with Last selected',
    (venue) => {
      const metadata = getExchangeMetadata(venue, { tpslOrderPath: 'position' });
      expect(resolveEnforcedRiskStopTrigger(metadata, OrderStopTriggerType.LastPrice)).toBe(
        OrderStopTriggerType.MarkPrice,
      );
    },
  );

  it('uses index on Apex Omni even with Last selected', () => {
    expect(resolveEnforcedRiskStopTrigger(exchangeMetadata.apexomni, OrderStopTriggerType.LastPrice)).toBe(
      OrderStopTriggerType.IndexPrice,
    );
  });

  it('omits a trigger override for Hyperliquid, where the venue fixes it to mark', () => {
    expect(
      resolveEnforcedRiskStopTrigger(exchangeMetadata.hyperliquid, OrderStopTriggerType.LastPrice),
    ).toBeUndefined();
  });
});
