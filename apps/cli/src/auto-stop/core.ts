// The Auto SL policy the CLI hosts: the enforced-risk crate's `AutoStopMaintainer` (combined wasm engine, TEAL-751;
// `sdk-rs/algos/enforced-risk/src/js/maintainer.rs`). Every plan, price, warning and recheck is the crate's. This
// file only types the JSON boundary and wraps the wasm class, so the driver and its tests talk to an interface.

import { decodeWire, encodeWire } from '@tealstreet/cli-core/src/order/enforcedRisk/policy';
import type { CliAutoStopEntryAnswer } from '@tealstreet/cli-core/src/order/enforcedRisk/host';
import type {
  CliAdmitOutcome,
  CliAlgoStartInput,
  CliAlgoStartOutcome,
  CliGateBase,
  CliGateOrder,
  CliRunningChase,
  CliRunningTwap,
  CliTradeSpec,
  EnforcedRiskPlannedStops,
  EnforcedRiskReservations,
} from '@tealstreet/cli-core/src/order/enforcedRisk/policy';
import type { Market, Order, OrderSide, OrderStopTriggerType, Position } from '@tealstreet/safe-cex/src/types';

export type AutoStopSide = 'long' | 'short';

/** The account's store as one call reads it (crate `ViewData`). */
export interface AutoStopStoreView {
  readonly exchangeName: string;
  readonly orders: readonly Order[];
  /** The store's rows as they are; the crate reads each one's `liquidationPrice`. */
  readonly positions: readonly Position[];
  readonly positionsLoaded: boolean;
  readonly positionsComplete: boolean;
  /** Complete lists this process has seen, counted: the crate tells a new one from the one it saw before. */
  readonly positionsUndated: number;
  readonly balanceLoaded: boolean;
  readonly privateLive: boolean;
  readonly ordersLoaded: boolean;
  /** `loaded.orders === true`, where `ordersLoaded` is `!== false`. */
  readonly ordersRead: boolean;
  readonly ordersStale: boolean;
  /** `loaded.positionsStale`: a private stream gap may have outdated the positions list. */
  readonly positionsStale: boolean;
  /** When the account's whole order list now shown was asked for. */
  readonly accountOrdersReadAt?: number;
  readonly nativeRemaining: Readonly<Record<string, number>>;
  /** What the store shows per symbol the call may visit; the crate builds each live book from it. */
  readonly trades: Readonly<Record<string, CliTradeSpec>>;
  readonly plannedStops?: EnforcedRiskPlannedStops;
  readonly sentBrackets?: Readonly<Record<string, { readonly long?: number; readonly short?: number }>>;
  readonly ledger?: EnforcedRiskReservations;
  /** Symbols with fills the position is not yet seen to hold: a stop there moves nearer, never farther. */
  readonly unprovenFills?: readonly string[];
  readonly chases?: readonly CliRunningChase[];
  readonly twaps?: readonly CliRunningTwap[];
}

/** The crate's runtime message (`riskText`): the English text is what the host prints. */
export interface AutoStopMessage {
  readonly key: string;
  readonly text: string;
  readonly params?: unknown;
}

export type AutoStopAction =
  | { readonly kind: 'amend'; readonly order: Order; readonly price?: number; readonly amount?: number }
  | {
      readonly kind: 'placeStop';
      readonly symbol: string;
      readonly side: OrderSide;
      readonly price: number;
      /** 0 is a Full stop. */
      readonly amount: number;
      readonly reduceOnly?: true;
      /** Sent as the order's client id when the crate names one. */
      readonly clientOrderId?: string;
      /** The crate's trigger source for an Auto SL stop (TEAL-755): mark where the venue offers it. */
      readonly slTriggerType?: OrderStopTriggerType;
    }
  | { readonly kind: 'cancel'; readonly orders: readonly Order[] }
  /** No write: answer `done` after the wait. */
  | { readonly kind: 'pause'; readonly delayMs: number }
  /** No write: `done` only once the store holds a read of the symbol's orders sent after this ask. */
  | { readonly kind: 'readOrders'; readonly symbol: string }
  /** No write: `done` only where the exchange's own answer, asked for after this, shows the side flat; `failed` with an empty message where it shows it open. */
  | { readonly kind: 'readPosition'; readonly symbol: string; readonly side: 'long' | 'short' };

