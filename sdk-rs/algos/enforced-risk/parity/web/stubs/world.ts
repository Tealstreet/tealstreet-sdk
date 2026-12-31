import type { Order } from '@tealstreet/safe-cex/src/types';

/**
 * The world the maintainer's mocked I/O reads and writes, as the web tests' `vi.mock` factories do: the engine
 * and its store, the book the live-book read answers, and a log of every venue write and toast. One case at a
 * time; the oracle resets it.
 */
export interface Send {
  readonly at: number;
  readonly kind: 'amend' | 'place' | 'cancel';
  readonly ids: readonly string[];
  readonly price?: number;
  readonly amount?: number;
}

/** What the venue answers the next write of a kind, `delay` ms later: a placement's ids, or an error and its outcome. */
export type Answer = { readonly delay?: number } & (
  | { readonly ids?: readonly string[] }
  | { readonly error: string; readonly outcome: string; readonly venueCode?: string }
);

export interface World {
  engine: { name: string; store: Record<string, unknown> & { orders: Order[] } };
  book: () => unknown;
  /** The openings sent and not yet listed, as the send ledger holds them. */
  opening: () => readonly { readonly symbol: string; readonly side: string }[];
  policy: (account: string) => unknown;
  sends: Send[];
  warnings: { at: number; message: string }[];
  infos: { at: number; message: string }[];
  answer: (kind: Send['kind']) => Answer;
  current: boolean;
  /** `ledgerOf`'s answer: no send is in flight unless a case puts one there. */
  ledger: { sends: Record<string, unknown>[]; journals: Record<string, unknown>[] };
  /** The keyed toasts on screen, by `toastId`. */
  toasts: Map<string, string>;
  /** `enforcedRiskGate.ts`'s, set once the oracle has loaded the module. */
  placementAmountOf: (order: Order, nativeSize: number) => number | undefined;
}

export const world: World = {
  engine: { name: 'bybit', store: { orders: [] } },
  book: () => undefined,
  opening: () => [],
  policy: () => ({ kind: 'off' }),
  sends: [],
  warnings: [],
  infos: [],
  answer: () => ({}),
  current: true,
  ledger: { sends: [], journals: [] },
  toasts: new Map(),
  placementAmountOf: () => {
    throw new Error('the web gate is not loaded');
  },
};

export const answered = async (kind: Send['kind'], fields: Omit<Send, 'at' | 'kind'>): Promise<string[]> => {
  world.sends.push({ at: Date.now(), kind, ...fields });
  const { delay, ...answer } = world.answer(kind);
  if (delay !== undefined) await new Promise((resolve) => setTimeout(resolve, delay));
  if ('error' in answer) {
    const { error, ...fields } = answer;
    throw Object.assign(new Error(error), fields);
  }
  return [...(answer.ids ?? [])];
};
