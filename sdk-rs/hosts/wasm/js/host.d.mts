/**
 * Which coins have an order the exchange has not confirmed: placed or edited and still without an answer, or
 * whose answer was lost and no fresh order read has settled it. `account`: there is one, on a coin nobody
 * knows. `side` only where every such order on the coin is known to have it. `cannotTell` proves nothing.
 */
export type UnconfirmedOrders =
  | { readonly kind: 'cannotTell' }
  | { readonly kind: 'account' }
  | { readonly kind: 'coins'; readonly coins: readonly { readonly symbol: string; readonly side?: 'buy' | 'sell' }[] };

export type HistoryFailureDetail = {
  readonly operation: 'bybitClosedPnl' | 'bybitOrders' | 'bybitFills' | 'bybitIncome' | 'bybitTrades' | 'requestBudget';
  readonly kind: 'rejected' | 'invalidInput' | 'insufficientBalance' | 'authInvalid' | 'authExpired' |
    'authPermission' | 'rateLimited' | 'network' | 'timeout' | 'venueUnavailable' | 'unsupported' | 'internal';
  readonly outcome?: 'notSent';
  readonly venueCode?: '10000' | '10001' | '10002' | '10003' | '10004' | '10005' | '10006' | '10010' |
    '10016' | '10018' | '10024' | '10027' | '10028' | '10029' | '100028' | '33004' | '429' | 'other';
};
export function historyFailureOf(value: unknown): HistoryFailureDetail | undefined;

/** Runs a WasmEngine against a transport. See host.mjs. */
import type { EngineCapabilities, OptionCapabilities } from './capabilities.mjs';

export type { EngineCapabilities, OptionCapabilities };
export type HistoryDecodeDetail = {
  schema: 'bitgetClassicFills' | 'bitgetUtaFills' | 'bitgetClassicOrders' | 'bitgetUtaOrders'
    | 'bitgetClassicIncome' | 'bitgetUtaIncome' | 'bitgetPublicTrades' | 'krakenFills' | 'krakenOrders' | 'krakenIncome'
    | 'bingxIncome' | 'bingxOrders';
  reason: 'rowShape' | 'identity' | 'symbol' | 'quantity' | 'filledQuantity' | 'timestamp'
    | 'timestampOrder' | 'side' | 'orderStatus' | 'orderType' | 'fee' | 'market' | 'economics'
    | 'quantityNegative' | 'quantityZero' | 'filledQuantityNegative' | 'filledQuantityExceedsQuantity'
    | 'quantityDecimal' | 'filledQuantityDecimal' | 'timestampDecimal' | 'lastUpdateTimestampDecimal' | 'limitPriceDecimal'
    | 'fieldType' | 'fieldValue' | 'envelopeShape' | 'envelopeCode' | 'dataShape';
  shape?: {
    field: 'root' | 'code' | 'msg' | 'data' | 'data.orders' | 'row' | 'row.symbol' | 'row.incomeType'
      | 'row.income' | 'row.asset' | 'row.time' | 'row.tranId' | 'row.tradeId' | 'row.orderId'
      | 'row.side' | 'row.type' | 'row.status' | 'row.price' | 'row.avgPrice' | 'row.origQty'
      | 'row.executedQty' | 'row.reduceOnly' | 'row.positionSide' | 'row.updateTime';
    expected: 'object' | 'array' | 'integer' | 'string' | 'numberOrNumericString' | 'stringOrInteger'
      | 'booleanOrStringOrNull' | 'stringOrNull' | 'stringOrIntegerOrNull' | 'arrayOrObject';
    actual: 'missing' | 'invalidJson' | 'null' | 'boolean' | 'number' | 'string' | 'array' | 'object';
    envelopeCode: 'present' | 'absent' | 'unavailable';
  };
};
export function historyDecodeOf(value: unknown): HistoryDecodeDetail | undefined;
/** Closed facts of the order a failed amend targeted (`engine/src/error.rs` `AmendTarget`). */
export interface AmendTargetDetail {
  orderType: 'market' | 'limit' | 'conditional' | 'stop_market' | 'take_profit_market' | 'trailing_stop_market';
  reduceOnly: boolean;
  market: 'perp' | 'builderPerp' | 'spot';
}
export function amendTargetOf(value: unknown): AmendTargetDetail | undefined;

export interface BingxWriteShapeDetail {
  endpointFamily: 'order' | 'amend' | 'cancelReplace' | 'cancelAll';
  method: 'DELETE' | 'POST';
  parameterNames: Array<'cancelClientOrderId' | 'cancelOrderId' | 'cancelReplaceMode' | 'cancelRestrictions'
    | 'clientOrderId' | 'closePosition' | 'orderId' | 'positionId' | 'positionSide' | 'price'
    | 'priceProtect' | 'quantity' | 'reduceOnly' | 'side' | 'signature' | 'stopGuaranteed'
    | 'stopPrice' | 'symbol' | 'timeInForce' | 'timestamp' | 'type' | 'workingType'>;
  hasOtherParameters: boolean;
  /** `numericOverInt64`: all digits but above BingX's signed int64 `orderId`. */
  idClass: 'numeric' | 'other' | 'missing' | 'numericOverInt64';
  /** 64 means 64 or more digits; other/missing identities use zero. */
  idDigits: number;
  targetKind: 'limit' | 'takeProfit' | 'stopLoss' | 'trigger' | 'attached' | 'trailing' | 'other' | 'unavailable' | 'multiple';
  symbolFormat: 'hyphenated' | 'compact' | 'other' | 'missing';
  replacement: 'observed' | 'unobserved' | 'notApplicable';
  /** Why a code-0 reply did not prove the change (venue code 0, outcome unknown). */
  unconfirmed: 'notApplicable' | 'cancelUnproven' | 'cancelAck' | 'amendAck' | 'replaceAck' | 'placeAck' | 'placementUnproven';
}
export function bingxWriteShapeOf(value: unknown): BingxWriteShapeDetail | undefined;
export function bingxWriteShapeFromError(value: unknown): BingxWriteShapeDetail | undefined;

/**
 * What a timed command had reached when the host's caller deadline fired. Closed
 * fields only; diagnostic evidence that never changes the outcome. A managed request's
 * owner is the command the engine names (`httpCommandOwner`). `ownedSent: false` is not
 * proof that nothing was sent: socket, legacy and ownerless sends carry no owner.
 */
export interface CommandTimeoutEvidence {
  /** The furthest stage the command's own managed requests reached; `response` once an answer reached the engine. */
  stage: 'accepted' | 'sent' | 'response';
  /** A managed request the command owns was handed to the transport, even one whose dispatch threw. */
  ownedSent: boolean;
  /** A legacy or ownerless HTTP request was handed to the transport while it was pending. */
  unattributedSend: boolean;
  /** Any socket frame was handed to a socket while it was pending, even one whose send threw. */
  socketSend: boolean;
}
export function commandTimeoutEvidenceOf(value: unknown): CommandTimeoutEvidence | undefined;
export function commandTimeoutEvidenceFromError(value: unknown): CommandTimeoutEvidence | undefined;

