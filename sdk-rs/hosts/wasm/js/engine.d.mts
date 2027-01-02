/** The wasm-bindgen engine module (`pkg/web` or `pkg/node`, built by `yarn rust:build-wasm`). */
import type { EntropyProvider, WasmEngineLike } from './host.mjs';

export class WasmEngine implements WasmEngineLike {
  failed(): boolean;
  capabilities(): string;
  construction(): string;
  /** Native construction failures throw Error with JSON-encoded venueError detail. */
  constructor(venue: string, optionsJson: string, signerSetupJson?: string);
  /** Configure identity/ID and jitter entropy before startup; signing stays independent. */
  setEntropy(source: EntropyProvider): void;
  /** Explicit independent override for signing nonces and salts, before startup only. */
  setSigningEntropy(source: EntropyProvider): void;
  /** JSON-encoded health counters. */
  health(): string;
  backgroundReadAdmission(token: number, expiresAt: number, now: number): string;
  start(now: number): string;
  command(json: string, now: number): string;
  takeFrame(now: number, marketOnly: boolean): Uint8Array | undefined;
  snapshotFrame(now: number): Uint8Array;
  accountSnapshotFrame(now: number): Uint8Array;
  wsOpen(socket: number, now: number): string;
  wsMessage(socket: number, text: string, now: number): string;
  /** Optional text fast paths; Paradex-only builds use wsMessage for controls. */
  wsMessageActions?(socket: number, text: string, now: number): string | undefined;
  wsMessageBytes?(socket: number, bytes: Uint8Array, now: number): string | undefined;
  wsBinary(socket: number, data: Uint8Array, now: number): string;
  wsClose(socket: number, code: number, now: number): string;
  wsRouteExhausted(socket: number, now: number): string;
  httpStart(request: number, status: number, headers: string, now: number): string;
  httpChunk(request: number, data: Uint8Array, now: number): string;
  httpEnd(request: number, now: number): string;
  httpFailed(request: number, error: string, now: number): string;
  /** Our proxy refused the login before forwarding: a write settles `notSent`, a read as `httpFailed`. */
  httpProxyRefused?(request: number, error: string, now: number): string;
  reconnectRoutes(now: number): string;
  signingPending(attempt: number): boolean;
  /** Trusted pre-start negotiation; absent on builds without address-nonce. */
  setAddressSetupSupport?(protocol: 'publicAddressOwned'): void;
  initializeAddressSetup?(now: number, reinitialize: boolean): string;
  addressSetupReady?(): boolean;
  hostedWalletSigning?(toSign: string, outputFormat: string, now: number): string;
  addressSetupRetired?(token: string, now: number): string;
  /** Present only in builds with the sign-meta feature. */
  signMeta?(attempt: number): string | undefined;
  httpReadClass?(request: number): 0 | 1 | 2 | 3;
  /** Actual native command owning a managed request; independent of host timing attribution. */
  httpCommandOwner?(request: number): number | undefined;
  httpPreparationPending(preparation: string): boolean;
  httpPrepared(preparation: string, resource: string, expiresAt: number | undefined, now: number): string;
  /** `detail`: the host's redacted error class and message; older engines ignore it. */
  httpPreparationFailed(preparation: string, code: string, now: number, detail?: string): string;
  httpClaim(permit: string, now: number): string;
  httpGroupPending?(permit: string): boolean;
  httpClaimGroup?(permit: string, now: number, bounds: Float64Array): 0 | 1 | 2;
  /** Headers are name:value lines, with no added whitespace. */
  requiresExternalSigner(): boolean;
  /** JSON array of SignAlgorithm the JS provider can sign; omitted means unknown. */
  useExternalSigner(algorithmsJson?: string): void;
  coinbaseSigningMetadata?(): string;
  hostedSigningClock(now: number): string;
  prepareJoinProof(requestJson: string, now: number): string;
  prepareHostedSigning(inputJson: string, now: number): string;
  localHostedSigning(id: number, now: number): string;
  finishHostedSigning(id: number, resultJson: string, now: number): string;
  cancelHostedSigning(id: number): void;
  signed(attempt: number, resultJson: string, now: number): string;
  signFailed(attempt: number, code: 'refused' | 'timedOut' | 'invalidResult' | 'unavailable', now: number): string;
  prepareDispatch(now: number): string;
  timer(timer: number, now: number): string;
  /** `algos` builds (every family): JSON of `EnforcedRiskOpeningRequest` → `EnforcedRiskOpeningAnswer` (`host.d.mts`). */
  enforcedRiskOpening(requestJson: string): string;
  /** `algos` builds (every family): JSON of `EnforcedRiskAutoStopRequest` → `EnforcedRiskAutoStopAnswer` (`host.d.mts`). */
  enforcedRiskAutoStop(requestJson: string): string;
  free(): void;
}

