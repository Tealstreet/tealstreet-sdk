import type {
  AmendTargetDetail,
  BingxWriteShapeDetail,
  BuilderAuthorizationDetail,
  CommandTimeoutEvidence,
  HistoryDecodeDetail,
  OrderIdentityReceipt,
  OrderRefusalCause,
  VenueErrorDetail,
} from '@tealstreet/safe-cex-wasm/host';
import type { ErrorCategory } from './health/errorPatterns';
import type { SentSize } from './sentSizes';

import {
  amendTargetOf,
  bingxWriteShapeFromError,
  builderAuthorizationOf,
  commandTimeoutEvidenceFromError,
  commandTimeoutEvidenceOf,
  historyDecodeOf,
  writeCommandOf,
  writePlanElementsOf,
} from '@tealstreet/safe-cex-wasm/host';
import { sentSizesOfError } from './sentSizes';

// Engine reply commands that only read. A read's failure, a 120 s timeout included, names
// which one through `readCommand` / `error_read_command` (TEALSTREET-NEXT-F3T); `command`
// stays write-only. Closed like the write set: arbitrary text never becomes a tag.
const READ_COMMANDS: ReadonlySet<string> = new Set([
  'fetchAccount', 'fetchAccountGreeks', 'fetchAccountTier', 'fetchBalanceInfo', 'fetchCandles',
  'fetchClosedPnl', 'fetchClosedPositions', 'fetchFills', 'fetchIncome', 'fetchLeverage', 'fetchMarkets',
  'fetchMaxLeverage', 'fetchOptionChain', 'fetchOptionChains', 'fetchOrderBook', 'fetchOrderHistory',
  'fetchOrders', 'fetchPublicTrades', 'fetchStpMode', 'filledPartsDue', 'findOrderByClientOrderId', 'readPositions',
  'readTicker', 'refreshMarkets', 'refreshOrders', 'refreshSettings', 'registerCancelChecks',
]);
const readCommandOf = (value: unknown): string | undefined =>
  typeof value === 'string' && READ_COMMANDS.has(value) ? value : undefined;

// Frozen errors must retain their identity and command outcome. Weak membership
// carries only reporting state and cannot keep completed operations alive.
const reportedErrors = new WeakSet<object>();

export const markErrorReported = (value: unknown): void => {
  if (value === null || typeof value !== 'object') return;
  reportedErrors.add(value);
  try {
    Object.defineProperty(value, 'errorReported', {
      value: true,
      configurable: true,
      writable: true,
      enumerable: true,
    });
  } catch {
    /* Frozen/native errors retain reporting state through the WeakSet. */
  }
};

export const isErrorReported = (value: unknown): boolean => {
  if (value === null || typeof value !== 'object') return false;
  if (reportedErrors.has(value)) return true;
  try {
    return (value as { errorReported?: unknown }).errorReported === true;
  } catch {
    return false;
  }
};

export type CommandOutcome = 'notSent' | 'rejected' | 'unknown';
export type ExchangeErrorKind =
  | 'rejected'
  | 'invalidInput'
  | 'insufficientBalance'
  | 'authInvalid'
  | 'authExpired'
  | 'authPermission'
  | 'rateLimited'
  | 'network'
  | 'timeout'
  | 'venueUnavailable'
  | 'unsupported'
  | 'internal';
const OUTCOMES: readonly string[] = ['notSent', 'rejected', 'unknown'];
const KINDS: readonly string[] = [
  'rejected',
  'invalidInput',
  'insufficientBalance',
  'authInvalid',
  'authExpired',
  'authPermission',
  'rateLimited',
  'network',
  'timeout',
  'venueUnavailable',
  'unsupported',
  'internal',
];