export const DEFAULT_COMMAND_TIMEOUT_MS: 120000;
/** The wait for a command placing `orders` orders: `baseMs`, plus 2 s for each order past 32. */
export function commandWaitMs(baseMs: number, orders?: number): number;
/** Closed caller write names only; never a payload, URL or native endpoint inference. */
export function writeCommandOf(value: unknown): string | undefined;

export interface Socket {
  send(text: string): void;
  close(): void;
}

export interface HttpResponse {
  status: number;
  /** `name: value` lines. */
  headers?: string;
  body: Uint8Array | AsyncIterable<Uint8Array>;
}

/** Why the engine called a request off; hosts filter reporting on its exact message. */
export const ENGINE_CANCEL_REASON: () => DOMException;

export class HttpPreparationError extends Error {
  readonly code: string;
  readonly cause?: 'info_admission';
  constructor(reason: 'unsupported' | 'timedOut' | 'stale' | 'invalid' | 'network', cause?: 'info_admission');
}

export interface HttpPacket {
  /** Required for managed requests; absent on older transport callers. */
  request?: number;
  method: string;
  route?: 'direct' | 'publicCors' | 'primary' | 'secondary';
  requestClass?: 'discovery' | 'orderRead' | 'orderWrite' | 'history' | 'read';
  /** Remaining original lifecycle timeout, never renewed by binding. */
  timeoutMs?: number;
  url: string;
  headers: Record<string, string>;
  body?: string;
  /** Native admission hint; never sent as an HTTP header or payload field. */
  readClass?: 'normal' | 'critical' | 'reconciliation' | 'bulk';
  signal?: AbortSignal;
  /** Once sent, only `signal` ends the request: its owner keeps the time limit. */
  endsBySignal?: boolean;
  /** Host-only observation; never serialized or used for admission authority. */
  onPreparationStage?(stage: HttpPreparationStage, route?: 'direct' | 'proxy' | 'tunnel'): void;
  /** Diagnostic-only observation after invoking fetch; never grants admission. */
  onHttpHandoff?(): void;
}
export type HttpPreparationStage = 'route_resolve' | 'proxy_token' | 'tunnel' | 'transport_prepare' | 'catalogue_wait' | 'budget_wait';

export interface PreparedHttp {
  /** Optional absolute engine raw time. */
  expiresAt?: number;
  /** Validate/build synchronously; may not send or await. */
  bind(packet: HttpPacket): BoundHttp;
  /** Release only this prepared resource; idempotent. */
  cancel?(): void;
}
export interface BoundHttp {
  ready(): boolean;
  /** Recheck shared admission, then invoke claim + dispatch synchronously in handoff. Not group-compatible. */
  admitDispatch?(handoff: () => void): Promise<void>;
  /** Invoke synchronously inside admitDispatch when supplied; otherwise synchronously at call. */
  dispatch(): Promise<HttpResponse>;
  cancel?(): void;
}

/** Remaining lease lifetime on its monotonic clock, sampled immediately before native issuance. */
export interface BackgroundReadSlot { remainingMs(): number; release(): Promise<void>; }
export interface Transport {
  /** Queue an unissued venue read; this grants no HTTP or mutation authority. */
  backgroundReadAdmission?(url: string, weight: number, core: boolean, signal: AbortSignal): Promise<BackgroundReadSlot>;
  /** Default account HTTP adapter, resolved by the routing host. */
  httpMode?: 'direct' | 'how';
  /** Host-derived protocol options; apply after caller options when constructing the engine. */
  engineOptions?: Readonly<Record<string, unknown>>;
  /** Header-capable raw socket constructor for HOW and relay protocol clients. */
  WebSocket?: typeof globalThis.WebSocket;
  /** Server fetch does not add browser Origin/Referer headers automatically. */
  serverHeaders?: boolean;
  dispose?(): void;
  /** Upgrade headers must be supported without dropping authentication. */
  webSocketHeaders?: boolean;
  now(): number;
  /** A write is going out: until the returned call, `now` leaves out any time the page does not run. */
  awaitAnswer?(): () => void;
  connect(
    url: string,
    handlers: { binary?: boolean; onBinary?(data: Uint8Array): void; context?: { feed: string; recover: boolean; rejectRoute?: boolean }; channel?: 'public' | 'private' | 'business'; publicTopics?: boolean; headers?: Record<string, string>; onOpen(): void; onMessage(text: string): void; onClose(code?: number): void; onRouteExhausted?(): void },
  ): Socket;
  /** Explicit prepare/bind/claim support is mandatory for managed and bounded native HTTP. */
  prepareHttp?(request: HttpPacket & { intent?: 'public' | 'primary' | 'secondary' }): PreparedHttp | Promise<PreparedHttp>;
  request(request: HttpPacket): Promise<HttpResponse>;
  setTimeout(fn: () => void, ms: number): unknown;
  clearTimeout(handle: unknown): void;
}

/** Validated definitive GRVT builder refusal, independent of JS class identity. */
export interface BuilderAuthorizationDetail {
  code: 'GRVT_BUILDER_UNAUTHORIZED';
  reason: 'unauthorized' | 'cap-too-low';
  requiredRaw: number;
  authorizedRaw?: number;
}
export function builderAuthorizationOf(value: unknown): BuilderAuthorizationDetail | undefined;

/** Closed warning causes emitted only from native refusal evidence. */
export type OrderRefusalCause = 'REDUCE_ONLY_NO_POSITION' | 'POST_ONLY_WOULD_TAKE';

/** Structured engine failure (`engine/src/error.rs`); `message` is the user-facing text. */
export interface VenueErrorDetail {
  message: string;
  kind?: 'rejected' | 'invalidInput' | 'insufficientBalance' | 'authInvalid' | 'authExpired' | 'authPermission'
    | 'rateLimited' | 'network' | 'timeout' | 'venueUnavailable' | 'unsupported' | 'internal';
  outcome?: 'notSent' | 'rejected' | 'unknown';
  /** Expected refusals: REDUCE_ONLY_NO_POSITION or POST_ONLY_WOULD_TAKE; absent without native proof. */
  causeCode?: string;
  historyDecode?: HistoryDecodeDetail;
  bingxWriteShape?: BingxWriteShapeDetail;
  amendTarget?: AmendTargetDetail;
  venueCode?: string;
  venueMessage?: string;
  retryAfterMs?: number;
  /** A stop or take-profit edit refused after its cancel: the old order was put back, or nothing protects the position. */
  protection?: 'restored' | 'unprotected';
  partial?: { orderIds: string[]; total?: number; failedIndex?: number };
  /** Complete logical outcomes of a validated multi-write plan, in dispatch order; `role` names a split placement's leg when the venue knows it. */
  elements?: ({ index: number; clientOrderId?: string; role?: 'entry' | 'takeProfit' | 'stopLoss' | 'other' } & (
    | { status: 'placed'; orderIds: string[] }
    | { status: 'applied'; effect: 'cancel' | 'amend' | 'tradingStop' | 'settings' | 'deferredChild' | 'positionTrigger'; targetOrderId?: string; positionKey?: string }
    | { status: 'notSent'; error?: VenueErrorDetail }
    | { status: 'unknown'; error: VenueErrorDetail }
  ))[];
  builderAuthorization?: BuilderAuthorizationDetail;
}