/** How a send ended; `poll` answers a `wait`. */
export type AutoStopSendResult =
  | { readonly kind: 'done'; readonly ids: readonly string[] }
  | {
      readonly kind: 'failed';
      readonly message: string;
      readonly mayHaveTakenEffect: boolean;
      readonly venueCode?: string;
      /** The write took the position's stop away, so no warning may say it is kept. */
      readonly unprotected?: boolean;
    }
  | { readonly kind: 'accountChanged' }
  | { readonly kind: 'poll' };

export type AutoStopStep =
  | { readonly send: AutoStopAction; readonly symbol: string; readonly side: AutoStopSide }
  /** Look at the store again this many ms later, then answer `poll`. */
  | { readonly wait: number }
  | {
      readonly finished: true;
      /** A tighten that could not move the stops: the opening is refused with this message. */
      readonly refused?: AutoStopMessage;
      /** The login ended while it ran. */
      readonly retired?: true;
    };

export type AutoStopEvent =
  | { readonly kind: 'warn'; readonly m: string; readonly message: AutoStopMessage }
  | { readonly kind: 'clearWarning'; readonly m: string }
  | { readonly kind: 'nearLiquidation'; readonly m: string; readonly message: AutoStopMessage }
  /** Each kind is a timer of its own for `k`; its round runs `delayMs` later. */
  | {
      readonly kind: 'recheckAfter' | 'retryAfter' | 'checkPastLossAfter';
      readonly k: string;
      readonly delayMs: number;
      readonly account?: string;
    }
  | { readonly kind: 'cancelRetry' | 'cancelPastLossCheck'; readonly k: string; readonly account?: string }
  /** Run the account's round again as soon as this one ends. */
  | { readonly kind: 'passAgain'; readonly k: string; readonly account?: string };

/** One side whose position the exchange itself must be asked for. */
export interface AutoStopSideAsk {
  readonly symbol: string;
  readonly side: AutoStopSide;
  readonly id: number;
}

/** A shown position Auto SL waits on, as the crate reads it now. */
export interface AutoStopSideWait {
  readonly symbol: string;
  readonly side: AutoStopSide;
  readonly reason: 'balanceUnread' | 'turnOnPending' | 'listOutOfDate' | 'dataUnread' | 'stopNotShown' | 'placing';
  /** Its stop loss meanwhile. `unproven`: only an out-of-date list shows it. `notSeen`: that list may hide one. */
  readonly stop: 'resting' | 'unproven' | 'notSeen' | 'none';
}

/** The raw stored records the maintainer reads: the mode, and what the server keeps per side. */
export interface AutoStopCoreSettings {
  readonly mode: unknown;
  readonly owned: unknown;
  /** Left out, a core keeps the frozen record it holds. */
  readonly frozen?: unknown;
  readonly excluded: unknown;
}

/** The account an ownership call is about, and when. */
interface AutoStopAccountInput {
  readonly account: string;
  readonly exchangeName: string;
  readonly now: number;
}

interface RunContext {
  readonly view: AutoStopStoreView;
  readonly now: number;
  readonly settingsCurrent: boolean;
}

/** `owner` and `lifetime` are what the crate builds the TS-shaped side keys from (`k`, `m`). */
interface RunOwner {
  readonly account: string;
  readonly owner: string;
  readonly lifetime: number;
}

