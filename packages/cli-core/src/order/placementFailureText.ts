import type { SerializedCommandError } from '@tealstreet/safe-cex/src/commandOutcome';
import type { ExchangeLike } from '../types';

import { OrderStatus, OrderType } from '@tealstreet/safe-cex/src/types';

type Elements = NonNullable<SerializedCommandError['elements']>;

const LEG_NAMES: Partial<Record<NonNullable<Elements[number]['role']>, string>> = {
  stopLoss: 'stop loss',
  takeProfit: 'take profit',
  other: 'stop loss or take profit',
};
const legNames = (elements: Elements, status: Elements[number]['status']): string[] => [
  ...new Set(elements.flatMap((row) => (row.status === status && LEG_NAMES[row.role ?? 'entry']) || [])),
];
const sentence = (text: string) => (/[.!?]$/.test(text) ? text : `${text}.`);

/** What the entry left behind: an order still resting, a position, or neither seen yet. A filled
 *  entry's row can outlast its fill, and a market order never rests. */
const seenEntryState = (
  ids: readonly string[],
  symbols: readonly string[],
  exchange: ExchangeLike | null | undefined,
): string | undefined => {
  const store = exchange?.store;
  const rows = store?.orders?.filter(({ id }) => ids.includes(id)) ?? [];
  if (rows.some(({ type, filled }) => type === OrderType.Market || filled > 0)) return 'Your position is open';
  if (rows.some(({ status }) => status === OrderStatus.Open)) return 'Your entry order is open';
  if (store?.positions?.some(({ symbol, contracts }) => symbols.includes(symbol) && contracts !== 0))
    return 'Your position is open';
  return undefined;
};

/** The refused leg's answer can beat the fill's account update by a few milliseconds. */
const ENTRY_STATE_WAIT_MS = 1_000;
const entryState = async (...seen: Parameters<typeof seenEntryState>): Promise<string> => {
  const deadline = Date.now() + ENTRY_STATE_WAIT_MS;
  for (;;) {
    const state = seenEntryState(...seen);
    if (state || Date.now() >= deadline) return state ?? 'Your entry order went in';
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
};

/**
 * A failed command's message, plus what it left on the exchange: an entry without its stop or
 * target (from the legs' `role`), and every order ID that was placed. A message which already
 * names those IDs is kept as it is.
 */
export const placementFailureText = async (
  error: SerializedCommandError,
  symbol: string,
  exchange: ExchangeLike | null | undefined,
): Promise<string> => {
  const ids = error.partialOrderIds ?? [];
  const words = new Set(error.message.split(/[\s,.;:()]+/));
  if (!ids.length || ids.every((id) => words.has(id))) return error.message;
  const elements = error.elements ?? [];
  const entries = elements.flatMap((row) => (row.role === 'entry' && row.status === 'placed' ? row.orderIds : []));
  const missing = legNames(elements, 'notSent');
  const unconfirmed = legNames(elements, 'unknown');
  const legs = [
    ...(missing.length ? [`has no ${missing.join(' or ')} from this order`] : []),
    ...(unconfirmed.length ? [`its ${unconfirmed.join(' and ')} isn’t confirmed`] : []),
  ];
  const symbols = [symbol, ...(error.orderIdentities ?? []).map((row) => row.symbol)];
  return [
    sentence(error.message),
    ...(entries.length && legs.length
      ? [`${await entryState(entries, symbols, exchange)} and ${legs.join(', and ')}.`]
      : []),
    `Placed: ${ids.length > 1 ? 'IDs' : 'ID'} ${ids.join(', ')}.`,
  ].join(' ');
};