/** Validate and clone indexed write outcomes; malformed arrays return undefined. */
export function writePlanElementsOf(value: unknown): VenueErrorDetail['elements'];

/**
 * A host-wide observer (`onEvent`, the `onLog` fallback or a socket-failure log,
 * `onDeactivate`, `onStartupFailed`) threw. The batch still completed. Closed parts only:
 * never the error's message or a payload. `frame` is its first real stack frame reduced
 * to the function name and the location's origin and path, or `no frame`.
 */
export interface HostObserverDiagnostic {
  readonly code: 'host.observer_failed';
  readonly handler: 'onEvent' | 'onLog' | 'onDeactivate' | 'onStartupFailed';
  readonly eventCode: string | null;
  readonly errorName: string;
  readonly frame: string;
}

export interface EngineHandlers {
  /** Called once after a WASM trap makes this host terminal and releases its I/O. */
  onDead?(error: EngineDeadError): void;
  onDeactivate?(): void;
  /** Typed native evidence for one configured signer and private-read scope.
   * No transport/body inference, command ownership or implicit error reporting. */
  onAccountAuth?(result: AccountAuthResult): void;
  /** Startup cannot complete; the account should fail `start` with this. */
  onStartupFailed?(detail: VenueErrorDetail): void;
  /** One frame per flush; transfer it, don't copy it. */
  onFrame?(buffer: ArrayBuffer): void;
  /** Associated native command errors arrive as warning diagnostics. Known
   * successful partial/best-effort commands promote the first diagnostic once
   * after settlement; rejected commands report at the SDK promise boundary.
   * Late diagnostics remain warnings. Background logs keep their native level. */
  onLog?(level: 'info' | 'warning' | 'error', message: string): void;
  /** Native identities are delivered before the corresponding I/O. Late events
   * retain the same key after a deadline; consumers may merge receipt tuples.
   * Complete events are idempotent and may repeat for duplicate native done. */
  onCommandProgress?(event: CommandProgress): void;
  /** Structured events at or above the engine's `logLevel` option, plus semantic
   * history.incomplete markers and the ws.public_unavailable / ws.public_recovered
   * pair regardless of level; Info+ also reach `onLog` when this is absent. `order.size_rounded`
   * and `order.size_sent` only ever reach `onLog`: the answer carries their sizes. */
  onEvent?(event: EngineEvent): void;
  /** A socket opened, received its first frame, or closed; never per frame. */
  onSocketChange?(): void;
  /** The first host-wide observer failure, once per host. It is kept apart from the
   * observers that may be broken: report it without them, and never as a user-facing
   * error. Absent or throwing, it is an `onLog` warning; repeats reach only the console. */
  onHostDiagnostic?(diagnostic: HostObserverDiagnostic): void;
  /** One Rust algo reply, as the worker posts it: `error`, `warning`, `log`,
   * `chaser:complete`, `twap:stateUpdate`, `exec-log`, `exec-result`, or `store`
   * (`{ activeChasers, activeTWAPs }` rows). */
  onAlgoEmit?(op: string, data: unknown): void;
}

export interface AlgoStopAllResult {
  stoppedChasers: string[];
  stoppedTwaps: string[];
  settled: boolean;
  /** Symbols the algos attempted a placement on; their orders may not show yet. */
  placedSymbols?: string[];
}

export interface AccountAuthResult {
  readonly credential: 'primary' | 'secondary';
  readonly scope: 'account' | 'balance' | 'orders' | 'positions' | 'settings';
  readonly outcome: 'accepted' | 'rejected';
}

export interface OrderIdentityReceipt {
  readonly symbol: string;
  readonly kind: 'clientOrderId' | 'clientOrderIndex' | 'orderCode';
  /** Exact native identity; numeric indices and codes remain decimal strings. */
  readonly identity: string;
}

export interface CommandProgress {
  readonly receiptKey: string;
  readonly commandId: number;
  /** Immutable per-action delta. The host keeps no receipt ledger after settlement. */
  readonly receipts: readonly OrderIdentityReceipt[];
  readonly complete: boolean;
  readonly late: boolean;
}

export class EngineDeadError extends Error {
  constructor(cause: unknown, command?: CommandIdentity);
  readonly code: 'ENGINE_DEAD';
  readonly kind: 'internal';
  readonly command?: string;
  /** An interrupted write may already have been accepted; reconcile before retrying. */
  readonly outcome?: 'unknown';
  readonly clientOrderId?: string;
  readonly clientOrderIds?: string[];
  readonly receiptKey?: string;
  readonly commandId?: number;
  readonly orderIdentities?: readonly OrderIdentityReceipt[];
  readonly actualClientOrderIds?: readonly string[];
}

export interface CommandIdentity {
  op: string;
  /** Caller-supplied identifiers only; native-generated identifiers need separate receipts. */
  clientOrderId?: string;
  clientOrderIds?: string[];
  receiptKey?: string;
  commandId?: number;
  orderIdentities?: readonly OrderIdentityReceipt[];
}

/** A classified venue failure built from the engine's `detail`; `message` is unchanged venue text. */
export class ExchangeError extends Error {
  readonly command?: string;
  readonly code?: 'GRVT_BUILDER_UNAUTHORIZED';
  readonly reason?: BuilderAuthorizationDetail['reason'];
  readonly requiredRaw?: number;
  readonly authorizedRaw?: number;
  constructor(message: string, detail?: VenueErrorDetail);
  readonly kind?: NonNullable<VenueErrorDetail['kind']>;
  /** `unknown`: the write may have executed; `notSent`/`rejected`: it did not take effect. */
  readonly outcome?: NonNullable<VenueErrorDetail['outcome']>;
  readonly causeCode?: string;
  readonly historyDecode?: HistoryDecodeDetail;
  readonly bingxWriteShape?: BingxWriteShapeDetail;
  readonly amendTarget?: AmendTargetDetail;
  readonly venueCode?: string;
  readonly venueMessage?: string;
  readonly retryAfterMs?: number;
  readonly protection?: NonNullable<VenueErrorDetail['protection']>;
  readonly partialOrderIds?: string[];
  readonly partialOrderCount?: number;
  readonly totalOrderCount?: number;
  readonly failedOrderIndex?: number;
  readonly elements?: VenueErrorDetail['elements'];
  /** The `order.size_sent` rows of the command that failed; `safe-cex` validates and reads them (`sentSizesOf`). */
  readonly sentSizes?: readonly object[];
  readonly receiptKey?: string;
  readonly commandId?: number;
  readonly orderIdentities?: readonly OrderIdentityReceipt[];
  readonly actualClientOrderIds?: readonly string[];
}

export class CommandTimeoutError extends Error {
  constructor(timeoutMs: number, command?: CommandIdentity, evidence?: CommandTimeoutEvidence);
  readonly code: 'COMMAND_TIMEOUT';
  readonly timeoutMs: number;
  /** Present for timed commands (those with an `onStage` observer). */
  readonly timeoutEvidence?: CommandTimeoutEvidence;
  readonly command?: string;
  /** The write can still complete at the venue. Reconcile before retrying. */
  readonly outcome?: 'unknown';
  readonly clientOrderId?: string;
  readonly clientOrderIds?: string[];
  readonly receiptKey?: string;
  readonly commandId?: number;
  readonly orderIdentities?: readonly OrderIdentityReceipt[];
  readonly actualClientOrderIds?: readonly string[];
}