/** Cloneable command failure details shared by SDK workers and CLI consumers. */
export type SerializedCommandError = {
  message: string;
  name?: string;
  stack?: string;
  code?: string | number;
  /** Definitive builder approval details; present only with the validated stable code. */
  reason?: BuilderAuthorizationDetail['reason'];
  requiredRaw?: number;
  authorizedRaw?: number;
  command?: string;
  timeoutMs?: number;
  /** `unknown`: the write may have executed; `notSent`/`rejected`: it did not take effect. */
  outcome?: CommandOutcome;
  /** Rust venue classification (`ExchangeError`); absent where the venue did not classify. */
  kind?: ExchangeErrorKind;
  causeCode?: string;
  historyDecode?: HistoryDecodeDetail;
  bingxWriteShape?: BingxWriteShapeDetail;
  /** What a timed command had reached at its host deadline; diagnostic only (ES4). */
  timeoutEvidence?: CommandTimeoutEvidence;
  /** Closed facts of the order a failed amend targeted; diagnostic only. */
  amendTarget?: AmendTargetDetail;
  venueCode?: string;
  venueMessage?: string;
  retryAfterMs?: number;
  /** A stop or take-profit edit refused after its cancel: the old order was put back, or nothing protects the position. */
  protection?: 'restored' | 'unprotected';
  clientOrderId?: string;
  clientOrderIds?: string[];
  /** Correlates this immutable snapshot with later native receipt events. */
  receiptKey?: string;
  commandId?: number;
  orderIdentities?: OrderIdentityReceipt[];
  /** Actual native client IDs; caller requests and other namespaces stay separate. */
  actualClientOrderIds?: string[];
  partialOrderIds?: string[];
  partialOrderCount?: number;
  totalOrderCount?: number;
  failedOrderIndex?: number;
  /** Complete validated logical outcomes, including the untouched suffix. */
  elements?: VenueErrorDetail['elements'];
  /** Sizes in coins or dollars, by the order's place in the command. On an answer, these are the orders that went out. On
   *  an error, as here, they are the sizes prepared for sending, and none when nothing was sent (`sentSizesOfError`). */
  sentSizes?: SentSize[];
  errorReported?: boolean;
};

// Diagnostics must not introduce another failure from a foreign error getter.
const safeAmendTarget = (value: object): AmendTargetDetail | undefined => {
  try {
    return amendTargetOf((value as { amendTarget?: unknown }).amendTarget);
  } catch {
    return undefined;
  }
};

/** Preserve known command attribution without copying arbitrary error properties. */
export const serializeCommandError = (value: unknown): SerializedCommandError => {
  const source = (value !== null && typeof value === 'object' ? value : {}) as Record<string, unknown>;
  const result: SerializedCommandError = {
    message: typeof source.message === 'string' ? source.message : String(value),
  };
  if (typeof source.causeCode === 'string' && /^[A-Z][A-Z0-9_]{0,63}$/.test(source.causeCode)) result.causeCode = source.causeCode;
  const historyDecode = historyDecodeOf(source.historyDecode);
  if (historyDecode) result.historyDecode = historyDecode;
  const bingxWriteShape = bingxWriteShapeFromError(source);
  if (bingxWriteShape) result.bingxWriteShape = bingxWriteShape;
  const timeoutEvidence = commandTimeoutEvidenceFromError(source);
  if (timeoutEvidence) result.timeoutEvidence = timeoutEvidence;
  const amendTarget = safeAmendTarget(source);
  if (amendTarget) result.amendTarget = amendTarget;
  const elements = writePlanElementsOf(source.elements);
  if (elements) result.elements = elements;
  const sentSizes = sentSizesOfError(source);
  if (sentSizes.length > 0) result.sentSizes = sentSizes;
  const errorReported = isErrorReported(value) ? true : source.errorReported;
  if (typeof errorReported === 'boolean') result.errorReported = errorReported;
  for (const key of ['name', 'stack', 'command', 'clientOrderId', 'receiptKey', 'venueCode', 'venueMessage'] as const) {
    const field = source[key];
    if (typeof field === 'string') result[key] = field;
  }
  if (
    (typeof source.code === 'string' && source.code !== 'GRVT_BUILDER_UNAUTHORIZED') ||
    (typeof source.code === 'number' && Number.isFinite(source.code))
  ) {
    result.code = source.code;
  }
  const builder = builderAuthorizationOf(source);
  if (builder) Object.assign(result, builder);
  if (
    typeof source.timeoutMs === 'number' &&
    Number.isSafeInteger(source.timeoutMs) &&
    source.timeoutMs > 0 &&
    source.timeoutMs <= 2_147_483_647
  )
    result.timeoutMs = source.timeoutMs;
  if (typeof source.outcome === 'string' && OUTCOMES.includes(source.outcome)) {
    result.outcome = source.outcome as CommandOutcome;
  }
  if (typeof source.kind === 'string' && KINDS.includes(source.kind)) result.kind = source.kind as ExchangeErrorKind;
  if (typeof source.retryAfterMs === 'number' && Number.isFinite(source.retryAfterMs) && source.retryAfterMs >= 0) {
    result.retryAfterMs = source.retryAfterMs;
  }
  if (source.protection === 'restored' || source.protection === 'unprotected') result.protection = source.protection;
  for (const key of ['clientOrderIds', 'actualClientOrderIds', 'partialOrderIds'] as const) {
    const ids = source[key];
    if (Array.isArray(ids) && ids.every((id): id is string => typeof id === 'string')) result[key] = [...ids];
  }
  if (typeof source.commandId === 'number' && Number.isSafeInteger(source.commandId) && source.commandId > 0) {
    result.commandId = source.commandId;
  }
  if (Array.isArray(source.orderIdentities) && source.orderIdentities.every(isOrderIdentityReceipt)) {
    result.orderIdentities = source.orderIdentities.map(({ symbol, kind, identity }) => ({ symbol, kind, identity }));
  }
  for (const key of ['partialOrderCount', 'totalOrderCount', 'failedOrderIndex'] as const) {
    const count = source[key];
    if (typeof count === 'number' && Number.isSafeInteger(count) && count >= 0) result[key] = count;
  }
  return result;
};

