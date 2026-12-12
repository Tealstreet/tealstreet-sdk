import type { EnforcedRiskBook, EnforcedRiskStopEdit } from './enforcedRisk';
import type { EnforcedRiskMessageInfo } from './enforcedRiskMessages';

import { describe, expect, it } from 'vitest';

import { exchangeMetadata } from '@tealstreet/safe-cex/src/exchangeMetadata';
import { OrderSide, PositionSide } from '@tealstreet/safe-cex/src/types';
import { decideEntryStopAmend, decideStopEdit, enforceOpeningRisk } from './enforcedRisk';
import {
  enforcedRiskBook,
  LINEAR_BTCUSDT,
  limitBuy,
  limitEntry,
  marketBuy,
  openPosition,
  stopOrder,
  workedExamples,
} from './enforcedRisk.fixtures';
import {
  autoStopUnavailableMessage,
  autoStopUnavailableMessageInfo,
  autoStopVenueSupport,
} from './enforcedRiskAutoStopVenues';

const LONG = PositionSide.Long;
const edit = (book: EnforcedRiskBook, changes: Partial<EnforcedRiskStopEdit> = {}) =>
  decideStopEdit(book, LONG, { orderId: 'stop', fromPrice: 59_000, toPrice: 58_000, ...changes }, 'refuse');
const simple = () =>
  enforcedRiskBook({
    positions: [openPosition(LONG, 0.01, 60_000)],
    orders: [stopOrder(LONG, 59_000, 0, { id: 'stop' })],
  });
// Check the serialized contract as well: hosts can carry this over a worker boundary.
const assertMessage = (result: unknown, message: string, messageInfo: EnforcedRiskMessageInfo) => {
  expect(result).toMatchObject({ message, messageInfo });
  expect(JSON.parse(JSON.stringify(result))).toMatchObject({ message, messageInfo });
};

