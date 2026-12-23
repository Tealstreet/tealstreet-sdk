import type { Market } from '@tealstreet/safe-cex/src/types';

export const createMockMarket = (): Market => ({
  id: 'BTCUSDT',
  symbol: 'BTCUSDT',
  base: 'BTC',
  quote: 'USDT',
  active: true,
  precision: { amount: 0.001, price: 0.01 },
  limits: { amount: { min: 0.001, max: 10000 }, leverage: { min: 1, max: 100 } },
  contractSize: 1,
  isInverse: false,
  isSpot: false,
});