/** Restore the same allowlisted fields after a worker's structured-clone boundary. */
export const deserializeCommandError = (value: unknown): Error & SerializedCommandError => {
  const details = serializeCommandError(value);
  return Object.assign(new Error(details.message), details);
};

export const isPhemexTradingCapacityRefusal = (value: unknown): value is Error => {
  if (!(value instanceof Error)) return false;
  const { causeCode, kind, outcome } = value as Error & Partial<SerializedCommandError>;
  return causeCode === 'PHEMEX_TRADING_CAPACITY' && kind === 'rateLimited' && outcome === 'notSent';
};

const isOrderIdentityReceipt = (value: unknown): value is OrderIdentityReceipt => {
  if (value === null || typeof value !== 'object') return false;
  const row = value as Record<string, unknown>;
  return (
    typeof row.symbol === 'string' &&
    typeof row.identity === 'string' &&
    ['clientOrderId', 'clientOrderIndex', 'orderCode'].includes(row.kind as string)
  );
};

const CATEGORIES: Record<ExchangeErrorKind, ErrorCategory> = {
  rejected: 'order_rejected',
  invalidInput: 'order_rejected',
  insufficientBalance: 'insufficient_balance',
  authInvalid: 'auth_invalid',
  authExpired: 'auth_expired',
  authPermission: 'auth_permissions',
  rateLimited: 'rate_limit',
  network: 'network',
  timeout: 'network',
  venueUnavailable: 'exchange_down',
  unsupported: 'unsupported_backend',
  internal: 'unknown',
};

/** The health category of a classified failure; undefined leaves text classification to decide. */
export const exchangeErrorCategory = (value: unknown): ErrorCategory | undefined => {
  if (value === null || typeof value !== 'object') return undefined;
  const { kind } = value as { kind?: unknown };
  return typeof kind === 'string' && KINDS.includes(kind) ? CATEGORIES[kind as ExchangeErrorKind] : undefined;
};

const AUTH_REFUSALS = ['lapsed', 'keyInvalid', 'unrecognised'] as const;
export type AuthRefusal = (typeof AUTH_REFUSALS)[number];
const authRefusalOf = (value: unknown): AuthRefusal | undefined => {
  const { authRefusal } = value as { authRefusal?: unknown };
  return AUTH_REFUSALS.find((refusal) => refusal === authRefusal);
};

/**
 * Set by a host's own engine loader when it stops trying: the download failed, or a release replaced the page's files.
 * A worker's error must carry it to the page, which would otherwise take a lost download for a refused key.
 */
const ENGINE_LOAD_CAUSES = ['ENGINE_LOAD_FAILED', 'ENGINE_LOAD_OUTDATED'] as const;
type EngineLoadCause = (typeof ENGINE_LOAD_CAUSES)[number];

/** The classified fields of an engine error, for the `'error'` event payload. */
export type ClassifiedError = {
  causeCode?: OrderRefusalCause | 'UNSUPPORTED_VENUE_ROUTE' | 'PROTECTIVE_AMEND_REFUSED' | EngineLoadCause;
  kind?: ExchangeErrorKind;
  outcome?: CommandOutcome;
  venueCode?: string;
  command?: string;
  /** The read command that failed; `command` names writes only. */
  readCommand?: string;
  /** How the engine read a code-less private auth refusal (Bybit); never the venue's words. */
  authRefusal?: AuthRefusal;
  bingxWriteShape?: BingxWriteShapeDetail;
  timeoutEvidence?: CommandTimeoutEvidence;
  amendTarget?: AmendTargetDetail;
};