/** The host could not arm a deadline after handing the command to the engine.
 * This is a waiting failure, not an expired deadline or an engine trap. */
export class CommandDeadlineError extends Error {
  constructor(cause: unknown, command?: CommandIdentity);
  readonly code: 'COMMAND_DEADLINE_FAILED';
  readonly command?: string;
  readonly outcome?: 'unknown';
  readonly clientOrderId?: string;
  readonly clientOrderIds?: string[];
  readonly receiptKey?: string;
  readonly commandId?: number;
  readonly orderIdentities?: readonly OrderIdentityReceipt[];
  readonly actualClientOrderIds?: readonly string[];
}

/** A malformed result or unsupported action prevents confirming the command outcome. */
export class CommandProtocolError extends Error {
  constructor(cause: unknown, command?: CommandIdentity);
  readonly code: 'ENGINE_PROTOCOL_ERROR';
  readonly command?: string;
  readonly outcome?: 'unknown';
  readonly clientOrderId?: string;
  readonly clientOrderIds?: string[];
  readonly receiptKey?: string;
  readonly commandId?: number;
  readonly orderIdentities?: readonly OrderIdentityReceipt[];
  readonly actualClientOrderIds?: readonly string[];
}

export class EngineDisposedError extends Error {
  constructor(command?: CommandIdentity, interrupted?: boolean);
  readonly code: 'ENGINE_DISPOSED';
  readonly command?: string;
  readonly outcome?: 'unknown';
  readonly clientOrderId?: string;
  readonly clientOrderIds?: string[];
  readonly receiptKey?: string;
  readonly commandId?: number;
  readonly orderIdentities?: readonly OrderIdentityReceipt[];
  readonly actualClientOrderIds?: readonly string[];
}

export type SignAlgorithm = 'hmacSha256' | 'hmacSha512' | 'sha256SecretSuffix' | 'ed25519' | 'es256' | 'secp256k1Digest' | 'starkDigest' | 'schnorrDigest' | 'zkLinkContract';
export type SignPart = { kind: 'bytes'; bytes: number[] } | { kind: 'credential'; key: string }
  | { kind: 'result'; index: number; encoding: 'raw' | 'hex' | 'base64' | 'base64Hex' | 'evmHex' };
export interface SigningIdentity {
  credential: string; signing: string; passphrase?: string;
  /** Trusted caller-assigned identity/nonce scope; never a key hash or slot name. */
  stableId?: string;
  /** Additional provider-owned signing refs; never an identity or nonce scope. */
  extra?: { zklinkSeed?: string; l1Wallet?: string; kucoinBroker?: string };
}
export interface SigningIdentities { primary?: SigningIdentity; secondary?: SigningIdentity }
export interface LocalIdentityMetadata {
  stableId?: string;
  secretEncoding?: 'utf8' | 'base64' | 'hex' | 'pem' | 'base64Text' | 'base58';
  trimCredential?: boolean;
  /** Trim the signing-key text once at trusted setup. The SDK sets it only from
   * the family's declared policy; caller metadata cannot. */
  trimSigning?: boolean;
}
/** Trusted local setup metadata; credential strings arrive on the setup channel. */
export interface LocalSignerMetadata { primary?: LocalIdentityMetadata; secondary?: LocalIdentityMetadata }
/** Canonical facts in protocol UTC milliseconds; neither field is fabricated. */
export interface SignReceipt { stampMs?: number; expiryMs?: number; nonce?: string }
export interface SignResult {
  values: number[][];
  receipt: SignReceipt;
  /** Bounded same-attempt callback metadata; trusted native HTTP policy owns precedence. */
  headers?: [string, string][];
}

export interface HostedSigningClock { stampMs: number; revision: string }
export type HostedSigningInput = { kind: 'credential' }
  | { kind: 'http'; payload: string; stampMs: number; revision: string }
  | { kind: 'wsAuth'; toSign: string; outputFormat: 'hex' | 'base64' | 'hex-base64' | 'bitunix-double-sha256' | 'coinbase-jws' | 'backpack-ed25519' | 'orderly-ed25519' | 'kucoin-batch' | 'apexomni-batch' | 'kraken-sha512' | 'kraken-challenge' };
export interface HostedJoinProofOutput { readonly id: string; readonly joinProof: { readonly version: 1; readonly signature: string } }
export interface HostedSigningOutput { credential?: string; signature?: string; headers?: [string, string][] }
export interface SignRequest {
  receipt: SignReceipt;
  operations: ({ kind: 'sign'; algorithm: SignAlgorithm; key: string; payload: SignPart[] } | { kind: 'present'; key: string } | { kind: 'sha256'; payload: SignPart[] }
    | { kind: 'publicAddress'; key: string } | { kind: 'publicKey'; algorithm: SignAlgorithm; key: string })[];
  context: { venue: string; method: string; host: string; path: string };
}
export type SigningScope = 'account' | 'balance' | 'orders' | 'positions' | 'settings';
export type SigningRole = { readonly kind: 'read'; readonly scope: SigningScope | null }
  | { readonly kind: 'primaryRead'; readonly reason: 'clientOrderLookup' | 'postUnknownOrderRead'
    | 'degradedRead' | 'catalog' | 'history' | 'keyPermissions'; readonly scope: SigningScope | null }
  | { readonly kind: 'mutation' | 'sessionAuth' };
/** Immutable engine ownership captured at Action::Sign delivery. */
export interface SignMeta {
  readonly task: number;
  readonly owner: Readonly<{ kind: 'managed'; request: number; generation: number }
    | { kind: 'session'; generation: number }>;
  readonly deadlineMs: number;
  readonly slot: 'primary' | 'secondary';
  readonly role: SigningRole;
}
/** Owns secrets. Atomic results are exact raw operation bytes; errors are never logged. */
export type Signer = (request: SignRequest, context: { signal: AbortSignal; meta?: SignMeta }) => Promise<SignResult> | SignResult;

export interface EngineHostOptions {
  /** Drain a newly observed protocol clock correction at a host entry, outside
   * physical HTTP handoffs. Must only sample/drain data, never call the engine.
   * A refused correction stays pending in the host until a later successful entry. */
  protocolTime?: () => { now: number; utc: number } | undefined;
  /** Transfer raw engine allocation ownership after successful construction.
   * Defaults false; borrowed callers dispose the host, then free their engine.
   * Trap cleanup is best effort. */
  ownsEngine?: boolean;
  /** Overrides local signing before startup. Context is advisory, not an allowlist. */
  signer?: Signer;
  /** What `signer` can sign. Undeclared is unknown, so multi-release commands
   * that check capability before their first release refuse as notSent. */
  signerAlgorithms?: readonly SignAlgorithm[];
  /** Synchronous identity/ID and retry-jitter bytes, also used for host receipt IDs.
   * Defaults to Web Crypto. A seed here never replaces signing entropy. */
  entropy?: EntropyProvider;
  /** Independent signing nonces/salts. Defaults to the engine's cryptographic source.
   * Deterministic signing requires this explicit override, intended for fixtures. */
  signingEntropy?: EntropyProvider;
  /** Whole-command waiting deadline, including pagination; default 120000 ms.
   * A placement of more than 32 orders waits longer (`commandWaitMs`).
   * Positive safe integer <= 2147483647. Long history queries may need a larger value.
   * Expiry does not cancel venue work or retry it. */
  commandTimeoutMs?: number;
}

