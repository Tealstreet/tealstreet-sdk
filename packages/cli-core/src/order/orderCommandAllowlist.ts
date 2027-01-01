/**
 * The order-command allowlist for triggers (REALTIME_EVENTS_v1 §13.5, TEAL-566).
 *
 * `classifyOrderCommand` turns a trigger's command text into typed order actions
 * or one typed refusal. It reads no account, market or network: the router's DO
 * runs it at admission, and the resident later resolves the symbol, converts the
 * size and checks the cap. It must stay bundleable in a Cloudflare Worker, so it
 * imports only import-free modules (`orderCommandPurity.test.ts`).
 *
 * Its token grammar is the CLI's own (`orderTokens.ts`, `parseArgs.ts`,
 * `preprocess/tokenize.ts`). Its argument placement follows `BaseBuySellCommand`
 * and `CloseCommand`, with symbols taken as written; `orderCommandAllowlist.cliParity.test.ts`
 * runs every accepted form through those commands and compares the orders.
 */

import { isDashToken, tokenize } from '../commands/parseArgs';
import { splitChain } from '../preprocess/tokenize';
import { parseOrderNumber } from './orderNumber';
import {
  BUY_SELL_MODIFIERS,
  CLOSE_SELECTOR_WORDS,
  buySellSymbolSlots,
  closeSelectorOf,
  isAnchorOffsetToken,
  isPriceAnchorToken,
  looksLikeNonSymbolToken,
  isSizeToken,
  parseOrderSize,
  parsePriceToken,
  tickerAnchorOf,
  type OrderSize,
  type PercentScope,
  type TickerAnchor,
} from './orderTokens';

export type { OrderSize, PercentScope, TickerAnchor };

/**
 * The body cap a trigger is admitted under (§13.5). A string of this many
 * characters is at least this many bytes, so a capped body always fits.
 */
export const MAX_ORDER_COMMAND_LENGTH = 4096;

/**
 * A price the resident resolves against the order's own market at execution.
 * Offsets are finite and a percent offset is above -100%, but an amount offset can
 * still resolve to zero or below and a huge percent to Infinity: the resident
 * refuses any resolved price that is not finite and positive. As in the CLI, an
 * amount offset adds with safe-math `add` and a percent is `anchor + anchor * pct / 100`:
 * at a half tick, float addition rounds a tick away.
 */
export type PriceSpec =
  | { kind: 'absolute'; price: number }
  | {
      kind: 'relative';
      anchor: TickerAnchor;
      offset?: { kind: 'percent'; percent: number } | { kind: 'amount'; amount: number };
    };

/** `best` is a limit at the best bid for a buy or the best ask for a sell, else the last price (`handleBestOrder`). */
export type OrderEntry = { kind: 'market' } | { kind: 'limit'; price: PriceSpec } | { kind: 'best' };

export type ClassifiedOrderAction =
  | {
      kind: 'order';
      side: 'buy' | 'sell';
      /** As written, for the resident's resolver (§13.7): data, never a lookup key (`__proto__` classifies). */
      symbol: string;
      size: OrderSize;
      entry: OrderEntry;
      reduceOnly: boolean;
      postOnly: boolean;
      stopLoss?: PriceSpec;
      takeProfit?: PriceSpec;
    }
  | {
      kind: 'close';
      /** `close longs` is one action the resident expands into one order per position (§13.4). */
      target:
        | { kind: 'all' }
        | { kind: 'longs' }
        | { kind: 'shorts' }
        | { kind: 'symbol'; symbol: string; side?: 'long' | 'short' };
      /**
       * Absent: the whole position. The resident caps it at the position (`CloseCommand.capCloseAmount`),
       * and refuses a sized close without a side on a symbol holding both legs, as `CloseCommand` does.
       */
      size?: OrderSize;
    };

export type OrderCommandRefusalReason =
  | 'empty'
  | 'tooLarge'
  /** Not a CLI order command, or syntax a trigger cannot carry: `&`, aliases, variables, captures, blocks. */
  | 'notOrderCommand'
  /** `retry` resends. */
  | 'resends'
  /** Leverage and margin mode are never allowed. */
  | 'accountChange'
  /** An order command this allowlist does not carry. */
  | 'notCarried'
  /** A TradingView placeholder (`{{ticker}}`) the sender did not fill. */
  | 'unfilledPlaceholder'
  | 'missingSymbol'
  | 'symbolList'
  | 'invalidSymbol'
  | 'missingSize'
  | 'invalidSize'
  /** A bare number such as `0.01`: sizes are `$N`, `N$`, `N%`, `N%bal` or `N%pos`. */
  | 'plainSize'
  | 'missingPrice'
  | 'invalidPrice'
  /** A price anchor other than `$last`, `$bid`, `$ask`, `$mark` or `$index`. */
  | 'unsupportedPrice'
  | 'duplicateModifier'
  | 'conflictingModifiers'
  | 'unknownArgument';