/** Only the closed-set classification of `value`; undefined when it carries none. */
export const classifiedError = (value: unknown): ClassifiedError | undefined => {
  if (value === null || typeof value !== 'object') return undefined;
  const { kind, outcome, venueCode, command } = value as { kind?: unknown; outcome?: unknown; venueCode?: unknown; command?: unknown };
  const result: ClassifiedError = {};
  const { causeCode } = value as { causeCode?: unknown };
  if (
    causeCode === 'REDUCE_ONLY_NO_POSITION' ||
    causeCode === 'POST_ONLY_WOULD_TAKE' ||
    causeCode === 'PROTECTIVE_AMEND_REFUSED' ||
    causeCode === 'UNSUPPORTED_VENUE_ROUTE'
  )
    result.causeCode = causeCode;
  const engineLoad = ENGINE_LOAD_CAUSES.find((cause) => cause === causeCode);
  if (engineLoad) result.causeCode = engineLoad;
  const operation = writeCommandOf(command);
  if (operation) result.command = operation;
  const read = readCommandOf(command) ?? readCommandOf((value as { readCommand?: unknown }).readCommand);
  if (read) result.readCommand = read;
  if (typeof kind === 'string' && KINDS.includes(kind)) result.kind = kind as ExchangeErrorKind;
  if (typeof outcome === 'string' && OUTCOMES.includes(outcome)) result.outcome = outcome as CommandOutcome;
  if (typeof venueCode === 'string' && venueCode) result.venueCode = venueCode;
  const authRefusal = authRefusalOf(value);
  if (authRefusal) result.authRefusal = authRefusal;
  const bingxWriteShape = bingxWriteShapeFromError(value);
  if (bingxWriteShape) result.bingxWriteShape = bingxWriteShape;
  const timeoutEvidence = commandTimeoutEvidenceFromError(value);
  if (timeoutEvidence) result.timeoutEvidence = timeoutEvidence;
  const amendTarget = safeAmendTarget(value);
  if (amendTarget) result.amendTarget = amendTarget;
  return Object.keys(result).length ? result : undefined;
};

/**
 * A network/timeout failure with no write command and an outcome other than `unknown`.
 * Necessary, not sufficient, for transport noise: a write refusal can have this shape
 * too, so only a caller that knows the operation was a read may treat it as transient.
 */
export const isTransportFailure = (classified: ClassifiedError | undefined): boolean =>
  (classified?.kind === 'network' || classified?.kind === 'timeout') &&
  !classified.command &&
  classified.outcome !== 'unknown';

const AUTH_KINDS: readonly string[] = ['authInvalid', 'authExpired', 'authPermission'];

/**
 * The classification an engine diagnostic carries in `fields` (engine
 * `notice_error`). An auth kind counts only on `auth.rejected`, the
 * account-level evidence; a read or order refusal never asserts one
 * (ExchangeHealthMonitor.processEvent). No kind is invented: an IP mismatch is
 * not a bad key.
 */
export const engineEventClassified = (event: {
  code: string;
  fields?: Record<string, unknown>;
}): ClassifiedError | undefined => {
  const classified = classifiedError(event.fields) ?? {};
  const accountAuth = event.code === 'auth.rejected';
  if (!accountAuth && classified.kind && AUTH_KINDS.includes(classified.kind)) delete classified.kind;
  return Object.keys(classified).length ? classified : undefined;
};

// Mirrors engine::ErrorCause. A syntax check alone would admit private uppercase values.
const ERROR_CAUSES: readonly string[] = [
  'UNSUPPORTED_VENUE_ROUTE',
  'ORDER_GONE',
  'STALE_NONCE',
  'ORDER_FENCED',
  'PROXY_AUTHORIZATION',
  'ACCOUNT_SETUP',
  'PROTECTIVE_AMEND_REFUSED',
  'REDUCE_ONLY_NO_POSITION',
  'POST_ONLY_WOULD_TAKE',
  'HISTORY_RATE_LIMITED',
  'HISTORY_AUTH_INVALID',
  'HISTORY_AUTH_PERMISSION',
  'HISTORY_INVALID_PARAMS',
  'HISTORY_VENUE_ERROR',
  'HISTORY_HTTP_ERROR',
  'HISTORY_DECODE',
  'HISTORY_CURSOR_STALLED',
  'HISTORY_PAGE_LIMIT',
  'HISTORY_WINDOW_MISMATCH',
  'HISTORY_NETWORK',
  'HISTORY_TIMEOUT',
  'DEVICE_CLOCK',
  'SIGNING_KEY_UNREADABLE',
];