/** Return exactly length bytes; the host copies the returned storage.
 * Throwing or returning another type/length fails the draw. */
export type EntropyProvider = (length: number) => Uint8Array;

export interface CommandOptions {
  /** Synchronously return undefined or throw if the captured owner retired.
   * Checked at command-owned managed HTTP continuations/handoffs until native terminal, even after caller timeout.
   * Requires native httpCommandOwner metadata. */
  assertCurrent?(): void;
  /** Synchronously return undefined, or throw to keep a request of this command from being sent; the
   * command then fails NotSent with that error's message and kind. Asked before each request until the
   * command's first write has gone out, and never of an answer: a command that has begun must finish.
   * Requires native httpCommandOwner metadata. */
  beforeSend?(): void;
  /** Override the host deadline for this call only; same bounds as commandTimeoutMs.
   * The effective wait also enters the engine as receipt metadata; never the venue. */
  timeoutMs?: number;
  /** Command-bound events while this request remains pending, including synchronous
   * dispatch. Internal fields.command is unchanged; routing hosts translate it.
   * Installed before dispatch and released on settlement, timeout or disposal.
   * Observer failures cannot replace the native result. */
  onEvent?(event: EngineEvent): void;
  /** Stamps this write's engine stages: `signed` only for a provider signer, and
   * `sent`/`response` for requests this command started. Observer failures are ignored. */
  onStage?(stage: 'accepted' | 'signed' | 'sent' | 'response' | 'reply'): void;
}

export interface EngineEvent {
  level: 'debug' | 'info' | 'warn' | 'error';
  /** Stable dotted identifier such as `ws.reconnect`; match on this, not the message. */
  code: string;
  message: string;
  /** Redacted values arrive as `"[redacted]"`; non-finite numbers as `null`. */
  fields: Record<string, string | number | boolean | null>;
}

/** One socket channel's state since host construction; times are `Date.now()`. */
/** Per carried channel; a multiplexed physical socket contributes to both channels. */
export interface EngineSocketStats {
  /** Sockets currently open. */
  open: number;
  /** Open sockets that have received a frame since opening. */
  initialized: number;
  /** Newest frame on any socket of this channel; 0 before the first. */
  lastReceived: number;
  lastCloseCode?: number;
  lastCloseAt: number;
  /** Monotonic close count. */
  closes: number;
  /** Closes since a socket last received a frame. */
  closeStreak: number;
}

export type EngineSocketChannel = 'public' | 'business' | 'private';

/** Counters since engine construction. */
export interface EngineHealth {
  wsOpened: number;
  wsClosed: number;
  reconnects: number;
  authFailures: number;
  httpFailures: number;
  rateLimited: number;
  snapshotsDiscarded: number;
  rowsSkipped: number;
  /** Engine clock of the newest private-socket frame; null before the first. */
  lastPrivateMessage: number | null;
  /** Engine clock when the last read that proved the positions was asked for; null while none has. */
  positionsRequestedAt?: number | null;
}

/** Optional SDK helpers declared by the venue before asynchronous engine startup. */
export interface EngineHelperCapabilities {
  resolveLeverageContext?: boolean;
  fetchAlgoOrders?: boolean;
  tickerInterest?: boolean;
}

/** The subset of the wasm-bindgen engine the host drives. */
export interface EngineBridgeConstruction {
  spot: boolean;
  demo: boolean;
  primaryCredentialsOnly: boolean;
  payloadSigning: boolean;
  apiKeyIndexRequired: boolean;
  isolatedBookSubscriptions: boolean;
  dispatchSigning:boolean;
  /** `key` is a public address the engine reads, kept under dispatch signing; absent is false. */
  publicKey?: boolean;
  /** Declared read-key policy; absent installs the read key as before. */
  readCredentials?: 'validateOnly' | 'publicRead';
  helpers?: EngineHelperCapabilities;
}

export interface EngineConstruction {
  bridge?: EngineBridgeConstruction;
  canSign?: boolean;
  publicDataOnly?: boolean;
  asterdexApiVersion?: 'v1' | 'v3';
}

