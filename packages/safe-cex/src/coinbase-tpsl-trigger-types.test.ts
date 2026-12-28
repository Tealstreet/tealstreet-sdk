import { describe, expect, it } from 'vitest';

import { exchangeMetadata, getExchangeMetadata, resolveEnforcedRiskStopTrigger } from './exchangeMetadata';
import { OrderStopTriggerType } from './types';

describe('Coinbase TP/SL trigger sources (TEAL-755)', () => {
  it.each(['BTC_USDC-PERPETUAL', 'BTC-PERP-INTX'])('offers Last and Mark on the perpetual %s', (symbol) => {
    const metadata = getExchangeMetadata('coinbase', { symbol });
    expect(metadata.supportedTPSLTriggerTypes).toEqual([
      OrderStopTriggerType.LastPrice,
      OrderStopTriggerType.MarkPrice,
    ]);
    // what the engine sends when no source is named
    expect(metadata.defaultSLTriggerType).toBe(OrderStopTriggerType.LastPrice);
    expect(resolveEnforcedRiskStopTrigger(metadata)).toBe(OrderStopTriggerType.MarkPrice);
  });

  it.each([undefined, 'BTC-USD', 'BIT-26DEC25-CDE'])(
    'offers none elsewhere (%s), where the venue refuses one',
    (symbol) => {
      expect(getExchangeMetadata('coinbase', { symbol })).toBe(exchangeMetadata.coinbase);
      expect(exchangeMetadata.coinbase.supportedTPSLTriggerTypes).toEqual([]);
    },
  );

  it('leaves Coinbase Spot alone', () => {
    expect(getExchangeMetadata('coinbasespot', { symbol: 'BTC-USD' })).toBe(exchangeMetadata.coinbasespot);
  });
});