/** Bytes of wasm linear memory currently reserved. */
export function wasmMemoryBytes(): number;

/** Web build only: fetch and instantiate the module. */
export default function init(module?: unknown): Promise<unknown>;

/** Resolved account choices without construction or I/O. */
export function resolveConstruction(venue: string, optionsJson: string): string;

/**
 * One account's spike rule engine (TEAL-750, `docs/plans/SPIKE_TRIGGERS_v1.md` in the web repo), in every
 * build (feature `spike-triggers`). It sends nothing and reads no clock: the host feeds it prices
 * and account state, performs the steps it answers and reports how each one ended. Both throw on an
 * input they cannot read, an unknown field included (but not inside a `Market`, `Position` or stored
 * rule); the engine is unchanged then.
 *
 * `call` takes `{now: number (monotonic ms), view, call}` and answers `{steps: Step[], nextWake:
 * number | null (call `tick` then), watchedSymbols: string[], unfinished: Unfinished[]}`.
 *
 * `view`: `{venue, markets?, positions?, locked?: {symbol, side}[], hedged?, autoStopLabels?: string[]}`.
 * `call`: `{op:'configure', rules (as stored), firings: {[ruleId]: {id, armedAt, firedAt?, host?}[]}}` |
 * `{op:'setSettingsCurrent', current, revision}` | `{op:'setStanding', standing: 'holder' | 'standby' |
 * 'pending' | 'fallback' | 'off', takeover}` | `{op:'observe', symbol, last: number | null}` (a trade
 * price just delivered, equal ones included; null: a delivery without one) | `{op:'resetSymbol', symbol}`
 * (its feed broke) | `{op:'recordResult', firing, result: 'landed' | 'claimedElsewhere' | 'ruleChanged' |
 * 'settingsMoved' | 'failed'}` | `{op:'resolve', id, result}` | `{op:'onAccount'}` (the view changed) |
 * `{op:'tick'}`.
 *
 * The host must call `resetSymbol` after a reconnect or a wake, and pass `observe` a price only when the
 * ticker receipt says the last is a current trade (`lastIsTrade`, and `lastReported` once since the reset).
 *
 * `result` of a sent step: `{kind:'placed', orderIds, sent, filled?}` | `{kind:'chaseStarted', job, sent?}` |
 * `{kind:'ended', filled, reason?, unprotected?}` (`unprotected`: the filled size left with no stop) |
 * `{kind:'kept', filled, reason?}` (answers a cancel: the limit stays, its filled part's stop unconfirmed) |
 * `{kind:'refused', reason}` | `{kind:'unknown', reason?}`.
 *
 * `Step`: `{step:'record', …the claim}` (nothing is sent before `landed`) | `{step:'send', id, ruleId,
 * firingId, account, action}` | `{step:'cancel', id, ruleId, firingId, target}` | `{step:'event', kind,
 * feed, message: RuntimeMessage, …}`.
 *
 * `Unfinished`: `{firingId, claimed, message: RuntimeMessage | null, resting: {orderIds, order:
 * RuntimeMessage}[]}`: what a page closing now leaves behind. Store it on every change; the next page
 * shows it. `claimed: false` fired only if the server holds the firing. A limit answered `kept` stays in
 * `resting` for the engine's life: check it is still open before naming it.
 */
export class SpikeEngineHost {
  /** `{host: string, account: string, accountKey?: string}`. */
  constructor(setupJson: string);
  call(inputJson: string): string;
  free(): void;
}

