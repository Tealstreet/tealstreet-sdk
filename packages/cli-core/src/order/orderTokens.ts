/**
 * The token grammar of order commands: sizes, prices and price anchors.
 *
 * This file imports only `orderNumber.ts`, which imports nothing, on purpose. The CLI commands (`TradingBaseCommand`,
 * `CloseCommand`, the preprocessor) and the router Worker's trigger classifier
 * (`orderCommandAllowlist.ts`) all read their tokens through it, so both sides
 * parse one grammar and the Worker can bundle it. `orderCommandPurity.test.ts`
 * holds the no-import rule.
 */

import { ORDER_NUMBER, parseOrderNumber } from './orderNumber';

export type PercentScope = 'position' | 'balance';

/** The modifiers `buy` / `sell` take. Matched exactly: a case variant is never one. */
export const BUY_SELL_MODIFIERS = ['reduce', 'po', 'best', 'at', 'stop', 'tp'] as const;

const PRICED_BUY_SELL_MODIFIERS: ReadonlySet<string> = new Set(['at', 'stop', 'tp']);

/**
 * Where a size-first buy/sell may name its market, nearest the end first: any slot after
 * the size that is not a modifier or the price after `at`, `stop` or `tp`. Both the CLI and
 * the trigger classifier pick the first of these that is a market, so `buy $100 X at 5` and
 * `buy $100 at 5 X` place the same order.
 */
export function buySellSymbolSlots(args: readonly string[]): number[] {
  const modifiers: ReadonlySet<string> = new Set(BUY_SELL_MODIFIERS);
  const slots: number[] = [];
  for (let i = args.length - 1; i >= 2; i--) {
    if (!modifiers.has(args[i]) && !PRICED_BUY_SELL_MODIFIERS.has(args[i - 1])) slots.push(i);
  }
  return slots;
}

/** A `close` selector: one side of a symbol, or a sweep of every matching position. */
export type CloseSelector =
  { kind: 'side'; side: 'long' | 'short' } | { kind: 'global'; target: 'all' | 'longs' | 'shorts' };

const CLOSE_SELECTORS: Readonly<Record<string, CloseSelector>> = {
  long: { kind: 'side', side: 'long' },
  short: { kind: 'side', side: 'short' },
  longs: { kind: 'global', target: 'longs' },
  shorts: { kind: 'global', target: 'shorts' },
  allpos: { kind: 'global', target: 'all' },
  all: { kind: 'global', target: 'all' },
};

export const CLOSE_SELECTOR_WORDS: readonly string[] = Object.keys(CLOSE_SELECTORS);

/** `close` selectors match in any case, unlike the buy/sell modifiers. */
export function closeSelectorOf(token: string | undefined): CloseSelector | undefined {
  const key = token?.toLowerCase();
  return key !== undefined && Object.hasOwn(CLOSE_SELECTORS, key) ? CLOSE_SELECTORS[key] : undefined;
}

/**
 * A parsed size token. Converting it to contracts needs live market data, and a
 * size that converts to zero or a non-finite amount (`buy 1000000%`) is refused there.
 */
export type OrderSize =
  | { kind: 'usd'; usd: number }
  | {
      kind: 'percent';
      percent: number;
      /** What the percent is of: the `%bal` / `%pos` suffix, else `defaultScope`. */
      scope: PercentScope;
      /** The command's default scope, which also picks the rounding rule. */
      defaultScope: PercentScope;
    };

/** `plainSize` is a bare number, which a typo like `buy 100` would be: no command takes one. */
export type OrderSizeRefusal = 'invalidSize' | 'invalidPercentage' | 'plainSize';

export type OrderSizeParse = { ok: true; size: OrderSize } | { ok: false; reason: OrderSizeRefusal };

const USD_PREFIX_RE = new RegExp(String.raw`^\$${ORDER_NUMBER}$`);
const USD_SUFFIX_RE = new RegExp(String.raw`^${ORDER_NUMBER}\$$`);
const SIGNED_PERCENT_SIZE_RE = new RegExp(`^[+-]?${ORDER_NUMBER}(?:%|%bal|%pos)$`);
const PERCENT_SIZE_RE = new RegExp(`^${ORDER_NUMBER}(?:%|%bal|%pos)$`);
const PRICE_RE = new RegExp(String.raw`^\$?[+-]?${ORDER_NUMBER}%?$`);
const SIGNED_NUMBER_OR_PERCENT_RE = new RegExp(`^[+-]?${ORDER_NUMBER}%?$`);
const PLAIN_NUMBER_RE = new RegExp(`^${ORDER_NUMBER}$`);
const ANCHOR_OFFSET_RE = new RegExp(`^[+-]${ORDER_NUMBER}%?$`);

/**
 * A USD size: `$1000` (prefix) or `1000$` (suffix). Bare numbers are not sizes,
 * so a typo like `buy 100` fails loud rather than coercing (Phase 0 decision 1).
 */
export function isUsdSizeToken(token: string): boolean {
  return USD_PREFIX_RE.test(token) || USD_SUFFIX_RE.test(token);
}

/** The amount of a token `isUsdSizeToken` accepted; undefined otherwise. */
export function usdSizeAmount(token: string): number | undefined {
  if (token.startsWith('$')) return parseOrderNumber(token.slice(1));
  if (token.endsWith('$')) return parseOrderNumber(token.slice(0, -1));
  return undefined;
}

/** A size-shaped token without a sign: `$N`, `N$`, `N%`, `N%bal`, `N%pos`. */
export function isSizeToken(token: string): boolean {
  return isUsdSizeToken(token) || PERCENT_SIZE_RE.test(token);
}