describe('enforced-risk message metadata', () => {
  it('distinguishes new and current unreadable stop prices under the same refusal code', () => {
    assertMessage(edit(simple(), { toPrice: NaN }), 'Stop not moved: the new stop price cannot be read.', {
      kind: 'stopNewPriceUnreadable',
      params: {},
    });
    assertMessage(edit(simple(), { fromPrice: NaN }), "Stop not moved: the stop's current price cannot be read.", {
      kind: 'stopCurrentPriceUnreadable',
      params: {},
    });
  });

  it('describes unreadable size, a non-reducing larger stop and a smaller stop past the market', () => {
    assertMessage(
      edit(simple(), { fromNativeSize: 1, toNativeSize: NaN }),
      'Stop not resized: its size cannot be read. A larger stop, or moving it closer, still works.',
      { kind: 'stopSizeUnreadable', params: {} },
    );
    assertMessage(
      edit(simple(), { fromNativeSize: 1, toNativeSize: 2 }),
      'Stop not made larger: it is not reduce-only, so the extra size could open a position. Moving it closer still works.',
      { kind: 'stopLargerNotReduceOnly', params: {} },
    );
    assertMessage(
      edit(simple(), { fromNativeSize: 'whole', toNativeSize: 0.005, toPrice: 61_000 }),
      'Stop not made smaller: past the market it fires at once, and what it would leave unstopped cannot be measured. Keep its size there, or make it smaller on the loss side of the market.',
      { kind: 'stopSmallerPastMarket', params: {} },
    );
  });

  it('exposes the farthest price rather than requiring extraction from English', () => {
    assertMessage(
      edit(workedExamples.linearAddMore(), { toPrice: 58_500 }),
      'Stop not moved: that price risks more than the max loss. The farthest stop within it is 58935.4.',
      { kind: 'stopPriceExceedsMaxLoss', params: { farthest: 58_935.4 } },
    );
  });

  it('distinguishes the stop-limit variants sharing stopNotFound', () => {
    const limited = (limit: number) =>
      enforcedRiskBook({
        positions: [openPosition(LONG, 0.01, 60_000)],
        orders: [stopOrder(LONG, 59_000, 0, { id: 'stop', extra: { conditionalOrderPrice: limit } })],
      });
    assertMessage(
      edit(limited(60_100)),
      'Stop not moved. Its limit at 60100 is past the market: fired, it would rest unfilled and close nothing.',
      { kind: 'stopLimitPastMarket', params: { limit: 60_100 } },
    );
    assertMessage(
      edit(limited(58_500)),
      'Stop not moved farther: past its limit at 58500 it would never fill. The farthest stop within the max loss is 58500.',
      { kind: 'stopLimitExceeded', params: { limit: 58_500, farthest: 58_500 } },
    );
    assertMessage(
      edit(limited(59_000)),
      'Stop not moved farther. Past its limit at 59000 it would never fill. Moving it closer still works.',
      {
        kind: 'stopEditRefused',
        params: {
          action: 'moveFarther',
          recovery: 'closer',
          why: { kind: 'stopPastLimit', params: { limit: 59_000 } },
        },
      },
    );
    assertMessage(
      edit(simple(), { orderId: 'missing' }),
      'Stop not moved farther. That stop is not a working stop loss on this trade, so its risk cannot be measured. Moving it closer still works.',
      {
        kind: 'stopEditRefused',
        params: { action: 'moveFarther', recovery: 'closer', why: { kind: 'stopMissing', params: {} } },
      },
    );
  });

  it('exposes the smallest fitting stop size', () => {
    const market = { ...LINEAR_BTCUSDT, takerFee: 0, precision: { amount: 0.1, price: 0.01 } };
    const book = enforcedRiskBook({
      market,
      bufferBps: 0,
      referencePrice: 100,
      maxLoss: { kind: 'amount', value: 10 },
      positions: [openPosition(LONG, 1, 100, market)],
      orders: [stopOrder(LONG, 95, 1, { id: 'stop' }), stopOrder(LONG, 80)],
    });
    assertMessage(
      edit(book, { fromPrice: 95, toPrice: 95, fromNativeSize: 1, toNativeSize: 0.5, reduceOnly: true }),
      'Stop not made smaller: that size risks more than the max loss. The smallest stop within it is 0.7.',
      { kind: 'stopSizeExceedsMaxLoss', params: { smallest: 0.7 } },
    );
  });

  it.each([false, true])(
    'exposes stranded entries, a covering price and cancellation advice (far stop=%s)',
    (hasFar) => {
      const market = { ...LINEAR_BTCUSDT, precision: { amount: 0.001, price: 0.01 } };
      const entry = { orderId: 'entry', side: OrderSide.Buy, price: 95, nativeSize: 1 };
      const book = {
        ...enforcedRiskBook({
          market,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 30 },
          positions: [openPosition(LONG, 1, 100, market)],
          orders: [
            stopOrder(LONG, 90, 0, { id: 'stop' }),
            ...(hasFar ? [stopOrder(LONG, 60)] : []),
            limitEntry(LONG, 95, 1, { id: 'entry' }),
          ],
        }),
        bracketStopOf: () => null,
      };
      assertMessage(
        edit(book, { fromPrice: 90, toPrice: 97 }),
        hasFar
          ? 'Stop not moved: that price risks more than the max loss. The resting entry buy 1 at 95 would fill after this stop closes the trade, and only a farther stop closes it. Cancel it first. The nearest stop within the max loss is 94.99.'
          : 'Stop not moved. The resting entry buy 1 at 95 would fill after the stops close the trade, with no stop loss to close it. Cancel it first. The nearest stop that keeps it covered is 94.99.',
        hasFar
          ? { kind: 'stopLoweringExceedsMaxLoss', params: { action: 'move', entries: [entry], nearest: 94.99 } }
          : {
              kind: 'stopEntriesStranded',
              params: { action: 'move', entries: [entry], covering: 94.99, cancel: true, pastMarket: false },
            },
      );
    },
  );

  it('carries opening cap size and closing advice separately', () => {
    assertMessage(
      enforceOpeningRisk(workedExamples.linearFirstEntry(), marketBuy(60_000, 1), 'refuse'),
      'Not sent. Only 0.089 fits within the max loss.',
      {
        kind: 'openingRefused',
        params: { closing: 'none', why: { kind: 'openingSizeCap', params: { availableSize: 0.089 } } },
      },
    );
    const book = enforcedRiskBook({ positions: [openPosition(PositionSide.Short, 0.01, 60_000)] });
    assertMessage(
      enforceOpeningRisk(book, marketBuy(60_000, 0.02), 'refuse'),
      'Not sent: this order would flip the position, and its opening part is refused. The trade has no stop loss. A reduce-only close of the existing position goes through.',
      {
        kind: 'openingRefused',
        params: { closing: 'flip', why: { kind: 'riskReason', params: { reason: 'noStop' } } },
      },
    );
  });

  it.each([
    [0.005, {}, 'Send it as a market order instead.'],
    [0.01, { size: '0.005' }, 'Send a market order of 0.005 instead; that size fits within the max loss.'],
  ] as const)('keeps market alternative advice for size %s', (size, params, advice) => {
    const book = { ...workedExamples.linearAddMore(), attachedStopOnResting: false };
    assertMessage(
      enforceOpeningRisk(book, limitBuy(59_900, size), 'refuse'),
      `Not sent. This venue can't attach a stop loss to a resting order of this type. ${advice}`,
      {
        kind: 'openingRefused',
        params: {
          closing: 'none',
          why: { kind: 'restingOrderUnsupported', params: { advice: { kind: 'marketAlternative', params } } },
        },
      },
    );
  });

  it.each([
    [0.02, {}, 'it as a market order'],
    [0.1, { size: '0.083' }, 'a market order of 0.083'],
  ] as const)('includes the covering whole stop and optional market size for %s', (size, params, send) => {
    const book = enforcedRiskBook({
      attachedStopOnResting: false,
      positions: [openPosition(LONG, 0.05, 60_000)],
      orders: [stopOrder(LONG, 59_500, 0.03), stopOrder(LONG, 59_300, 0.02)],
    });
    assertMessage(
      enforceOpeningRisk(book, limitBuy(59_900, size), 'refuse'),
      `Not sent. This venue can't attach a stop loss to a resting order of this type. A market order needs a stop loss for the whole position: add one at 59300, then send ${send}.`,
      {
        kind: 'openingRefused',
        params: {
          closing: 'none',
          why: {
            kind: 'restingOrderUnsupported',
            params: { advice: { kind: 'marketAlternativeWithStop', params: { stopPrice: 59_300, ...params } } },
          },
        },
      },
    );
  });

  it('includes the refused market alternative reason', () => {
    const book = { ...workedExamples.linearAddMore(58_940), attachedStopOnResting: false };
    assertMessage(
      enforceOpeningRisk(book, limitBuy(59_900, 0.01), 'refuse'),
      "Not sent. This venue can't attach a stop loss to a resting order of this type. A market order would not be sent either. Not even one lot fits within the max loss.",
      {
        kind: 'openingRefused',
        params: {
          closing: 'none',
          why: {
            kind: 'restingOrderUnsupported',
            params: {
              advice: {
                kind: 'marketAlternativeRefused',
                params: { why: { kind: 'riskReason', params: { reason: 'exceedsMaxLoss' } } },
              },
            },
          },
        },
      },
    );
  });

  it.each([false, true])('keeps the entry-removal advice when hadStop=%s', (hadStop) => {
    const book = simple();
    assertMessage(
      decideEntryStopAmend(book, book, LONG, { fromStop: hadStop ? 59_000 : undefined, toStop: null }),
      `Entry's stop loss not removed. Without a stop of its own the entry could fill after the position closes, with no stop to close it. ${hadStop ? 'Move it instead, or cancel the entry.' : 'Cancel the entry instead.'}`,
      { kind: 'entryStopRemoval', params: { hadStop } },
    );
  });

  it('distinguishes positions not loaded from unknown size even though both return unknownSize', () => {
    const book = { ...simple(), positionsLoaded: false };
    assertMessage(
      decideEntryStopAmend(book, book, LONG, { fromStop: 59_000, toStop: 58_000 }),
      "Entry's stop loss not moved farther. Positions have not loaded. Retry when they have. Moving it closer still works.",
      {
        kind: 'entryStopRefused',
        params: { action: 'moveFarther', why: { kind: 'riskReason', params: { reason: 'positionsNotLoaded' } } },
      },
    );
  });

  it('retains each raw entry so a host can translate side, list and plural forms', () => {
    const entries = [
      { side: OrderSide.Buy, price: 59_900, nativeSize: 0.01 },
      { side: OrderSide.Buy, price: 59_800, nativeSize: 0.02, filled: true },
    ];
    const book = {
      ...simple(),
      extraEntries: entries,
      farthestBrackets: {},
    };
    const result = enforceOpeningRisk(book, marketBuy(60_000, 0.01), 'refuse');
    expect(result).toMatchObject({
      messageInfo: {
        kind: 'openingRefused',
        params: { why: { kind: 'riskReason', params: { reason: 'unknownBracket', entries: expect.any(Array) } } },
      },
    });
    if (
      result.send ||
      result.messageInfo?.kind !== 'openingRefused' ||
      result.messageInfo.params.why.kind !== 'riskReason'
    )
      throw new Error('expected named refusal');
    expect(result.messageInfo.params.why.params.entries).toEqual(expect.arrayContaining(entries));
  });

  it('carries warning entries on an allowed close-by-stop', () => {
    const entry = limitEntry(LONG, 59_500, 0.01, { id: 'entry' });
    const book = { ...simple(), orders: [...simple().orders, entry] };
    const result = edit(book, { toPrice: 60_100 });
    expect(result).toMatchObject({
      kind: 'allow',
      warning: {
        message:
          'Past the market this stop fires at once. The resting entry buy 0.01 at 59500 may then fill without it. Cancel it if the trade is done.',
        messageInfo: {
          kind: 'stopCloseWarning',
          params: { entries: [{ orderId: 'entry', side: OrderSide.Buy, price: 59_500, nativeSize: 0.01 }] },
        },
      },
    });
  });

  it.each([
    ['unknown', 'Unknown', 'unknownVenue', 'it is not a known venue'],
    [
      'binance',
      'Binance',
      'noGaplessReplace',
      'it allows one whole-position stop per side and cannot move it in place',
    ],
  ] as const)('gives stable venue availability metadata for %s', (venue, label, reason, why) => {
    const support = autoStopVenueSupport(venue);
    expect(autoStopUnavailableMessage(label, support)).toBe(`Auto stop loss isn't available on ${label} yet: ${why}.`);
    expect(autoStopUnavailableMessageInfo(label, support)).toEqual({
      kind: 'autoStopUnavailable',
      params: { venueLabel: label, reason },
    });
  });

  it('describes a venue whose sized stops lock the position', () => {
    const original = exchangeMetadata.bitget.supportsInfinityStops;
    exchangeMetadata.bitget.supportsInfinityStops = false;
    try {
      const support = autoStopVenueSupport('bitget');
      expect(autoStopUnavailableMessage('Bitget', support)).toBe(
        "Auto stop loss isn't available on Bitget yet: its stops hold the position size, so a replacement cannot rest beside the old one.",
      );
      expect(autoStopUnavailableMessageInfo('Bitget', support)).toEqual({
        kind: 'autoStopUnavailable',
        params: { venueLabel: 'Bitget', reason: 'locksPositionSize' },
      });
    } finally {
      exchangeMetadata.bitget.supportsInfinityStops = original;
    }
  });

  it('leaves legacy/custom support records on their English fallback', () => {
    const custom = { supported: false, why: 'custom reason' } as const;
    expect(autoStopUnavailableMessage('Custom', custom)).toBe(
      "Auto stop loss isn't available on Custom yet: custom reason.",
    );
    expect(autoStopUnavailableMessageInfo('Custom', custom)).toBeUndefined();
    expect(autoStopUnavailableMessageInfo('Bybit', autoStopVenueSupport('bybit'))).toBeUndefined();
  });
});