/**
 * Enforced risk and Auto SL (TEAL-751), combined build only (feature `enforced-risk`): the
 * `safe-cex-enforced-risk` crate over JSON, so a TS host runs the one implementation. Every number
 * that is not finite travels as `{"$f": "NaN" | "Infinity" | "-Infinity"}`, in and out.
 *
 * `enforcedRiskCall(op, input)` answers `{"ok": output}`, or `{"error": message}` for an unknown op
 * or an input it cannot read. Every parity family (`sdk-rs/algos/enforced-risk/parity/*Families.ts`)
 * is an op under its own name with the oracle's input and output. The host ops:
 *
 * - `cliAdmitOrder` — cli-core `admitGated`, the decision half. Input:
 *   `{settings?: {status:'known', settings: ModeSettings, plannedStops} | {status:'off'},
 *     account?: string, freshPositionsRead: boolean, trade: TradeSpec, chases?: RunningChase[],
 *     twaps?: RunningTwap[], ledger: Reservations | null, sentBrackets?: {long?, short?},
 *     order: {symbol, side, type, amount, price?, triggerPrice?, stopLoss?, reduceOnly?, close?,
 *       timeInForce?, opening?},
 *     sendId: string, at: number}`. `settings` absent is no registered host; `ledger` null is an
 *   account with no ledger yet; `held?: string[]` names its sends kept counted through a lost connection, and a
 *   refusal or sizing they cause says so. Output: `{kind:'ungoverned'}` (send the order unchanged) |
 *   `{kind:'refused', message, ledger?}` | `{kind:'admitted', amount, reduceOnly?: true,
 *   stopLoss?, reserved, sentBrackets, sizing?: {symbol, requestedSize, sentSize, maxLoss?,
 *   currency, reason}, autoStopPrice?, autoStopLeg?: {trigger, restless}, ledger}`. Send
 *   `{...order, amount, reduceOnly?, stopLoss?}`;
 *   print `sizing.reason` first; `reserved` means the send holds a reservation under `sendId`;
 *   store `ledger` and `sentBrackets` whenever present (a refusal after the book was read keeps
 *   the resting reservations it wrote). `autoStopPrice` and `autoStopLeg` come only from
 *   `AutoStopMaintainer.admitOrder`; `autoStopLeg` (the order carries Auto SL's own stop) goes to
 *   `noteOwnEntry` once the send is answered. `opening: true` prices all of it as an opening (its
 *   closing part was already sent).
 * - `cliAlgoStart` — cli-core `gateCliAlgoStart`. The same base input with `trade: TradeSpec | null`
 *   (null: unlisted), `input: {symbol, side, nativeSize, reduceOnly, kind: 'chase' | 'TWAP'}` and
 *   `sendId?` (a TWAP's start reservation). Output: `{kind:'ungoverned'}` | `{kind:'refused',
 *   message, ledger?}` | `{kind:'start', nativeSize, report?, reserved, ledger}`.
 * - `cliGovernedAccount` — `governedPolicy` for a fill: the base input with `trade`. Output:
 *   `{kind:'ungoverned'}` | `{kind:'governed', account}` | `{kind:'refused', message}`.
 * - `reservationOp` — `{state: Reservations | null, op}`, `op` one ledger call with the TS
 *   function's arguments as members: `{op:'reserveSend', send}`, `{op:'acknowledgeSend', id, ack}`,
 *   `{op:'releaseNotSent', id}`, `{op:'clearReservation', sendId, at}`, `{op:'reserveAmend', amend}`,
 *   `{op:'recordFill', event, positionBefore}`, `{op:'absorbFills', account, symbol, positions}`,
 *   `{op:'applyVenueRead', account, symbol, read}`. While the positions list is out of date (the CLI's own steps):
 *   `{op:'positionsGap', account}` when it goes out of date, `{op:'holdUnlisted', account, trade, before, held, at}`
 *   (`before` is `trade` with the rows seen last; `held` the send ids earlier calls added) for rows that left it, and
 *   `{op:'currentList', account, symbol, asOf, positions, held}` once it is current, `asOf` the last time it was
 *   before. With `read`, `positions` were asked for after `asOf` with no gap between. Output `{state}` | `{error: {code, message}}`.
 * - `legPositions` — `{positions, symbol, market}` → `{legs: {long, short, net}}`, a leg `null` where
 *   a row's size cannot be read.
 * - `isHedgedTrade` — `{positions, symbol, ledger: Reservations | null, accountHedged}` → boolean: the
 *   one rule for the leg an order is held on and the leg its fill is booked on. A listed hedge row,
 *   else the leg the ledger holds on the symbol, else a listed one-way row, else `accountHedged`.
 * - `isWorkingOpeningRow` — `{order, side, orders}` → boolean.
 * - `withEnforcedRiskDefaults` — the raw stored `trade.enforcedRiskMode` (any JSON) → ModeSettings.
 * - `tagAutoStopClientOrderId` — `{minted}` (the venue's `mintClientOrderId`) → the auto stop
 *   tagged id, or null where the venue's format cannot carry the tag (send none).
 *
 * `TradeSpec`: one trade as the host's store shows it: `{exchangeName, market, minimumAmount, maximumAmount?,
 * reduceOnlyMarket, balanceInQuote, adjustedBalance, positions, positionsLoaded,
 * positionsComplete (`=== true`), positionsStale (`=== true`: no size proves anything), accountHedged (`store.options.isHedged === true`), orders, nativeRemaining: {[orderId]: number}, referencePrice?, lotStep?, bid?, ask?, btcPrice?}`, where
 * `adjustedBalance` is the margin-currency slice plus its uPnL (NaN unloaded), `referencePrice` the
 * ticker's positive last, `minimumAmount` the smallest order in the units orders are sized in (`sliceMinimum`; never `limits.amount.min`, which OKX, BloFin and MEXC publish in coins), `lotStep` `cliNativeLotStep`, and `bid`/`ask` the raw ticker touch.
 * `RunningChase`: `{id, symbol, side, reduceOnly, twapId?, isStopped, remainingSize}`;
 * `RunningTwap`: `{id, symbol, side, reduceOnly, completed, ordersSizes, inFlight?: number}`.
 */