/** Detached, closed cause and history evidence for diagnostics; never copies a row or request. */
export const historyErrorDiagnostics = (
  value: unknown,
): { causeCode?: string; historyDecode?: HistoryDecodeDetail } => {
  const result: { causeCode?: string; historyDecode?: HistoryDecodeDetail } = {};
  if (value === null || typeof value !== 'object' || Array.isArray(value)) return result;
  try {
    const { causeCode } = value as { causeCode?: unknown };
    if (typeof causeCode === 'string' && ERROR_CAUSES.includes(causeCode)) result.causeCode = causeCode;
  } catch {
    /* Unreadable metadata is absent. */
  }
  try {
    const detail = historyDecodeOf((value as { historyDecode?: unknown }).historyDecode);
    if (detail) result.historyDecode = detail;
  } catch {
    /* Unreadable metadata is absent. */
  }
  return result;
};

/**
 * Closed-set Sentry tags for a classified failure: kind, its health category,
 * outcome, venue code and closed history evidence. Never includes row values.
 */
export const exchangeErrorTags = (value: unknown): Record<string, string> => {
  if (value === null || typeof value !== 'object') return {};
  const { kind, outcome, venueCode } = value as { kind?: unknown; outcome?: unknown; venueCode?: unknown };
  const tags: Record<string, string> = {};
  const operation = writeCommandOf((value as { command?: unknown }).command);
  if (operation) tags.error_command = operation;
  const read =
    readCommandOf((value as { command?: unknown }).command) ??
    readCommandOf((value as { readCommand?: unknown }).readCommand);
  if (read) tags.error_read_command = read;
  if (typeof kind === 'string' && KINDS.includes(kind)) {
    tags.error_kind = kind;
    tags.error_category = CATEGORIES[kind as ExchangeErrorKind];
  }
  if (typeof outcome === 'string' && OUTCOMES.includes(outcome)) tags.error_outcome = outcome;
  if (typeof venueCode === 'string' && /^[\w.-]{1,32}$/.test(venueCode)) tags.venue_code = venueCode;
  const authRefusal = authRefusalOf(value);
  if (authRefusal) tags.auth_refusal = authRefusal;
  const shape = bingxWriteShapeFromError(value);
  if (shape) {
    tags.bingx_endpoint = shape.endpointFamily;
    tags.bingx_method = shape.method;
    tags.bingx_param_names_1 = shape.parameterNames.slice(0, 10).join(',');
    tags.bingx_param_names_2 = shape.parameterNames.slice(10, 20).join(',');
    tags.bingx_param_names_3 = shape.parameterNames.slice(20).join(',');
    tags.bingx_other_params = String(shape.hasOtherParameters);
    tags.bingx_id_class = shape.idClass;
    tags.bingx_id_digits = String(shape.idDigits);
    tags.bingx_target_kind = shape.targetKind;
    tags.bingx_symbol_format = shape.symbolFormat;
    tags.bingx_replacement = shape.replacement;
    tags.bingx_unconfirmed = shape.unconfirmed;
  }
  // A classified record has dropped its code; the record itself is closed either way.
  let timeout: CommandTimeoutEvidence | undefined;
  try {
    timeout = commandTimeoutEvidenceOf((value as { timeoutEvidence?: unknown }).timeoutEvidence);
  } catch {
    /* An unreadable record is absent. */
  }
  if (timeout) {
    tags.timeout_stage = timeout.stage;
    tags.timeout_owned_sent = String(timeout.ownedSent);
    tags.timeout_unattributed_send = String(timeout.unattributedSend);
    tags.timeout_socket_send = String(timeout.socketSend);
  }
  const amendTarget = safeAmendTarget(value);
  if (amendTarget) {
    tags.amend_order_type = amendTarget.orderType;
    tags.amend_reduce_only = String(amendTarget.reduceOnly);
    tags.amend_market = amendTarget.market;
  }
  const { causeCode, historyDecode } = historyErrorDiagnostics(value);
  if (causeCode) tags.cause_code = causeCode;
  if (historyDecode) {
    tags.history_schema = historyDecode.schema;
    tags.history_reason = historyDecode.reason;
  }
  return tags;
};
