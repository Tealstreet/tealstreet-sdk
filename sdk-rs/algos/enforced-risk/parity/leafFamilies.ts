import type { Family } from './families';
import type { Rng } from './generate';
import type { Order } from '@tealstreet/safe-cex/src/types';

import { exchangeMetadata } from '@tealstreet/safe-cex/src/exchangeMetadata';
import { OrderSide, OrderType } from '@tealstreet/safe-cex/src/types';
import { walkLossDirection } from '@tealstreet/safe-cex/src/utils/risk';
import { nativePositionSize } from '@tealstreet/safe-cex/src/utils/nativePositionSize';
import { roundDownToMultiple } from '../../../../packages/math/src/roundDownToMultiple';
import {
  roundToNearestMultiple,
  roundToNearestMultipleDown,
} from '../../../../packages/math/src/roundToNearestMultiple';
import { roundUpToMultiple } from '../../../../packages/math/src/roundUpToMultiple';
import { handleRoundingError } from '../../../../packages/math/src/handleRoundingError';
import {
  attachedLegEntry,
  foldAttachedLegs,
  isWorkingOpeningRow,
} from '../../../../packages/script-api-core/src/order/enforcedRiskAttachedLegs';
import {
  autoStopMoveAfterRefusal,
  autoStopRefusedForDistance,
} from '../../../../packages/script-api-core/src/order/enforcedRiskAutoStopRefusal';
import {
  autoStopPlacesBeforeCancel,
  autoStopUnavailableMessage,
  autoStopUnavailableMessageInfo,
  autoStopVenueSupport,
} from '../../../../packages/script-api-core/src/order/enforcedRiskAutoStopVenues';
import {
  attachedStopHeldBy,
  attachesStopOnResting,
  entryStopRefusedOn,
  marketEntryStopLimit,
  partialStopMinimum,
  placesRealStopWhileFlat,
} from '../../../../packages/script-api-core/src/order/enforcedRiskPlannedStopVenues';
import {
  enforcedRiskMaxLossValueError,
  enforcedRiskMaxLossValueFor,
  frozenMaxLossFor,
  parseEnforcedRiskMaxLoss,
  plannedStopFor,
  resolveEnforcedRiskAccount,
  withEnforcedRiskDefaults,
  withEnforcedRiskMaxLossByKind,
} from '../../../../packages/script-api-core/src/order/enforcedRiskSettings';
import {
  isRiskCurrencyQuote,
  pnlInRiskCurrency,
  positionValueInRiskCurrency,
  quoteToRiskCurrency,
  riskCurrencyOf,
  riskToNativeSize,
} from '../../../../packages/script-api-core/src/order/riskCurrency';
import { orderOut } from './book';
import { genBook, genScene } from './generate';

const VENUES = [...Object.keys(exchangeMetadata), 'notavenue', 'bybit', 'binance', 'hyperliquid', 'bitrue'];

/** Numbers that stress the formatting and rounding helpers: dyadic ties, float noise, huge and tiny values. */
const numberOf = (rng: Rng): number =>
  rng.pick([
    () => rng.range(-1e6, 1e6),
    () => rng.int(-4096, 4096) / 2048,
    () => rng.int(0, 1e6) / 1e6,
    () => 0.1 * rng.int(0, 100) + 0.2,
    () => rng.pick([0, -0, 1e21, -1e21, 1e-7, 123456789012345.5, 0.5, 2.5, -2.5, 1.005, NaN, Infinity, -Infinity]),
    () => 10 ** rng.int(-12, 22) * rng.range(1, 10),
  ])();

const stepOf = (rng: Rng) => rng.pick([0.1, 0.5, 0.01, 1, 0.001, 0.0001, 0.25, 3, 1e-8]);

/** Values a stored setting may hold after any past build, a hand edit or a sync merge. */
const rawOf = (rng: Rng, depth = 0): unknown => {
  const leaf = () =>
    rng.pick([
      null,
      true,
      false,
      0,
      1,
      -1,
      0.5,
      100,
      1e9,
      '',
      'x',
      '5',
      'percentOfAdjustedBalance',
      'amount',
      [],
      [1, 2],
    ]);
  if (depth > 2 || rng.chance(0.3)) return leaf();
  return Object.fromEntries(
    Array.from({ length: rng.int(0, 4) }, () => [
      rng.pick([
        'kind',
        'value',
        'maxLoss',
        'exempt',
        'maxLossByKind',
        'enabled',
        'bufferBps',
        'accountOverrides',
        'autoStopLoss',
        'acc',
        'other',
        'from',
        'long',
        'short',
        'SYM',
      ]),
      rawOf(rng, depth + 1),
    ]),
  );
};

