import type { SerializedCommandError } from '@tealstreet/safe-cex/src/commandOutcome';
import type { OrderFillEvent } from '@tealstreet/safe-cex/src/types';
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
/** Every order's rows, also those of one request inside a command that sent several. */
const allRows = (elements: Elements): Elements[number][] =>
  elements.flatMap((row) => [row, ...allRows(('error' in row && row.error?.elements) || [])]);
const sentence = (text: string) => (/[.!?]$/.test(text) ? text : `${text}.`);

/** IDs of the orders that filled from now until `stop`: a position alone never says which order opened it. */
export const watchFilledOrders = (exchange: ExchangeLike | null | undefined) => {
  const ids = new Set<string>();
  const onFill = (fill: unknown) => {
    const id = (fill as OrderFillEvent | undefined)?.orderId;
    if (id) ids.add(id);
  };
  exchange?.emitter?.on('fill', onFill);
  return { ids, stop: () => exchange?.emitter?.off('fill', onFill) };
};

/** The refused leg's answer can beat the fill's account update by a few milliseconds. */
const ENTRY_STATE_WAIT_MS = 1_000;
/** What the entry left behind. Only its own fill says a position is open; a row still open at the
 *  end of the wait is resting, except a market order's, which never rests. */
const entryState = async (
  ids: readonly string[],
  exchange: ExchangeLike | null | undefined,
  filledIds: ReadonlySet<string>,
): Promise<string> => {
  const deadline = Date.now() + ENTRY_STATE_WAIT_MS;
  for (;;) {
    const rows = exchange?.store?.orders?.filter(({ id }) => ids.includes(id)) ?? [];
    if (ids.some((id) => filledIds.has(id)) || rows.some(({ filled }) => filled > 0)) return 'Your position is open';
    if (Date.now() >= deadline) {
      const resting = rows.some(({ type, status }) => type !== OrderType.Market && status === OrderStatus.Open);
      return resting ? 'Your entry order is open' : 'Your entry order went in';
    }
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
};

/**
 * A failed command's message, plus what it left on the exchange: an entry without its stop or
 * target (from the legs' `role`), and every order ID that was placed, unless the message already
 * names them all.
 */
export const placementFailureText = async (
  error: SerializedCommandError,
  exchange: ExchangeLike | null | undefined,
  filledIds: ReadonlySet<string>,
): Promise<string> => {
  const ids = error.partialOrderIds ?? [];
  const words = new Set(error.message.split(/[\s,.;:()]+/));
  const named = ids.every((id) => words.has(id));
  const elements = allRows(error.elements ?? []);
  const entries = elements.flatMap((row) => (row.role === 'entry' && row.status === 'placed' ? row.orderIds : []));
  const missing = legNames(elements, 'notSent');
  const unconfirmed = legNames(elements, 'unknown');
  const legs = [
    ...(missing.length ? [`has no ${missing.join(' or ')} from this order`] : []),
    ...(unconfirmed.length ? [`its ${unconfirmed.join(' and ')} isn’t confirmed`] : []),
  ];
  const unprotected = entries.length > 0 && legs.length > 0;
  if (named && !unprotected) return error.message;
  return [
    sentence(error.message),
    ...(unprotected
      ? [`${await entryState(entries, exchange, filledIds)} and ${legs.join(', and ')}.`]
      : []),
    ...(named ? [] : [`Placed: ${ids.length > 1 ? 'IDs' : 'ID'} ${ids.join(', ')}.`]),
  ].join(' ');
};