export function enforcedRiskCall(op: string, input: string): string;

/**
 * The Auto SL maintainer's page state for one signed-in process (web `enforcedRiskAutoStop.ts`).
 * Methods take and return JSON text; they throw on an input they cannot read. At most one round or
 * tighten runs at a time: drive each to `finished` before starting the next.
 *
 * `view` (the account's store, every call): `{exchangeName, orders, positions: (Position &
 * {liquidationPrice?})[], positionsLoaded, positionsComplete, balanceLoaded? (`!== false`),
 * positionsUndated? (complete lists seen so far, counted), positionsRequestedAt?, privateLive?
 * (initialized and healthy, each `!== false`), ordersLoaded? (`!== false`), ordersRead?
 * (`=== true`), ordersStale?, positionsStale?, accountOrdersReadAt? (`store.ordersReadCover('')`), nativeRemaining?,
 * trades: {[symbol]: TradeSpec (positions and orders may be left out: the view's are used)},
 * plannedStops?, sentBrackets?: {[symbol]: {long?, short?}}, ledger?, chases?, twaps?,
 * unprovenFills?: string[] (symbols with fills the position is not yet seen to hold: a stop there
 * moves nearer, never farther)}`.
 *
 * A step: `{send: Action, symbol, side}` (execute it, then `resolve` with its result and the store
 * as it is then) | `{wait: ms}` (resolve `{kind:'poll'}` after `ms`) | `{finished: true}` |
 * `{finished: true, refused: RuntimeMessage}` (a tighten: refuse the order with `refused.text`) |
 * `{finished: true, retired: true}` (the account changed: send nothing).
 * `Action`: `{kind:'amend', order, price?, amount?}` | `{kind:'placeStop', symbol, side, price,
 * amount, reduceOnly: true}` (`amount` 0 is a Full stop; mint its client order id through
 * `tagAutoStopClientOrderId`) | `{kind:'cancel', orders}` | `{kind:'pause', delayMs}` (no write:
 * answer `done` after it) | `{kind:'readOrders', symbol}` (no write: `done` only once the store holds
 * a read of the symbol's orders sent after this ask, else `failed`).
 * A result: `{kind:'done', ids?}` | `{kind:'failed', message, mayHaveTakenEffect, venueCode?, unprotected?}`
 * (`mayHaveTakenEffect` false only for a definitive notSent/rejected; `unprotected` where the error's `protection`
 * says so) | `{kind:'accountChanged'}` | `{kind:'poll'}`.
 * `RuntimeMessage`: `{key, params, text}`, the web's i18n key and its English text.
 */