/** A max loss as stored JSON can hold it: finite values only, valid or not. */
const jsonMaxLossOf = (rng: Rng) =>
  rng.chance(0.5)
    ? { kind: 'percentOfAdjustedBalance' as const, value: rng.pick([1, 2, 0.5, 100, 101, 0, -1]) }
    : { kind: 'amount' as const, value: rng.pick([10, 500, 0, -5]) };

const maxLossOf = (rng: Rng) =>
  rng.chance(0.5)
    ? { kind: 'percentOfAdjustedBalance' as const, value: rng.pick([1, 2, 0.5, 100, 101, 0, -1, NaN]) }
    : { kind: 'amount' as const, value: rng.pick([10, 500, 0, -5, NaN, Infinity]) };

const modeSettingsOf = (rng: Rng) => {
  const accounts = ['main', 'alt', 'acc'];
  return withEnforcedRiskDefaults({
    enabled: rng.chance(0.85),
    maxLoss: maxLossOf(rng),
    bufferBps: rng.pick([0, 5, 50, 1000, 2000, -1, NaN]),
    ...(rng.chance(0.5) ? { autoStopLoss: rng.chance(0.8) ? true : 'yes' } : {}),
    accountOverrides: Object.fromEntries(
      accounts
        .filter(() => rng.chance(0.4))
        .map((account) => [account, rng.chance(0.4) ? { exempt: true } : { maxLoss: maxLossOf(rng) }]),
    ),
  });
};

const marketOf = (rng: Rng) => genScene(rng).market;