export interface WasmEngineLike {
  /** Sticky native fatal state; absent only on older or test engines. */
  failed?(): boolean;
  /** Optional native allocation cleanup; managed EngineHosts opt into ownership. */
  free?(): void;
  /** Configure before startup; optional only for older/fake engines without injection. */
  setEntropy?(source: EntropyProvider): void;
  setSigningEntropy?(source: EntropyProvider): void;
  /** Resolved account choices, without credentials. Older hosts may omit it. */
  construction?(): string;
  accountId?(): string | undefined;
  /** JSON-encoded {@link EngineHealth}. */
  health?(): string;
  /** JSON of the venue's capability record. */
  capabilities(): string;
  syncHostTime?(now: number, utc: number): boolean;
  backgroundReadAdmission?(token: number, expiresAt: number, now: number): string;
  start(now: number): string;
  command(json: string, now: number): string;
  /** `algos` builds: `now` is the engine clock, `wall` epoch ms. */
  algoStart?(accountName: string, now: number, wall: number): void;
  algoStartOwned?(accountName: string, twapOwnerJson: string, now: number, wall: number): void;
  algoStartUnowned?(accountName: string, now: number, wall: number): void;
  algoOp?(op: string, dataJson: string, now: number, wall: number): string;
  algoAdvance?(now: number, wall: number): string;
  algoDeadline?(): number | undefined;
  algoEmits?(): string;
  algoDispose?(now: number, wall: number, reason?: string): string;
  algoStopAll?(now: number, wall: number, reason?: string): string;
  algoRunning?(): boolean;
  /** `algos` builds: enforced risk on this account (TEAL-836). JSON of {@link EnforcedRiskOpeningRequest} → {@link EnforcedRiskOpeningAnswer}. */
  enforcedRiskOpening?(requestJson: string): string;
  /**
   * `algos` builds: JSON of {@link EnforcedRiskAutoStopRequest} → {@link EnforcedRiskAutoStopAnswer}. Auto SL's memory
   * is the module's, shared by every engine as the web keeps it per page.
   */
  enforcedRiskAutoStop?(requestJson: string): string;
  /** A `frameFed` engine's ingest of one data-source frame; returns actions JSON. */
  applyFrame?(frame: Uint8Array, snapshot: boolean, now: number): string;
  /** A `frameFed` engine's data-source clock minus the host's, in ms. */
  setSourceClockOffset?(offsetMs: number | undefined): void;
  /** Only builds of a venue that streams tickers by interest have it. */
  tickerStale?(symbol: string, now: number): boolean;
  /** Symbols a `frameFed` engine still holds for an uncertain write, comma-joined; absent on older builds. */
  heldOrders?(): string | undefined;
  /** Symbols the engine replacing this one must hold, comma-joined; absent on older builds. */
  unansweredOrders?(): string | undefined;
  /** Symbols with an unconfirmed order, each after its side mark; absent on older builds. */
  unconfirmedOrders?(): string | undefined;
  /** Stops on one of those symbols that are none of its unanswered orders, comma-joined; absent on older builds. */
  stopsApart?(symbol: string): string;
  /** Hold one symbol; the times are on the host clock. An older build ignores `apart`. */
  holdOrders?(symbol: string, landsBy: number, endsAt: number, now: number, apart?: string): string;
  /** Venue state kept across an engine restart for one account scope. */
  exportRestartState?(scope: string): Uint8Array | undefined;
  /** Restore an earlier engine's export for the same scope: 0 applied, a negated refusal applies nothing. */
  restoreRestartState?(scope: string, record: Uint8Array): number;
  /** How many restart links the engine holds now. */
  restartLinkCount?(): number | undefined;
  /** Brackets dropped for room without being known closed; absent on a build that cannot share its record. */
  restartLinksDropped?(): number | undefined;
  /** `[step, minimum, contracts]` for each slice now, in order units; absent on older builds. */
  sliceMinimum?(symbol: string, marketOrder: boolean, reduceOnly: boolean, slices: number): Float64Array | undefined;
  takeFrame(now: number, marketOnly: boolean): Uint8Array | undefined;
  snapshotFrame(now: number): Uint8Array;
  /** Full private sections and unflushed catalog; absence is unsupported. */
  accountSnapshotFrame?(now: number): Uint8Array;
  wsOpen(socket: number, now: number): string;
  wsMessage(socket: number, text: string, now: number): string | undefined;
  /** Optional fast entry: undefined means no actions; legacy engines remain supported. */
  wsMessageActions?(socket: number, text: string, now: number): string | undefined;
  /** Optional UTF-8 entry; invalid bytes are ignored without changing engine state. */
  wsMessageBytes?(socket: number, bytes: Uint8Array, now: number): string | undefined;
  wsBinary?(socket: number, data: Uint8Array, now: number): string;
  wsClose(socket: number, code: number, now: number): string;
  wsRouteExhausted(socket: number, now: number): string;
  httpStart(request: number, status: number, headers: string, now: number): string;
  httpChunk(request: number, data: Uint8Array, now: number): string;
  httpEnd(request: number, now: number): string;
  httpFailed(request: number, error: string, now: number): string;
  /** Our proxy refused the login before forwarding; older engines settle it as `httpFailed`. */
  httpProxyRefused?(request: number, error: string, now: number): string;
  /** Explicit read-route retry; older engines have no terminal route holds. */
  reconnectRoutes?(now: number): string;
  signingPending?(attempt: number): boolean;
  /** Trusted pre-start negotiation; absent on builds without address-nonce. */
  setAddressSetupSupport?(protocol: 'publicAddressOwned'): void;
  initializeAddressSetup?(now: number, reinitialize: boolean): string;
  addressSetupReady?(): boolean;
  hostedWalletSigning?(toSign: string, outputFormat: string, now: number): string;
  addressSetupRetired?(token: string, now: number): string;
  /** Optional engine ownership export; invalid or absent data retains the legacy context. */
  signMeta?(attempt: number): string | undefined;
  httpReadClass?(request: number): 0 | 1 | 2 | 3;
  httpCommandOwner?(request: number): number | undefined;
  httpPreparationPending?(preparation: string): boolean;
  httpPrepared?(preparation: string, resource: string, expiresAt: number | undefined, now: number): string;
  httpPreparationFailed?(preparation: string, code: 'unsupported' | 'timedOut' | 'infoAdmissionTimedOut' | 'stale' | 'invalid' | 'network', now: number, detail?: string): string;
  /** Scalar status only: never drain work before the synchronous handoff. */
  httpClaim?(permit: string, now: number): string;
  httpGroupPending?(permit: string): boolean;
  httpClaimGroup?(permit: string, now: number, bounds: Float64Array): 0 | 1 | 2;
  /** Headers are name:value lines, with no added whitespace. */
  requiresExternalSigner?(): boolean;
  useExternalSigner?(algorithmsJson?: string): void;
  hostedSigningClock?(now: number): string;
  coinbaseSigningMetadata?(): string;
  prepareJoinProof?(requestJson: string, now: number): string;
  prepareHostedSigning?(inputJson: string, now: number): string;
  localHostedSigning?(id: number, now: number): string;
  finishHostedSigning?(id: number, resultJson: string, now: number): string;
  cancelHostedSigning?(id: number): void;
  signed?(attempt: number, resultJson: string, now: number): string;
  signFailed?(attempt: number, code: 'refused' | 'timedOut' | 'invalidResult' | 'unavailable', now: number): string;
  prepareDispatch?(now: number): string;
  timer(timer: number, now: number): string;
}

/** Why an engine refused a restart record. */
export type RestartRefusal = 'account' | 'version' | 'malformed' | 'tooLarge' | 'lostEvidence';

