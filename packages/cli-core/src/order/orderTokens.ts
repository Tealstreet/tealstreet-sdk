/**
 * The token grammar of order commands: sizes, prices and price anchors.
 *
 * This file has NO imports, on purpose. The CLI commands (`TradingBaseCommand`,
 * `CloseCommand`, the preprocessor) and the router Worker's trigger classifier
 * (`orderCommandAllowlist.ts`) all read their tokens through it, so both sides
 * parse one grammar and the Worker can bundle it. `orderCommandPurity.test.ts`
 * holds the no-import rule.
 */

export type PercentScope = 'position' | 'balance';

/** The modifiers `buy` / `sell` take. Matched exactly: a case variant is never one. */
export const BUY_SELL_MODIFIERS = ['reduce', 'po', 'best', 'at', 'stop', 'tp'] as const;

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

export type OrderSizeParse =
  { ok: true; size: OrderSize } | { ok: false; reason: 'invalidSize' | 'invalidPercentage'; message: string };

const USD_PREFIX_RE = /^\$\d+(\.\d+)?$/;
const USD_SUFFIX_RE = /^\d+(\.\d+)?\$$/;
const SIGNED_PERCENT_SIZE_RE = /^[+-]?\d+(\.\d+)?(%|%bal|%pos)$/;
const PERCENT_SIZE_RE = /^\d+(?:\.\d+)?(?:%|%bal|%pos)$/;
const PRICE_RE = /^\$?[+-]?\d+(\.\d+)?%?$/;

/**
 * A USD size: `$1000` (prefix) or `1000$` (suffix). Bare numbers are not sizes,
 * so a typo like `buy 100` fails loud rather than coercing (Phase 0 decision 1).
 */
export function isUsdSizeToken(token: string): boolean {
  return USD_PREFIX_RE.test(token) || USD_SUFFIX_RE.test(token);
}

/** The amount of a token `isUsdSizeToken` accepted; undefined otherwise. */
export function usdSizeAmount(token: string): number | undefined {
  if (token.startsWith('$')) return parseFloat(token.slice(1));
  if (token.endsWith('$')) return parseFloat(token.slice(0, -1));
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
  if (/^[+-]?\d+(?:\.\d+)?$/.test(t)) return true;
  return /^[+-]?\d+(?:\.\d+)?%$/.test(t);
}

/**
 * Parse a size token: `$1000` / `1000$` (USD notional) and, when
 * `allowPercent`, `50%` / `50%bal` / `50%pos`. A bare `%` takes
 * `defaultPercentScope`: entry commands pass `'balance'`, exits `'position'`.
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
    const percent = parseFloat(digits);
    if (!Number.isFinite(percent) || percent <= 0) {
      return { ok: false, reason: 'invalidPercentage', message: `Invalid percentage: ${size}` };
    }
    return { ok: true, size: { kind: 'percent', percent, scope, defaultScope: defaultPercentScope } };
  }
  const usd = isUsdSizeToken(trimmed) ? usdSizeAmount(trimmed) : undefined;
  // A digit run too long for a double reads as Infinity: refuse it rather than size an order with it.
  if (usd !== undefined && Number.isFinite(usd)) return { ok: true, size: { kind: 'usd', usd } };
  return {
    ok: false,
    reason: 'invalidSize',
    message: `Invalid size "${size}". Use $1000, 1000$, or NN% (or NN%bal / NN%pos).`,
  };
}

/** A price operand: `100`, `100.5`, `$100`, `+100`, `-50`, `5%`, `-0.1%`. */
export function isPriceToken(token: string): boolean {
  return PRICE_RE.test(token);
}

/**
 * A parsed price operand. `text` is the token without its `$`, which is what
 * the CLI keeps for an absolute price. A percent or a signed amount is relative
 * to the market's last price.
 */
export type PriceToken =
  | { kind: 'absolute'; text: string; price: number }
  | { kind: 'percent'; text: string; percent: number }
  | { kind: 'offset'; text: string; amount: number };

export function parsePriceToken(token: string): PriceToken | undefined {
  if (!isPriceToken(token)) return undefined;
  const text = token.startsWith('$') ? token.slice(1) : token;
  if (text.endsWith('%')) return { kind: 'percent', text, percent: parseFloat(text.slice(0, -1)) };
  if (text.startsWith('+') || text.startsWith('-')) return { kind: 'offset', text, amount: parseFloat(text) };
  return { kind: 'absolute', text, price: parseFloat(text) };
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
  return /^[+-]\d+(\.\d+)?%?$/.test(token);
}