/**
 * Anything that already parses as a size, price or percent. The symbol
 * resolvers skip these, so `1000$` cannot fuzzy-match a market whose base is
 * `1000` (cli-core CLAUDE.md, "Token detection gotcha").
 */
export function looksLikeNonSymbolToken(token: string): boolean {
  const t = token.trim();
  if (!t) return false;
  if (isSizeToken(t)) return true;
  return SIGNED_NUMBER_OR_PERCENT_RE.test(t);
}

/**
 * Parse a size token: `$1000` / `1000$` (USD notional) and, when
 * `allowPercent`, `50%` / `50%bal` / `50%pos`. A bare `%` takes
 * `defaultPercentScope`: entry commands pass `'balance'`, exits `'position'`.
 * Nothing is converted, and a refusal is a reason the host words.
 */
export function parseOrderSize(
  size: string,
  { allowPercent, defaultPercentScope }: { allowPercent: boolean; defaultPercentScope: PercentScope },
): OrderSizeParse {
  const trimmed = size.trim();
  if (allowPercent && SIGNED_PERCENT_SIZE_RE.test(trimmed)) {
    let scope = defaultPercentScope;
    let digits = trimmed.slice(0, -1);
    if (trimmed.endsWith('%bal')) {
      scope = 'balance';
      digits = trimmed.slice(0, -4);
    } else if (trimmed.endsWith('%pos')) {
      scope = 'position';
      digits = trimmed.slice(0, -4);
    }
    const percent = parseOrderNumber(digits);
    if (!Number.isFinite(percent) || percent <= 0) {
      return { ok: false, reason: 'invalidPercentage' };
    }
    return { ok: true, size: { kind: 'percent', percent, scope, defaultScope: defaultPercentScope } };
  }
  const usd = isUsdSizeToken(trimmed) ? usdSizeAmount(trimmed) : undefined;
  // A digit run too long for a double reads as Infinity: refuse it rather than size an order with it.
  if (usd !== undefined && Number.isFinite(usd)) return { ok: true, size: { kind: 'usd', usd } };
  return { ok: false, reason: PLAIN_NUMBER_RE.test(trimmed) ? 'plainSize' : 'invalidSize' };
}

/** A price operand: `100`, `100.5`, `$100`, `+100`, `-50`, `5%`, `-0.1%`. */
export function isPriceToken(token: string): boolean {
  return PRICE_RE.test(token);
}

/**
 * A parsed price operand. `text` is the token without its `$` and grouping commas,
 * which is what the CLI keeps for an absolute price. A percent or a signed amount is relative
 * to the market's last price.
 */
export type PriceToken =
  | { kind: 'absolute'; text: string; price: number }
  | { kind: 'percent'; text: string; percent: number }
  | { kind: 'offset'; text: string; amount: number };

export function parsePriceToken(token: string): PriceToken | undefined {
  if (!isPriceToken(token)) return undefined;
  const text = (token.startsWith('$') ? token.slice(1) : token).replaceAll(',', '');
  if (text.endsWith('%')) return { kind: 'percent', text, percent: parseOrderNumber(text.slice(0, -1)) };
  if (text.startsWith('+') || text.startsWith('-')) return { kind: 'offset', text, amount: parseOrderNumber(text) };
  return { kind: 'absolute', text, price: parseOrderNumber(text) };
}

/** Ticker fields a trigger can anchor a price to. Read from the order's own market. */
export type TickerAnchor = 'last' | 'bid' | 'ask' | 'mark' | 'index';

const TICKER_ANCHOR_BY_TOKEN: Readonly<Record<string, TickerAnchor>> = {
  $bid: 'bid',
  $ask: 'ask',
  $last: 'last',
  $mark: 'mark',
  $index: 'index',
};

/** The ticker anchor a token names (`$last` -> `last`), if it is one of the five. */
export function tickerAnchorOf(token: string): TickerAnchor | undefined {
  return Object.hasOwn(TICKER_ANCHOR_BY_TOKEN, token) ? TICKER_ANCHOR_BY_TOKEN[token] : undefined;
}

// The preprocessor substitutes these before a command parses its arguments
// (`substitute.ts`). Position anchors read the focused symbol's position;
// ticker anchors read its ticker. `$mid` / `$midprice` read a published mid.
export const POSITION_PRICE_ANCHORS: ReadonlySet<string> = new Set(['$entry', '$lentry', '$sentry', '$liq']);
export const TICKER_PRICE_ANCHORS: ReadonlySet<string> = new Set([
  ...Object.keys(TICKER_ANCHOR_BY_TOKEN),
  '$mid',
  '$midprice',
]);

/** `$roe<N>`: the price at which the focused position's ROE would be N%. */
const ROE_TOKEN_RE = /^\$roe[+-]?\d+(\.\d+)?$/i;
export const isRoeToken = (token: string): boolean => ROE_TOKEN_RE.test(token);

/** Any token the preprocessor resolves to a price, and that takes an inline offset. */
export function isPriceAnchorToken(token: string): boolean {
  return POSITION_PRICE_ANCHORS.has(token) || TICKER_PRICE_ANCHORS.has(token) || isRoeToken(token);
}

/**
 * The offset token after a price anchor: `+100`, `-50.5`, `+1%`, `-1.1%`. The
 * preprocessor folds `$last -1%` into one price; an unsigned `1%` is not one.
 */
export function isAnchorOffsetToken(token: string): boolean {
  return ANCHOR_OFFSET_RE.test(token);
}