export class EngineHost {
  readonly dead: boolean;
  readonly deadError?: EngineDeadError;
  /** The venue's capability record, read once from the engine. */
  capabilities(): EngineCapabilities;
  constructor(engine: WasmEngineLike, transport: Transport, handlers?: EngineHandlers, options?: EngineHostOptions);
  start(): void;
  /** Bind address-bound slots through the injected signer before `start`; resolves
   * once every setup task has settled (bound or refused). A no-op without a signer. */
  prepareAddressSetup(): Promise<void>;
  /** Sign compatibility bytes without startup, transport actions or account mutation. */
  coinbaseSigningMetadata(): { keyName: string; algorithm: 'es256' | 'edDsa' };
  hostedSigningClock(): HostedSigningClock;
  hostedJoinProof(requestJson: string): Promise<HostedJoinProofOutput>;
  hostedSigning(input: HostedSigningInput): Promise<HostedSigningOutput>;
  /** Device answer for a keyless server's wallet ws-auth request, signed by the
   * local provider; refuses an injected signer. Returns the venue's encoded result. */
  hostedWalletSigning(input: { toSign: string; outputFormat: 'txflow-agent' | 'txflow-address' | 'asterdex-address' | 'asterdex-hmac' | 'asterdex-wallet' | 'grvt-order' | 'grvt-address' | 'derive-address' | 'derive-login' | 'derive-order' | 'hyperliquid-l1' | 'hyperliquid-address' | 'lighter-tx' | 'paradex-stark' | 'paradex-public' }): string;
  /** Resolves with the command's result for commands that report one. */
  command(command: { op: string; [field: string]: unknown }, options?: CommandOptions): Promise<unknown>;
  /** With `marketOnly`, only books, candles and fills. */
  flush(marketOnly?: boolean): void;
  /** Apply one data-source frame to a `frameFed` engine; a snapshot resets its account state first. */
  applyFrame(frame: ArrayBuffer | Uint8Array, snapshot: boolean): void;
  /** A `frameFed` engine's data-source clock minus this host's, in ms. */
  syncHostTime(utc: number, observedNow?: number): void;
  setSourceClockOffset(offsetMs: number | undefined): void;
  /** Whether the stored price of `symbol` may be old because nothing streams it. */
  tickerStale(symbol: string): boolean;
  /** Symbols a `frameFed` engine still holds for an uncertain write, comma-joined (`''`: the account); undefined when none. */
  heldOrders(): string | undefined;
  /** Symbols the engine replacing a `frameFed` one must hold: orders in flight or without an answer (`''`: the account). */
  unansweredOrders(): string | undefined;
  /** Which coins have an order that is not confirmed, in flight included, or that this engine cannot tell. */
  unconfirmedOrders(): UnconfirmedOrders;
  /** Whether a group of requests is being handed off: until that returns, most calls throw. */
  readonly handingOffHttp: boolean;
  /** Hold one of those symbols until the data source sends orders read after its order can no longer
   * land (`landsInMs`), or until `endsInMs`; false on an older build. Only the stops in `apart` may
   * move meanwhile. */
  holdOrders(symbol: string, landsInMs: number, endsInMs: number, apart?: string[]): boolean;
  /** The stops on one of those symbols that are none of its unanswered orders; empty when it cannot tell. */
  stopsApart(symbol: string): string[];
  /** Venue state to keep for `scope` (the account) across an engine restart. */
  exportRestartState(scope: string): Uint8Array | undefined;
  /** Restore an earlier engine's export for the same scope; false applies nothing. */
  restoreRestartState(scope: string, record: ArrayBuffer | Uint8Array): boolean;
  /** Diagnostics: links held now, open brackets dropped for room, and why the last record given was refused. */
  restartLinks(): { held: number; droppedOpen?: number; refusal?: RestartRefusal } | undefined;
  /** The step and smallest order the venue takes now, as a TWAP start is gated on them, and
   * whether they count contracts (`Market.contractSize` coin each) rather than coin. */
  sliceMinimum(
    symbol: string,
    order?: { market?: boolean; reduceOnly?: boolean; slices?: number },
  ): { step: number; minimum: number; contracts: boolean } | undefined;
  snapshot(): ArrayBuffer;
  accountSnapshot(): ArrayBuffer;
  socketHealth(): Record<EngineSocketChannel, EngineSocketStats>;
  /** Abnormally close open sockets of `channel` (all when omitted). Recovery
   * bounds retain pre-pause physical receipts until stale, preserving
   * fresh/uninitialized siblings; returns how many sockets were closed. */
  reconnectRouteReads(): void;
  reconnectSockets(channel?: EngineSocketChannel, recovery?: { staleBefore: number; suspendedBefore?: number }): number;
  /** Sockets waiting out plain backoff redial now; a venue-imposed floor still binds. */
  redialWaitingSockets(): void;
  /** Undefined for an engine without `health()`. */
  health(): EngineHealth | undefined;
  /** Start this account's Rust algos on an `algos` engine build; the host then
   * keeps their timer armed and delivers replies to `onAlgoEmit`.
   * Execution under a false/throwing owner check retires the host before further work. */
  algoStart(accountName: string, twapOwner?: Readonly<{ ownerId: string; generation: number }> | null, isOwnerCurrent?: () => boolean): void;
  /** Started, undisposed and still owned. Observation alone never fails or frees the host. */
  readonly algosRunning: boolean;
  /** Execution admission: a retired/throwing owner fails the host before any algo work. */
  checkAlgosForExecution(): boolean;
  /** One algo op (`chaser:start`, `twap:stop`, `exec`, ...); throws if refused. */
  algoOp(op: string, data: unknown): void;
  /** Stop every algo (chases once their cancels settle, bounded); resolves when
   * they are gone. Retired-owner cleanup is a no-op; dispose still releases the host. */
  algoDispose(reason?: string): Promise<void>;
  /** A nuke's first step: stop every TWAP and chase, the algos staying up.
   * Resolves once chase cancels settle (bounded by the engine at 10 s);
   * `settled` is false when they did not or the algos ended first. */
  algoStopAll(reason?: string): Promise<AlgoStopAllResult>;
  dispose(): void;
}

export function nativeTransport(): Transport;

/** Ordered text and gzip/deflate binary WebSocket message decoding. */
export function socketMessages(onMessage: (text: string) => void, onError: (error: unknown) => void): (data: string | Blob | ArrayBuffer | ArrayBufferView) => void;

/** Preserve binary application frames when explicitly requested by the venue. */
export function socketMessages(onMessage: (data: string | Uint8Array) => void, onError: (error: unknown) => void, binary: boolean | undefined): (data: string | Blob | ArrayBuffer | ArrayBufferView) => void;

/**
 * Enforced risk on the engine's own account (TEAL-836): `safe_cex_enforced_risk::host::account`.
 * The policy reads the account through the algos' port; the host passes only its synced
 * `trade.*` settings values. Nested decision and budget shapes are script-api-core's
 * `EnforcedRiskOutcome`/`EnforcedRiskCandidate`; a non-finite number arrives as `null`.
 */
export type EnforcedRiskPolicyRecord = {
  /** `trade.enforcedRiskMode`. */
  mode?: unknown;
  /** `trade.enforcedRiskPlannedStops`. */
  plannedStops?: Record<string, Record<string, { long?: number; short?: number }>>;
  /** `trade.enforcedRiskAutoStopFrozen`. */
  frozen?: unknown;
  /** `trade.enforcedRiskAutoStopExcluded`. */
  excluded?: unknown;
  /** `trade.enforcedRiskAutoStopOwned`. */
  owned?: unknown;
};
export type EnforcedRiskLegWire = { price: number; nativeSize: number; marketFilled: boolean; trigger?: number };
/** script-api-core's `EnforcedRiskWorkingEntry`, which is assignable to it. */
export type EnforcedRiskWorkingEntryWire = EnforcedRiskLegWire & {
  side: 'buy' | 'sell';
  id?: string;
  stop?: number | null;
  knownStops?: readonly number[];
  bracketUnread?: boolean;
  closeOnly?: boolean;
  filled?: boolean;
  worstFill?: { price: number; marketFilled: boolean };
  latestRest?: number;
  alternateTerms?: boolean;
};
export type EnforcedRiskCandidateWire = {
  side: 'buy' | 'sell';
  legs: EnforcedRiskLegWire[];
  reduceOnly?: boolean;
  closesPosition?: boolean;
  attachedStop?: number;
};
/** A translatable message: `key` is the `trade.json` key, `text` its English default. */
export type EnforcedRiskRuntimeMessage = { key: string; params: Record<string, unknown>; text: string };
export type EnforcedRiskOutcomeWire =
  | { send: true; nativeSize: number; capped: boolean; decision: Record<string, unknown>; sends: Record<string, unknown>[] }
  | { send: false; decision: Record<string, unknown>; message: string; messageInfo?: Record<string, unknown> };