export class AutoStopMaintainer {
  /** `{mode, owned?, frozen?, excluded?}`: the raw stored settings and Auto SL records. */
  constructor(settingsJson: string);
  /** A newer settings read: the same shape; records left out are kept. */
  setSettings(settingsJson: string): void;
  /** `{account, market, exchangeName, side?}`: `autoStopActive` (`autoStopActiveForSide` with a side). */
  active(inputJson: string): boolean;
  /**
   * `cliAdmitOrder`, deciding as web does where Auto SL is active for the order's side. `stopsStay: true` when no
   * tighten ran and nothing here will move the side's stops: the order must also fit with them where they are.
   */
  admitOrder(inputJson: string): string;
  /** `cliAlgoStart`, a side Auto SL runs priced at its frozen max loss as `admitOrder` prices it. */
  algoStart(inputJson: string): string;
  /**
   * `{account, exchangeName, symbol, side: 'long' | 'short', entryIds, trigger, restless,
   * mayBePlaced, now}`: an opening admitted with `autoStopLeg` was answered. `entryIds` are its
   * venue ids (with a journal's placed entry legs); `mayBePlaced` is false only for a definitive
   * notSent/rejected. Records the entries and the leg as Auto SL's; drain with `takeOwnedRecord`.
   */
  noteOwnEntry(inputJson: string): void;
  /**
   * `{account, exchangeName, symbol, side: 'long' | 'short', orders, edited?, now}`: the trader sets
   * the side's Full stop, or edits the stops `edited` names (theirs then on every venue). `{refused: RuntimeMessage}` (send nothing) | `{taken: string[]}`: the slot is
   * the trader's from now on; hand `taken` to `restoreOwnAutoStops` if the send is definitively
   * refused.
   */
  noteTraderFullStop(inputJson: string): string;
  /**
   * `noteTraderFullStop`'s input, checked without taking the slot: `{refused: RuntimeMessage}` where
   * it would refuse, else `{}`. Asked before the stop being replaced is cancelled.
   */
  traderFullStopRefusal(inputJson: string): string;
  /** `{account, ids, now}`: the ids are Auto SL's again. */
  restoreOwnAutoStops(inputJson: string): void;
  /**
   * `{account, owner?, view (its `trades` may be empty), listedMarkets: string[], privateConnected?,
   * privateCloses?, canAsk?, now}`: the account's store changed, whether or not this process maintains
   * it. `{round: boolean, asks: {symbol, side: 'long' | 'short', id}[], dueAt?}`: run a round; read each
   * asked side's position from the exchange and answer it through `noteSideAnswer`; call again at `dueAt`.
   */
  noteStore(inputJson: string): string;
  /**
   * `{account, symbol, side, id, position: 'flat' | 'open' | 'unlisted'}`: the exchange's answer to an
   * ask (a failed read is none). True when it ended the trade: run a round, which saves that.
   */
  noteSideAnswer(inputJson: string): boolean;
  /** `{account, handedOver?, now}`: this process stopped maintaining the account; its retries start over. */
  endMaintenance(inputJson: string): void;
  /**
   * `{account, owner?, lifetime?, view, now, settingsCurrent}`: the account's round (every symbol it
   * holds, both sides), as web's maintenance runs it. `owner`/`lifetime` key its memory (default
   * `cli`/`0`; a new lifetime per sign-in). Returns the first step.
   */
  beginRound(inputJson: string): string;
  /**
   * `{account, owner?, lifetime?, order: CliGateOrder, trade: TradeSpec, view, now, settingsCurrent,
   * settingsBehindPush?}`: web's `tightenAutoStopBeforeOpening` for this opening. `order` is
   * `cliAdmitOrder`'s order and the crate prices its legs exactly as admission does (the host
   * computes none); `trade` also stands in for `view.trades[order.symbol]` when the view lacks it.
   * `{symbol, side: 'long' | 'short', legs}` in place of `order` and `trade` is still accepted.
   * Finishes at once, sending nothing, for a reduce-only or close order and where Auto SL is not
   * active for the order's side. The CLI's Auto SL send path: run it to `finished`, then
   * `admitOrder`, then send (a `refused` or `retired` finish refuses the order).
   */
  beginTighten(inputJson: string): string;
  /** `{result, view, now, settingsCurrent}`: the next step of the running round or tighten. */
  resolve(inputJson: string): string;
  /**
   * Events since the last call, as a JSON array. Each names the side's `account`, `symbol`, `side`:
   * `{kind:'warn', m, message: RuntimeMessage}` (show until cleared) | `{kind:'clearWarning', m}` |
   * `{kind:'nearLiquidation', m, committedLoss, currency, message}` (an info notice) |
   * `{kind:'recheckAfter', k, delayMs}` (run the account's round `delayMs + 100` later; one timer a `k`,
   * at the earliest asked for) | `{kind:'retryAfter', k, delayMs}` (the same on its own
   * timer) | `{kind:'cancelRetry', k}` | `{kind:'checkPastLossAfter', k, delayMs}` (its own
   * timer too) | `{kind:'cancelPastLossCheck', k}` | `{kind:'passAgain', k}` (a round right after this one).
   */
  takeEvents(): string;
  /**
   * `{account, owner?, lifetime?, view, now, kept?}`: the shown positions Auto SL waits on, for the host to show, as
   * `[{symbol, side: 'long' | 'short', reason, stop}]`. `stop`: `resting | unproven` (only an
   * out-of-date list shows it) `| notSeen | none`. `reason`:
   * `balanceUnread | turnOnPending | listOutOfDate | dataUnread | stopNotShown | placing`. `kept`: earlier
   * answers for sides the position list no longer shows but cannot clear, answered again. Changes nothing.
   */
  waits(inputJson: string): string;
  /** The frozen max loss record as held now (`trade.enforcedRiskAutoStopFrozen`), JSON. */
  frozen(): string;
  excluded(): string;
  /** What the ownership record gained since the last call, merged into one record (JSON), else "". */
  takeOwnedRecord(): string;
  free(): void;
}