export interface OrderCommandRefusal {
  reason: OrderCommandRefusalReason;
  /** Index of the `;` segment that was refused. */
  segment: number;
  /** The token that was refused, when one was. Hosts word the refusal from this and the reason. */
  token?: string;
}

export type OrderCommandClassification =
  { ok: true; actions: ClassifiedOrderAction[] } | { ok: false; refusal: OrderCommandRefusal };

// Canonical names and aliases, as registered (`CommandExecutor.ts`); the
// registry test in `orderCommandAllowlist.test.ts` fails if they drift.
export const CARRIED_ORDER_COMMANDS: Readonly<Record<string, 'buy' | 'sell' | 'close'>> = {
  buy: 'buy',
  b: 'buy',
  sell: 'sell',
  s: 'sell',
  close: 'close',
  c: 'close',
};
export const ACCOUNT_CHANGE_COMMANDS: ReadonlySet<string> = new Set(['leverage', 'lev', 'marginmode', 'mmode']);
export const UNCARRIED_ORDER_COMMANDS: ReadonlySet<string> = new Set([
  'spot',
  'bump',
  'move',
  'mv',
  'cancel',
  'x',
  'nuke',
  'scale',
  'stop',
  'be',
  'breakeven',
  'trail',
  'swarm',
  'chase',
  'twap',
  'kill',
  'fuck',
  'terminate',
]);

const CLOSE_KEYWORDS: ReadonlySet<string> = new Set(CLOSE_SELECTOR_WORDS);

// The router's `valid_symbol` (sdk-rs/events/src/v1.rs), which every
// `trigger.*` event's `symbolInput` must pass. `isSymbolCandidate` also needs a
// letter, so that math like `100/2` is never read as a symbol.
const SYMBOL_RE = /^[A-Za-z0-9\-_/.:]{1,40}$/;

class Refused extends Error {
  constructor(
    readonly reason: OrderCommandRefusalReason,
    readonly token?: string,
  ) {
    super(reason);
  }
}

/** One argument after the preprocessor's anchor fold: `$last -1%` is one price argument. */
type Arg = { text: string; anchor?: { token: string; offset?: string } };