export interface AutoStopCore {
  setSettings(settings: AutoStopCoreSettings): void;
  /**
   * The account's store changed, whoever maintains it: the crate follows its open trades, its connection and stops on
   * their way back. `round`: run one. `asks`: read these sides and answer `noteSideAnswer`. Call again at `dueAt`.
   */
  noteStore(input: {
    readonly account: string;
    readonly owner: string;
    readonly view: AutoStopStoreView;
    readonly listedMarkets: readonly string[];
    readonly privateConnected: boolean;
    readonly privateCloses: number;
    readonly canAsk: boolean;
    readonly now: number;
  }): { readonly round: boolean; readonly asks: readonly AutoStopSideAsk[]; readonly dueAt?: number };
  /** The exchange's answer to an ask; true when it ended the trade. A failed read is no answer. */
  noteSideAnswer(
    input: AutoStopSideAsk & { readonly account: string; readonly position: 'flat' | 'open' | 'unlisted' },
  ): boolean;
  /** This process stopped maintaining the account: its retries start over when it does again. */
  endMaintenance(input: { readonly account: string; readonly handedOver: boolean; readonly now: number }): void;
  /** One account round, every side planned before any applies; its first step. One run at a time. */
  beginRound(input: RunOwner & RunContext): AutoStopStep;
  /** `{account, market, exchangeName, side?}`: Auto SL governs that market (and side) here. */
  active(input: {
    readonly account: string;
    readonly market: Market;
    readonly exchangeName: string;
    readonly side?: AutoStopSide;
  }): boolean;
  /** The pre-entry tighten for `order`, its legs priced from `trade` as `cliAdmitOrder` prices them. */
  beginTighten(
    input: RunOwner &
      RunContext & {
        readonly order: CliGateOrder;
        readonly trade: CliTradeSpec;
        readonly settingsBehindPush?: boolean;
      },
  ): AutoStopStep;
  /** `cliAdmitOrder` under this process's Auto SL state. */
  /** `stopsStay`: no tighten ran and nothing here moves the side's stops, so the order must fit with them as is. */
  admitOrder(input: CliGateBase & { readonly order: CliGateOrder; readonly stopsStay?: true }): CliAdmitOutcome;
  /** `cliAlgoStart` under this process's Auto SL state: a side it runs is priced at its frozen max loss. */
  algoStart?(input: CliGateBase & { readonly input: CliAlgoStartInput; readonly sendId: string }): CliAlgoStartOutcome;
  /** An opening admitted with `autoStopLeg` was answered: its entries and leg are Auto SL's (`takeOwnedRecord`). */
  noteOwnEntry?(input: AutoStopAccountInput & CliAutoStopEntryAnswer): void;
  /** The trader sets the side's Full stop: refused, or the ids now theirs that were Auto SL's. */
  noteTraderFullStop?(
    input: AutoStopAccountInput & {
      readonly symbol: string;
      readonly side: AutoStopSide;
      readonly orders: readonly Order[];
      /** Stops the trader edits themselves: theirs from now on, on every venue. */
      readonly edited?: readonly string[];
    },
  ): { readonly refused: AutoStopMessage } | { readonly taken: readonly string[] };
  /** `noteTraderFullStop`'s refusal, asked without taking the slot (before the replaced stop is cancelled). */
  traderFullStopRefusal?(
    input: AutoStopAccountInput & {
      readonly symbol: string;
      readonly side: AutoStopSide;
      readonly orders: readonly Order[];
    },
  ): { readonly refused?: AutoStopMessage };
  /** The trader's Full stop was refused for sure: these ids are Auto SL's again. */
  restoreOwnAutoStops?(input: {
    readonly account: string;
    readonly ids: readonly string[];
    readonly now: number;
  }): void;
  /** How the last step ended, and the store as it is now: the next step. */
  resolve(input: RunContext & { readonly result: AutoStopSendResult }): AutoStopStep;
  takeEvents(): AutoStopEvent[];
  /** What Auto SL waits on in this view. A read for the host to show, allowed mid-run. */
  waits?(
    input: RunOwner & {
      readonly view: AutoStopStoreView;
      readonly now: number;
      /** Earlier answers for sides the position list no longer shows but cannot clear, to answer again. */
      readonly kept?: readonly AutoStopSideWait[];
    },
  ): AutoStopSideWait[];
  /** The frozen max loss record as held now: what this process's rounds froze, to send to the server. */
  frozen(): unknown;
  /** The exclusions as held now: a side seen flat is forgotten here before any read says so. */
  excluded(): unknown;
  /** What the ownership record gained since the last call (to merge into the server's), else undefined. */
  takeOwnedRecord(): unknown;
  free(): void;
}

