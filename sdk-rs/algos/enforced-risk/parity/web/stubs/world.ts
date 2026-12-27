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

/** What the venue answers the next write of a kind: ids for a placement, or an error's message and outcome. */
export type Answer =
  | { readonly ids?: readonly string[] }
  | { readonly error: string; readonly outcome: string; readonly venueCode?: string };

export interface World {
  engine: { name: string; store: Record<string, unknown> & { orders: Order[] } };
  book: () => unknown;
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
  const answer = world.answer(kind);
  if ('error' in answer) {
    const { error, ...fields } = answer;
    throw Object.assign(new Error(error), fields);
  }
  return [...(answer.ids ?? [])];
};