export const LEAF_FAMILIES: Record<string, Family> = {
  numbers: {
    cases: 1500,
    input: (rng) => ({ x: numberOf(rng), m: stepOf(rng), digits: rng.int(0, 12), precision: rng.int(1, 21) }),
    run: ({ x, m, digits, precision }: { x: number; m: number; digits: number; precision: number }) => ({
      round: Math.round(x),
      handleRoundingError: handleRoundingError(x),
      nearest: roundToNearestMultiple(x, m),
      nearestDown: roundToNearestMultipleDown(x, m),
      down: roundDownToMultiple(x, m),
      up: roundUpToMultiple(x, m),
      fixed: Number.isFinite(x) ? x.toFixed(digits) : String(x),
      precision: x.toPrecision(precision),
      text: String(x),
      reparsed: Number(x.toPrecision(12)),
    }),
  },
  walkLossDirection: {
    cases: 600,
    input: (rng) => {
      const orders = Array.from({ length: rng.int(0, 6) }, (_, i) => ({
        id: `w${i}`,
        type: rng.pick([
          OrderType.Limit,
          OrderType.StopLoss,
          OrderType.TrailingStopLoss,
          OrderType.TakeProfit,
          OrderType.Conditional,
        ]),
        price: 100 - i * rng.range(0.5, 2),
        amount: rng.pick([0, 1, 2.5, 0.001, 10]),
        filled: rng.pick([0, 0, 1]),
        remaining: rng.pick([0, 1, 2.5, 0.001, 10]),
        reduceOnly: rng.chance(0.7),
      }));
      return {
        start: { size: rng.pick([0, 1, 5, 0.3, -1]), entryPrice: rng.pick([100, 101.5, 0]) },
        orders,
        native: rng.chance(0.5),
      };
    },
    run: ({
      start,
      orders,
      native,
    }: {
      start: never;
      orders: { remaining: number; amount: number }[];
      native: boolean;
    }) => walkLossDirection(start, orders as never[], native ? (o: { amount: number }) => o.amount * 2 : undefined),
  },
  nativePositionSize: {
    cases: 400,
    input: (rng) => {
      const { contractSize: _drop, isInverse: _inverse, ...market } = marketOf(rng);
      const contractSize = rng.pick([1, 0, 0.01, 10, -1, NaN, undefined]);
      const isInverse = rng.pick([true, false, undefined]);
      const contracts = rng.pick([1, 0.5, -2, 0, NaN, Infinity, 1234.5, 0.1 + 0.2]);
      const notional = rng.pick([100, -50, 0, null, Infinity, 123456.78]);
      const source = isInverse ? notional : contracts;
      const coherent =
        typeof source === 'number'
          ? Math.abs(source) / (contractSize === 0 || contractSize === undefined ? 1 : contractSize)
          : 1;
      return {
        position: {
          symbol: market.symbol,
          side: rng.pick(['long', 'short']),
          entryPrice: 100,
          contracts,
          notional,
          ...(rng.chance(0.7)
            ? {
                extra: rng.chance(0.85)
                  ? {
                      contractsNative: rng.chance(0.5)
                        ? coherent * rng.pick([1, -1, 1 + 4 * Number.EPSILON, 1 + 1e-9])
                        : rng.pick([1, 2, 0.5, -1, null, NaN, Infinity, 100]),
                    }
                  : {},
              }
            : {}),
        },
        market: {
          ...market,
          ...(contractSize === undefined ? {} : { contractSize }),
          ...(isInverse === undefined ? {} : { isInverse }),
        },
      };
    },
    run: ({ position, market }: { position: never; market: never }) => nativePositionSize(position, market),
  },
  riskCurrency: {
    cases: 800,
    input: (rng) => ({
      ctx: {
        market: marketOf(rng),
        balanceInQuote: rng.chance(0.5),
        ...(rng.chance(0.4) ? { btcPrice: rng.pick([60_000, 0, NaN]) } : {}),
      },
      nativeSize: rng.pick([1, 0.5, 100, 0, 37]),
      entry: rng.pick([100, 30_000, 1.2345, 0, -1]),
      exit: rng.pick([99, 29_500.5, 1.3, 0, 100]),
      isLong: rng.chance(0.5),
      amount: rng.pick([10, 0, 1234.56, -5]),
      riskInQuote: rng.chance(0.3),
    }),
    run: ({ ctx, nativeSize, entry, exit, isLong, amount, riskInQuote }: never) => ({
      currency: riskCurrencyOf(ctx),
      isQuote: isRiskCurrencyQuote(ctx),
      quote: quoteToRiskCurrency(ctx, amount, exit),
      pnl: pnlInRiskCurrency(ctx, nativeSize, entry, exit, isLong),
      value: positionValueInRiskCurrency(ctx, nativeSize, exit),
      size: riskToNativeSize(ctx, amount, entry, exit, { riskInQuote }),
    }),
  },
  settings: {
    cases: 1200,
    input: (rng) => {
      const current = jsonMaxLossOf(rng);
      const side = rng.pick(['long', 'short']);
      const sideValue = () => rng.pick([99, 5, 0, NaN, -1, Infinity]);
      const jsonSideValue = () => rng.pick([99, 5, 0, -1, 1e-9]);
      return {
        raw: rng.chance(0.5) ? rawOf(rng) : { ...modeSettingsOf(rng) },
        rawMaxLoss: rng.chance(0.5) ? rawOf(rng) : jsonMaxLossOf(rng),
        settings: modeSettingsOf(rng),
        account: rng.pick(['main', 'main', 'main', 'main', 'alt', 'acc', 'constructor', 'toString']),
        kind: rng.pick(['percentOfAdjustedBalance', 'amount']),
        value: rng.pick([1, 0, -3, 150, 100, NaN, Infinity, undefined, null]),
        byKind: rng.chance(0.5)
          ? rawOf(rng)
          : { amount: rng.pick([10, -1]), percentOfAdjustedBalance: rng.pick([2, 101]) },
        planned: rng.chance(0.8)
          ? { [rng.chance(0.8) ? 'main' : 'alt']: { [rng.chance(0.85) ? 'SYM' : 'OTHER']: { [side]: sideValue() } } }
          : undefined,
        frozen: rng.chance(0.8)
          ? {
              [rng.chance(0.8) ? 'main' : 'alt']: {
                [rng.chance(0.85) ? 'SYM' : 'OTHER']: {
                  [rng.chance(0.8) ? side : 'other']: rng.chance(0.85)
                    ? {
                        value: jsonSideValue(),
                        from: rng.chance(0.6) ? current : rng.chance(0.5) ? jsonMaxLossOf(rng) : rawOf(rng),
                      }
                    : rawOf(rng),
                },
              },
            }
          : rawOf(rng),
        side,
        current,
        balance: rng.pick([undefined, null, 0, 1234, 49, 50, 1e9, NaN, -5]),
      };
    },
    run: (i: never) => {
      const { raw, rawMaxLoss, settings, account, kind, value, byKind, planned, frozen, side, current, balance } =
        i as Record<string, never>;
      return {
        defaults: withEnforcedRiskDefaults(raw),
        maxLoss: parseEnforcedRiskMaxLoss(rawMaxLoss) ?? null,
        valueError: enforcedRiskMaxLossValueError(kind, value) ?? null,
        byKind: withEnforcedRiskMaxLossByKind(parseEnforcedRiskMaxLoss(rawMaxLoss), byKind),
        valueFor: enforcedRiskMaxLossValueFor(kind, withEnforcedRiskMaxLossByKind(undefined, byKind), balance) ?? null,
        policy: resolveEnforcedRiskAccount(settings, account),
        planned: plannedStopFor(planned, account, 'SYM', side) ?? null,
        frozen: frozenMaxLossFor(frozen, account, 'SYM', side, current) ?? null,
      };
    },
  },
  attachedLegs: {
    cases: 600,
    input: (rng) => ({ book: genBook(rng), side: rng.pick([OrderSide.Buy, OrderSide.Sell]) }),
    run: ({ book, side }: { book: { orders: Order[] }; side: OrderSide }) => ({
      entries: book.orders.map((o) => attachedLegEntry(o, book.orders)?.id ?? null),
      opening: book.orders.map((o) => isWorkingOpeningRow(o, side, book.orders)),
      folded: foldAttachedLegs(book.orders).map(orderOut),
    }),
  },
  venues: {
    cases: 400,
    input: (rng) => ({
      venue: rng.pick(VENUES),
      conditional: rng.chance(0.5),
      label: rng.pick(['Bybit', 'X']),
      symbol: rng.pick(['BTCUSDT', 'BIT-29JAN27-CDE', 'BTC-PERP-INTX', 'BTC_USDC-PERPETUAL', 'BTC-PERP-INTX-X']),
      maximum: rng.pick([0, 100]),
    }),
    run: ({
      venue,
      conditional,
      label,
      symbol,
      maximum,
    }: {
      venue: string;
      conditional: boolean;
      label: string;
      symbol: string;
      maximum: number;
    }) => {
      const support = autoStopVenueSupport(venue);
      const market = {
        id: symbol,
        symbol,
        limits: { amount: { min: 1, max: maximum }, leverage: { min: 1, max: 10 } },
      };
      return {
        support,
        placesBeforeCancel: autoStopPlacesBeforeCancel(venue),
        message: autoStopUnavailableMessage(label, support) ?? null,
        messageInfo: autoStopUnavailableMessageInfo(label, support) ?? null,
        attachesStopOnResting: attachesStopOnResting(venue, conditional),
        attachedStopHeldBy: attachedStopHeldBy(venue) ?? null,
        entryStopRefused: entryStopRefusedOn(venue, market),
        partialStopMinimum: partialStopMinimum(venue) ?? null,
        marketEntryStopLimit: marketEntryStopLimit(venue, market),
        realStopWhileFlat: placesRealStopWhileFlat(venue),
      };
    },
  },
  autoStopRefusal: {
    cases: 1200,
    input: (rng) => {
      const pct = rng.pick(['10', '80', '12.5', '0', '150']);
      const message = rng.pick([
        `StopLoss(0):1000 ${rng.pick(['<', '>'])} ${pct}_pcnt of base:451101000`,
        `PartialStopLoss(12):99 > ${pct}_pcnt of base:1`,
        `Order price cannot be more than ${pct}% away from the ${rng.pick(['reference', 'oracle', 'mark', 'index'])} price`,
        rng.pick([
          'Trigger price is too far from the market',
          'price out of range',
          'The order price is outside the allowed range',
          'Price deviates too much',
          'trigger price exceeds the price limit',
          'price exceeds the liquidation price',
          'quantity too small',
          'Order would immediately trigger',
          'Invalid tick size for price',
          '',
          'PRICE AWAY FROM MARKET',
        ]),
      ]);
      return {
        isLong: rng.chance(0.5),
        reference: rng.pick([100, 0, 30_000]),
        message: rng.chance(0.2) ? `${rng.pick(['Error: ', 'bybit: '])}${message}` : message,
        ...(rng.chance(0.7) ? { rejectedPrice: rng.pick([50, 99, 101, 150, 0, 12000]) } : {}),
        ...(rng.chance(0.4) ? { maxAdverseMoveBps: rng.pick([100, 500, 9000, 0, -1]) } : {}),
      };
    },
    run: (input: never) => ({
      move: autoStopMoveAfterRefusal(input) ?? null,
      distance: autoStopRefusedForDistance((input as { message: string }).message),
    }),
  },
};