export type EnforcedRiskAutoStopReason = 'notEnforced' | 'flat' | 'unknown' | 'pastMaxLoss' | 'noFit' | 'liquidation' | 'stopLimit';
/** script-api-core's `EnforcedRiskReservations`: the host's ledger for the account. */
export type EnforcedRiskReservationsWire = { sends: unknown[]; journals: unknown[] };
/** A stop row's terms while an amend of it is unsettled (`resolveUncertainStops`), keyed by the row's id. */
export type EnforcedRiskStopTermsWire = {
  id: string;
  symbol: string;
  price: number;
  nativeSize: number;
  whole: boolean;
};
/**
 * The web gate's `planOpening` decision on the store book, for an order that is not an algo: it prices the side's
 * planned stop and the order's own stop, which an algo never carries. The caller keeps what only it runs: the
 * unconfirmed-stop latch, algo admission (an algo's plan and `algoRefused`), the wait for unread data, the wording of
 * a trader's stop on the wrong side, the market-minimum refusal of a sized-down send, and the preview's Full-stop check.
 * A send and a preview are decided alike: Auto SL's stops count where they go once the order is sent (TEAL-1049), so
 * the host must move them, and retry a move that fails.
 */
export type EnforcedRiskOpeningRequest = {
  account: string;
  symbol: string;
  policy: EnforcedRiskPolicyRecord;
  candidate: EnforcedRiskCandidateWire;
  gateMode: 'cap' | 'refuse';
  /** An order that only opens (a program's): no part of it is credited as closing. */
  opening?: boolean;
  /** Epoch ms. */
  now: number;
  /** Opening size neither the store nor the ledger shows: running chases and unsent TWAP slices. */
  extraEntries?: EnforcedRiskWorkingEntryWire[];
  /** The host's farthest-bracket record for this symbol (`readFarthestBrackets`), as it holds it: absent is unknown. */
  farthestBrackets?: { long?: number; short?: number };
  /** Stops with an unsettled amend, matched to a row by id and symbol. */
  stopTerms?: EnforcedRiskStopTermsWire[];
  /**
   * The ledger after `withAdoptedSendRows`; the answer carries it back with the resting orders reserved. A web host
   * must pass it: without it the host's own sends in flight are not reserved.
   */
  reservations?: EnforcedRiskReservationsWire;
  /**
   * The host's in-progress order rows as `mergeOrdersWithInProgress` keeps them (its `creating` and `rest`, after its
   * replacement and in-place checks): safe-cex `Order`s. The export merges them as the web's open-order list does.
   */
  inProgressOrders?: unknown[];
  /** As the Auto SL request's. */
  ownershipReader?: EnforcedRiskOwnershipReader;
  /** As the Auto SL request's. */
  ownerLifetime?: number;
};
export type EnforcedRiskOpeningAnswer =
  | { kind: 'noMarket' }
  | {
    kind: 'refuse';
    /** The last two: a resting entry's attached stop would have to move and cannot (TEAL-1004). */
    reason: EnforcedRiskAutoStopReason | 'attachedStop' | 'attachedStopUnread';
    message: EnforcedRiskRuntimeMessage;
    /** Present when the request carried a ledger: keep it. */
    reservations?: EnforcedRiskReservationsWire;
  }
  | {
    kind: 'decision';
    outcome: EnforcedRiskOutcomeWire;
    worded: EnforcedRiskRuntimeMessage | null;
    /** The admitted candidate: Auto SL's legs and attached stop as sent. */
    candidate: EnforcedRiskCandidateWire;
    autoStop: {
      price: number; clampedByLiquidation: boolean; clampedByVenueBand?: boolean;
      legs: EnforcedRiskLegWire[]; requestedSize: number; sentSize: number; minStopDistancePct?: number;
    } | null;
    autoSized: boolean;
    reservations?: EnforcedRiskReservationsWire;
  };
export type EnforcedRiskAutoStopRequest = {
  account: string;
  symbol: string;
  side: 'long' | 'short';
  policy: EnforcedRiskPolicyRecord;
  /** Epoch ms. */
  now: number;
  /** As the opening request's: the side is priced with them. */
  extraEntries?: EnforcedRiskWorkingEntryWire[];
  farthestBrackets?: { long?: number; short?: number };
  stopTerms?: EnforcedRiskStopTermsWire[];
  /** Read only. */
  reservations?: EnforcedRiskReservationsWire;
  inProgressOrders?: unknown[];
  /** The page's ownership reader as the host runs it; absent, it has never read. */
  ownershipReader?: EnforcedRiskOwnershipReader;
  /**
   * The signed-in owner's lifetime (the web's `getAccountOwnerLifetime()`), which moves at every sign-in and sign-out,
   * even back to the same user: a change forgets Auto SL's memory, as the web's does. Pass it on every call.
   */
  ownerLifetime?: number;
  /**
   * As in the CLI maintainer's `view` (`engine.d.mts`): when the last complete positions list was asked for, how many
   * complete lists came with no such date, and whether the private connection is up. The wasm store carries none of
   * them. Left out, only a position seen to leave the list ends its trade's frozen max loss.
   */
  positionsRequestedAt?: number;
  positionsUndated?: number;
  privateLive?: boolean;
};
/**
 * The page's one reader of the server's `trade.enforcedRiskAutoStopOwned` (the web's `readServerRecord`), which the
 * host runs and passes to every engine alike: when its latest successful read began, when it last tried (epoch ms,
 * absent when never), whether a read is out, and every successful read's record merged (absent while none is stored).
 * Reset it when `ownerLifetime` changes. `policy.owned` stays the settings' record; the engine merges the read over
 * it.
 */
export type EnforcedRiskOwnershipReader = {
  foldedStartedAt?: number;
  attemptAt?: number;
  inFlight?: boolean;
  record?: unknown;
};
export type EnforcedRiskAutoStopResult =
  | { kind: 'price'; price: number; clampedByLiquidation: boolean; clampedByVenueBand?: boolean }
  | { kind: 'none'; reason: EnforcedRiskAutoStopReason; blockedBy?: { kind: 'market' | 'entry'; price: number }; minStopDistancePct?: number }
  | { kind: 'refused'; price: number; reason: string; minStopDistancePct?: number };
export type EnforcedRiskAutoStopAnswer =
  | { kind: 'noMarket' }
  /** Not enforced, not Auto SL's side, not judged yet (`pending`), or its balance is unread. */
  | { kind: 'notPlanned' }
  | {
    kind: 'plan';
    result: EnforcedRiskAutoStopResult;
    /** Whether the side holds a position; null while the list cannot say. */
    open: boolean | null;
    /** The list shows a position there, though an out-of-date one leaves `open` null. */
    shown: boolean;
    /** Place, tighten or grow a stop at `result`, never loosen one. */
    loosensNone: boolean;
    wholeStopId: string | null;
    /** The frozen max loss record after this plan, for `trade.enforcedRiskAutoStopFrozen`. */
    frozen: unknown;
    /**
     * The ownership record after this plan, for `trade.enforcedRiskAutoStopOwned`: merge it into the stored record
     * before the next plan. The engine keeps the rest of Auto SL's memory between calls itself.
     */
    owned: unknown;
    /**
     * Start the page reader's read now: `attemptAt` is this request's `now` and it is in flight. A success raises
     * `foldedStartedAt` to that `now` and merges its record; a failure only ends the flight. The maintainer around the
     * plan (the web's flat marker after a flat plan, its wait for a fresh order list, the writes) stays the host's.
     */
    ownershipReadDue: boolean;
  };