/** Classify a trigger's command text. Never throws. */
export function classifyOrderCommand(text: string): OrderCommandClassification {
  let segment = 0;
  try {
    if (typeof text !== 'string') throw new Refused('empty');
    if (text.length > MAX_ORDER_COMMAND_LENGTH) {
      throw new Refused('tooLarge');
    }
    const unsupported = /[&()"'@\\]/.exec(text);
    if (unsupported) {
      throw new Refused('notOrderCommand', unsupported[0]);
    }
    const segments = splitChain(text);
    if (segments.length === 0) throw new Refused('empty');
    const actions: ClassifiedOrderAction[] = [];
    for (; segment < segments.length; segment++) actions.push(classifySegment(segments[segment].command));
    return { ok: true, actions };
  } catch (error) {
    if (error instanceof Refused) {
      return {
        ok: false,
        refusal: {
          reason: error.reason,
          segment,
          ...(error.token !== undefined ? { token: error.token } : {}),
        },
      };
    }
    // A defect here must still answer with a refusal: the DO never dispatches an unparsed command.
    return { ok: false, refusal: { reason: 'notOrderCommand', segment } };
  }
}

function classifySegment(command: string): ClassifiedOrderAction {
  const tokens = tokenize(command);
  const placeholder = tokens.find((token) => token.includes('{{') || token.includes('}}'));
  if (placeholder !== undefined) {
    throw new Refused('unfilledPlaceholder', placeholder);
  }
  const verb = tokens[0]?.toLowerCase() ?? '';
  const canonical = Object.hasOwn(CARRIED_ORDER_COMMANDS, verb) ? CARRIED_ORDER_COMMANDS[verb] : undefined;
  if (canonical === undefined) {
    if (verb === 'retry') throw new Refused('resends', tokens[0]);
    if (ACCOUNT_CHANGE_COMMANDS.has(verb)) {
      throw new Refused('accountChange', tokens[0]);
    }
    if (UNCARRIED_ORDER_COMMANDS.has(verb)) {
      throw new Refused('notCarried', tokens[0]);
    }
    throw new Refused('notOrderCommand', tokens[0]);
  }
  const args = foldPriceAnchors(tokens);
  for (const arg of args.slice(1)) {
    if (arg.anchor) continue;
    // Order commands refuse these before parsing (`refusedOrderToken`): parseArgs would drop them.
    if (isDashToken(arg.text)) throw unknownArgument(arg.text);
    if (/^\$[A-Za-z]/.test(arg.text)) {
      throw new Refused('notOrderCommand', arg.text);
    }
  }
  return canonical === 'close' ? classifyClose(args) : classifyBuySell(canonical, args);
}

/** The preprocessor's fold (`substituteTokens`): an anchor takes a signed offset after it. */
function foldPriceAnchors(tokens: string[]): Arg[] {
  const args: Arg[] = [];
  for (let i = 0; i < tokens.length; i++) {
    const token = tokens[i];
    if (i > 0 && isPriceAnchorToken(token)) {
      const next = tokens[i + 1];
      const offset = next !== undefined && isAnchorOffsetToken(next) ? next : undefined;
      if (offset !== undefined) i++;
      args.push({
        text: offset === undefined ? token : `${token} ${offset}`,
        anchor: { token, ...(offset ? { offset } : {}) },
      });
    } else {
      args.push({ text: token });
    }
  }
  return args;
}

function unknownArgument(token: string): Refused {
  return new Refused('unknownArgument', token);
}

function refuseAssignments(args: Arg[]): void {
  const assignment = args.slice(1).find((arg) => /^(sl|tp)=/i.test(arg.text));
  if (assignment) throw unknownArgument(assignment.text);
}

/** A token that could name a market. Keywords, sizes, prices and anchors never do. */
function isSymbolCandidate(arg: Arg | undefined, keywords: ReadonlySet<string>): arg is Arg {
  if (!arg || arg.anchor) return false;
  const token = arg.text;
  if (keywords.has(token) || looksLikeNonSymbolToken(token) || token.startsWith('$')) return false;
  // Symbol characters (and a list's commas) with a letter: `+5%bal` is a malformed size, not a market.
  return /^[A-Za-z0-9\-_/.:,]+$/.test(token) && /[A-Za-z]/.test(token);
}

function symbolAsWritten(token: string): string {
  if (token.includes(',')) {
    throw new Refused('symbolList', token);
  }
  if (!SYMBOL_RE.test(token)) throw new Refused('invalidSymbol', token);
  return token;
}

function sizeOf(token: string | undefined, defaultPercentScope: PercentScope): OrderSize {
  if (token === undefined) throw new Refused('missingSize');
  const parsed = parseOrderSize(token, { allowPercent: true, defaultPercentScope });
  if (!parsed.ok) throw new Refused(parsed.reason === 'plainSize' ? 'plainSize' : 'invalidSize', token);
  // The CLI refuses a size that rounds to zero; a zero notional always does.
  if (parsed.size.kind === 'usd' && !(parsed.size.usd > 0)) {
    throw new Refused('invalidSize', token);
  }
  return parsed.size;
}

type PriceOffset = NonNullable<Extract<PriceSpec, { kind: 'relative' }>['offset']>;

/** A digit run too long for a double, or a percent that leaves no price, never reaches the resident. */
function relative(anchor: TickerAnchor, offset: PriceOffset, text: string): PriceSpec {
  const value = offset.kind === 'percent' ? offset.percent : offset.amount;
  if (!Number.isFinite(value)) throw new Refused('invalidPrice', text);
  if (offset.kind === 'percent' && value <= -100) {
    throw new Refused('invalidPrice', text);
  }
  return { kind: 'relative', anchor, offset };
}

function priceOf(arg: Arg | undefined, keyword: string): PriceSpec {
  if (arg === undefined) throw new Refused('missingPrice', keyword);
  if (arg.anchor) {
    const anchor = tickerAnchorOf(arg.anchor.token);
    if (anchor === undefined) {
      throw new Refused('unsupportedPrice', arg.anchor.token);
    }
    const offset = arg.anchor.offset;
    if (offset === undefined) return { kind: 'relative', anchor };
    const value = parseOrderNumber(offset.replace('%', ''));
    return relative(
      anchor,
      offset.endsWith('%') ? { kind: 'percent', percent: value } : { kind: 'amount', amount: value },
      arg.text,
    );
  }
  const parsed = parsePriceToken(arg.text);
  if (!parsed) throw new Refused('invalidPrice', arg.text);
  // `processPrice`: a percent or a signed amount is relative to the market's last price.
  if (parsed.kind === 'percent') return relative('last', { kind: 'percent', percent: parsed.percent }, arg.text);
  if (parsed.kind === 'offset') return relative('last', { kind: 'amount', amount: parsed.amount }, arg.text);
  if (!Number.isFinite(parsed.price) || parsed.price <= 0) {
    throw new Refused('invalidPrice', arg.text);
  }
  return { kind: 'absolute', price: parsed.price };
}

const BUY_SELL_KEYWORDS: ReadonlySet<string> = new Set(BUY_SELL_MODIFIERS);

type BuySellModifier = (typeof BUY_SELL_MODIFIERS)[number];
type ModifierMeaning = 'reduceOnly' | 'postOnly' | 'best' | 'limit' | 'stopLoss' | 'takeProfit';

/**
 * What each shared modifier means in an action. A modifier added to `BUY_SELL_MODIFIERS` fails
 * typecheck here until it has a meaning, and a new meaning fails `classifyBuySell` until it is read.
 */
export const BUY_SELL_MODIFIER_MEANINGS = {
  reduce: 'reduceOnly',
  po: 'postOnly',
  best: 'best',
  at: 'limit',
  stop: 'stopLoss',
  tp: 'takeProfit',
} as const satisfies Record<BuySellModifier, ModifierMeaning>;

const meaningOf = (token: string): ModifierMeaning | undefined =>
  Object.hasOwn(BUY_SELL_MODIFIER_MEANINGS, token) ? BUY_SELL_MODIFIER_MEANINGS[token as BuySellModifier] : undefined;

const takesPrice = (meaning: ModifierMeaning): boolean =>
  meaning === 'limit' || meaning === 'stopLoss' || meaning === 'takeProfit';

/** `BaseBuySellCommand.execute`, with the symbol taken as written rather than resolved. */
function classifyBuySell(side: 'buy' | 'sell', args: Arg[]): ClassifiedOrderAction {
  const texts = args.map((arg) => arg.text);
  const keys = texts.slice(1).map((text) => text.split('=')[0]);
  const groups: ModifierMeaning[][] = [['reduceOnly'], ['postOnly'], ['best', 'limit'], ['stopLoss'], ['takeProfit']];
  for (const group of groups) {
    const found = keys.filter((key) => {
      const meaning = meaningOf(key);
      return meaning !== undefined && group.includes(meaning);
    });
    if (found.length > 1) {
      throw new Refused('duplicateModifier', found[1]);
    }
  }
  // Each meaning's first position: a duplicate was refused above.
  const modifiers = new Map<ModifierMeaning, number>();
  texts.forEach((text, index) => {
    const meaning = index > 0 ? meaningOf(text) : undefined;
    if (meaning !== undefined && !modifiers.has(meaning)) modifiers.set(meaning, index);
  });
  if (modifiers.has('postOnly') && !modifiers.has('limit') && !modifiers.has('best')) {
    throw new Refused('conflictingModifiers', texts[modifiers.get('postOnly')!]);
  }
  if (modifiers.has('reduceOnly') && (modifiers.has('stopLoss') || modifiers.has('takeProfit'))) {
    throw new Refused('conflictingModifiers', texts[modifiers.get('reduceOnly')!]);
  }

  // A modifier in another case (`REDUCE`, `Po`) is never a symbol after the leading slot: the CLI
  // refuses it as ambiguous or unknown (`assertUnambiguousOrderModifiers`), so a typo cannot pick a market.
  const variant = args.findIndex(
    (arg, index) => index >= 2 && arg.text !== arg.text.toLowerCase() && BUY_SELL_KEYWORDS.has(arg.text.toLowerCase()),
  );
  if (variant !== -1) {
    throw unknownArgument(texts[variant]);
  }

  const leading = isSymbolCandidate(args[1], BUY_SELL_KEYWORDS);
  const consumed = new Set(leading ? [1, 2] : [1]);
  // `best` sets the price, so the CLI leaves an `at` beside it unconsumed (and the group above refuses it).
  const limitIndex = modifiers.has('best') ? undefined : modifiers.get('limit');
  for (const [meaning, index] of modifiers) {
    if (meaning === 'limit' && limitIndex === undefined) continue;
    consumed.add(index);
    if (takesPrice(meaning) && index + 1 < args.length) consumed.add(index + 1);
  }
  let symbolIndex = leading ? 1 : -1;
  if (!leading) {
    const slot = buySellSymbolSlots(texts).find((i) => isSymbolCandidate(args[i], BUY_SELL_KEYWORDS));
    if (slot !== undefined) {
      symbolIndex = slot;
      consumed.add(slot);
    }
  }
  refuseAssignments(args);
  const leftover = args.findIndex((_, index) => !consumed.has(index) && index > 0);
  if (leftover !== -1) throw unknownArgument(texts[leftover]);
  if (symbolIndex === -1) {
    throw new Refused('missingSymbol');
  }
  const symbol = symbolAsWritten(texts[symbolIndex]);
  const sizeIndex = leading ? 2 : 1;
  const sizeToken = texts[sizeIndex];
  // The CLI reads a token it cannot class as a size or price as a symbol (`findUnknownSymbolToken`),
  // so a signed `+5%bal` is refused there although its size parser would take it.
  if (sizeToken !== undefined && !args[sizeIndex].anchor && !looksLikeNonSymbolToken(sizeToken)) {
    throw unknownArgument(sizeToken);
  }
  const size = sizeOf(sizeToken, modifiers.has('reduceOnly') ? 'position' : 'balance');

  const action: Extract<ClassifiedOrderAction, { kind: 'order' }> = {
    kind: 'order',
    side,
    symbol,
    size,
    entry: { kind: 'market' },
    reduceOnly: false,
    postOnly: false,
  };
  for (const [meaning, index] of modifiers) {
    const price = () => priceOf(args[index + 1], texts[index]);
    switch (meaning) {
      case 'reduceOnly':
        action.reduceOnly = true;
        break;
      case 'postOnly':
        action.postOnly = true;
        break;
      case 'best':
        action.entry = { kind: 'best' };
        break;
      case 'limit':
        if (limitIndex !== undefined) action.entry = { kind: 'limit', price: price() };
        break;
      case 'stopLoss':
        action.stopLoss = price();
        break;
      case 'takeProfit':
        action.takeProfit = price();
        break;
      default: {
        const unread: never = meaning;
        throw new Refused('unknownArgument', unread);
      }
    }
  }
  return action;
}

/** `CloseCommand.execute`, with the symbol taken as written rather than resolved. */
function classifyClose(args: Arg[]): ClassifiedOrderAction {
  const texts = args.map((arg) => arg.text);
  refuseAssignments(args);
  const selector = closeSelectorOf(texts[1]);
  const sideFilter = selector?.kind === 'side' ? selector.side : undefined;
  if (sideFilter && texts.length === 3 && closeSelectorOf(texts[2])?.kind === 'side') {
    throw new Refused('conflictingModifiers', texts[2]);
  }
  const global = selector?.kind === 'global' ? selector.target : undefined;
  const sizeIndex = texts.findIndex((text, index) => index > 0 && !args[index].anchor && isSizeToken(text));
  const consumed = new Set(sizeIndex > 0 ? [sizeIndex] : []);
  if (global || sideFilter) consumed.add(1);
  const symbolIndexes: number[] = [];
  if (!global) {
    for (let i = 1; i <= 3 && i < args.length; i++) {
      if (consumed.has(i) || !isSymbolCandidate(args[i], CLOSE_KEYWORDS)) continue;
      consumed.add(i);
      symbolIndexes.push(i);
    }
  }
  const leftover = args.findIndex((_, index) => !consumed.has(index) && index > 0);
  if (leftover !== -1) throw unknownArgument(texts[leftover]);
  const size = sizeIndex > 0 ? sizeOf(texts[sizeIndex], 'position') : undefined;
  const withSize = size ? { size } : {};
  if (global) return { kind: 'close', target: { kind: global }, ...withSize };
  if (symbolIndexes.length === 0) {
    throw new Refused('missingSymbol');
  }
  if (symbolIndexes.length > 1) {
    const token = texts[symbolIndexes[1]];
    throw new Refused('symbolList', token);
  }
  const symbol = symbolAsWritten(texts[symbolIndexes[0]]);
  return {
    kind: 'close',
    target: { kind: 'symbol', symbol, ...(sideFilter ? { side: sideFilter } : {}) },
    ...withSize,
  };
}