/** The wasm-bindgen class (`sdk-rs/hosts/wasm/js/engine.d.mts`): JSON strings both ways. */
export interface WasmAutoStopMaintainer {
  noteStore(json: string): string;
  noteSideAnswer(json: string): boolean;
  endMaintenance(json: string): void;
  setSettings(json: string): void;
  active(json: string): boolean;
  admitOrder(json: string): string;
  algoStart(json: string): string;
  noteOwnEntry(json: string): void;
  noteTraderFullStop(json: string): string;
  traderFullStopRefusal(json: string): string;
  restoreOwnAutoStops(json: string): void;
  beginRound(json: string): string;
  beginTighten(json: string): string;
  resolve(json: string): string;
  takeEvents(): string;
  waits(json: string): string;
  frozen(): string;
  excluded(): string;
  takeOwnedRecord(): string;
  free(): void;
}

export type WasmAutoStopMaintainerClass = new (json: string) => WasmAutoStopMaintainer;

let maintainerClass: WasmAutoStopMaintainerClass | undefined;

/** `rust-engine.ts` registers the class once the engine has loaded, so nothing here imports the engine. */
export const setAutoStopMaintainerClass = (next: WasmAutoStopMaintainerClass | undefined): void => {
  maintainerClass = next;
};

/** The crate's maintainer class; undefined until the engine is loaded, or in an engine built without it. */
export const autoStopMaintainerClass = (): WasmAutoStopMaintainerClass | undefined => maintainerClass;

export const wrapWasmMaintainer = (
  Class: WasmAutoStopMaintainerClass,
  settings: AutoStopCoreSettings,
): AutoStopCore => {
  const inner = new Class(encodeWire(settings));
  return {
    setSettings: (next) => inner.setSettings(encodeWire(next)),
    active: (input) => inner.active(encodeWire(input)),
    admitOrder: (input) => decodeWire(inner.admitOrder(encodeWire(input))),
    algoStart: (input) => decodeWire(inner.algoStart(encodeWire(input))),
    noteOwnEntry: (input) => inner.noteOwnEntry(encodeWire(input)),
    noteTraderFullStop: (input) => decodeWire(inner.noteTraderFullStop(encodeWire(input))),
    traderFullStopRefusal: (input) => decodeWire(inner.traderFullStopRefusal(encodeWire(input))),
    restoreOwnAutoStops: (input) => inner.restoreOwnAutoStops(encodeWire(input)),
    noteStore: (input) => decodeWire(inner.noteStore(encodeWire(input))),
    noteSideAnswer: (input) => inner.noteSideAnswer(encodeWire(input)),
    endMaintenance: (input) => inner.endMaintenance(encodeWire(input)),
    beginRound: (input) => decodeWire(inner.beginRound(encodeWire(input))),
    beginTighten: (input) => decodeWire(inner.beginTighten(encodeWire(input))),
    resolve: (input) => decodeWire(inner.resolve(encodeWire(input))),
    takeEvents: () => decodeWire(inner.takeEvents()),
    waits: (input) => decodeWire(inner.waits(encodeWire(input))),
    frozen: () => JSON.parse(inner.frozen()) as unknown,
    excluded: () => JSON.parse(inner.excluded()) as unknown,
    takeOwnedRecord: () => {
      const record = inner.takeOwnedRecord();
      return record ? (JSON.parse(record) as unknown) : undefined;
    },
    free: () => inner.free(),
  };
};
