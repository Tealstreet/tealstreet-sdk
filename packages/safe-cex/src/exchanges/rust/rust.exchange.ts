import type {
  AccountAuthResult,
  AlgoStopAllResult,
  CommandProgress,
  EngineBridgeConstruction,
  EngineCapabilities,
  EngineConstruction,
  EngineEvent,
  EngineHealth,
  EngineHelperCapabilities,
  EngineHost as EngineHostType,
  HostObserverDiagnostic,
  Transport,
  VenueErrorDetail,
  WasmEngineLike,
} from '@tealstreet/safe-cex-wasm/host';
import type { CancelOrdersOptions } from '../../cancelHeld';
import type { ExchangeErrorKind } from '../../commandOutcome';
import type { JoinProofResponse } from '../../joinProof.types';
import type { BybitEvidence } from '../../journal/bybit.evidence';
import type { VenuePositionHistory } from '../../journal/venueRecords';
import type { SecondPosition } from '../../store/secondPosition';
import type { CancelTelemetry } from '../../telemetry';
import type {
  AccountGreeks,
  Candle,
  ClosedPnlEntry,
  ExchangeAccount,
  ExchangeName,
  ExchangeOptions,
  Execution,
  ExecutionsOptions,
  FetchedLeverage,
  HistoricalOrder,
  HistoricalTradeOptions,
  IncomeHistoryOptions,
  IncomeRecord,
  MarginType,
  Market,
  NukeResult,
  OHLCVOptions,
  OptionChainQuery,
  OptionChainRow,
  OptionChainSummary,
  Order,
  OrderBook,
  OrderHistoryOptions,
  PartialFill,
  PlaceOrderOpts,
  Position,
  PositionMode,
  PublicTrade,
  RemoteSignerRequest,
  RemoteSignerResponse,
  Ticker,
  UpdateOrderOpts,
  ValidateAccountResult,
} from '../../types';
import type { UnconfirmedOrders } from '../../unconfirmedOrders';
import type { TwapOwner } from '../../webworker/twap/TwapOwner';
import type { WorkerMethodArguments } from '../../webworker/workerMethodArguments';
import type { AsterDEXPlaceOrderOpts, AsterDEXStpMode } from '../asterdex/asterdex.types';
import type {
  CallableMethodsInWorker,
  EngineSnapshot,
  ExchangeCapabilities,
  FilledPartsDue,
  OHLCVFrameRejection,
  OrderBookFrameRejection,
} from '../base';
import type { BaseWebSocket } from '../base.ws';
import type { ClientOrderIdRule, ClientOrderLookup } from '../clientOrderId';
import type { LighterAccountTier } from '../lighter/lighter.account-tier';
import type { AccountDataSource } from './accountDataGate';
import type { ChaseEnd } from './algoControlWatch';
import type { AsterDEXPublicSetup } from './asterdexSignerSetup';
import type { HeldWrite } from './heldOrders';
import type { PageCandleLease } from './pageCandleSources';
import type { RustPublicFeedPort } from './publicFeed';
import type { BracketLinkFacts, RestartRestore } from './restartState';
import type { FailedPrivateReadKind } from './startupDiagnostics';

import {
  commandWaitMs,
  DEFAULT_COMMAND_TIMEOUT_MS,
  EngineHost,
  ExchangeError,
  nativeTransport,
} from '@tealstreet/safe-cex-wasm/host';
import { Frame, LOADED_FLAG, TICKER_FIELDS, unknownCapabilityFields } from '@tealstreet/safe-cex-wasm/wire';
import {
  classifiedError,
  engineEventClassified,
  isErrorReported,
  isPhemexTradingCapacityRefusal,
  isTransportFailure,
  markErrorReported,
  serializeCommandError,
} from '../../commandOutcome';
import { exchangeMetadata, getExchangeMetadata } from '../../exchangeMetadata';
import { copyHistoryCompleteness, historyCompletenessOf, withHistoryCompleteness } from '../../historyCompleteness';
import {
  BYBIT_EVIDENCE_SPAN_MS,
  BYBIT_HISTORY_MS,
  BYBIT_SETTLE_MS,
  proveBybitLifecycles,
} from '../../journal/bybit.evidence';
import { aggregateBybitClosedLifecycles, aggregateBybitClosedPnl } from '../../journal/bybit.position-adapter';
import { buildVenuePositionRecords } from '../../journal/venueRecords';
import { SECONDARY_READ_KEYS_ENABLED } from '../../secondaryReadKeys';
import { FrameApplyError, FrameStore } from '../../store/frameStore';
import { WorkerFrameRecoveryScopes } from '../../store/workerFrameRecoveryScopes';
import { cancelTelemetryId } from '../../telemetry';
import { bybitPublicRateLimitReport } from '../../transport/bybitPublicRateLimitTelemetry';
import { assertEngineAccountRouting, createEngineTransport, withSecondaryReadKeyPolicy } from '../../transport/engine';
import { withReadProgress } from '../../transport/readProgress';
import { withRequestsLog } from '../../transport/requestsLog';
import { tunnelProxyFallbackReport } from '../../transport/tunnelProxyFallbackTelemetry';
import { LogSeverity, OrderSide, OrderStatus, OrderType, PositionSide } from '../../types';
import { mergeUnconfirmedOrders, readUnconfirmedOrders, UNCONFIRMED_AFTER_CANCEL_ALL } from '../../unconfirmedOrders';
import { algoActionLabel } from '../../utils/algoActionLabel';
import { withBookSizes } from '../../utils/bookSizes';
import { diagnosticConsole } from '../../utils/diagnosticRedaction';
import { nativePositionSize } from '../../utils/nativePositionSize';
import { adjust } from '../../utils/safe-math';
import { shownReason } from '../../utils/shownReason';
import { nativeToBase, nativeToQuote } from '../../utils/sizing';
import { subscribeTickIntervalMultipliers } from '../../utils/tickIntervalOverride';
import { uuid } from '../../utils/uuid';
import { virtualClock } from '../../utils/virtualClock';
import { stopAccountAlgos as stopLocalAccountAlgos } from '../../webworker/stopAccountAlgos';
import { captureTwapOwner } from '../../webworker/twap/TwapOwner';
import {
  claimWriteTiming,
  emitWriteTiming,
  runWithWriteTiming,
  TIMED_WRITE_METHODS,
  WriteTiming,
} from '../../writeTiming';
import { isAsterDEXStpMode, resolveAsterDEXApiVersion } from '../asterdex/asterdex.types';
import {
  BaseExchange,
  CAPABILITY_METHODS,
  markBaseCapabilityFallback,
  reduceOnlyMarket,
  summarizeSocketHealth,
  WORKER_FORWARDED_METHODS,
  WORKER_WRITE_METHODS,
  workerCallClientOrderIds,
} from '../base';
import { BROKER_ID as BLOFIN_BROKER_ID } from '../blofin/blofin.types';
import { builderFeeRateProtocol, isBuilderFeeBps } from '../builderFeeRate';
import {
  HYROTRADER_PROD_URL,
  HYROTRADER_PROD_WS_URL,
  HYROTRADER_SIMULATOR_URL,
  HYROTRADER_SIMULATOR_WS_URL,
} from '../bybit/bybit.types';
import {
  bitgetClientOrderIdRule,
  bitrueClientOrderIdRule,
  decodeWorkerOrderIds,
  isRegularClientOrderShape,
  isStandaloneStopClientOrderShape,
  mintTsClientOrderId,
  patternClientOrderIdRule,
  withReplacementClientOrderId,
} from '../clientOrderId';
import { isKeylessRemoteSigned } from '../hostedSigningVenues';
import { hyperliquidClientOrderIdRule } from '../hyperliquid/hyperliquid.cloid';
import { parseLighterApiKeyIndex } from '../lighter/lighter.utils';
import { BROKER_ID as OKX_BROKER_ID } from '../okx/okx.types';
import { BROKER_ID as PHEMEX_BROKER_ID } from '../phemex/phemex.types';
import { txflowClientOrderIdRule } from '../txflow/txflow.client-id';
import { captureAccountData } from './accountDataGate';
import { AlgoControlWatch, tabSeenEnds } from './algoControlWatch';
import { mapAsterDEXSignerSetup } from './asterdexSignerSetup';
import { createAwakeClock } from './awakeClock';
import { assertBetaAccount, assertBetaVenue, BETA_VENUES, isBetaVenue } from './betaVenues';
import {
  deriveBridgeConstruction,
  deriveEndpointSetupPolicy,
  derivePublicMode,
  deriveRemoteSigningPolicy,
  deriveSignerSetupMapping,
  deriveSignerSetupPolicy,
} from './construction';
import { DelegatedSignerSetup, selectDelegatedSigningMode, withoutDelegatedSigning } from './delegatedSignerSetup';
import { snapshotDelegatedSigningOptions, withoutDelegatedSigningSnapshot } from './delegatedSigningSnapshot';
import { heldOrdersAccount, HeldOrdersKeeper, WHOLE_ACCOUNT } from './heldOrders';
import { mapHyperliquidSignerSetup } from './hyperliquidSignerSetup';
import { signHostedHttp, signHostedWsAuth } from './legacySigning';
import { LocalSignerSetup, readCredentialsValidity, withoutSigningCredentials } from './localSignerSetup';
import { mapMEXCSignerSetup } from './mexcSignerSetup';
import {
  pageCandleSourceKey,
  pageCandleSourceOptions,
  PageCandleSourceRecovering,
  PageCandleSources,
} from './pageCandleSources';
import { mapParadexSignerSetup } from './paradexSignerSetup';
import {
  confirmsOnPage,
  decidesAfterAnswer,
  ORDER_STREAM_WAIT_MS,
  placementFailure,
  PlacementWatch,
  RefusalNotices,
} from './placementConfirmation';
import {
  IN_PROCESS_PUBLIC_FEED_TIMEOUT_MS,
  inProcessPortPair,
  RustPublicFeedClient,
  rustPublicFeedIdentity,
  serveInProcessPublicData,
} from './publicFeed';
import { restartStateScope, restoreRestartState, saveRestartState } from './restartState';
import { RUST_SOCKET_STALE_MS, RustSocketHandle } from './rustSockets';
import { failedPrivateReadKind, startupDiagnosticTags } from './startupDiagnostics';

/** The public registry and direct construction share the same beta policy. */
export const RUST_VENUES: ReadonlySet<ExchangeName> = new Set(BETA_VENUES);
export const isRustVenue = (name: ExchangeName) => isBetaVenue(name);
export const runsOnRustEngine = (name: ExchangeName, _options?: Partial<ExchangeOptions>) => isBetaVenue(name);

/** Warnings shown to the trader; any other warning reaches only the log. The engine's `log::code::SHOWN` is the same list. */
const SHOWN_WARNINGS: ReadonlySet<string> = new Set([
  'order.part_unprotected',
  'order.stop_too_small',
  'order.without_stop',
  'order.stop_cancelled_on_firing',
  'account.updates_missing',
  'close.after_leave',
]);

const isStopOrTakeProfit = (type: OrderType) => type === OrderType.StopLoss || type === OrderType.TakeProfit;
/**
 * OKX and BloFin merge a whole-position SL and TP into one order that keeps one ID, and refuse that
 * merge when either leg carries a caller ID. Every manual stop asks for a mint, so a whole-position
 * stop takes no caller ID there and merges as before; sized stops carry one (TEAL-550).
 */
const isUnmergedStopClientOrderShape = (opts: PlaceOrderOpts): boolean =>
  isStandaloneStopClientOrderShape(opts) && !(isStopOrTakeProfit(opts.type) && opts.amount === 0);
/** OKX takes `tag` as up to 16 alphanumerics; a broker code outside that is never sent. */
export const isValidOkxBrokerCode = (id: unknown): id is string =>
  typeof id === 'string' && /^[A-Za-z0-9]{1,16}$/.test(id);
const okxClientOrderIdRuleFor = (brokerCode: string, spot = false) =>
  patternClientOrderIdRule('OKX', /^[A-Za-z0-9]{1,32}$/, {
    // A stop's ID must not look like the engine's own broker-prefixed ones, which it may merge
    // into another full leg; `tag` still carries attribution. `LK` at 27 marks bracket links,
    // which the engine refuses as a caller ID, so no mint may carry it.
    mint: (opts) =>
      (isStopOrTakeProfit(opts.type) ? mintTsClientOrderId(32) : `${brokerCode}${uuid()}`.slice(0, 32)).replace(
        /^(.{27})LK/,
        '$1xK',
      ),
    // TEAL-550: a sized standalone stop's ID goes out as its `algoClOrdId`.
    isHonorableShape: (opts) => (spot && opts.type === OrderType.Conditional) || isUnmergedStopClientOrderShape(opts),
  });
const okxClientOrderIdRule = okxClientOrderIdRuleFor(OKX_BROKER_ID);
const okxSpotClientOrderIdRule = okxClientOrderIdRuleFor(OKX_BROKER_ID, true);
const bybitClientOrderIdRule = patternClientOrderIdRule('Bybit', /^[A-Za-z0-9_-]{1,36}$/);
const LIGHTER_TIER_SYNC_MS = 15_000;
/** Past a hold's `liftAfterMs`, so the source's read goes out after the write it must cover. */
const SOURCE_ORDERS_SLACK_MS = 500;
/** Pauses between repeated orders asks while the engine still holds a symbol: the first, doubling to the longest. */
const SOURCE_ORDERS_FIRST_PAUSE_MS = 5_000;
const SOURCE_ORDERS_LONGEST_PAUSE_MS = 60_000;
/** The engine's unsynced grace, for an `orders.held` event that names none. */
const UNSYNCED_FENCE_GRACE_MS = 30_000;
/** TS replaces `balance.info` on each REST balance tick; the engine caches the same payload. */
const BALANCE_INFO_SYNC_MS = 2_000;
/** `ensureReferrer` answers `pending` until its read lands and trading is quiet: ask again, a bounded number of times. */
const REFERRER_RETRY_MS = 10_000;
const REFERRER_TRIES = 30;
/** Logged once when every ask answered `pending`; names no account, address or key. */
const REFERRER_GAVE_UP = 'Hyperliquid referral code not set: the account was never quiet long enough to send it';
// ApeX and KuCoin Spot retain their existing getAccount command aliases below.
const orderlyClientOrderIdRule = patternClientOrderIdRule('Orderly', /^(?!-)[\x00-\x09\x0b\x0c\x0e-\x7f]{1,36}$/);
// Coinbase stores no reduce-only flag, so the engine reads it back from this prefix (TEAL-955).
// The engine refuses a caller ID on a close and mints its own.
const coinbaseClientOrderIdRule = patternClientOrderIdRule('Coinbase', /^\S{1,128}$/u, {
  mint: (opts) => `${opts.reduceOnly ? 'tealstreet-ro-' : 'tealstreet-'}${uuid()}`,
  isHonorableShape: (opts) => isRegularClientOrderShape(opts) && opts.close !== true,
});
const coinbaseSpotClientOrderIdRule = patternClientOrderIdRule('Coinbase', /^\S{1,128}$/u, {
  mint: () => `tealstreet-${uuid()}`,
  isHonorableShape: (opts) => isRegularClientOrderShape(opts) && opts.close !== true,
});
const clientOrderIdRules: Partial<Record<ExchangeName, ClientOrderIdRule>> = {
  coinbase: coinbaseClientOrderIdRule,
  coinbasespot: coinbaseSpotClientOrderIdRule,
  phemex: patternClientOrderIdRule('Phemex', /^.{1,40}$/, { mint: () => `${PHEMEX_BROKER_ID}_${uuid()}` }),
  apexomni: patternClientOrderIdRule('ApeX Omni', /^\S+$/),
  binance: patternClientOrderIdRule('Binance', /^[.A-Z:/a-z0-9_-]{1,36}$/, { mint: () => `x-s3vFFRQp${uuid()}` }),
  binancepm: patternClientOrderIdRule('Binance PM', /^[.A-Z:/a-z0-9_-]{1,32}$/, {
    mint: () => `x-s3vFFRQp${uuid()}`.slice(0, 32),
  }),
  binancespot: patternClientOrderIdRule('Binance Spot', /^[A-Za-z0-9_-]{1,36}$/, { mint: () => `x-s3vFFRQp${uuid()}` }),
  kodiakfi: orderlyClientOrderIdRule,
  mode: orderlyClientOrderIdRule,
  what: orderlyClientOrderIdRule,
  woofi: orderlyClientOrderIdRule,
  woo: {
    label: 'WOO',
    mint: () => String(100_000_000_000_000 + Math.floor(Math.random() * 900_000_000_000_000)),
    requirement: 'be a canonical positive decimal integer within the JavaScript safe-integer range',
    isValid: (id) => /^[1-9]\d*$/.test(id) && Number.isSafeInteger(Number(id)),
  },
  bitget: bitgetClientOrderIdRule,
  bitgetusdc: bitgetClientOrderIdRule,
  bitgetinverse: bitgetClientOrderIdRule,
  backpack: {
    label: 'Backpack',
    isHonorableShape: (opts) => isRegularClientOrderShape(opts) && opts.close !== true,
    requirement: 'be a canonical decimal uint32 between 1 and 4294967295',
    isValid: (id) => /^[1-9]\d{0,9}$/.test(id) && Number(id) <= 0xffff_ffff,
  },
  hyperliquid: hyperliquidClientOrderIdRule,
  hyperliquidspot: hyperliquidClientOrderIdRule,
  paradex: patternClientOrderIdRule('Paradex', /^.{1,64}$/, {
    mint: () => `ts_${uuid()}`,
    isHonorableShape: (opts) => isRegularClientOrderShape(opts) && opts.close !== true,
  }),
  txflow: txflowClientOrderIdRule,
  blofin: patternClientOrderIdRule('BloFin', /^[A-Za-z0-9]{1,32}$/, {
    // As on OKX, a stop's ID stays distinct from the engine's mints; `brokerId` carries attribution.
    mint: (opts) =>
      isStopOrTakeProfit(opts.type) ? mintTsClientOrderId(32) : `${BLOFIN_BROKER_ID}${uuid()}`.slice(0, 32),
    // TEAL-550: a sized standalone stop's ID goes out as its TP/SL `clientOrderId`.
    isHonorableShape: isUnmergedStopClientOrderShape,
  }),
  bingx: {
    label: 'BingX',
    isHonorableShape: (opts) => isRegularClientOrderShape(opts) && opts.close !== true,
    mint: () => `ts${uuid()}`.toLowerCase().slice(0, 40),
    requirement: 'be 1-40 characters with no uppercase letters',
    isValid: (id) => id.length >= 1 && id.length <= 40 && id === id.toLowerCase(),
  },
  bitunix: patternClientOrderIdRule('Bitunix', /^\S+$/),
  bitrue: bitrueClientOrderIdRule,
  grvt: {
    label: 'GRVT',
    requirement: 'be a canonical decimal integer between 1 and 9223372036854775807',
    isValid: (id) => /^[1-9]\d{0,18}$/.test(id) && BigInt(id) <= 9223372036854775807n,
  },
  kucoin: patternClientOrderIdRule('KuCoin', /^[A-Za-z0-9_-]{1,40}$/),
  kucoinspot: patternClientOrderIdRule('KuCoin Spot', /^[A-Za-z0-9_-]{1,40}$/),
  cryptocom: patternClientOrderIdRule('Crypto.com', /^.{1,36}$/),
  weex: patternClientOrderIdRule('WEEX', /^[.A-Z:/a-z0-9_-]{1,36}$/, {
    mint: () => `ts${uuid()}`.slice(0, 36),
  }),
  bybit: bybitClientOrderIdRule,
  bybitinverse: bybitClientOrderIdRule,
  bybitspot: bybitClientOrderIdRule,
  bybitdemo: bybitClientOrderIdRule,
  okx: okxClientOrderIdRule,
  okxeu: okxClientOrderIdRule,
  okxspot: okxSpotClientOrderIdRule,
  okxdemospot: okxSpotClientOrderIdRule,
  okxdemo: okxClientOrderIdRule,
  okxeudemo: okxClientOrderIdRule,
};

/** `reason` is the failure's own text, for a log or for a person who can correct the account's settings. */
export type PageEngineFailure = {
  readonly causeCode: 'PAGE_ENGINE_LOAD_FAILED' | 'PAGE_ENGINE_SETUP_FAILED';
  readonly reason: string;
};

export type WasmEngineModule = {
  resolveConstruction?: (venue: string, optionsJson: string) => string;
  WasmEngine: (new (venue: string, optionsJson: string, signerSetupJson?: string) => WasmEngineLike) & {
    /** Whether `frameFed: true` construction is implemented for this venue's family. */
    frameFedSupported?: (venue: string) => boolean;
  };
};

const frameFedSupported = (wasm: WasmEngineModule, venue: string): boolean =>
  wasm.WasmEngine.frameFedSupported?.(venue) === true;

/** Preserve the classification of an error the engine threw, as command failures keep theirs. */
const engineError = (error: unknown): unknown => {
  const encoded = (error as { venueError?: unknown } | null)?.venueError;
  if (typeof encoded !== 'string') return error;
  try {
    const detail = JSON.parse(encoded) as VenueErrorDetail;
    if (detail && typeof detail.message === 'string') return new ExchangeError(detail.message, detail);
  } catch {
    /* Older or custom loaders retain their original error. */
  }
  return error;
};
type SignerSetup = LocalSignerSetup | DelegatedSignerSetup;
const constructEngine = (
  Constructor: WasmEngineModule['WasmEngine'],
  venue: string,
  options: string,
  setup?: SignerSetup,
): WasmEngineLike => {
  try {
    return setup ? setup.construct(Constructor, venue, options) : new Constructor(venue, options);
  } catch (error) {
    throw engineError(error);
  }
};

/**
 * How this realm loads the wasm engine for a Rust venue: that venue's family
 * build in browsers and Workers, the combined build on servers and in tests.
 * Registered once by the host, like the transport. Loaders share pending and
 * completed initialization: wasm-bindgen init replaces module-wide memory.
 */
const defaultWasmLoader = async (venue: string): Promise<WasmEngineModule> => {
  const { loadEngine } = await import('@tealstreet/safe-cex-wasm/engine');
  return loadEngine(venue);
};
let loadWasmEngine: (venue: string) => Promise<WasmEngineModule> = defaultWasmLoader;
export const setWasmEngineLoader = (loader: (venue: string) => Promise<WasmEngineModule>) => {
  loadWasmEngine = loader;
};

/** The numbers of an order that filled only partly; other notices with that code lack them. */
const partialFillOf = (fields: EngineEvent['fields'] | undefined): PartialFill | undefined => {
  const { orderId, symbol, side, amount, filled } = fields ?? {};
  if (typeof orderId !== 'string' || typeof symbol !== 'string') return undefined;
  if (side !== OrderSide.Buy && side !== OrderSide.Sell) return undefined;
  if (typeof amount !== 'number' || typeof filled !== 'number') return undefined;
  return { orderId, symbol, side, amount, filled };
};

const synchronizedEngineTransport = (noteClockJump: (now: number, utc: number) => void): Transport => {
  // Keep scheduling stable across clock corrections and clocks that stop in
  // suspend. Clock reads record a correction and defer resync; EngineHost
  // applies protocol time outside the physical HTTP handoff.
  const origin = virtualClock.getCurrentTimeMs();
  const clock = createAwakeClock();
  const started = clock.now();
  let sampledMonotonic = started;
  let sampledWall = Date.now();
  return {
    ...nativeTransport(),
    awaitAnswer: clock.awaitAnswer,
    now: () => {
      const monotonic = clock.now();
      const wall = Date.now();
      const now = origin + (monotonic - started);
      if (Number.isFinite(monotonic) && Number.isFinite(wall)) {
        const divergence = wall - sampledWall - (monotonic - sampledMonotonic);
        if (Math.abs(divergence) > 1_000) {
          noteClockJump(now, virtualClock.getCurrentTimeMs());
          // A wall step leaves virtualClock's cached server offset stale.
          // Defer even Node's synchronous sync notification past this read.
          void Promise.resolve()
            .then(() => virtualClock.syncClientServerTime({ afterClockStep: true }))
            .catch(() => {
              // Best effort; scheduled synchronization can retry.
            });
        }
        sampledMonotonic = monotonic;
        sampledWall = wall;
      }
      return now;
    },
  };
};
let engineTransport: (() => Transport) | undefined;
/** Explicit hosts own their clock; omit the factory to restore the synchronized SDK default. */
export const setRustEngineTransport = (factory?: () => Transport) => {
  engineTransport = factory;
};

const ALGO_CONTROL_OPS = ['chaser:start', 'chaser:terminate', 'twap:start', 'twap:resume', 'twap:pause', 'twap:stop'];
const MULTI_COMMAND_WORKER_METHODS = new Set<CallableMethodsInWorker>([
  'cancelAllOrders',
  'nuke',
  'nukePositions',
  'nukeOrders',
]);
const NUKE_CLOSE_RETRIES = 3;
const NUKE_CLOSE_RETRY_MS = 100;
const NUKE_FLAT_ROUNDS = 3;
const NUKE_FLAT_SETTLE_MS = 2_000;
/** The least wait after a close round before the read that can prove flat. */
const NUKE_READ_SETTLE_MS = 500;
/** How long a nuke waits for the read a held close is sized from. */
const NUKE_HELD_READ_MS = 10_000;
/** A `close-held` event: a close or a stop an unconfirmed order still holds back. */
export type HeldClose = {
  orders: readonly PlaceOrderOpts[];
  /** What each order would close, for the trader to see before deciding. */
  sizes: readonly CloseSize[];
  reason: string;
  /**
   * Sends the sizes the trader was `shown`, at most once. Sends nothing when the position changed since: show what is
   * `changed` and ask again. It can open the other side if the unconfirmed order closed the position.
   */
  closeAnyway: (shown: readonly CloseSize[]) => Promise<CloseAnyway>;
};
/** `size` in coins, or in quote on an inverse market; zero when nothing is listed to close. */
export type CloseSize = {
  symbol: string;
  side: OrderSide;
  size: number;
  unit: string;
  /** A Spot sell: no position stands behind it, and the risk is to sell twice. */
  isSpot?: true;
};
export type CloseAnyway = { orderIds: string[] } | { changed: readonly CloseSize[] };
/** A close the trader sent anyway. */
type SentAnyway = {
  /** What went out, to tell a second press of the same close from another close. */
  orders: string;
  answer: Promise<CloseAnyway>;
  began: number;
  /** Infinity until it was answered. */
  ended: number;
  /** What was listed on each side when it went out. */
  listed: ReadonlyMap<string, number>;
};
/** The engine's own words (`close_read::EARLIER_CLOSE`), which the web translates. */
const EARLIER_CLOSE_UNCONFIRMED =
  'Your earlier close isn’t confirmed yet. Check your open orders before closing again.';
/** How long a close held back by an unconfirmed order waits for the read it is sized from. */
const HELD_CLOSE_READ_MS = 2_000;
const NUKE_NOT_CONFIRMED = 'Nuke couldn’t confirm all positions were closed';
const describeOpen = (positions: Pick<Position, 'symbol' | 'side' | 'contracts'>[]) =>
  positions.map((p) => `${p.symbol} ${p.side} ${p.contracts}`).join(', ');
type FreshPositionsRead = {
  skipped: string[];
  open: Pick<Position, 'symbol' | 'side' | 'contracts'>[];
};
/** Only this exact shape can prove anything; an old array or a partial row proves nothing. */
const isFreshPositionsRead = (body: unknown): body is FreshPositionsRead => {
  const read = body as Partial<FreshPositionsRead> | null;
  return (
    Array.isArray(read?.skipped) &&
    read.skipped.every((symbol) => typeof symbol === 'string') &&
    Array.isArray(read.open) &&
    read.open.every(
      (row) =>
        typeof row?.symbol === 'string' &&
        typeof row.side === 'string' &&
        typeof row.contracts === 'number' &&
        Number.isFinite(row.contracts),
    )
  );
};
/** The worker or server answers from memory; one that takes longer cannot tell. */
const UNCONFIRMED_SOURCE_WAIT_MS = 5_000;
const NUKE_ORDERS_MAY_REMAIN =
  'Not all orders were confirmed cancelled, including triggers and TP/SL. Check your open orders.';
const NUKE_UNSEEN_ORDERS =
  'Cancellation doesn’t cover every newly placed order on this exchange. Check your open orders.';
/** The one rule for when a nuke warns that unseen orders may rest. */
const unseenOrdersWarning = (capabilities: EngineCapabilities): string | undefined =>
  capabilities.symbolCancelMissesUnseen && !capabilities.nukeAccountCancel ? NUKE_UNSEEN_ORDERS : undefined;
/** The failure, its message ending with the warning; a frozen error is wrapped, not changed. */
const withWarning = (error: unknown, warning: string | undefined): unknown => {
  if (!warning) return error;
  const message = `${errorMessage(error)}. ${warning}`;
  if (error instanceof Error && !Object.isFrozen(error)) {
    error.message = message;
    return error;
  }
  return Object.assign(new Error(message), error instanceof Error ? { ...error } : {}, { cause: error });
};
/** A stop's own result, plus the placements the stopping engine attempted. */
type AlgoStopWithPlacements = NukeResult & { placedSymbols?: string[] };
/**
 * How far, each side of a Bybit journal window, the order axis is searched for a closing
 * order the window's own read did not return (TEALSTREET-NEXT-EK8). A resting TP/SL or
 * limit close is created long before the close it causes, and later fills move it past the
 * window; V5 documents neither which time its range filters on, so the search reaches both
 * ways, widening only while an order is still unjoined. 7 days is V5's widest single range.
 */
const BYBIT_LEG_SEARCH_SPANS_MS = [60 * 60_000, 24 * 60 * 60_000, 7 * 24 * 60 * 60_000] as const;
/** A take profit can rest for months before it closes a position; a filled order is kept two years. */
const BYBIT_EVERY_ORDER_SPANS_MS = [...BYBIT_LEG_SEARCH_SPANS_MS, 90 * 24 * 60 * 60_000, BYBIT_HISTORY_MS] as const;
/** Error kinds that asking again cannot change. */
const BYBIT_PERMANENT_REFUSALS = new Set<string>(['rejected', 'invalidInput', 'unsupported']);
/** Gaps every retry of the same range would meet again. */
const BYBIT_PERMANENT_GAPS = new Set<string>([
  'pageFull',
  'pageBudget',
  'cursorStalled',
  'noNativeRead',
  'retentionLimit',
]);
const passingGap = (rows: unknown) => {
  const gap = historyCompletenessOf(rows);
  return BYBIT_PERMANENT_GAPS.has(gap?.reason ?? '') ? undefined : gap;
};
const BYBIT_SPANS_KEPT = 32;
/**
 * A window's search that came up empty, with every read complete, is not repeated on its
 * retries for a day: nothing older is left to search. It expires because an
 * order still resting when searched is absent from history until it ends. Oldest evicted first.
 */
const BYBIT_EMPTY_LEG_SEARCH_TTL_MS = 24 * 60 * 60_000;
const BYBIT_EMPTY_LEG_SEARCHES_KEPT = 256;
/**
 * Bybit marks every order read older than a day `retentionLimit`: its unfilled orders expire.
 * Those never opened or closed a position, and a missing filled order fails its own join.
 */
const filledOrderGap = (orders: HistoricalOrder[]) => {
  const gap = historyCompletenessOf(orders);
  return gap?.reason === 'retentionLimit' ? undefined : gap;
};
const errorMessage = (error: unknown): string => (error instanceof Error ? error.message : String(error));
const invalidCandleWindow = ({ from, to, limit }: OHLCVOptions, skipNonFinite: boolean): boolean => {
  if ([from, to, limit].some((value) => value !== undefined && !Number.isFinite(value))) return skipNonFinite;
  return (
    [from, to].some((value) => value !== undefined && (value < 0 || value > 8_640_000_000_000_000)) ||
    (limit !== undefined && limit < 0) ||
    // Venues read a zero bound as unset (createExchangeCandleFetcher fills a missing `to` with 0).
    (from !== undefined && to !== undefined && from !== 0 && to !== 0 && from > to)
  );
};
const NATIVE_ACCOUNT_READS = ['fetchOrders', 'fetchPositions', 'fetchBalance', 'fetchPositionMode'] as const;
/**
 * Engine methods a main-thread worker mirror cannot answer and does not forward:
 * they throw by name instead of failing later as "engine is not started".
 */
export const WORKER_MIRROR_UNSUPPORTED_METHODS = ['validateAccount', 'fetchEngineSnapshot', 'snapshotFrame'] as const;
export type WorkerMirrorUnsupportedMethod = (typeof WORKER_MIRROR_UNSUPPORTED_METHODS)[number];
/** The main-thread exchange's surface: everything else forwards or is correct locally. */
export type WorkerMirrorExchange = Omit<RustEngineExchange, WorkerMirrorUnsupportedMethod | 'fetchFillsForOrderIds'>;

/** Account history a public-only account cannot read: refused as not read, never answered empty. */
const PRIVATE_HISTORY_READS: ReadonlySet<string> = new Set([
  'fetchHistoricalFills',
  'fetchHistoricalOrders',
  'fetchIncomeHistory',
  'fetchIncomeHistoryRange',
]);

/** The engine commands behind those reads, refused the same way after the caller's input is checked. */
const PRIVATE_HISTORY_OPS: ReadonlySet<string> = new Set(['fetchFills', 'fetchOrderHistory', 'fetchIncome']);

/** Said when a server's newer value leaves this build unable to read something. */
const olderThanServer = (what: string): ExchangeError => {
  const message = `${what} not read: this app is older than the server. Update the app to read them.`;
  return new ExchangeError(message, { message, kind: 'unsupported', outcome: 'notSent' });
};

const notReadOnPublicData = (what: string): ExchangeError => {
  const message = `${what} was not read: this account is on public data`;
  return new ExchangeError(message, { message, kind: 'unsupported', outcome: 'notSent' });
};

/** One chain view's option window, its on-screen rows plus a margin of strikes (TEAL-429). */
export const OPTION_VIEW_WINDOW = 1024;

const sameSymbols = (a: readonly string[] | undefined, b: readonly string[]) =>
  a !== undefined && a.length === b.length && a.every((symbol, index) => symbol === b[index]);

/** Rust-only engine methods (not on BaseExchange) a mirror forwards whole. */
const RUST_FORWARDED_METHODS = [
  'fetchStpMode',
  'changeStpMode',
  'fetchOrderBook',
  'readPositions',
  'filledPartsDue',
  'coverFilledPart',
] as const;

/** A frame-fed mirror signs and sends these itself; everything else still goes to the account's data source. */
const FRAME_FED_WRITES: ReadonlySet<string> = new Set([
  'placeOrder',
  'placeOrders',
  'placeOrderWithClientOrderId',
  'updateOrder',
  'cancelOrders',
  'cancelSymbolOrders',
  'cancelAllOrders',
  'nuke',
  'nukePositions',
  'nukeOrders',
  'setLeverage',
  'setAllLeverage',
  'changeMarginType',
  'changePositionMode',
  'changeStpMode',
  'changeAccountTier',
  'scheduleCancel',
  // A read, but only the engine that sends the covers knows which are due.
  'filledPartsDue',
  'coverFilledPart',
]);

/**
 * The hosted server answers `fetchOrders`/`fetchPositions` with its engine's
 * snapshot frame, so the rows come from the same FrameStore as the worker's,
 * native-unit extras and NaN handling included. A worker's rows pass through.
 */
const rowsFromAccountFrame = (method: string, result: unknown, symbols: unknown): unknown => {
  const frame = (result as { accountFrame?: unknown } | null | undefined)?.accountFrame;
  if ((method !== 'fetchOrders' && method !== 'fetchPositions') || typeof frame !== 'string') return result;
  const bytes = Uint8Array.from(atob(frame), (char) => char.charCodeAt(0));
  const store = new FrameStore();
  store.apply(new Frame(bytes.buffer));
  const rows: ReadonlyArray<{ symbol: string }> = method === 'fetchOrders' ? store.orders : store.positions;
  return Array.isArray(symbols) ? rows.filter((row) => symbols.includes(row.symbol)) : rows;
};
const MULTI_COMMAND_WAIT_FACTOR = 5;
/** Engine ops safe to delay until the engine exists; anything unlisted is treated as a write. */
const COLD_START_READS = /^(fetch|find|refresh)/;
/**
 * Reads whose transport failure is reported with a `transient_read_op` tag, for the host
 * sink to demote (EGZ). A closed list: any other op, or a refusal with no op, is untagged.
 */
const TRANSIENT_READ_OPS: ReadonlySet<string> = new Set([
  'fetchCandles',
  'fetchFills',
  'fetchOrderHistory',
  'fetchIncome',
  'fetchClosedPositions',
  'fetchClosedPnl',
  'fetchBalanceInfo',
  'fetchAccountGreeks',
  'fetchOptionChain',
  'fetchOptionChains',
  'refreshMarkets',
]);
/**
 * A listed read whose tunnel socket closed before any answer (TEAL-820, EVS): one close fails
 * every read in flight on it, so the read is sent once more on the reconnected tunnel.
 * Only the host's untyped transport text, classified network with no venue evidence, qualifies;
 * an error whose fields cannot be read safely does not.
 */
const isReadLostToDisconnect = (op: string, error: unknown): boolean => {
  if (!TRANSIENT_READ_OPS.has(op)) return false;
  try {
    const classified = classifiedError(error);
    return (
      classified?.kind === 'network' &&
      classified.venueCode === undefined &&
      isTransportFailure(classified) &&
      (error as { message?: unknown }).message === 'HTTP transport request failed (cause: disconnect)'
    );
  } catch {
    return false;
  }
};
/** A resend with less of its caller's wait left than this cannot outlast a tunnel reconnect. */
const DISCONNECT_RESEND_MIN_MS = 1_000;
const RESEND_EXPIRED = Symbol('disconnect resend expired');
/** How long a write may queue for startup; it must not outlive its caller's wait. */
// Same text as the native V1_ROUTE_RETIRED refusal: Aster serves no V1 order routes.
const ASTER_V1_RETIRED =
  'Aster no longer serves V1 API key order routes: create an Aster V3 API wallet key and update this account';
const STARTUP_WRITE_WAIT_MS = 30_000;
/** How long a worker read may wait while the account loads, matching the write refusal. */
const STARTUP_READ_WAIT_MS = 30_000;
/** Static texts: web Sentry grouping keys on them, one issue per venue (TEALSTREET-NEXT-EGH). */
export const PAGE_MARKETS_LOADING = 'Not sent: market details are still loading. Try again in a moment.';
/**
 * How long a page cancel or amend waits for the page engine to take its source's orders
 * before sending anyway, for the engine to answer (TEAL-290).
 */
export const PAGE_ORDERS_WAIT_MS = 10_000;
/** Static text, like PAGE_MARKETS_LOADING: an amend the page orders wait could not clear. */
export const PAGE_ORDERS_LOADING =
  "Not sent: open orders are still loading, so the order wasn't changed. Try again in a moment.";
/**
 * Page writes that find their target in the page engine's orders. A symbol cancel names
 * no order, and a nuke sends one per symbol, so it never waits.
 */
/** Refused until orders are re-read; nothing was sent, and the placement's caller reports or repeats it. */
const isOrderFenced = (error: unknown): boolean =>
  (error as { causeCode?: unknown } | null | undefined)?.causeCode === 'ORDER_FENCED';
const PAGE_ORDER_WRITES: ReadonlySet<string> = new Set(['updateOrder', 'cancelOrders']);
/** Engine ops that can change a page engine's restart state (BingX bracket links, TEAL-501). */
const RESTART_STATE_OPS: ReadonlySet<string> = new Set([
  'placeOrders',
  'amendOrder',
  'amendOrderWithSymbol',
  'cancelOrders',
  'cancelOrdersWithSymbols',
  'cancelSymbolOrders',
  'cancelAccountOrders',
  'cancelVisibleOrder',
]);
export const PAGE_MARKETS_MISSING =
  "Market details did not load, so orders can't be sent. Reconnect the account to try again.";
/** After a write is refused for them, how long page markets may still arrive before that is an error. */
const PAGE_MARKETS_GIVE_UP_MS = 120_000;
const WORKER_CAPABILITY_RETRY_MS = 30_000;
const WORKER_BRIDGE_WAIT_MS = 30_000;
const WORKER_BRIDGE_POLL_MS = 25;
/** A page candle read stays well under the chart's 60 s hung-history verdict, end to end. */
const PAGE_CANDLE_MARKETS_WAIT_MS = 10_000;
/** A source still without markets this long after construction is stuck, not slow: rebuild it. */
const PAGE_CANDLE_MARKETS_STUCK_MS = 60_000;
/**
 * Outlasts the engine's 20 s candle request budget, which starts at issuance: an equal wait always
 * fired first and replaced the engine's timeout, naming the request stage, with a bare one (ED8).
 */
const PAGE_CANDLE_COMMAND_TIMEOUT_MS = 25_000;
/**
 * Consecutive candle read timeouts after which a source with markets is wedged, not slow: one is a
 * slow venue; a run of them kept one shared source failing every read for hours (ECB/ED8).
 */
const PAGE_CANDLE_WEDGED_TIMEOUTS = 2;
/**
 * The host's closed title for a read the shared Hyperliquid `/info` budget refused before sending
 * (`managed-http.mjs`). The source answered: a rebuild only adds discovery weight to that budget (EKR).
 */
const INFO_ADMISSION_REFUSAL = 'HTTP admission deadline expired';
/** One page candle source per realm and venue configuration, shared by every mirror (AGT-299). */
const pageCandleSources = new PageCandleSources<RustEngineExchange>();
/** Disposes the realm's shared page candle sources at once, including lingering ones. */
export const disposePageCandleSources = (): void => pageCandleSources.dispose();
const LOADED_SECTIONS = [
  [LOADED_FLAG.MARKETS, 'markets'],
  [LOADED_FLAG.TICKERS, 'tickers'],
  [LOADED_FLAG.ORDERS, 'orders'],
  [LOADED_FLAG.POSITIONS, 'positions'],
  [LOADED_FLAG.BALANCE, 'balance'],
] as const;

/** A source answers an orders ask on dispatch; its orders come in a later frame, within the refresh deadline. */
const SOURCE_ORDERS_FRAME_DEADLINE_MS = 30_000;

const sourceFrameHasOrders = (buffer: ArrayBuffer): boolean => {
  try {
    return Boolean(new Frame(buffer).orders());
  } catch {
    return false;
  }
};

/** For a frame the page engine missed: one too malformed to read may have carried orders. */
const sourceFrameMayHaveOrders = (buffer: ArrayBuffer): boolean => {
  try {
    return Boolean(new Frame(buffer).orders());
  } catch {
    return true;
  }
};

/** Frames whose clock samples estimate the data source's offset, and the change worth resetting it for. */
const SOURCE_CLOCK_SAMPLES = 20;
const SOURCE_CLOCK_STEP_MS = 25;

/** A nuke waits this long for stopped Rust chases to settle their cancels (the engine's bound). */
const NUKE_ALGO_STOP_MS = 10_000;
/** Past the engine's bound, a host that stopped advancing no longer holds the nuke. */
const NUKE_ALGO_STOP_GRACE_MS = 1_000;
// A host that failed before consuming its signer setup is rebuilt on a later call, after this backoff.
const HOST_RETRY_BASE_MS = 1_000;
const HOST_RETRY_MAX_MS = 30_000;
/** Algo ops held while the engine host starts; past this they are refused. */
const MAX_QUEUED_ALGO_OPS = 100;

type WorkerAdmission = ((method: string, args: unknown[]) => void) | undefined;

/** Store sections flush at the worker's store cadence. */
const STORE_FLUSH_MS = 250;
const SOCKET_HEALTH_SYNC_MS = 5_000;

/**
 * An exchange account run by the Rust engine. Venue I/O, parsing and state
 * live in wasm; each flush frame updates this exchange's store through
 * `FrameStore`, so the worker shell (chasers, TWAP, CLI, post-processors)
 * reads the same store it always has. Trading methods are engine commands.
 */
const VALIDATE_ACCOUNT_TIMEOUT_MS = 45_000;
const VALIDATE_ACCOUNT_TIMEOUT =
  'The exchange did not finish loading in time, so the key was not checked. Please try again.';

/** Engine events that say why an account is not loading. */
const LOAD_FAILURE_CODES = new Set([
  'request.failed',
  'auth.rejected',
  'rate_limited',
  'request.paused',
  'stream.unavailable',
]);

/** The failure's own words; the engine's retry line has none unless it carries a `reason`. */
const loadFailureReason = ({ message, fields }: EngineEvent): string | undefined => {
  if (fields?.retryScheduled !== true) return message || undefined;
  return typeof fields.reason === 'string' && fields.reason ? fields.reason : undefined;
};

export class RustEngineExchange extends BaseExchange {
  private readonly sourceWorkerCall: typeof this.callMethodInWorker;
  private workerOwnerSource?: () => { ownerId: string; generation: number } | undefined;

  /** Optional owner fencing; hosts without a binding retain legacy bridge dispatch behavior. */
  setWorkerOwner = (source: () => { ownerId: string; generation: number } | undefined): void => {
    if (typeof source !== 'function') throw new TypeError('Worker owner source must be a function');
    this.workerOwnerSource = source;
  };

  private accountDataSource?: AccountDataSource;

  /** For a host whose connection can go silent: writes priced or sized from old data are refused `notSent`. */
  setAccountDataSource = (source: AccountDataSource): void => {
    this.accountDataSource = source;
  };

  // A per-account OKX sub-broker code prefixes minted IDs as the engine's `tag` does.
  protected readonly clientOrderIdRule = (() => {
    const rule = clientOrderIdRules[this.name];
    const brokerCode = this.options.extra?.okxBrokerId;
    if (isValidOkxBrokerCode(brokerCode) && (rule === okxClientOrderIdRule || rule === okxSpotClientOrderIdRule)) {
      return okxClientOrderIdRuleFor(brokerCode, rule === okxSpotClientOrderIdRule);
    }
    return rule;
  })();
  private readonly defaultHistoricalPositions = (this as BaseExchange).fetchHistoricalPositions;
  private host?: EngineHostType;
  private readReconnectDiagnostics?: ReturnType<typeof createEngineTransport>['reconnectDiagnostics'];
  private engineNow = (): number => virtualClock.getCurrentTimeMs();
  private utcNow = (): number => virtualClock.getCurrentTimeMs();
  private engineFailure?: Error;
  private acceptingNewOrders = true;
  private publicFeedDisabled = false;
  /** Why a start that never finishes has not: a venue answer is not a slow connection. */
  lastReadFailure?: string;
  /** The last reason the venue or the connection gave for not loading, reads that ran out of time included. */
  private lastLoadFailure?: string;
  private lastHttpFailure?: string;
  /** When startup last finished a read it had not finished before, on `performance.now()`. */
  lastNewReadAt?: number;
  private startupLoaded = false;
  lastFailedPrivateReadKind?: FailedPrivateReadKind;

  /** From the frames, not the once-only startup event: a late tab and a promoted account read it right. */
  get bitgetAccountMode() {
    return this.name.startsWith('bitget') ? this.store.bitgetAccountMode : undefined;
  }

  /**
   * Open positions `store.positions` does not list, because the listed one has their ID (`secondPositionOf`):
   * OKX holds cross and isolated apart (TEAL-1317). No stop, close or Auto SL of ours acts on them.
   */
  get secondPositions(): readonly SecondPosition[] {
    return this.name.startsWith('okx') ? this.store.secondPositions : [];
  }
  /** False on OKX while the engine can't say whether there is a second position: then there may be one. */
  get secondPositionsKnown(): boolean {
    return !this.name.startsWith('okx') || this.store.secondPositionsKnown;
  }

  private nativeStartupTags: Record<string, string> = {};
  private nativeStartupSampleAt?: number;
  private httpStartupDiagnostics?: () => Record<string, string>;
  private invalidateInfoCatalogue?: () => void;
  get startupDiagnostics(): Record<string, string> {
    return {
      ...this.nativeStartupTags,
      ...(this.nativeStartupSampleAt === undefined
        ? {}
        : { startup_native_sample_age_ms: String(Math.max(0, Date.now() - this.nativeStartupSampleAt)) }),
      ...(this.lastFailedPrivateReadKind
        ? { startup_last_failed_private_read_kind: this.lastFailedPrivateReadKind }
        : {}),
      ...this.httpStartupDiagnostics?.(),
    };
  }

  /** A native trap is terminal for this instance, including after disposal. */
  get isEngineDead(): boolean {
    return this.engineFailure !== undefined;
  }

  get publicFeedMode(): 'direct' | 'disabled' | 'shared' {
    if (this.options.publicFeed?.mode === 'shared' || this.usesInProcessPublicData) return 'shared';
    // exchange-server keys its shared source by venue only, so testnet runs its own feed.
    if (this.options.externalPublicData?.type === 'in-process' && this.options.testnet) return 'direct';
    return this.publicFeedDisabled || this.isPrivateOnly ? 'disabled' : (this.options.publicFeed?.mode ?? 'direct');
  }

  private get usesInProcessPublicData() {
    return this.options.externalPublicData?.type === 'in-process' && !this.options.testnet;
  }

  override disablePublicWebsockets(): void {
    if (this.hasStarted) throw new Error('Disable Rust public sockets before startup');
    this.publicFeedDisabled = true;
  }
  private sharedPublicFeed?: RustPublicFeedClient;
  /** Each chain view's option window, by view (TEAL-429). */
  private readonly optionViews = new Map<string, readonly string[]>();
  /** What the host reads, once it has said; until then the engine streams every ticker. */
  private declaredTickers?: readonly string[] | 'all';
  /** Under `'all'`, the symbols that need a live price. */
  private visibleTickers: readonly string[] = [];
  /** The trader's builder rate once a host names one; null while it does not know it. */
  private declaredBuilderFeeBps?: number | null;
  private accountTickers: readonly string[] = [];
  private receiptTickers: readonly string[] = [];
  private stopAccountTickers?: () => void;
  /** The held and working options last named to the shared public feed. */
  private sharedHeldOptions: readonly string[] = [];
  private stopSharedHeldOptions?: () => void;
  private signingHost = (): Pick<
    EngineHostType,
    'hostedSigning' | 'hostedJoinProof' | 'hostedWalletSigning' | 'hostedSigningClock' | 'coinbaseSigningMetadata'
  > & { assertCurrent(): void } => {
    const host = this.host;
    if (!host) throw this.pageWriterUnavailable('signing');
    const assertCurrent = () => {
      if (this.isDelegatedMirror || this.isDisposed || this.host !== host) throw this.pageWriterUnavailable('signing');
    };
    return {
      assertCurrent,
      hostedSigning: async (input) => {
        assertCurrent();
        const result = await host.hostedSigning(input);
        assertCurrent();
        return result;
      },
      hostedJoinProof: async (input) => {
        assertCurrent();
        const result = await host.hostedJoinProof(input).catch((error: unknown) => {
          throw engineError(error);
        });
        assertCurrent();
        return result;
      },
      hostedWalletSigning: (input) => {
        assertCurrent();
        return host.hostedWalletSigning(input);
      },
      hostedSigningClock: () => {
        assertCurrent();
        return host.hostedSigningClock();
      },
      coinbaseSigningMetadata: () => {
        assertCurrent();
        return host.coinbaseSigningMetadata();
      },
    };
  };
  signJoinProof = async (requestJson: string): Promise<JoinProofResponse> => {
    const admitted = this.captureWorkerAdmission();
    admitted?.('signJoinProof', []);
    if (!this.bridgeConstruction.dispatchSigning || this.isDelegatedMirror || this.isDisposed)
      throw this.pageWriterUnavailable('signing');
    const initialization = this.ensureSigningHost();
    await initialization;
    admitted?.('signJoinProof', []);
    if (this.hostInitialization !== initialization) throw this.pageWriterUnavailable('signing');
    const host = this.signingHost();
    const result = await host.hostedJoinProof(requestJson);
    host.assertCurrent();
    admitted?.('signJoinProof', []);
    if (this.hostInitialization !== initialization) throw this.pageWriterUnavailable('signing');
    return result;
  };
  override signHttpRequest = async (request: RemoteSignerRequest): Promise<RemoteSignerResponse> => {
    if (this.bridgeConstruction.dispatchSigning) {
      try {
        await this.ensureSigningHost();
        if (this.isDelegatedMirror) throw this.pageWriterUnavailable('signing');
        const host = this.signingHost();
        const result = await signHostedHttp(
          this.name,
          this.engineOptions,
          Boolean(this.signerSetup?.primaryComplete),
          host,
          request,
        );
        host.assertCurrent();
        return result;
      } catch {
        return { id: request.id, error: 'This request couldn’t be signed' };
      }
    }
    return { id: request.id, error: 'This version doesn’t support signing requests on the server' };
  };

  override signWsAuth = async (request: RemoteSignerRequest): Promise<RemoteSignerResponse> => {
    if (this.bridgeConstruction.dispatchSigning) {
      try {
        await this.ensureSigningHost();
        if (this.isDelegatedMirror) throw this.pageWriterUnavailable('signing');
        const host = this.signingHost();
        const result = await signHostedWsAuth(host, request);
        host.assertCurrent();
        return result;
      } catch {
        return { id: request.id, error: 'The account connection couldn’t be signed in' };
      }
    }
    return { id: request.id, error: 'This version doesn’t support signing in to the account on the server' };
  };
  private stopInProcessFeed?: () => void;
  private requestSharedSnapshot = false;
  private sharedNativeSymbols = new Set<string>();
  private sharedValidatedMarkets?: FrameStore['markets'];
  private sharedPublicReady = false;
  private nativeLoaded = 0;
  /** A mirror's credential-free source for chart history; its reads are bounded. */
  private pageCandleSource = false;
  private readonly commandTimeoutMs: number;
  private readonly bridgeConstruction: EngineBridgeConstruction;
  private publicDemandReady = false;
  private readonly publicFeedObservers = new Set<{
    updated(catalogChanged: boolean): void;
    diagnostics?(frame: Frame): void;
    closed(): void;
  }>();

  /** Public providers observe applied native ticker frames, without replacing onFrame. */
  observePublicFeed(observer: {
    updated(catalogChanged: boolean): void;
    diagnostics?(frame: Frame): void;
    closed(): void;
  }): () => void {
    this.publicFeedObservers.add(observer);
    return () => {
      this.publicFeedObservers.delete(observer);
    };
  }
  private hostInitialization?: Promise<void>;
  /** Set while createHost awaits the engine module and the clock, before any signer setup is consumed. */
  private hostLoading = false;
  private hostRetry?: { attempts: number; notBefore: number; error: unknown };
  private startup?: Promise<void>;
  private stopTimeSync?: () => void;
  private startupState: 'idle' | 'pending' | 'ready' | 'failed' = 'idle';
  private startupFailure?: Error;
  private readonly attemptedPlacementSymbols = new Set<string>();
  private readonly startupWaiters = new Set<() => void>();
  private flushTimers: Array<ReturnType<typeof setInterval>> = [];
  private socketHealthTimer?: ReturnType<typeof setTimeout>;
  private referrerTimer?: ReturnType<typeof setTimeout>;
  private socketHealthClock?: () => number;
  private privateSocketInitialized = false;
  private readonly bookListeners = new Map<string, Map<number, (book: OrderBook) => void>>();
  private nextBookListenerId = 0;
  private readonly candleListeners = new Map<string, Set<(candle: Candle) => void>>();
  private readonly feedBookListeners = new Set<(book: OrderBook) => void>();
  private readonly feedCandleListeners = new Set<(candle: Candle) => void>();

  /**
   * Receives each frame after this exchange has applied it. When the worker
   * forwards frames to a main thread that reads them, book and candle
   * listeners here stay silent: main decodes those from the frame itself.
   */
  /** `snapshot`: the frame is a full baseline, so a frame-fed consumer resets before applying it. */
  onFrame?: (frame: ArrayBuffer, snapshot?: boolean) => void;
  /**
   * Whether the `onFrame` consumer decodes books and candles from the frames
   * itself (a main thread applying worker frames), so listeners here stay quiet.
   * A frame-fed page engine ingests only account sections: forwarding to it
   * keeps books and candles flowing to this exchange's own listeners.
   */
  framesCarryMarketData = true;

  private get frameConsumerDecodesMarketData(): boolean {
    return Boolean(this.onFrame) && this.framesCarryMarketData;
  }

  /**
   * A main-thread mirror whose family supports it runs its own engine fed by the
   * account's data source (`ingestSourceFrame`): that engine's frames are the UI
   * store, and it signs and sends manual writes itself. Others stay plain mirrors.
   */
  readonly frameFedReady: Promise<boolean>;
  private frameFed = false;
  private pageMarketsLoaded = false;
  /** Whether the page engine holds its source's orders, once its own frames have said. */
  private pageOrdersLoaded?: boolean;
  /** When a write was first refused for missing page markets; cleared once they arrive. */
  private pageMarketsLateSince?: number;
  private frameFedSettled = false;
  private pageWriteSupported?: boolean;
  private pageEngineProblem?: PageEngineFailure;
  private frameFedEngine = false;
  /** This page engine's account scope for restart state; undefined keeps none. */
  private restartScope?: string;
  private restartStateSaved?: string;
  /** Why the last save failed, so one HTTP handoff or full storage is logged once. */
  private restartSaveError?: string;
  private restartRestore?: RestartRestore & { at: number };
  /** What this page engine's unanswered orders hold, for the engine that replaces it. */
  private heldOrdersKeeper?: HeldOrdersKeeper;
  private heldSnapshotTimer?: ReturnType<typeof setTimeout>;
  private sourceBaseline = false;
  /** The page write engine's own baseline: it takes frames the UI rejected for display (TEAL-290). */
  private pageBaseline = false;
  /** The page engine skipped a source frame carrying orders: they are stale until a snapshot. */
  private pageOrdersStale = false;
  private pageBulkCancels = 0;
  private visibleCancelRunning = false;
  private visibleCancels = new Map<string, { order: Order; assertCurrent: () => void }>();
  /** Recent (source write time - arrival) samples, and the offset last handed to the engine. */
  private sourceClockSamples: number[] = [];
  private sourceClockOffset?: number;
  get isFrameFed(): boolean {
    return this.isWorkerMirror;
  }
  private stopPollingConfig?: () => void;
  private pollingPolicy?: { scale: number | null; ceiling?: number; promise?: Promise<void> };
  private syncingAccountState = false;
  private warnIgnoredCoinbaseReadOptions = false;
  private readonly accountAuthStreaks = new Uint8Array(10);
  fetchFillsForOrderIds?: (ids: string[]) => Promise<Map<string, number>>;
  /** Lighter: switch the account tier; the engine re-reads limits afterwards. */
  changeAccountTier?: (tier: LighterAccountTier) => Promise<void>;
  /** Lighter: the engine's cached account tier, when known. */
  fetchAccountTier?: () => Promise<LighterAccountTier | undefined>;

  override loadCapabilities = async (): Promise<ExchangeCapabilities> => {
    // A main-thread mirror asks the worker's engine rather than building its own.
    if (this.isWorkerMirror || (this.routesToWorker && !this.host)) await this.loadWorkerCapabilities();
    else await this.ensureHost();
    return this.capabilities;
  };

  /** Worker side of `loadCapabilities` for a main-thread mirror. */
  fetchEngineCapabilities = async (): Promise<EngineCapabilities | undefined> => {
    if (this.isWorkerMirror) {
      await this.loadWorkerCapabilities();
      return this.capabilityRecord;
    }
    await this.ensureHost();
    return this.capabilityRecord;
  };

  private workerCapabilities?: Promise<void>;
  private readonly helperCapabilities: Readonly<EngineHelperCapabilities>;
  private workerCapabilityRetryAt = 0;
  private stopWorkerCapabilitySync?: () => void;

  private loadWorkerCapabilities = (): Promise<void> =>
    (this.workerCapabilities ??= this.callWorker('fetchEngineCapabilities').then(
      (record) => {
        if (record && !this.capabilityRecord && !this.isDisposed)
          this.adoptEngineCapabilities(record as EngineCapabilities);
      },
      (error: unknown) => {
        this.workerCapabilities = undefined;
        this.workerCapabilityRetryAt = Date.now() + WORKER_CAPABILITY_RETRY_MS;
        throw error;
      },
    ));

  // A mirror learns capability-defined methods (Lighter tiers, history axes) once the worker has loaded.
  private syncWorkerCapabilities = () => {
    if (this.capabilityRecord || this.host || this.workerCapabilities || this.isDisposed) return;
    if (!this.store.loaded.markets || !this.routesToWorker || Date.now() < this.workerCapabilityRetryAt) return;
    void this.loadWorkerCapabilities().catch(() => {
      /* Retried on a later store update; explicit loadCapabilities callers see the failure. */
    });
  };

  /** What the venue answers, as its engine reports it; unknown until the engine exists. */
  get engineCapabilities(): EngineCapabilities | undefined {
    return this.capabilityRecord;
  }
  private capabilityRecord?: EngineCapabilities;
  /** The fields whose value only a newer server knows. */
  private readonly unknownCapabilities = new Set<string>();

  /** Why `method` can't be read, if the server describes it in a way this build does not know. */
  private readTooNew(method: string): ExchangeError | undefined {
    if (method === 'fetchHistoricalFills' && this.unknownCapabilities.has('fillHistoryTime'))
      return olderThanServer('Past fills were');
    if (method === 'fetchAccountGreeks' && this.unknownCapabilities.has('accountGreeks'))
      return olderThanServer('Account greeks were');
    return undefined;
  }

  override get capabilities() {
    const answers = super.capabilities;
    // An engine without the option record (one that predates it) answers no option read.
    const options = this.capabilityRecord?.optionCapabilities;
    if (!options?.chain) {
      answers.optionChain = false;
      answers.optionChains = false;
    }
    if (options?.accountGreeks !== 'venue') answers.accountGreeks = false;
    return { ...this.capabilityRecord, ...answers };
  }

  /** Venue-specific answers wait for the engine rather than guessing from the base contract. */
  private requireCapabilities(method: string): EngineCapabilities {
    if (this.capabilityRecord) return this.capabilityRecord;
    return this.capabilitiesUnavailable(method);
  }

  private capabilitiesUnavailable(method: string, startupFailed = false): never {
    const message = startupFailed
      ? `${this.name}.${method}: exchange has not started because startup failed; reconnect before calling ${method}.`
      : `${this.name}.${method}: exchange has not started; call start() or loadCapabilities() first.`;
    const error =
      (!startupFailed && this.engineFailure) ||
      new ExchangeError(message, { message, kind: 'invalidInput', outcome: 'notSent' });
    const cause = this.engineFailure ?? this.startupFailure;
    if (startupFailed && cause) Object.defineProperty(error, 'cause', { value: cause, configurable: true });
    this.reportCommandError(error);
    throw error;
  }

  /** Preserve immediate dispatch after readiness; only a pending startup queues user calls. */
  private capabilitiesFor(method: string): EngineCapabilities | Promise<EngineCapabilities> {
    if (this.startupState === 'pending' && this.startup) {
      return this.startup.then(
        () => this.requireCapabilities(method),
        () => this.capabilitiesUnavailable(method, true),
      );
    }
    if (this.startupState === 'failed') return this.capabilitiesUnavailable(method, true);
    return this.requireCapabilities(method);
  }

  /** `capabilitiesFor` for a write: queued past the bound it is refused and can never send. */
  private writeCapabilitiesFor(method: string): EngineCapabilities | Promise<EngineCapabilities> {
    const startup = this.startup;
    if (this.startupState !== 'pending' || !startup) return this.capabilitiesFor(method);
    return new Promise<EngineCapabilities>((resolve, reject) => {
      // Whichever runs first clears the other, so the refusal and the send are exclusive.
      const timer = setTimeout(() => {
        const message = `${this.name} ${method} was not sent: the account did not load within ${
          this.startupWriteWaitMs / 1000
        }s. Retry once it loads.`;
        const error = new ExchangeError(message, { message, kind: 'timeout', outcome: 'notSent' });
        settled = true;
        this.reportCommandError(error);
        reject(error);
      }, this.startupWriteWaitMs);
      let settled = false;
      const finish = (answer: () => EngineCapabilities) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        try {
          resolve(answer());
        } catch (error) {
          reject(error);
        }
      };
      startup.then(
        () => finish(() => this.requireCapabilities(method)),
        () => finish(() => this.capabilitiesUnavailable(method, true)),
      );
    });
  }

  private get startupWriteWaitMs(): number {
    return Math.min(STARTUP_WRITE_WAIT_MS, this.commandTimeoutMs);
  }

  // History axes the engine lacks take the branded base fallbacks, which
  // `exchange.capabilities` reports absent. A main-thread mirror adopts the
  // record from the worker's snapshot frame; the record never changes.
  protected override adoptEngineCapabilities(
    capabilities: EngineCapabilities,
    unknown: ReadonlyArray<{ field: string; value: number }> = [],
  ) {
    if (this.capabilityRecord) return;
    this.capabilityRecord = capabilities;
    // A frame numbers what it could not read; a JSON record only names the field.
    const numbers = new Map(unknown.map(({ field, value }) => [field, value]));
    for (const field of new Set([...numbers.keys(), ...unknownCapabilityFields(capabilities)])) {
      this.unknownCapabilities.add(field);
      const number = numbers.has(field) ? ` (${numbers.get(field)})` : '';
      this.log(`The server's ${field}${number} is newer than this app, which can't use it`, LogSeverity.Warning);
    }
    if (!capabilities.fillHistory)
      this.fetchHistoricalFills = markBaseCapabilityFallback('fetchHistoricalFills', async () => []);
    if (!capabilities.orderHistory)
      this.fetchHistoricalOrders = markBaseCapabilityFallback('fetchHistoricalOrders', async () => []);
    if (!capabilities.incomeHistory) {
      this.fetchIncomeHistory = markBaseCapabilityFallback('fetchIncomeHistory', async () => []);
      this.fetchIncomeHistoryRange = markBaseCapabilityFallback('fetchIncomeHistoryRange', async () => []);
    }
    // Fill lookups serve the worker's chasers; a mirror has no engine to ask.
    if (capabilities.fillsByOrderId && !this.isWorkerMirror) this.fetchFillsForOrderIds = this.fetchFilledQuantities;
    if (capabilities.accountTier) {
      this.changeAccountTier = async (tier: LighterAccountTier) => {
        const change = async () => {
          await this.command<null>({ op: 'setAccountTier', tier });
          this.host?.flush();
        };
        if (this.routesToWorker && !this.frameFed) {
          if (this.isWorkerMirror) return this.withPageWriter('changeAccountTier', [tier], change);
          await this.callWorker('changeAccountTier', tier);
          return;
        }
        await change();
      };
      this.fetchAccountTier = async () => {
        if (this.routesToWorker) return (await this.callWorker('fetchAccountTier')) as LighterAccountTier | undefined;
        return (await this.command<LighterAccountTier | null>({ op: 'fetchAccountTier' })) ?? undefined;
      };
    }
    if (capabilities.closedPositions) this.fetchClosedPnl = this.fetchReportedClosedPnl;
  }

  private fetchFilledQuantities = async (ids: string[]) => {
    const quantities = new Map<string, number>();
    for (const id of new Set(ids)) {
      const fills = await this.command<Execution[]>(
        { op: 'fetchFills', orderId: id, from: 0, limit: 1000 },
        { report: false },
      );
      for (const fill of fills) {
        if (fill.orderId === id) quantities.set(id, (quantities.get(id) ?? 0) + fill.qty);
      }
    }
    return quantities;
  };

  constructor(exchangeName: ExchangeName, options: ExchangeOptions, store: FrameStore) {
    assertBetaVenue(exchangeName);
    options = snapshotDelegatedSigningOptions(exchangeName, options);
    assertBetaAccount(exchangeName, options);
    const accountOptions = withoutDelegatedSigningSnapshot(options);
    const bridgeConstruction = deriveBridgeConstruction(exchangeName, options);
    // Coinbase drops its read egress with the key, as it always has (secondaryReadKeys.ts).
    if (
      !SECONDARY_READ_KEYS_ENABLED &&
      bridgeConstruction.primaryCredentialsOnly &&
      [options.secondary_key, options.secondary_secret, options.secondary_passphrase].some((v) => v !== undefined)
    ) {
      const { secondaryProxyUrl: _readProxy, ...primaryOnly } = options;
      options = primaryOnly;
    }
    options = withSecondaryReadKeyPolicy(options);
    const coinbaseReadOptions = bridgeConstruction.primaryCredentialsOnly
      ? [options.secondary_key, options.secondary_secret, options.secondary_passphrase]
      : [];
    // Empty saved fields are stripped too, but only an actual read key is worth a warning.
    const ignoredCoinbaseReadOptions = coinbaseReadOptions.some(Boolean);
    if (coinbaseReadOptions.some((value) => value !== undefined)) {
      // The native JWT signer uses primary credentials; its egress must use the same account policy.
      const {
        secondary_key: _readKey,
        secondary_secret: _readSecret,
        secondary_passphrase: _readPassphrase,
        secondaryProxyUrl: _readProxy,
        ...effectiveOptions
      } = options;
      options = effectiveOptions;
    }
    const lighterL1Address =
      deriveSignerSetupMapping(exchangeName) === 'lighter' && typeof options.key === 'string'
        ? options.key.match(/0x[0-9a-fA-F]{40}(?![0-9a-fA-F])/)?.[0]
        : undefined;
    if (options.localSigner !== undefined && !bridgeConstruction.dispatchSigning) {
      const message = 'Local signer setup is not supported for this Rust venue yet';
      throw new ExchangeError(message, { message, kind: 'unsupported', outcome: 'notSent' });
    }
    const delegatedPolicy = deriveRemoteSigningPolicy(exchangeName);
    const delegatedMode = selectDelegatedSigningMode(options);
    const delegated = delegatedPolicy?.enabled === true && delegatedMode !== undefined;
    // A setup refusal surfaces at start(), where callers route its message.
    let aster: ReturnType<typeof mapAsterDEXSignerSetup> | undefined;
    let setupError: ExchangeError | undefined;
    const agentMapping = deriveSignerSetupMapping(exchangeName);
    const agentWallet = agentMapping === 'hyperliquid' || agentMapping === 'txflow';
    const agentAccount = options.key;
    let agentSetup: ExchangeOptions | undefined;
    if (bridgeConstruction.dispatchSigning && !delegated && agentWallet) {
      try {
        agentSetup = mapHyperliquidSignerSetup(options, exchangeMetadata[agentMapping].prettyName);
      } catch (error) {
        if (!(error instanceof ExchangeError)) throw error;
        setupError = error;
      }
    }
    let paradexSetup: ExchangeOptions | undefined;
    if (bridgeConstruction.dispatchSigning && !delegated && deriveSignerSetupMapping(exchangeName) === 'paradex') {
      try {
        paradexSetup = mapParadexSignerSetup(options);
      } catch (error) {
        if (!(error instanceof ExchangeError)) throw error;
        setupError = error;
      }
    }
    if (bridgeConstruction.dispatchSigning && deriveSignerSetupMapping(exchangeName) === 'asterdex') {
      try {
        aster = mapAsterDEXSignerSetup(options);
      } catch (error) {
        if (!(error instanceof ExchangeError)) throw error;
        setupError = error;
      }
    }
    const signerSetup =
      bridgeConstruction.dispatchSigning && !setupError
        ? delegated
          ? new DelegatedSignerSetup(
              exchangeName,
              deriveSignerSetupMapping(exchangeName) === 'mexc' ? mapMEXCSignerSetup(options) : options,
            )
          : aster
            ? new LocalSignerSetup(
                aster.setupOptions,
                deriveSignerSetupPolicy(exchangeName),
                aster.secondarySigningFromPrimary,
              )
            : deriveSignerSetupMapping(exchangeName) === 'apexomni'
              ? new LocalSignerSetup(
                  options,
                  deriveSignerSetupPolicy(exchangeName),
                  false,
                  options.omniKeySeed || undefined,
                )
              : new LocalSignerSetup(
                  agentSetup ??
                    paradexSetup ??
                    (deriveSignerSetupMapping(exchangeName) === 'mexc' ? mapMEXCSignerSetup(options) : options),
                  deriveSignerSetupPolicy(exchangeName),
                )
        : undefined;
    const signingMode = signerSetup
      ? derivePublicMode(
          exchangeName,
          options,
          undefined,
          agentWallet
            ? { key: Boolean(agentAccount), secret: signerSetup.credentialPresence.secret }
            : signerSetup.credentialPresence,
        )
      : undefined;
    if (
      signingMode &&
      !signingMode.publicDataOnly &&
      delegatedMode === 'payload' &&
      delegatedPolicy &&
      !delegatedPolicy.payloadSupported
    ) {
      signerSetup?.dispose();
      const message = 'This Rust account has no REST-only PayloadSigner lifecycle';
      throw new ExchangeError(message, { message, kind: 'unsupported', outcome: 'notSent' });
    }
    options = withoutDelegatedSigningSnapshot(options);
    if (signerSetup || setupError)
      options = delegated ? withoutDelegatedSigning(options) : withoutSigningCredentials(options);
    // A declared public `key` (an address the engine reads) stays; only `secret` signs.
    const keepsKey = agentWallet || bridgeConstruction.publicKey === true;
    if (keepsKey && (signerSetup || setupError)) options = { ...options, key: agentAccount };
    const commandTimeoutMs = options.extra?.rustCommandTimeoutMs ?? DEFAULT_COMMAND_TIMEOUT_MS;
    if (!Number.isSafeInteger(commandTimeoutMs) || commandTimeoutMs <= 0 || commandTimeoutMs > 2_147_482_647) {
      signerSetup?.dispose();
      throw new Error('rustCommandTimeoutMs must be a positive integer no greater than 2147482647');
    }
    // The web forwards a mirror's options to the worker that owns the engine, so a
    // mirror keeps the account's own; its signing host uses the stripped copy.
    super(exchangeName, options.workerMirror === true ? accountOptions : options, store);
    this.engineOptions = options;
    this.bridgeConstruction = bridgeConstruction;
    this.signerSetup = signerSetup;
    this.asterPublicSetup = aster?.publicSetup;
    this.lighterL1Address = lighterL1Address;
    this.setupError = setupError;
    if (signerSetup instanceof DelegatedSignerSetup) {
      this.delegatedIntent = signerSetup.intent;
      this.delegatedUsesPayloadSigner = signerSetup.usesPayloadSigner;
    }
    if (signingMode) this.constructionRecord = { bridge: bridgeConstruction, ...signingMode };
    this.warnIgnoredCoinbaseReadOptions = ignoredCoinbaseReadOptions;
    this.commandTimeoutMs = commandTimeoutMs;
    // Handles satisfy the BaseWebSocket members callers read; venues own the sockets.
    const socket = (channel: RustSocketHandle['channel']) =>
      new RustSocketHandle(channel, this) as unknown as BaseWebSocket<any>;
    this.publicWebsocket = socket('public');
    this.businessWebsocket = socket('business');
    if (!this.isPublicDataOnly) this.privateWebsocket = socket('private');
    this.isSpot = bridgeConstruction.spot;
    this.isDemo = bridgeConstruction.demo;
    this.helperCapabilities = bridgeConstruction.helpers ?? {};
    if (this.helperCapabilities.resolveLeverageContext === true)
      this.resolveLeverageContext = this.resolvePhemexLeverageContext;
    this.on('activeTickerSymbols:changed', this.updateTickerSymbols);
    this.stopPollingConfig = subscribeTickIntervalMultipliers(this.updatePollingPolicy);
    this.forwardToWorker();
    if (this.isWorkerMirror) this.watchAlgoControls();
    if (this.isWorkerMirror) this.refuseOnMirror();
    this.frameFedReady = this.isWorkerMirror
      ? this.isPublicDataOnly
        ? Promise.resolve(true)
        : this.startFrameFed()
      : Promise.resolve(false);
    const frameFedSettled = () => {
      this.frameFedSettled = true;
    };
    this.frameFedReady.then(frameFedSettled, frameFedSettled);
    // Hosts that write through `callMethodInWorker` reach the frame-fed engine too.
    const viaWorker = this.callMethodInWorker;
    // Source dispatch must not re-enter the mirror's manual-write router.
    this.sourceWorkerCall = viaWorker;
    const members = this as unknown as Record<string, (...args: unknown[]) => Promise<unknown>>;
    this.callMethodInWorker = ((method: string, ...args: unknown[]) =>
      this.isWorkerMirror && FRAME_FED_WRITES.has(method)
        ? typeof members[method] === 'function'
          ? members[method](...args)
          : this.withPageWriter(method, args, () => Promise.reject(this.pageWriterUnavailable(method)))
        : method === 'fetchOHLCV'
          ? this.callCandleWorker(viaWorker, args)
          : (viaWorker as (m: string, ...a: unknown[]) => Promise<unknown>)(method, ...args)) as typeof viaWorker;
    this.stopWorkerCapabilitySync = this.store.subscribe(this.syncWorkerCapabilities);
  }

  override reconnect = () => {
    if (!this.isDisposed && classifiedError(this.startupFailure)?.causeCode === 'UNSUPPORTED_VENUE_ROUTE') {
      this.startupFailure = undefined;
      if (this.startupState !== 'ready') void this.trackStartup(this.completeStartup()).catch(() => undefined);
    }
    this.host?.reconnectRouteReads();
    this.getAllSockets().forEach((socket) => socket?.reconnect());
  };

  private algoControlWatch?: AlgoControlWatch;
  private seenEndsAccount?: string;

  /** Names the account (its hosted `accountName`) whose chase ends this tab remembers across reloads. */
  rememberSeenEndsFor(account: string) {
    this.seenEndsAccount = account;
  }

  /** The page clicks algo ops; only their account rows say they landed. */
  private watchAlgoControls() {
    const watch = new AlgoControlWatch({
      rows: () => this.store,
      subscribe: (listener) => this.store.subscribe(listener),
      resend: (op, data) => this.emitter.emit(op, data),
      tell: (message) => this.emitter.emit('error', message, { forceToast: true }),
      seen: tabSeenEnds(this.name, () => this.seenEndsAccount),
    });
    this.algoControlWatch = watch;
    for (const op of ALGO_CONTROL_OPS) this.on(op, (data: unknown, claim?: unknown) => watch.observe(op, data, claim));
    this.on('chaser:complete', (event?: ChaseEnd) => {
      if (event) watch.chaseCompleted(event);
    });
  }

  override fetchHistoricalPositions = async (opts: Parameters<BaseExchange['fetchHistoricalPositions']>[0]) => {
    if (this.routesToWorker && !this.host && !this.capabilityRecord) await this.loadWorkerCapabilities();
    const ready = this.capabilitiesFor('fetchHistoricalPositions');
    const capabilities = ready instanceof Promise ? await ready : ready;
    switch (capabilities.positionHistory) {
      case 'fillsAccount':
        return this.foldClosedPositionRecords(opts, { symbolScoped: false });
      case 'fillsSymbol':
        return this.foldClosedPositionRecords(opts, { symbolScoped: true });
      case 'bybit':
        return this.bybitJournal(opts, false);
      case 'bybitLifecycles':
        return this.bybitJournal(opts, true);
      case 'okx':
      case 'blofin':
      case 'bitunix':
        if (this.isPublicDataOnly) return [];
        return this.venueJournal(capabilities.positionHistory, opts);
      case 'wooOrders':
        return this.venueJournal(capabilities.positionHistory, opts);
      case 'unsupported':
      // A newer server's JSON record can carry a reader this build does not know.
      default:
        return this.defaultHistoricalPositions(opts);
    }
  };

  private venueJournal = (
    history: VenuePositionHistory,
    opts: Parameters<BaseExchange['fetchHistoricalPositions']>[0],
  ) =>
    buildVenuePositionRecords(
      history,
      {
        fetchClosedPositions: (range) => this.fetchClosedPositionRows(range, false),
        fetchHistoricalOrders: (range) => this.fetchHistoricalOrders(range),
      },
      { account: opts.account, from: opts.from, to: opts.to, markets: this.store, now: () => this.utcNow() },
    );

  get isPublicDataOnly(): boolean {
    return (
      this.constructionRecord?.publicDataOnly ??
      derivePublicMode(this.name, this.options, this.constructionRecord?.asterdexApiVersion).publicDataOnly
    );
  }

  private constructionRecord?: EngineConstruction;
  /** Options with signing material removed: everything that builds an engine reads these. */
  private readonly engineOptions: ExchangeOptions;
  private signerSetup?: SignerSetup;
  private delegatedIntent?: Readonly<{ remoteSigner: boolean; payloadSigner: boolean }>;
  private delegatedUsesPayloadSigner?: boolean;
  /** Resolved by trusted setup before credentials were stripped. */
  private asterPublicSetup?: AsterDEXPublicSetup;
  private lighterL1Address?: string;
  private setupError?: ExchangeError;

  private get asterApiVersion() {
    // Construction/getters are synchronous; WASM loads asynchronously on first use.
    return (
      this.constructionRecord?.asterdexApiVersion ??
      this.asterPublicSetup?.apiVersion ??
      resolveAsterDEXApiVersion(this.options)
    );
  }

  protected override get canSign(): boolean {
    return (
      this.constructionRecord?.canSign ??
      derivePublicMode(this.name, this.options, this.constructionRecord?.asterdexApiVersion).canSign
    );
  }
  /**
   * Streams the option rows one chain view shows (TEAL-429); an empty list closes the
   * view. Views count apart, so closing one never stops another's rows. A window keeps
   * its first {@link OPTION_VIEW_WINDOW} symbols. Held and working options stream
   * without a view; the rest of a chain is `fetchOptionChain`, never streamed.
   */
  setOptionInterest = (viewId: string, symbols: readonly string[]) => {
    const window = [...new Set(symbols.filter((symbol) => typeof symbol === 'string' && symbol.trim()))].slice(
      0,
      OPTION_VIEW_WINDOW,
    );
    if (window.length ? sameSymbols(this.optionViews.get(viewId), window) : !this.optionViews.has(viewId)) return;
    if (window.length) this.optionViews.set(viewId, window);
    else this.optionViews.delete(viewId);
    this.updateTickerSymbols();
  };

  /** Every open chain view's window, so a recovering worker can register them again. */
  getOptionInterest = (): Array<[viewId: string, symbols: readonly string[]]> => [...this.optionViews];

  /**
   * Streams tickers only for these symbols, beside whatever the account holds, works or
   * runs an algo on; `'all'` streams every market, for a host with a list of them open
   * (TEAL-943). Never called, every ticker streams. Bitget cannot afford to stream a whole
   * list: under `'all'` it streams `visible` and reads the other rows every 2 s, so name the
   * rows on screen and everything else that needs a live price. Only an engine that reads an
   * old price again before trading on it is told (`helpers.tickerInterest`: Bybit, Bitget);
   * every other venue streams what it did before, and options follow `setOptionInterest` and
   * active symbols. Returns whether the venue follows it.
   */
  setTickerInterest = (interest: readonly string[] | 'all', visible: readonly string[] = []): boolean => {
    const followed = this.helperCapabilities.tickerInterest === true;
    const clean = (symbols: readonly string[]) =>
      [...new Set(symbols.filter((symbol) => typeof symbol === 'string' && symbol.trim()))].sort();
    const next = interest === 'all' ? interest : clean(interest);
    const shown = interest === 'all' ? clean(visible) : [];
    // Sent every time: a worker that attached since the last call has not heard it.
    if (this.isWorkerMirror)
      this.emitter.emit('ui:state', {
        page: this.pageId,
        tickerInterest: next,
        ...(shown.length && { visibleTickers: shown }),
      });
    const previous = this.declaredTickers;
    const same = previous === next || (Array.isArray(previous) && next !== 'all' && sameSymbols(previous, next));
    if (same && sameSymbols(this.visibleTickers, shown)) return followed;
    this.declaredTickers = next;
    this.visibleTickers = shown;
    if (!followed) return false;
    this.watchAccountTickers();
    this.sendTickerInterest();
    return true;
  };

  /**
   * Reports every delivery of these tickers, equal prices included, to
   * `store.subscribeTickerReceipts`, and keeps them streaming whatever else is named.
   * An account on a shared public feed, or a hosted one, has no receipts yet: the engine says so
   * with an `engine-event` of code `ticker_receipts.unsupported`. No receipt means no price.
   */
  setTickerReceipts = (symbols: readonly string[]) => {
    const next = [...new Set(symbols.filter((symbol) => typeof symbol === 'string' && symbol.trim()))].sort();
    if (this.isWorkerMirror) this.emitter.emit('ui:state', { tickerReceipts: next });
    if (sameSymbols(this.receiptTickers, next)) return;
    this.receiptTickers = next;
    this.subscriptionCommand({ op: 'setTickerReceipts', symbols: next });
    if (this.getActiveTickerSymbols().length) this.updateTickerSymbols();
    this.sendTickerInterest();
  };

  /** What `setTickerReceipts` last named. */
  getTickerReceipts = (): readonly string[] => this.receiptTickers;

  /** What `setTickerInterest` last named; undefined while every ticker streams by default. */
  getTickerInterest = (): readonly string[] | 'all' | undefined => this.declaredTickers;

  /** Names this mirror to a worker that serves several pages, which streams what any of them reads. */
  private readonly pageId = uuid();

  /**
   * Whether `symbol`'s stored price may be old because its engine does not stream it: read it with
   * `fetchTicker` before sizing or pricing an order from it. Always false where every ticker streams.
   */
  isTickerStale = (symbol: string): boolean => {
    // A hosted account streams every ticker, and its server cannot read one on request.
    if (this.helperCapabilities.tickerInterest !== true || this.isDelegatedMirror) return false;
    // Another page on the same worker may have narrowed it, so this page's own list says nothing there.
    if (!this.routesToWorker && this.declaredTickers === undefined) return false;
    // Without a page engine only the worker can tell; it answers at once for a live price.
    if (this.routesToWorker && !this.frameFed) return true;
    return this.host?.tickerStale(symbol) ?? true;
  };

  /**
   * `symbol`'s current price: the stored row while its engine streams it, else one read from the
   * venue. Rejects when the price could not be read, so an old one is never returned as current.
   */
  fetchTicker = async (symbol: string): Promise<Ticker> => {
    if (this.isTickerStale(symbol)) {
      if (this.routesToWorker) return (await this.callWorker('fetchTicker', symbol)) as Ticker;
      await this.command({ op: 'readTicker', symbol }, { report: false });
      this.host?.flush();
    }
    const ticker = this.store.tickersBySymbol[symbol];
    if (!ticker) throw new Error(`There is no ${symbol} price on this account yet. Try again in a moment.`);
    return ticker;
  };

  /**
   * The rate this trader pays Tealstreet, for orders not yet being signed; `null` while the
   * host does not know it, and those orders carry no fee (TEAL-758). Never called, the venue's
   * standard fee applies. Lighter and AsterDEX only: other venues ignore it.
   */
  setBuilderFeeBps = (bps: number | null) => {
    if (builderFeeRateProtocol(this.name) === undefined) return;
    if (bps !== null && !isBuilderFeeBps(bps)) throw new Error(`${this.name} builder rate is out of range`);
    // As the engine: a failed read never clears a rate already known.
    const next = bps ?? this.declaredBuilderFeeBps ?? null;
    // Sent every time: a worker that attached since the last call has not heard it.
    if (this.isWorkerMirror) this.emitter.emit('ui:state', { builderFeeBps: next });
    if (next === this.declaredBuilderFeeBps) return;
    this.declaredBuilderFeeBps = next;
    this.subscriptionCommand({ op: 'setBuilderFee', bps: next });
  };

  private sendTickerInterest() {
    if (this.declaredTickers === undefined || this.helperCapabilities.tickerInterest !== true) return;
    const all = this.declaredTickers === 'all';
    const named = this.declaredTickers === 'all' ? this.visibleTickers : this.declaredTickers;
    const symbols = [...new Set([...named, ...this.accountTickers, ...this.receiptTickers])];
    this.subscriptionCommand({ op: 'setTickerInterest', symbols, ...(all && { all }) });
  }

  /** Algos live in the host, not the venue, so a TWAP between slices is known only here. */
  private watchAccountTickers() {
    if (this.stopAccountTickers || this.isDisposed) return;
    let seen: readonly unknown[] = [];
    const sync = () => {
      const { positions, orders, activeChasers, activeTWAPs } = this.store;
      const slices = [positions, orders, activeChasers, activeTWAPs];
      if (slices.every((slice, index) => slice === seen[index])) return;
      seen = slices;
      const symbols = new Set(this.heldSymbols());
      for (const chaser of activeChasers) if (!chaser.isStopped) symbols.add(chaser.symbol);
      for (const twap of activeTWAPs) if (twap.status !== 'completed' && !twap.markForCleanup) symbols.add(twap.symbol);
      const next = [...symbols].sort();
      if (sameSymbols(this.accountTickers, next)) return;
      this.accountTickers = next;
      this.sendTickerInterest();
    };
    this.stopAccountTickers = this.store.subscribe(sync);
    sync();
  }

  /** The active ticker symbols plus every view's option window; empty still means every ticker. */
  private activeTickers(): string[] {
    const symbols = new Set(this.getActiveTickerSymbols());
    for (const window of this.optionViews.values()) for (const symbol of window) symbols.add(symbol);
    // A set naming only options still means every other ticker, so a receipt must not narrow it.
    const markets = this.store.marketsBySymbol;
    if ([...symbols].some((symbol) => !markets[symbol]?.option))
      for (const symbol of this.receiptTickers) symbols.add(symbol);
    return [...symbols];
  }

  /** Symbols with a position or a live order. */
  private heldSymbols(): string[] {
    const held = new Set<string>();
    for (const position of this.store.positions) if (position.contracts !== 0) held.add(position.symbol);
    for (const order of this.store.orders)
      if (order.status !== OrderStatus.Closed && order.status !== OrderStatus.Canceled) held.add(order.symbol);
    return [...held].sort();
  }

  /** An account on the shared feed names its own held options: that engine holds nothing. */
  private heldOptions(): string[] {
    const markets = this.store.marketsBySymbol;
    return this.heldSymbols().filter((symbol) => markets[symbol]?.option);
  }

  private updateTickerSymbols = () => {
    const symbols = this.activeTickers();
    this.sharedPublicFeed?.send({
      op: 'tickerSymbols',
      symbols: [...new Set([...symbols, ...this.sharedHeldOptions])],
    });
    this.subscriptionCommand({ op: 'setTickerSymbols', symbols });
  };

  /** The shared feed's engine holds no positions, so this account names its own held options. */
  private watchSharedHeldOptions() {
    if (!this.sharedPublicFeed || !this.options.enableOptionMarkets || this.stopSharedHeldOptions) return;
    const sync = () => {
      const held = this.heldOptions();
      if (sameSymbols(this.sharedHeldOptions, held)) return;
      this.sharedHeldOptions = held;
      this.updateTickerSymbols();
    };
    this.stopSharedHeldOptions = this.store.subscribe(sync);
    sync();
  }

  override recordAuthFailure(): void {
    this.receiveAccountAuth({ credential: 'primary', scope: 'account', outcome: 'rejected' });
  }

  private authFailureNoted = false;
  /** One engine dispatch often reports a rejection twice (`auth.rejected` and `deactivate`). */
  private noteAuthFailure = () => {
    if (this.authFailureNoted) return;
    this.authFailureNoted = true;
    queueMicrotask(() => {
      this.authFailureNoted = false;
    });
    this.recordAuthFailure();
  };

  override recordAuthSuccess(): void {
    this.receiveAccountAuth({ credential: 'primary', scope: 'account', outcome: 'accepted' });
  }

  private receiveAccountAuth = ({ credential, scope, outcome }: AccountAuthResult): void => {
    if (this.isDisposed || this.engineFailure) return;
    const index =
      (credential === 'secondary' ? 5 : 0) + ['account', 'balance', 'orders', 'positions', 'settings'].indexOf(scope);
    // Reuse Base's cap for each context, then expose their maximum to its policy.
    this.accountAuthStreaks[index] = this.setAuthFailureStreak(
      outcome === 'accepted' ? 0 : this.accountAuthStreaks[index] + 1,
    );
    this.setAuthFailureStreak(Math.max(...this.accountAuthStreaks));
    this.updatePollingPolicy();
  };

  private syncPollingPolicy = (mode: 'startup' | 'background'): Promise<void> | undefined => {
    if (!this.host || this.isDisposed || this.engineFailure) return;
    const resolved = this.getTickInterval();
    if (resolved === undefined) return;
    // Venues keep their own reconcile cadences; the resolved tick (override,
    // server multiplier, auth backoff) scales them relative to the metadata tick.
    const reference = getExchangeMetadata(this._exchangeName).tickInterval;
    const scale = resolved === Number.POSITIVE_INFINITY ? null : reference ? resolved / reference : 1;
    // The resolved tick still bounds a slowdown (auth backoff and server multiplier
    // caps), unless a venue's native cadence is already slower.
    const ceiling = scale === null ? undefined : resolved;
    // Background policy has no user intent; the replacement applies its own policy.
    // Startup still requires delivery, and user commands retain their handoff fence.
    if (mode === 'background' && !this.algoOwnerCurrent(this.twapOwnerBinding)) return;
    if (this.pollingPolicy?.scale === scale && this.pollingPolicy.ceiling === ceiling)
      return this.pollingPolicy.promise;
    // Install before dispatch: native actions can synchronously change policy again.
    const policy: NonNullable<RustEngineExchange['pollingPolicy']> = { scale, ceiling };
    this.pollingPolicy = policy;
    policy.promise = this.command<void>({ op: 'setPollScale', scale, ...(ceiling !== undefined && { ceiling }) }).catch(
      (error) => {
        if (this.pollingPolicy === policy) this.pollingPolicy = undefined;
        throw error;
      },
    );
    return policy.promise;
  };

  private updatePollingPolicy = (): void => {
    void this.syncPollingPolicy('background')?.catch(() => {
      /* command() owns error reporting; the next check can retry. */
    });
  };

  /** Startup is single-use; metadata factories can replace an already-started instance. */
  get hasStarted(): boolean {
    return this.startup !== undefined;
  }

  /**
   * Why this account's page engine is not running, once `frameFedReady` said so. Undefined while it starts or runs,
   * and where the page never sends. A load can be asked for again; a setup failure used up this object's signer, so
   * only a new account object can try again, and the same settings will usually fail the same way.
   */
  get pageEngineFailure(): PageEngineFailure | undefined {
    return this.pageEngineProblem;
  }

  private startFrameFed = async (): Promise<boolean> => {
    try {
      const started = await this.startPageEngine();
      if (!started && this.pageWriteSupported === true && !this.isDisposed && !this.isDelegatedMirror)
        this.pageEngineProblem ??= { causeCode: 'PAGE_ENGINE_SETUP_FAILED', reason: 'it could not be set up' };
      return started;
    } catch (error) {
      const reason = error instanceof Error ? error.message : String(error);
      if (!this.isDisposed && !this.isDelegatedMirror) {
        // `ensureSigningHost` keeps its signer only after a failed load.
        const loaded = this.pageWriteSupported === true && this.hostRetry === undefined;
        this.pageEngineProblem = {
          causeCode: loaded ? 'PAGE_ENGINE_SETUP_FAILED' : 'PAGE_ENGINE_LOAD_FAILED',
          reason,
        };
      }
      this.log(`${this.name} isn’t ready for order changes yet: ${reason}`, LogSeverity.Warning);
      return false;
    }
  };

  private startPageEngine = async (): Promise<boolean> => {
    if (this.isDelegatedMirror) return false;
    // Asked before any engine exists: a family without it builds nothing on main.
    const wasm = await loadWasmEngine(this.name);
    this.pageWriteSupported = wasm.WasmEngine.frameFedSupported?.(this.name);
    if (this.pageWriteSupported !== true || this.isDisposed || this.isDelegatedMirror) return false;
    await this.ensureSigningHost();
    const host = this.host;
    const construction = this.constructionRecord as { frameFed?: boolean } | undefined;
    // Never start an engine that would open the venue's own streams on main.
    if (!host || this.isDisposed || !this.frameFedEngine || typeof host.applyFrame !== 'function') return false;
    if (construction?.frameFed !== true) return false;
    if (this.signerSetup instanceof DelegatedSignerSetup) await host.prepareAddressSetup();
    if (this.isDisposed || this.host !== host || this.isDelegatedMirror) return false;
    this.frameFed = true;
    host.start();
    this.sendTickerInterest();
    const multiplier = this.options.tuning?.dataUpdateThrottleMultiplier || 1;
    this.flushTimers.push(setInterval(() => this.host?.flush(), STORE_FLUSH_MS * multiplier));
    host.flush();
    return true;
  };

  /**
   * One frame from the account's data source (its worker, or the hosted server),
   * as its exact SCXF bytes. A snapshot resets the engine's account state; a delta
   * before the first snapshot is dropped, so a host asks the source for one once
   * `frameFedReady` resolves, and again after any gap or reconnect.
   */
  ingestSourceFrame = (frame: ArrayBuffer, snapshot: boolean): boolean => {
    if (!this.isWorkerMirror || this.isDisposed) return false;
    return this.store.withOrdersReadProof(() => this.ingestAcceptedSourceFrame(frame, snapshot));
  };

  private ingestAcceptedSourceFrame(frame: ArrayBuffer, snapshot: boolean, recover = true): boolean {
    const host = this.frameFed && !this.engineFailure ? this.host : undefined;
    const display = snapshot || this.sourceBaseline;
    const page = host !== undefined && (snapshot || this.pageBaseline);
    // A live page engine that skips an orders frame, whether or not the UI takes it, is stale.
    const pageStarved = host !== undefined && !page;
    if (pageStarved && !this.pageOrdersStale && sourceFrameMayHaveOrders(frame)) this.pageOrdersStale = true;
    if (!display) this.store.invalidateOrdersReadProof();
    // Even while both baselines recover, original fills and the source watermark advance.
    const { frame: decoded, displayAccepted } = this.applyWorkerFrameBuffer(
      frame,
      recover && (display || page),
      snapshot,
      display,
    );
    if (!display && !page) return false;
    if (!decoded) {
      this.sourceBaseline = false;
      this.pageBaseline = false;
      if (host && sourceFrameMayHaveOrders(frame)) this.pageOrdersStale = true;
      this.emitter.emit('frameFed:needsSnapshot');
      return false;
    }
    let rejected = display && !displayAccepted;
    // The source owns every account section, including algos and derived rows.
    if (display) this.sourceBaseline = displayAccepted;
    if (displayAccepted) {
      this.nativeLoaded = decoded.status()?.loaded ?? this.nativeLoaded;
      for (const wake of this.startupWaiters) wake();
    }
    // The page write engine reads only account sections, so a display rejection
    // (books, candles, fills) must not starve the orders its cancels need (TEAL-290).
    if (page && !this.feedPageEngine(host, frame, snapshot)) rejected = true;
    // A frame can fence or close links (VENUE_STATE, closed orders); a reload runs no dispose.
    else if (page) {
      this.saveRestartState();
      if (this.heldOrdersKeeper?.holding) this.heldOrdersKeeper.save();
    }
    // A delta a live page engine skipped for want of a baseline is not accepted: NX would
    // take it as proven and stop re-asking for the snapshot the page engine still needs.
    if (rejected || pageStarved) {
      this.store.invalidateOrdersReadProof();
      this.emitter.emit('frameFed:needsSnapshot');
    }
    if (rejected || pageStarved || !display) return false;
    this.settleWorkerFrameRecovery();
    const repeating = this.sourceOrdersAsk?.pause !== undefined;
    if ((repeating || this.sourceOrdersAwaited !== undefined) && sourceFrameHasOrders(frame)) {
      this.settleSourceOrders();
      if (repeating && this.heldOrders() === undefined) this.dropSourceOrdersAsk();
    }
    return true;
  }

  /** Applies one source frame to the page write engine; false when it refuses it. */
  private feedPageEngine(host: EngineHostType, frame: ArrayBuffer, snapshot: boolean): boolean {
    try {
      // This consumer can advance while the UI is waiting for recovery.
      this.noteWorkerFrameTime(new Frame(frame).time);
    } catch {
      // The native engine below still owns ingestion/refusal of malformed frames.
    }
    this.noteSourceClock(host, frame);
    let accepted: boolean;
    let published = true;
    try {
      host.applyFrame(frame, snapshot);
      host.flush();
      this.pageBaseline = accepted = true;
    } catch (error) {
      this.pageBaseline = accepted = false;
      diagnosticConsole.error(`${this.name} source frame refused`, error);
      // A refused delta may have stopped before its ORDERS (a bad MARKETS, an unparseable
      // frame); a refused snapshot already replaces or unloads them.
      if (!snapshot && sourceFrameMayHaveOrders(frame)) this.pageOrdersStale = true;
      // Publish the loaded bits the refused frame left before the next write is admitted.
      try {
        host.flush();
      } catch (flushError) {
        // Its loaded bits never reached the page: they cannot vouch for its orders.
        published = false;
        this.pageOrdersStale = true;
        diagnosticConsole.error(`${this.name} flush after a refused source frame failed`, flushError);
      }
    }
    // Even a refused snapshot replaces the engine's orders or unloads them; release held
    // writes only now, once its loaded bits have reached the page.
    if (snapshot && published && this.pageOrdersStale) {
      this.pageOrdersStale = false;
      for (const wake of this.startupWaiters) wake();
    }
    return accepted;
  }

  // The worker's recovery snapshot is a source snapshot too: a page engine that lost its
  // baseline takes it rather than waiting out the host's backoff (TEAL-290).
  protected override applyWorkerRecoverySnapshot(buffer: ArrayBuffer): boolean {
    if (!this.isWorkerMirror || this.isDisposed) return super.applyWorkerRecoverySnapshot(buffer);
    return this.store.withOrdersReadProof(() => this.ingestAcceptedSourceFrame(buffer, true, false));
  }

  /**
   * A frame-fed engine confirmed a settings write: its data source re-reads the
   * settings, so the hold the engine keeps over the source's frames can clear.
   */
  private refreshSourceSettings = (symbol: unknown) => {
    void this.refreshAccountSettings(typeof symbol === 'string' ? symbol : undefined).catch((error: unknown) => {
      const reason = error instanceof Error ? error.message : String(error);
      this.log(`${this.name} could not ask its data source to re-read settings: ${reason}`, LogSeverity.Warning);
    });
  };

  /** The next orders ask. `pause` marks a repeat: how long it waits after the ask before it. */
  private sourceOrdersAsk: { symbols: string[] | undefined; due: number; pause?: number } | undefined;
  private sourceOrdersTimer: ReturnType<typeof setTimeout> | undefined;
  private sourceCancelChecks: { id: string; symbol: string }[] = [];

  /**
   * A frame-fed engine holds an uncertain write until its data source sends orders from a read
   * sent after it. The source never saw that write, so the page asks once `liftAfterMs` has
   * passed. Each event names every standing symbol (`''` is the account), timed for the oldest:
   * the latest names replace the ask, and the earliest due time of the asks not yet sent stands.
   */
  private askSourceForOrders = (fields: Record<string, unknown> | undefined) => {
    const liftAfterMs = fields?.liftAfterMs;
    const lift =
      typeof liftAfterMs === 'number' && Number.isFinite(liftAfterMs) && liftAfterMs >= 0
        ? liftAfterMs
        : UNSYNCED_FENCE_GRACE_MS;
    const named = typeof fields?.symbols === 'string' ? fields.symbols.split(',') : [''];
    const symbols = named.includes('') ? undefined : named;
    this.lastHeldOrders = symbols?.join(',') ?? '';
    const waiting = this.sourceOrdersAsk;
    const firstDue = waiting && waiting.pause === undefined ? waiting.due : Infinity;
    this.armSourceOrdersAsk({ symbols, due: Math.min(firstDue, Date.now() + lift + SOURCE_ORDERS_SLACK_MS) });
  };

  private armSourceOrdersAsk = (ask: NonNullable<typeof this.sourceOrdersAsk>) => {
    this.sourceOrdersAsk = ask;
    clearTimeout(this.sourceOrdersTimer);
    this.sourceOrdersTimer = setTimeout(this.sendSourceOrdersAsk, Math.max(0, ask.due - Date.now()));
  };

  private dropSourceOrdersAsk = () => {
    clearTimeout(this.sourceOrdersTimer);
    this.sourceOrdersTimer = undefined;
    this.sourceOrdersAsk = undefined;
  };

  /** The last known held names, for when the engine cannot be asked. */
  private lastHeldOrders: string | undefined;
  private heldOrdersReadFailed = false;

  /** What the page engine still holds for an uncertain write, as `orders.held` names it. */
  private heldOrders = (): string | undefined => {
    if (this.isDisposed || this.engineFailure) return undefined;
    try {
      this.lastHeldOrders = this.host?.heldOrders?.();
    } catch (error) {
      // An engine that cannot answer frees nothing: what it last held stands.
      if (!this.heldOrdersReadFailed) {
        this.heldOrdersReadFailed = true;
        const reason = error instanceof Error ? error.message : String(error);
        this.log(`${this.name} could not read which orders are held: ${reason}`, LogSeverity.Warning);
      }
    }
    return this.isDisposed || this.engineFailure ? undefined : this.lastHeldOrders;
  };

  private sendSourceOrdersAsk = () => {
    const ask = this.sourceOrdersAsk;
    this.dropSourceOrdersAsk();
    if (!ask || this.isDisposed || this.engineFailure) return;
    // The question, its answer or the orders after it can be lost, so it repeats while the engine holds.
    const held = this.heldOrders();
    if (ask.pause !== undefined && held === undefined) return;
    const symbols = ask.pause === undefined ? ask.symbols : held ? held.split(',') : undefined;
    if (held !== undefined) {
      const pause = Math.min((ask.pause ?? SOURCE_ORDERS_FIRST_PAUSE_MS / 2) * 2, SOURCE_ORDERS_LONGEST_PAUSE_MS);
      this.armSourceOrdersAsk({ symbols, due: Date.now() + pause, pause });
    }
    this.refreshSourceOrders(symbols, ask.pause !== undefined);
  };

  /** Source order reads asked for and not yet answered: the held writes they settle are still open. */
  private sourceOrderReads = 0;
  /** An answered ask whose orders frame has not landed yet; the deadline stops a lost frame holding forever. */
  private sourceOrdersAwaited: ReturnType<typeof setTimeout> | undefined;

  /** A repeated ask leaves `hasUnsettledWrites` alone, or a long hold would put off a reload. */
  private refreshSourceOrders = (symbols?: string[], repeated = false) => {
    if (this.isDisposed || this.engineFailure) return;
    const checks = this.sourceCancelChecks;
    this.sourceCancelChecks = [];
    const counts = !repeated || checks.length > 0;
    if (counts) this.sourceOrderReads += 1;
    void this.refreshAccountOrders(symbols, checks.length ? checks : undefined)
      .then(
        () => {
          if (this.isDisposed || !counts) return;
          clearTimeout(this.sourceOrdersAwaited);
          this.sourceOrdersAwaited = setTimeout(this.settleSourceOrders, SOURCE_ORDERS_FRAME_DEADLINE_MS);
        },
        (error: unknown) => {
          if (this.isDisposed) return;
          const reason = error instanceof Error ? error.message : String(error);
          this.log(`${this.name} could not ask its data source for orders: ${reason}`, LogSeverity.Warning);
        },
      )
      .finally(() => {
        if (counts) this.sourceOrderReads -= 1;
      });
  };

  private settleSourceOrders = () => {
    clearTimeout(this.sourceOrdersAwaited);
    this.sourceOrdersAwaited = undefined;
  };

  /** Data source: send orders, for these symbols or the account, from a read sent after this call. */
  private ordersReadNamespace?: string;
  private ordersReadSequence = 0;

  /** Request a source read and return the page token to compare against FrameStore. */
  requestOrdersRead = async (symbols?: string[]): Promise<string> => {
    this.ordersReadNamespace ??= globalThis.crypto.randomUUID();
    const sequence = ++this.ordersReadSequence;
    if (sequence > 0xffffffffffff) throw new Error('Orders read token sequence exhausted');
    const token = `${this.ordersReadNamespace}-${sequence.toString(16).padStart(12, '0')}`;
    await this.refreshAccountOrders(symbols, undefined, token);
    return token;
  };

  refreshAccountOrders = async (
    symbols?: string[],
    cancelChecks?: { id: string; symbol: string }[],
    readToken?: string,
  ): Promise<void> => {
    const args =
      readToken !== undefined
        ? [symbols ?? null, cancelChecks ?? null, readToken]
        : cancelChecks?.length
          ? [symbols, cancelChecks]
          : symbols !== undefined
            ? [symbols]
            : [];
    if (this.routesToWorker) {
      if (!this.workerOwnerSource) {
        // Preserve the legacy refresh's disposal no-op as well as its bridge wait.
        await this.untilWorkerBridge();
        if (this.isDisposed) return;
        await (this.callMethodInWorker as (m: string, ...a: unknown[]) => Promise<unknown>)(
          'refreshAccountOrders',
          ...args,
        );
        return;
      }
      try {
        await this.callWorker('refreshAccountOrders', ...args);
      } catch (error) {
        if (!this.isDisposed) throw error;
      }
      return;
    }
    try {
      if (cancelChecks?.length) {
        await this.command({ op: 'registerCancelChecks', orders: cancelChecks }, { report: false });
      }
    } finally {
      // Registration grants no read authority; a refusal must not suppress the repair read.
      await this.command(
        {
          op: 'refreshOrders',
          ...(symbols != null ? { symbols } : {}),
          ...(readToken !== undefined ? { readToken } : {}),
        },
        { report: false },
      );
    }
  };

  /** Data source: re-read the settings a frame-fed engine changed, for one symbol or the account. */
  refreshAccountSettings = async (symbol?: string): Promise<void> => {
    if (this.routesToWorker) {
      await this.callWorker('refreshAccountSettings', ...(symbol !== undefined ? [symbol] : []));
      return;
    }
    await this.command({ op: 'refreshSettings', ...(symbol !== undefined ? { symbol } : {}) }, { report: false });
  };

  /**
   * The source's clock minus this engine's, from each frame's flush time (header
   * bytes 8-15): transit only delays a frame, so the largest recent sample is the
   * closest estimate. A LOCAL worker shares this page's clock and measures ~0;
   * a hosted server measures its real offset.
   */
  private noteSourceClock = (host: EngineHost, frame: ArrayBuffer) => {
    if (frame.byteLength < 16) return;
    const written = new DataView(frame).getFloat64(8, true);
    if (!Number.isFinite(written) || written <= 0) return;
    const samples = this.sourceClockSamples;
    samples.push(written - this.engineNow());
    if (samples.length > SOURCE_CLOCK_SAMPLES) samples.shift();
    const offset = Math.round(Math.max(...samples));
    if (this.sourceClockOffset !== undefined && Math.abs(offset - this.sourceClockOffset) < SOURCE_CLOCK_STEP_MS)
      return;
    this.sourceClockOffset = offset;
    host.setSourceClockOffset(offset);
  };

  /** The account's running chasers and TWAPs, stopped before a nuke run elsewhere: the
   * worker's run in its Rust algos; an in-process CLI's run in the TS algos. */
  stopAccountAlgos = async (): Promise<AlgoStopWithPlacements> => {
    const stopped: AlgoStopWithPlacements = this.host?.checkAlgosForExecution()
      ? await this.stopRustAlgos()
      : await stopLocalAccountAlgos(this);
    return { ...stopped, placedSymbols: [...(stopped.placedSymbols ?? []), ...this.attemptedPlacementSymbols] };
  };

  /** Whether this account's engine runs algos, once its engine host exists to say. */
  private algoRoute: 'rust' | 'unsupported' | undefined;
  /** Algo ops that arrived before the engine host, replayed in order once it decides. */
  private queuedAlgoOps: {
    op: string;
    rust: () => void;
    refuse: (message: string) => void;
    owner: TwapOwner | null | undefined;
  }[] = [];
  private twapOwnerProvider?: () => TwapOwner | null;
  private twapOwnerBinding: TwapOwner | null | undefined;

  setTwapOwnerProvider(getOwner?: () => TwapOwner | null, owner = captureTwapOwner(getOwner)) {
    this.twapOwnerProvider = getOwner;
    this.twapOwnerBinding = owner && { ...owner };
  }

  private algoOwnerCurrent = (owner: TwapOwner | null | undefined): boolean => {
    const current = captureTwapOwner(this.twapOwnerProvider);
    if (owner === undefined || owner === null) return current === owner;
    return !!current && current.ownerId === owner.ownerId && current.generation === owner.generation;
  };

  /** Chaser, TWAP and exec ops run in this account's engine (an `algos` build). */
  get runsRustAlgos(): boolean {
    return this.host?.algosRunning === true;
  }

  /** The amount step and smallest order the venue takes for `symbol` now, in order units, as a
   * Rust TWAP start is gated on them; undefined before the engine loads or on an older build. */
  sliceMinimum = (symbol: string, order?: { market?: boolean; reduceOnly?: boolean; slices?: number }) =>
    this.host?.sliceMinimum(symbol, order);

  /** Start the engine's algos under the worker's account name; false on a build
   * without them, or before the engine host exists (nothing is decided then). */
  startAlgos = (accountName: string): boolean => {
    const host = this.host;
    if (!host || this.isDisposed || this.engineFailure) return false;
    if (this.algoRoute) return this.algoRoute === 'rust' && host.checkAlgosForExecution();
    try {
      const owner = this.twapOwnerBinding;
      host.algoStart(accountName, owner, owner === undefined ? undefined : () => this.algoOwnerCurrent(owner));
      this.algoRoute = 'rust';
    } catch (error) {
      if (!(error instanceof ExchangeError && error.kind === 'unsupported')) throw error;
      this.algoRoute = 'unsupported';
    }
    this.replayQueuedAlgoOps();
    return this.algoRoute === 'rust';
  };

  /**
   * Route one worker algo op to the engine's Rust algos: `rust` runs it there,
   * now or, before the engine host exists, once it starts (bounded, in arrival
   * order). An op that cannot run there reaches `refuse` with the reason.
   */
  routeAlgoOp = (accountName: string, op: string, rust: () => void, refuse: (message: string) => void): void => {
    if (!this.algoRoute) {
      try {
        this.startAlgos(accountName);
      } catch (error) {
        refuse(`${algoActionLabel(op)} wasn’t possible: ${error instanceof Error ? error.message : String(error)}`);
        return;
      }
    }
    if (this.algoRoute === 'rust') {
      if (this.host?.checkAlgosForExecution()) rust();
      else refuse(`${algoActionLabel(op)} wasn’t possible because ${this.name} was interrupted`);
      return;
    }
    if (this.algoRoute === 'unsupported') {
      refuse(this.noAlgosMessage(op));
      return;
    }
    if (this.isDisposed || this.engineFailure) {
      refuse(`${algoActionLabel(op)} wasn’t possible because ${this.name} was interrupted`);
      return;
    }
    if (this.queuedAlgoOps.length >= MAX_QUEUED_ALGO_OPS) {
      refuse(
        `${algoActionLabel(op)} wasn’t possible on ${this.name}: too many requests are waiting. Try again shortly.`,
      );
      return;
    }
    this.queuedAlgoOps.push({ op, rust, refuse, owner: captureTwapOwner(this.twapOwnerProvider) });
  };

  private noAlgosMessage = (op: string) => `${algoActionLabel(op)} isn’t available for ${this.name} in this version`;

  private replayQueuedAlgoOps() {
    const queued = this.queuedAlgoOps.splice(0);
    for (const { op, rust, refuse, owner } of queued) {
      try {
        if (!this.algoOwnerCurrent(owner))
          refuse(`${algoActionLabel(op)} stopped because the account connection changed`);
        else if (this.algoRoute === 'rust' && this.host?.checkAlgosForExecution()) rust();
        else if (this.algoRoute === 'unsupported') refuse(this.noAlgosMessage(op));
        else refuse(`${algoActionLabel(op)} wasn’t possible because ${this.name} couldn’t load`);
      } catch (error) {
        refuse(`${algoActionLabel(op)} didn’t finish: ${error instanceof Error ? error.message : String(error)}`);
      }
    }
  }

  /** One worker algo op; a refusal reaches the user as an `error` event. */
  algoOp = (op: string, data: unknown): void => {
    try {
      if (!this.host) throw new Error(`${this.name} is still loading`);
      if (!this.host.checkAlgosForExecution()) throw new Error(`Automated orders on ${this.name} aren’t running`);
      this.host.algoOp(op, data);
    } catch (error) {
      this.emitter.emit(
        'error',
        `${algoActionLabel(op)} didn’t finish: ${error instanceof Error ? error.message : String(error)}`,
      );
    }
  };

  /** Rust action replies; algorithm state arrives in SCXF sections. */
  private receiveAlgoEmit = (op: string, data: unknown) => {
    // Nobody awaits a running algo, so its error is its only outcome: it must beat the
    // gates that drop an unforced error on a stream that looks down, as a dead key's does.
    if (op === 'error') this.emitter.emit(op, data, { forceToast: true });
    else this.emitter.emit(op, data);
  };

  /** As `stopAccountAlgos.ts`, in the engine: TWAPs first, then every chase, waiting
   * (bounded) for their cancels. */
  private stopRustAlgos = async (): Promise<AlgoStopWithPlacements> => {
    const host = this.host!;
    let backstop: ReturnType<typeof setTimeout> | undefined;
    const unanswered = new Promise<AlgoStopAllResult>((resolve) => {
      backstop = setTimeout(
        () => resolve({ stoppedChasers: [], stoppedTwaps: [], settled: false }),
        NUKE_ALGO_STOP_MS + NUKE_ALGO_STOP_GRACE_MS,
      );
    });
    let result: AlgoStopAllResult;
    try {
      result = await Promise.race([host.algoStopAll('Stopped by nuke'), unanswered]);
    } finally {
      clearTimeout(backstop);
    }
    if (!result.settled)
      this.log('Some chase cancellations weren’t confirmed before Nuke. Check your open orders.', LogSeverity.Warning);
    return {
      stoppedChasers: result.stoppedChasers,
      stoppedTwaps: result.stoppedTwaps,
      placedSymbols: result.placedSymbols ?? [],
    };
  };

  // A refused relay route can resume in place only after explicit reconnect.
  start = (): Promise<void> => {
    if (this.isDisposed) return Promise.reject(new Error('Exchange disposed during startup'));
    if (this.isWorkerMirror) return Promise.resolve();
    if (!this.startup) return this.trackStartup(this.startEngine());
    return this.startup;
  };

  private trackStartup(work: Promise<void>) {
    this.startupState = 'pending';
    const startup: Promise<void> = work.then(
      () => {
        if (this.startup === startup) this.startupState = 'ready';
      },
      (error: unknown) => {
        if (this.startup === startup) this.startupState = 'failed';
        throw error;
      },
    );
    this.startup = startup;
    return startup;
  }

  private ensureHost = (): Promise<void> => {
    if (this.isWorkerMirror) return Promise.reject(new Error(`${this.name} worker mirror never runs an engine`));
    return this.ensureSigningHost();
  };

  /** Hosted signing builds the engine without starting it; a mirror still drops its frames. */
  private ensureSigningHost = (): Promise<void> => {
    if (this.isDelegatedMirror) return Promise.reject(this.pageWriterUnavailable('signing'));
    if (this.isDisposed) return Promise.reject(new Error('Exchange disposed during startup'));
    if (this.hostInitialization) return this.hostInitialization;
    const retry = this.hostRetry;
    if (retry && performance.now() < retry.notBefore) return Promise.reject(retry.error);
    const initialization: Promise<void> = this.createHost().then(
      () => {
        this.hostRetry = undefined;
      },
      (error: unknown) => {
        // A failed clock or module wait consumed nothing: the next call builds the host again,
        // rather than this account never signing until it re-registers.
        if (this.hostLoading && !this.isDisposed && this.hostInitialization === initialization) {
          this.hostLoading = false;
          this.hostInitialization = undefined;
          const attempts = (retry?.attempts ?? 0) + 1;
          const delay = Math.min(HOST_RETRY_BASE_MS * 2 ** (attempts - 1), HOST_RETRY_MAX_MS);
          this.hostRetry = { attempts, notBefore: performance.now() + delay, error };
        } else {
          this.hostLoading = false;
          this.signerSetup?.dispose();
        }
        throw error;
      },
    );
    this.hostInitialization = initialization;
    return initialization;
  };

  private createHost = async () => {
    const options = this.engineOptions;
    if (this.setupError) throw this.setupError;
    if (deriveEndpointSetupPolicy(this.name) === 'hyrotrader') {
      const simulator = options.extra?.hyrotraderMode === 'demo';
      const network = options.testnet ? 'testnet' : 'livenet';
      const rest = simulator ? HYROTRADER_SIMULATOR_URL : HYROTRADER_PROD_URL;
      const sockets = simulator ? HYROTRADER_SIMULATOR_WS_URL : HYROTRADER_PROD_WS_URL;
      if (!rest[network] || !sockets.public.linear[network] || !sockets.private[network]) {
        const message = `HyroTrader ${simulator ? 'simulator' : 'production'} URLs are not configured in this build.`;
        const error = new ExchangeError(message, { message, kind: 'invalidInput', outcome: 'notSent' });
        this.reportCommandError(error);
        throw error;
      }
    }
    if (this.warnIgnoredCoinbaseReadOptions) {
      this.warnIgnoredCoinbaseReadOptions = false;
      this.log(
        'Saved read credentials and their proxy are ignored; Coinbase private reads use primary credentials.',
        LogSeverity.Warning,
      );
    }
    if (options.externalPublicData?.type === 'websocket') {
      throw new Error(
        'Rust externalPublicData websocket gateways are unsupported; use publicFeed: { mode: "shared", port } or an in-process source',
      );
    }
    if (options.externalPublicData && options.publicFeed) {
      throw new Error('externalPublicData conflicts with publicFeed policy');
    }
    if (options.privateOnly && options.publicFeed?.mode === 'direct') {
      throw new Error('privateOnly conflicts with direct publicFeed policy');
    }
    assertEngineAccountRouting(options, this.name);
    if (!this.isPublicDataOnly && !this.signerSetup?.primaryComplete && isKeylessRemoteSigned(this.name, options)) {
      throw new ExchangeError('Server trading isn’t available in this version', {
        message: 'Server trading isn’t available in this version',
        kind: 'unsupported',
        outcome: 'notSent',
      });
    }
    const transportFactory = engineTransport;
    this.hostLoading = true;
    const wasm = await new Promise<WasmEngineModule>((resolve, reject) => {
      const disposed = () => {
        if (!this.isDisposed) return;
        this.startupWaiters.delete(disposed);
        reject(new Error('Exchange disposed during startup'));
      };
      this.startupWaiters.add(disposed);
      try {
        void loadWasmEngine(this.name)
          .then(async (module) => {
            if (this.isDisposed) throw new Error('Exchange disposed during startup');
            if (!transportFactory) await virtualClock.start();
            return module;
          })
          .then(resolve, reject)
          .finally(() => this.startupWaiters.delete(disposed));
      } catch (error) {
        this.startupWaiters.delete(disposed);
        reject(error);
      }
    });
    this.hostLoading = false;
    if (this.isDisposed) throw new Error('Exchange disposed during startup');
    if (this.isDelegatedMirror) throw this.pageWriterUnavailable('startup');
    const { WasmEngine } = wasm;
    // Decided with the build, so a signing host built first is the same frame-fed engine.
    this.frameFedEngine = this.isWorkerMirror && !this.isPublicDataOnly && frameFedSupported(wasm, this.name);
    const {
      key,
      secret,
      passphrase,
      omniKeySeed,
      paradexAddress,
      subkeyAddress,
      testnet,
      applicationId,
      vault,
      hyperliquidBuilder,
      enableSpotMarkets,
    } = options;
    const publicDataOnly = this.isPublicDataOnly;
    let pendingProtocolTime: { now: number; utc: number } | undefined;
    const routedTransport = createEngineTransport(
      this.name,
      options,
      transportFactory
        ? transportFactory()
        : synchronizedEngineTransport((now, utc) => {
            pendingProtocolTime = { now, utc };
          }),
      this.signerSetup,
      (message, source) => {
        this.emitAndLogError(
          message,
          undefined,
          source ? { sentryTags: { http_preparation_source: source } } : undefined,
        );
      },
      (notice) => {
        // Sentry and the log only: the account keeps working, degraded, so no toast.
        const { message, sentryData } = tunnelProxyFallbackReport(this.name, notice);
        this.emitter.emit('log', `[${this.name}] ${message}`, LogSeverity.Error, { sendToSentry: true, sentryData });
      },
      (notice) => {
        const { message, sentryData } = bybitPublicRateLimitReport(this.name, notice);
        this.emitter.emit('log', `[${this.name}] ${message}`, LogSeverity.Error, { sendToSentry: true, sentryData });
      },
      (event) => this.receiveEvent(event),
      this.pageCandleSource
        ? 'page-candle-source'
        : this.frameFedEngine
          ? 'page-frame-fed-writer'
          : publicDataOnly
            ? 'public-only'
            : 'account-worker',
    );
    this.httpStartupDiagnostics = routedTransport.startupDiagnostics;
    this.invalidateInfoCatalogue = routedTransport.invalidateCatalogue;
    this.readReconnectDiagnostics = routedTransport.reconnectDiagnostics;
    const transport = withRequestsLog(
      withReadProgress(
        routedTransport,
        () => !this.startupLoaded,
        () => (this.lastNewReadAt = performance.now()),
      ),
      this.name,
      (event, message) => this.emitter.emit(event, message),
      (event) => this.emitter.emit('ws-diagnostic', event),
    );
    this.socketHealthClock = () => transport.now();
    const engine = constructEngine(
      WasmEngine,
      this.name,
      JSON.stringify({
        key,
        secret,
        passphrase,
        // A ValidateOnly family receives only the result, never the read key.
        ...(this.bridgeConstruction.readCredentials === 'validateOnly'
          ? (() => {
              const valid = readCredentialsValidity(options);
              return valid === undefined ? {} : { readCredentialsValid: valid };
            })()
          : options.secondary_key
            ? {
                readCredentials: {
                  key: options.secondary_key,
                  secret: options.secondary_secret,
                  passphrase: options.secondary_passphrase ?? passphrase,
                },
              }
            : {}),
        omniKeySeed,
        testnet: Boolean(testnet),
        bybitSiteId: options.bybitSiteId,
        brokerAttribution: process.env.NODE_ENV === 'production' || Boolean(options.tealstreetProxy),
        publicDataOnly: Boolean(publicDataOnly),
        publicMode: {
          requested: options.publicDataOnly ?? null,
          remoteSigner: this.delegatedIntent?.remoteSigner ?? Boolean(options.remoteSigner),
          payloadSigner: this.delegatedIntent?.payloadSigner ?? Boolean(options.payloadSigner),
          apiKeyIndexPresent: Boolean(options.apiKeyIndex),
        },
        remoteSigning: this.delegatedIntent !== undefined || Boolean(options.remoteSigner || options.payloadSigner),
        extra: {
          kucoinBroker: options.extra?.kucoinBroker,
          okxBrokerId: options.extra?.okxBrokerId,
          // TEAL-634: the payload `brokerId` only; minted IDs keep BLOFIN_BROKER_ID.
          blofinBrokerId: options.extra?.blofinBrokerId,
        },
        hyrotrader: {
          mode: options.extra?.hyrotraderMode,
          production: {
            rest: HYROTRADER_PROD_URL,
            publicWs: HYROTRADER_PROD_WS_URL.public.linear,
            privateWs: HYROTRADER_PROD_WS_URL.private,
          },
          simulator: {
            rest: HYROTRADER_SIMULATOR_URL,
            publicWs: HYROTRADER_SIMULATOR_WS_URL.public.linear,
            privateWs: HYROTRADER_SIMULATOR_WS_URL.private,
          },
        },
        recvWindow: options.extra?.recvWindow,
        applicationId,
        subaccount: options.subaccount,
        apiKeyIndex: parseLighterApiKeyIndex(options.apiKeyIndex)?.toString() ?? options.apiKeyIndex,
        lighterL1Address: this.lighterL1Address,
        lighterRemoteSigner: Boolean(options.remoteSigner),
        lighterSignerProvider: (options.extra as { lighterSignerProvider?: string } | undefined)?.lighterSignerProvider,
        lighterIntegratorAccountIndex: options.extra?.lighterIntegratorAccountIndex,
        lighterStopSlippagePct: options.extra?.lighterStopSlippagePct,
        lighterWsRoute: Boolean(options.tealstreetWsRoute),
        vault,
        hyperliquidBuilder,
        hyperliquidFastBook: options.hyperliquidFastBook === true,
        builderFeeExempt: options.builderFeeExempt === true,
        builderFeeBps: this.declaredBuilderFeeBps,
        enableSpotMarkets: Boolean(enableSpotMarkets),
        enableInverseMarkets: Boolean(options.enableInverseMarkets && !options.externalPublicData),
        enableOptionMarkets: Boolean(options.enableOptionMarkets),
        tuning: { calculateUpnlFromRealtimeLastPrice: options.tuning?.calculateUpnlFromRealtimeLastPrice === true },
        grvtTradingAccountId: options.grvtTradingAccountId,
        grvtSignerAddress: options.grvtSignerAddress,
        polymarket: options.polymarket,
        paradexAddress,
        subkeyAddress,
        payloadSigner: this.delegatedUsesPayloadSigner ?? Boolean(options.payloadSigner),
        // Key material reaches the provider only through signer setup.
        asterdex: {
          apiVersion:
            this.asterPublicSetup?.apiVersion ??
            (['v1', 'v3'].includes(options.extra?.asterdexApiVersion ?? '')
              ? options.extra?.asterdexApiVersion
              : undefined),
          userAddress: options.auth?.userAddress,
          signerAddress: this.asterPublicSetup?.signerAddress ?? options.auth?.signerAddress,
          readSignerAddress: this.asterPublicSetup?.readSignerAddress,
          builderAddress: options.extra?.asterBuilderAddress,
          builderFeeRateMaker: options.extra?.asterBuilderFeeRateMaker,
          builderFeeRateTaker: options.extra?.asterBuilderFeeRateTaker,
        },
        ...transport.engineOptions,
        publicFeed: { mode: this.publicFeedMode },
        // The engine reports account sections missing at startup only when untilLoaded waits for them.
        accountStartup: !this.isPublicDataOnly,
        ...(this.frameFedEngine ? { frameFed: true } : {}),
        privateWsHeaders: Boolean(transport.webSocketHeaders),
      }),
      this.signerSetup,
    );
    // Construction transfers allocation ownership only when EngineHost succeeds.
    let host: EngineHost;
    try {
      if (engine.construction) this.constructionRecord = JSON.parse(engine.construction()) as EngineConstruction;
      host = new EngineHost(
        engine,
        transport,
        {
          onFrame: this.receiveFrame,
          onLog: this.receiveLog,
          onEvent: this.receiveEvent,
          onHostDiagnostic: this.receiveHostDiagnostic,
          onSocketChange: this.syncSocketHealthToStore,
          onDead: this.receiveEngineFailure,
          onCommandProgress: this.receiveCommandProgress,
          onAccountAuth: this.receiveAccountAuth,
          onAlgoEmit: this.receiveAlgoEmit,
          onDeactivate: () => {
            this.noteAuthFailure();
            this.startupFailure ??= new Error(`${this.name} credentials were rejected`);
            for (const wake of this.startupWaiters) wake();
            this.emitter.emit('deactivate', this.startupFailure.message);
          },
          onStartupFailed: (detail) => {
            // Keeps kind/venueCode so start() and validateAccount can branch on them.
            this.startupFailure ??= new ExchangeError(detail.message, detail);
            for (const wake of this.startupWaiters) wake();
          },
        },
        {
          commandTimeoutMs: this.commandTimeoutMs,
          ownsEngine: true,
          ...(!transportFactory
            ? {
                protocolTime: () => {
                  // Sample only outside the HTTP handoff. now() itself never calls Rust.
                  transport.now();
                  const correction = pendingProtocolTime;
                  pendingProtocolTime = undefined;
                  return correction;
                },
              }
            : {}),
          ...(this.signerSetup instanceof DelegatedSignerSetup
            ? { signer: this.signerSetup.signer, signerAlgorithms: this.signerSetup.signerAlgorithms }
            : {}),
        },
      );
    } catch (error) {
      try {
        engine.free?.();
      } catch {
        /* Keep the original construction error. */
      }
      throw error;
    }
    try {
      const capabilities = host.capabilities();
      this.adoptEngineCapabilities(capabilities);
      if (!transportFactory) {
        host.syncHostTime(virtualClock.getCurrentTimeMs());
        // A refused sync keeps the engine on its previous clock; it must not escape the
        // shared clock listener loop as an unhandled rejection (TEALSTREET-NEXT-DYX).
        this.stopTimeSync = virtualClock.subscribeToTimeSync((utc) => {
          try {
            host.syncHostTime(utc);
          } catch (error) {
            this.log(
              `Host clock sync was not applied: ${error instanceof Error ? error.message : String(error)}`,
              LogSeverity.Warning,
            );
          }
        });
      }
    } catch (error) {
      host.dispose();
      throw error;
    }
    this.engineNow = () => transport.now();
    if (transportFactory) this.utcNow = () => transport.now();
    this.host = host;
    // Only the page engine signs this tab's writes, so only it keeps their links.
    this.restartScope = this.frameFedEngine
      ? restartStateScope(this.name, this.options.key, this.options.testnet === true)
      : undefined;
    if (this.frameFedEngine) {
      this.heldOrdersKeeper = new HeldOrdersKeeper(this.name, heldOrdersAccount(this.name, this.options), {
        unanswered: () => {
          if (this.engineFailure || !this.host) throw this.engineFailure ?? new Error('no engine');
          return this.host.unansweredOrders?.();
        },
        stopsApart: (coin) => this.host?.stopsApart?.(coin),
        hold: this.holdEarlierOrder,
        took: () => this.askForLaterSnapshot(SOURCE_ORDERS_FIRST_PAUSE_MS),
        waitMs: this.commandTimeoutMs,
      });
      this.heldOrdersKeeper.start();
    }
    if (this.restartScope) {
      // A failed cancel reports this too: the breadcrumb scrolls out of a busy page's report.
      this.restartRestore = { ...restoreRestartState(host, this.restartScope), at: transport.now() };
      diagnosticConsole.info(`${this.name} bracket links on restart: ${this.restartRestore.outcome}`);
    }
  };

  // Nuke and cancel-all run several engine commands in sequence on the worker.
  // A placement gets the host's own wait for its order count, so the page never gives up first.
  protected override workerCommandTimeoutMs = (method: CallableMethodsInWorker, args: unknown[]) => {
    const orders = method === 'placeOrders' && Array.isArray(args[0]) ? args[0].length : 0;
    return Math.min(
      (MULTI_COMMAND_WORKER_METHODS.has(method) ? MULTI_COMMAND_WAIT_FACTOR : 1) *
        commandWaitMs(this.commandTimeoutMs, orders) +
        1000,
      this.isWorkerReadDuringLoad(method) ? STARTUP_READ_WAIT_MS : 2_147_483_647,
    );
  };

  private isWorkerReadDuringLoad(method: CallableMethodsInWorker) {
    if (WORKER_WRITE_METHODS.has(method) || MULTI_COMMAND_WORKER_METHODS.has(method)) return false;
    const { markets, balance, orders, positions } = this.store.loaded;
    return !markets || (!this.isPublicDataOnly && !(balance && orders && positions));
  }

  protected override workerCommandTimeoutError = (method: CallableMethodsInWorker, args: unknown[]): Error => {
    const clientOrderIds = workerCallClientOrderIds(method, args);
    const message = this.isWorkerReadDuringLoad(method)
      ? `${this.name} ${method} got no answer: the account has not finished loading. Retry once it loads.`
      : WORKER_WRITE_METHODS.has(method)
        ? 'Rust worker command timed out; reconcile interrupted writes before retrying'
        : 'Rust worker read timed out; retry after the account reconnects';
    return Object.assign(new Error(message), {
      code: 'COMMAND_TIMEOUT',
      command: method,
      ...(WORKER_WRITE_METHODS.has(method) ? { outcome: 'unknown' as const } : {}),
      ...(clientOrderIds ? { clientOrderIds } : {}),
    });
  };

  /**
   * The host's worker bridge listens for `callMethod` on a main-thread instance;
   * the worker's instance owns the engine and never has that listener. Trading
   * runs there whole, so preflight, placement scopes and nuke retries see the
   * authoritative state, even if a main-thread read started a local engine.
   */
  private get routesToWorker(): boolean {
    return this.isWorkerMirror || this.emitter.hasListeners('callMethod');
  }

  private get isWorkerMirror(): boolean {
    return this.options.workerMirror === true;
  }

  private get isDelegatedMirror(): boolean {
    return this.isWorkerMirror && this.options.signingMode === 'delegated';
  }

  /** Calls a worker method by name, including Rust-only ones absent from the base `Exchange`. */
  private callWorker = (method: string, ...args: unknown[]): Promise<unknown> =>
    this.callWorkerForOwner(this.captureWorkerAdmission(), method, ...args);

  private workerOwnerChanged = (method: string, args: unknown[]): Error => {
    const message = `${this.name} ${method} was not sent: the account worker changed or its owner is not bound`;
    const clientOrderIds = workerCallClientOrderIds(method, args);
    return Object.assign(
      new ExchangeError(message, {
        message,
        kind: 'internal',
        ...(WORKER_WRITE_METHODS.has(method) ? { outcome: 'notSent' as const } : {}),
      }),
      { code: 'WORKER_STOPPED', command: method, ...(clientOrderIds ? { clientOrderIds } : {}) },
    );
  };

  private captureWorkerAdmission = (): WorkerAdmission => {
    const source = this.workerOwnerSource;
    if (!source) return undefined;
    const readOwner = () => {
      try {
        return source();
      } catch {
        return undefined;
      }
    };
    const owner = readOwner();
    const ownerId = owner?.ownerId;
    const generation = owner?.generation;
    const bound =
      typeof ownerId === 'string' &&
      ownerId.length > 0 &&
      typeof generation === 'number' &&
      Number.isSafeInteger(generation) &&
      generation >= 0;
    const bridgeIsCurrent = this.emitter.hasListeners('callMethod')
      ? this.emitter.captureListenerGuard('callMethod')
      : undefined;
    return (method, args) => {
      // This explicit public read alone may cross replacement bridges.
      if (method === 'fetchOHLCV') return;
      const current = readOwner();
      if (
        this.isDisposed ||
        source !== this.workerOwnerSource ||
        (bridgeIsCurrent && !bridgeIsCurrent()) ||
        !bound ||
        current?.ownerId !== ownerId ||
        current?.generation !== generation
      ) {
        throw this.workerOwnerChanged(method, args);
      }
    };
  };

  private finishing = false;

  /**
   * Sends a write that completes one already begun, such as the stop of an entry that was placed: it goes
   * out even while the account data is old. `part` must call the exchange before it awaits.
   */
  finishWrite = <T>(part: () => T): T => {
    const outer = this.finishing;
    this.finishing = true;
    try {
      return part();
    } finally {
      this.finishing = outer;
    }
  };

  /** Asked at admission, after each wait and before each send, never of an answer: a pause can fall anywhere. */
  private captureCurrentData = (method: string, args: unknown[]): (() => void) | undefined => {
    const source = this.finishing ? undefined : this.accountDataSource;
    return source && captureAccountData(source, method, args);
  };

  private capturePageWriteAdmission = (method: string, args: unknown[]): (() => void) => {
    const admitted = this.isWorkerMirror ? this.captureWorkerAdmission() : undefined;
    const assertCurrent = () => admitted?.(method, args);
    assertCurrent();
    return assertCurrent;
  };

  private callWorkerForOwner = async (
    admitted: WorkerAdmission,
    method: string,
    ...args: unknown[]
  ): Promise<unknown> => {
    const timing = TIMED_WRITE_METHODS.has(method) ? new WriteTiming(method) : undefined;
    timing?.mark('called');
    admitted?.(method, args);
    const bridgeIsCurrent = await this.untilWorkerBridge(admitted && (() => admitted(method, args)));
    admitted?.(method, args);
    if (admitted && (this.isDisposed || !bridgeIsCurrent())) {
      throw this.workerOwnerChanged(method, args);
    }
    const workerCall =
      this.isWorkerMirror && FRAME_FED_WRITES.has(method) ? this.sourceWorkerCall : this.callMethodInWorker;
    const call = () => (workerCall as (m: string, ...a: unknown[]) => Promise<unknown>)(method, ...args);
    return timing ? runWithWriteTiming(timing, call) : call();
  };

  private callCandleWorker = async (call: typeof this.callMethodInWorker, args: unknown[]): Promise<unknown> => {
    const read = async () => {
      await this.untilWorkerBridge();
      return (call as (method: string, ...args: unknown[]) => Promise<unknown>)('fetchOHLCV', ...args);
    };
    try {
      return await read();
    } catch (error) {
      if (this.isDisposed || (error as { code?: string })?.code !== 'WORKER_STOPPED') throw error;
      // Only this idempotent public read may cross a replaced bridge, once.
      return read();
    }
  };

  /**
   * A manual write clicked while the page engine loads. Past the bound it is refused,
   * and the rejection and the continuation that sends are exclusive: nothing goes
   * out after the user was told it failed.
   */
  private untilFrameFedSettled = (method: string): Promise<void> =>
    new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        const message = `${this.name} ${method} was not sent: the account did not load within ${
          this.startupWriteWaitMs / 1000
        }s. Retry once it loads.`;
        reject(new ExchangeError(message, { message, kind: 'timeout', outcome: 'notSent' }));
      }, this.startupWriteWaitMs);
      const settled = () => {
        clearTimeout(timer);
        resolve();
      };
      this.frameFedReady.then(settled, settled);
    });

  private pageWriterUnavailable = (method: string): ExchangeError => {
    let reason: string;
    if (this.isDelegatedMirror) {
      reason = 'this account makes changes through its server connection.';
    } else if (this.pageWriteSupported === false) {
      reason = 'this exchange doesn’t support making this change from the current connection.';
    } else if (this.pageWriteSupported === true) {
      reason = 'the account couldn’t get ready to make changes.';
    } else {
      reason = "this page could not load or verify the venue's frame-fed manual-write support.";
    }
    const message = `${this.name} ${method} was not sent: ${reason}`;
    const causeCode = this.pageEngineProblem?.causeCode;
    return new ExchangeError(message, {
      message,
      kind: 'unsupported',
      outcome: 'notSent',
      ...(causeCode ? { causeCode } : {}),
    });
  };

  private withPageWriter = async <T>(
    method: string,
    args: unknown[],
    send: () => Promise<T>,
    sendSource?: (admitted: WorkerAdmission) => Promise<T>,
  ): Promise<T> => {
    const bulkCancel = ['cancelSymbolOrders', 'cancelAllOrders', 'nuke', 'nukeOrders'].includes(method);
    if (bulkCancel) this.pageBulkCancels += 1;
    try {
      if (this.isDelegatedMirror) throw this.pageWriterUnavailable(method);
      const { finishing } = this;
      const assertCurrentData = this.captureCurrentData(method, args);
      assertCurrentData?.();
      const admitted = this.captureWorkerAdmission();
      if (!this.frameFedSettled) await this.untilFrameFedSettled(method);
      admitted?.(method, args);
      if (this.isDisposed) throw this.workerOwnerChanged(method, args);
      if (this.isDelegatedMirror) throw this.pageWriterUnavailable(method);
      if (!this.frameFed) {
        // A structurally unsupported LOCAL/COSIGNED mirror keeps its existing source writer.
        // A missing module/capability or a failed supported page engine must never reroute.
        if (this.pageWriteSupported === false && sendSource) {
          return await sendSource((sourceMethod, sourceArgs) => {
            admitted?.(sourceMethod, sourceArgs);
            if (this.isDelegatedMirror) throw this.pageWriterUnavailable(method);
          });
        }
        throw this.pageWriterUnavailable(method);
      }
      await this.untilPageMarkets();
      if (PAGE_ORDER_WRITES.has(method)) {
        await this.untilPageOrders();
        // A cancel names its order and is safe to send; an amend would be sized from rows
        // the page engine knows are unloaded or stale, and could over-fill.
        if (method === 'updateOrder' && (this.pageOrdersLoaded === false || this.pageOrdersStale)) {
          const message = PAGE_ORDERS_LOADING;
          throw new ExchangeError(message, { message, kind: 'timeout', outcome: 'notSent' });
        }
      }
      admitted?.(method, args);
      if (this.isDisposed) throw this.workerOwnerChanged(method, args);
      if (this.isDelegatedMirror) throw this.pageWriterUnavailable(method);
      assertCurrentData?.();
      return await (finishing ? this.finishWrite(send) : send());
    } catch (error) {
      const callerReports =
        (this.options.callerReportsPlacementFailures || isOrderFenced(error)) &&
        (method === 'placeOrder' || method === 'placeOrders' || method === 'placeOrderWithClientOrderId');
      if (!callerReports) {
        const requestId = method === 'cancelOrders' ? cancelTelemetryId(args[1]) : undefined;
        const report = () => this.reportCommandError(error, undefined, requestId);
        if (this.refusalNotices) this.refusalNotices.tell(report);
        else report();
      }
      throw error;
    } finally {
      if (bulkCancel) {
        this.pageBulkCancels -= 1;
        this.flushVisibleCancels();
      }
    }
  };

  private flushVisibleCancels = () => {
    if (this.pageBulkCancels || this.visibleCancelRunning || !this.visibleCancels.size) return;
    setTimeout(() => {
      if (this.pageBulkCancels || this.visibleCancelRunning) return;
      const next = this.visibleCancels.entries().next().value;
      if (!next) return;
      const [id, { order, assertCurrent }] = next;
      this.visibleCancels.delete(id);
      this.visibleCancelRunning = true;
      void this.command({ op: 'cancelVisibleOrder', order }, { report: false, assertCurrent })
        .catch(() => {})
        .finally(() => {
          this.visibleCancelRunning = false;
          this.flushVisibleCancels();
        });
    }, 0);
  };

  /** Source readiness cannot authorize the page engine's independent instrument read. */
  private untilPageMarkets = (): Promise<void> =>
    new Promise((resolve, reject) => {
      const finish = (error?: Error) => {
        clearTimeout(timeout);
        this.startupWaiters.delete(wake);
        if (error) reject(error);
        else resolve();
      };
      const wake = () => {
        const failure = this.engineFailure ?? this.startupFailure;
        if (failure || this.isDisposed) finish(failure ?? new Error('Exchange disposed during page market load'));
        else if (this.pageMarketsLoaded) finish();
      };
      const message = PAGE_MARKETS_LOADING;
      const timeout = setTimeout(() => {
        this.watchLatePageMarkets();
        finish(new ExchangeError(message, { message, kind: 'timeout', outcome: 'notSent' }));
      }, this.startupWriteWaitMs);
      this.startupWaiters.add(wake);
      wake();
    });

  /**
   * A page engine that has not yet taken its source's orders, or skipped an orders delta
   * while it waits for a snapshot, would refuse a cancel of a row the UI shows. Waits, bounded,
   * for them; then the write goes to the engine regardless.
   */
  private untilPageOrders = (): Promise<void> =>
    new Promise((resolve, reject) => {
      const finish = (error?: Error) => {
        clearTimeout(timeout);
        this.startupWaiters.delete(wake);
        if (error) reject(error);
        else resolve();
      };
      const wake = () => {
        const failure = this.engineFailure ?? this.startupFailure;
        if (failure || this.isDisposed) finish(failure ?? new Error('Exchange disposed during page order load'));
        else if (this.pageOrdersLoaded !== false && !this.pageOrdersStale) finish();
      };
      const timeout = setTimeout(() => finish(), Math.min(PAGE_ORDERS_WAIT_MS, this.startupWriteWaitMs));
      this.startupWaiters.add(wake);
      wake();
    });

  /**
   * The refused write is never resent; this only tells the user when trading works again.
   * Markets still missing after the give-up bound are reported once as an error.
   */
  private watchLatePageMarkets = () => {
    if (this.pageMarketsLateSince !== undefined) return;
    const since = Date.now();
    this.pageMarketsLateSince = since;
    const stop = () => {
      clearTimeout(giveUp);
      this.startupWaiters.delete(wake);
      this.pageMarketsLateSince = undefined;
    };
    const wake = () => {
      // An engine failure or disposal already reports itself.
      if (this.isDisposed || this.engineFailure || this.startupFailure) stop();
      else if (this.pageMarketsLoaded) {
        stop();
        const seconds = Math.round((Date.now() - since) / 1000);
        this.log(`${this.name} market details loaded ${seconds}s late; orders can be sent again.`, LogSeverity.Info);
      }
    };
    // Fires at most once: the watch stays open until the markets arrive.
    const giveUp = setTimeout(() => {
      const message = PAGE_MARKETS_MISSING;
      this.reportCommandError(new ExchangeError(message, { message, kind: 'timeout', outcome: 'notSent' }));
    }, PAGE_MARKETS_GIVE_UP_MS);
    this.startupWaiters.add(wake);
  };

  /** A mirror can be used before its host wires `callMethod`; calls wait for that bridge. */
  private untilWorkerBridge = async (assertCurrent?: () => void): Promise<() => boolean> => {
    const deadline = Date.now() + WORKER_BRIDGE_WAIT_MS;
    while (!this.emitter.hasListeners('callMethod')) {
      assertCurrent?.();
      if (this.isDisposed) throw new Error(`${this.name} disposed before its worker bridge was wired`);
      if (Date.now() >= deadline) throw new Error(`${this.name} worker bridge was not wired`);
      await new Promise((resolve) => setTimeout(resolve, WORKER_BRIDGE_POLL_MS));
    }
    return this.emitter.captureListenerGuard('callMethod');
  };

  private refuseOnMirror() {
    for (const method of WORKER_MIRROR_UNSUPPORTED_METHODS) {
      this[method] = () => {
        const message = `${method} is not available on the main-thread exchange: it runs in the account's worker`;
        throw new ExchangeError(message, { message, kind: 'unsupported', outcome: 'notSent' });
      };
    }
  }

  private forwardToWorker() {
    // A branded fallback answers locally; wrapping it would hide the brand `capabilities` reads.
    // The brand alone decides: a mirror learns the record (options included) only later.
    const capabilities = super.capabilities;
    const inert = new Set<string>(
      Object.entries(CAPABILITY_METHODS)
        .filter(([capability]) => !capabilities[capability as keyof ExchangeCapabilities])
        .map(([, method]) => method),
    );
    // Native account reads start an engine, so a mirror asks the worker's instead.
    // Journals are not forwarded: a mirror folds them itself from forwarded raw reads,
    // so the hosted server, which has no TS mappers, only serves those reads.
    type Method =
      | (typeof WORKER_FORWARDED_METHODS)[number]
      | (typeof NATIVE_ACCOUNT_READS)[number]
      | (typeof RUST_FORWARDED_METHODS)[number]
      | 'fetchClosedPnl';
    const methods: Method[] = [
      ...WORKER_FORWARDED_METHODS,
      ...NATIVE_ACCOUNT_READS,
      ...RUST_FORWARDED_METHODS,
      'fetchClosedPnl',
    ];
    type Args = Pick<WorkerMethodArguments, Method>;
    const install = <M extends Method>(
      method: M,
      members: { [K in Method]: (...args: Args[K]) => Promise<unknown> },
    ) => {
      // A capability-defined method this venue lacks stays absent, never a forwarder.
      if (inert.has(method) || typeof members[method] !== 'function') return;
      const local = members[method];
      // An engine-owning instance calls straight through, keeping its own synchronous refusals.
      const route = (...args: Args[M]): Promise<unknown> => {
        // The explicit flag, not isPublicDataOnly: a keyed account's mirror holds no key and derives public.
        if (this.routesToWorker && this.options.publicDataOnly === true && PRIVATE_HISTORY_READS.has(method))
          return Promise.reject(notReadOnPublicData(method));
        // Not fills: a server that runs the read converts their window by its own rule.
        const tooNew = method === 'fetchAccountGreeks' ? this.readTooNew(method) : undefined;
        if (tooNew) return Promise.reject(tooNew);
        if (
          method === 'fetchOHLCV' &&
          this.routesToWorker &&
          !this.isDelegatedMirror &&
          !getExchangeMetadata(this.name).fetchOHLCVInWorker
        )
          return Reflect.apply(this.fetchPageCandles, this, args);
        if (!this.routesToWorker) return local(...args);
        const viaWorker = (admitted: WorkerAdmission) =>
          this.callWorkerForOwner(admitted, method, ...args).then(
            (result) =>
              // Array properties do not survive every bridge, so the worker sends the replacement ID beside the IDs.
              method === 'updateOrder' ? decodeWorkerOrderIds(result) : rowsFromAccountFrame(method, result, args[0]),
            (error: unknown) => {
              // Mirrors report in withPageWriter, which honors caller-owned placement errors.
              // A LOCAL worker's marked failure is not reported twice by other forwarders.
              if (FRAME_FED_WRITES.has(method) && !this.isWorkerMirror) this.reportCommandError(error);
              throw error;
            },
          );
        if (this.isWorkerMirror && FRAME_FED_WRITES.has(method)) {
          return this.withPageWriter(method, args, () => local(...args), viaWorker);
        }
        if (this.frameFed && FRAME_FED_WRITES.has(method)) return local(...args);
        return viaWorker(this.captureWorkerAdmission());
      };
      const forwarded = FRAME_FED_WRITES.has(method)
        ? (...args: Args[M]) => this.trackWrite(() => route(...args))
        : route;
      Object.assign(members, { [method]: forwarded });
    };
    for (const method of methods) install(method, this);
  }

  private writesInFlight = 0;

  private trackWrite = <T>(send: () => Promise<T>): Promise<T> => {
    this.writesInFlight += 1;
    let sent: Promise<T>;
    try {
      sent = Promise.resolve(send());
    } catch (error) {
      this.writesInFlight -= 1;
      throw error;
    }
    return sent.finally(() => {
      this.writesInFlight -= 1;
    });
  };

  /** The engine holds a symbol until a newer orders read shows what became of an uncertain write; no time limit. */
  get holdsUncertainWrites(): boolean {
    return this.heldOrders() !== undefined;
  }

  /**
   * A user write here has not answered, or an uncertain one waits for the first orders asked of its
   * source. Time-limited: a coin held for longer shows in `holdsUncertainWrites` only.
   */
  get hasUnsettledWrites(): boolean {
    return (
      this.writesInFlight > 0 ||
      (this.sourceOrdersAsk !== undefined && this.sourceOrdersAsk.pause === undefined) ||
      this.sourceCancelChecks.length > 0 ||
      this.sourceOrderReads > 0 ||
      this.sourceOrdersAwaited !== undefined
    );
  }

  /** The startup sections this engine applied from frames itself; carried or seeded rows never set these. */
  get appliedSections(): Record<(typeof LOADED_SECTIONS)[number][1], boolean> {
    const sections = {} as Record<(typeof LOADED_SECTIONS)[number][1], boolean>;
    for (const [flag, name] of LOADED_SECTIONS) sections[name] = (this.nativeLoaded & flag) === flag;
    return sections;
  }

  private receiveCommandProgress = (progress: CommandProgress) => {
    if (this.isDisposed || this.engineFailure) return;
    try {
      this.emitter.emit('command-progress', progress);
    } finally {
      // Existing main-thread log consumers can retain IDs selected after an RPC
      // timed out, even before they adopt the typed progress event.
      if (progress.late && progress.receipts.length)
        this.log(`Late order identity receipt ${progress.receiptKey}: ${JSON.stringify(progress.receipts)}`);
    }
  };

  private receiveEngineFailure = (error: Error) => {
    if (this.engineFailure) return;
    this.engineFailure = error;
    this.startupFailure = error;
    markErrorReported(error);
    for (const wake of this.startupWaiters) wake();
    try {
      this.emitAndLogError(error);
    } finally {
      try {
        this.emitter.emit('engine-dead', error);
      } finally {
        this.dispose();
      }
    }
  };

  /** exchange-server's in-process source speaks the shared-feed protocol over an in-memory port. */
  private openSharedFeedPort = ():
    { port: RustPublicFeedPort; policy?: { handshakeTimeoutMs: number; inProcess: true } } | undefined => {
    if (this.options.publicFeed?.mode === 'shared') return { port: this.options.publicFeed.port };
    const external = this.options.externalPublicData;
    if (external?.type !== 'in-process' || !this.usesInProcessPublicData) return undefined;
    const [port, sourcePort] = inProcessPortPair();
    this.stopInProcessFeed = serveInProcessPublicData(external.source, sourcePort);
    return { port, policy: { handshakeTimeoutMs: IN_PROCESS_PUBLIC_FEED_TIMEOUT_MS, inProcess: true } };
  };

  private startEngine = async () => {
    await this.ensureHost();
    if (this.isDisposed || !this.host) throw new Error('Exchange disposed during startup');
    const sharedFeed = this.openSharedFeedPort();
    if (sharedFeed) {
      this.sharedPublicFeed = new RustPublicFeedClient(
        sharedFeed.port,
        rustPublicFeedIdentity(this.name, this.options),
        async (update) => {
          await this.host?.command(update);
          const wasReady = this.sharedPublicReady;
          if (
            this.requestSharedSnapshot &&
            update.tickers?.some(
              (ticker) =>
                this.store.marketsBySymbol[ticker.symbol] &&
                TICKER_FIELDS.some((field) => Number.isFinite(ticker[field])),
            )
          )
            this.sharedPublicReady = true;
          this.host?.flush();
          // An unchanged provider snapshot produces no frame or store notification.
          if (!wasReady && this.sharedPublicReady) for (const wake of this.startupWaiters) wake();
        },
        (error) => {
          this.startupFailure = error;
          for (const wake of this.startupWaiters) wake();
          this.emitAndLogError(error);
          markErrorReported(error);
          this.dispose();
        },
        { ...sharedFeed.policy, observations: new Frame(this.host.snapshot()).tickerObservations?.() !== undefined },
      );
      try {
        await this.sharedPublicFeed.connect();
      } catch (error) {
        this.dispose();
        throw error;
      }
      if (this.isDisposed || !this.host) throw new Error('Exchange disposed during startup');
      this.watchSharedHeldOptions();
      if (!this.sharedPublicFeed.isReady)
        this.log('In-process public data has not loaded; continuing private startup', LogSeverity.Warning);
    }
    // A fresh engine's full native snapshot clears the previous worker stream's
    // catalog/book baselines before any new deltas reach the main consumer.
    if (this.onFrame) this.applyEngineFrame(this.host.snapshot(), true, true);
    try {
      let applied: Promise<void> | undefined;
      for (;;) {
        const latest = this.syncPollingPolicy('startup');
        if (!latest || latest === applied) break;
        await latest;
        applied = latest;
        this.assertEngineAlive();
      }
    } catch (error) {
      this.startupFailure = error instanceof Error ? error : new Error(String(error));
      this.dispose();
      throw error;
    }
    // An injected signer binds address-bound slots before the venue starts.
    if (this.signerSetup instanceof DelegatedSignerSetup) await this.host?.prepareAddressSetup();
    if (this.isDisposed || !this.host) throw new Error('Exchange disposed during startup');
    this.host?.start();
    if (this.engineFailure) throw this.engineFailure;
    if (this.isDisposed || !this.host) throw new Error('Exchange disposed during startup');
    this.updateTickerSymbols();
    this.sendTickerInterest();
    if (this.receiptTickers.length) this.subscriptionCommand({ op: 'setTickerReceipts', symbols: this.receiptTickers });
    if (this.engineFailure) throw this.engineFailure;
    // Books, candles and fills go out at the venue's book cadence, the rest
    // at the store's, matching what the TS worker posts today.
    const multiplier = this.options.tuning?.dataUpdateThrottleMultiplier || 1;
    const bookMs = (exchangeMetadata[this.name]?.orderbookTickDelay || STORE_FLUSH_MS) * multiplier;
    this.flushTimers.push(
      setInterval(() => {
        this.updatePollingPolicy();
        this.host?.flush();
      }, STORE_FLUSH_MS * multiplier),
    );
    this.startSocketHealthCheck();
    if (bookMs < STORE_FLUSH_MS * multiplier) {
      this.flushTimers.push(setInterval(() => this.host?.flush(true), bookMs));
    }
    await this.completeStartup();
  };

  private completeStartup = async () => {
    try {
      await this.untilLoaded();
      this.assertEngineAlive();
      this.startupLoaded = true;
    } catch (error) {
      if (classifiedError(error)?.causeCode !== 'UNSUPPORTED_VENUE_ROUTE') this.dispose();
      throw error;
    }
    if (this.fetchAccountTier && !this.isPublicDataOnly) {
      void this.syncLighterTier();
      this.flushTimers.push(setInterval(() => void this.syncLighterTier(), LIGHTER_TIER_SYNC_MS));
    }
    // Only the engine that reads and signs for the account; it sends at most one setReferrer.
    if (this.capabilityRecord?.referrer && !this.isPublicDataOnly && !this.frameFed && !this.isWorkerMirror) {
      this.ensureReferrer(REFERRER_TRIES);
    }
    // Interval only: a background read never interleaves with the caller's first commands.
    if (this.capabilityRecord?.balanceInfo && !this.isPublicDataOnly) {
      this.flushTimers.push(setInterval(() => void this.syncBalanceInfo(), BALANCE_INFO_SYNC_MS));
    }
  };

  /** Unreported: a write no user asked for must never surface its failure. */
  private ensureReferrer = (tries: number) => {
    this.referrerTimer = undefined;
    if (this.isDisposed) return;
    this.command<string>({ op: 'ensureReferrer' }, { report: false }).then(
      (answer) => {
        if (answer !== 'pending' || this.isDisposed) return;
        if (tries <= 1) {
          this.log(REFERRER_GAVE_UP, LogSeverity.Info);
          return;
        }
        this.referrerTimer = setTimeout(() => this.ensureReferrer(tries - 1), REFERRER_RETRY_MS);
        this.referrerTimer.unref?.();
      },
      () => undefined,
    );
  };

  /** Native queries publish their balance metadata in the following SCXF flush. */
  private syncBalanceInfo = async () => {
    try {
      await this.command({ op: 'fetchBalanceInfo' }, { report: false });
      if (!this.isDisposed) this.host?.flush();
    } catch {
      // Retain the last successfully decoded native section.
    }
  };

  private syncLighterTier = async () => {
    try {
      const tier = await this.fetchAccountTier?.();
      if (tier && !this.isDisposed) this.host?.flush();
    } catch {
      // The engine reports tier-read failures itself; the last known tier stays.
    }
  };

  /** The whole current state as one frame, for a consumer that starts late. */
  snapshotFrame = () => {
    this.host?.flush();
    return this.host?.snapshot();
  };

  fetchEngineSnapshot = async (): Promise<EngineSnapshot> => this.captureEngineSnapshot();

  private captureEngineSnapshot(): EngineSnapshot {
    const frame = this.snapshotFrame();
    if (!frame) throw new Error('The account is still loading');
    return { frame };
  }

  /** A late shared subscriber receives the current native book without waiting for a trade. */
  snapshotOrderBook = (symbol: string): OrderBook | undefined => {
    const snapshot = this.snapshotFrame();
    return snapshot
      ? this.store.books(new Frame(snapshot)).find((entry) => entry.symbol === symbol)?.orderbook
      : undefined;
  };

  updateSymbolMetadata = async (symbol: string) => {
    if (this.isPublicDataOnly) return;
    // A page with cached or kept rows selects before this engine has its markets, and nothing asks again.
    if (this.startupState === 'pending') await this.startup?.catch(() => undefined);
    const capabilities = this.capabilityRecord;
    if (!capabilities) {
      this.log(`Symbol metadata for ${symbol} was not refreshed: the engine has not started`, LogSeverity.Warning);
      return;
    }
    const readsLeverage =
      capabilities.leverageQuery === 'onMetadata' || capabilities.leverageQuery === 'onReadAndMetadata';
    if (capabilities.maxLeverage !== 'query' && !readsLeverage) return;
    // Refreshed on every symbol selection, and a read can refuse routinely (portfolio margin).
    try {
      await this.untilNativeData(LOADED_FLAG.MARKETS, 'markets');
      if (this.isDisposed || !Object.hasOwn(this.store.marketsBySymbol, symbol)) return;
      if (capabilities.maxLeverage === 'query') {
        await this.fetchSymbolMaxLeverage(symbol);
        return;
      }
      await this.command<FetchedLeverage | null>({ op: 'fetchLeverage', symbol }, { report: false });
      this.host?.flush();
    } catch (error) {
      this.log(`Error refreshing leverage for ${symbol}: ${error}`, LogSeverity.Warning);
    }
  };

  private frameRecoveryPending = false;

  private receiveFrame = (buffer: ArrayBuffer) => {
    // A page write engine never republishes account state over its source's frames.
    if (this.isWorkerMirror) {
      const loaded = new Frame(buffer).status()?.loaded;
      if (loaded !== undefined) {
        this.pageMarketsLoaded = (loaded & LOADED_FLAG.MARKETS) !== 0;
        this.pageOrdersLoaded = (loaded & LOADED_FLAG.ORDERS) !== 0;
      }
      for (const wake of this.startupWaiters) wake();
      return;
    }
    this.applyEngineFrame(buffer, true);
  };

  private applyEngineFrame(buffer: ArrayBuffer, recover: boolean, snapshot = false) {
    const accepted = this.store.withOrdersReadProof(() => this.applyDirectFrame(buffer, snapshot) === true);
    if (!accepted && recover) this.recoverEngineFrame();
  }

  private applyDirectFrame(buffer: ArrayBuffer, snapshot: boolean): boolean | undefined {
    if (this.isDisposed) return;
    let frame: Frame | undefined;
    let notified: Set<string> | undefined;
    const rejected = (section: 'frame' | 'books' | 'candles', error: unknown) => {
      if (notified?.has(section)) return;
      (notified ??= new Set()).add(section);
      let symbols: readonly string[] = [];
      try {
        if (frame) symbols = this.store.marketSymbolsFor(frame);
      } catch {
        /* Unknown identities fan out. */
      }
      const signal = new WorkerFrameRecoveryScopes().reject(section, error, frame, symbols);
      if (section === 'frame' || section === 'books')
        this.dispatchFrameEvent(() => this.emitter.emit('workerBookFrameRejected', signal));
      if (this.isDisposed) return;
      if (section === 'frame' || section === 'candles')
        this.dispatchFrameEvent(() => this.emitter.emit('workerCandleFrameRejected', signal));
    };
    try {
      frame = new Frame(buffer);
      this.validateSourceFrameMetadata(frame);
    } catch (error) {
      this.invalidateFrameMarketIdentity();
      rejected('frame', error);
      diagnosticConsole.error('Invalid engine frame', error);
      if (frame && !this.isDisposed) {
        try {
          for (const fill of this.store.fills(frame)) {
            this.dispatchFrameEvent(() => this.emitter.emit('fill', fill));
            if (this.isDisposed) break;
          }
        } catch (fillError) {
          diagnosticConsole.error('Engine fill section failed', fillError);
        }
      }
      if (!this.isDisposed) this.dispatchFrameEvent(() => this.onFrame?.(buffer, snapshot));
      return;
    }
    const decoded = frame;
    const previousMarkets = this.store.markets;
    let needsSnapshot = false;
    try {
      this.store.apply(frame, !this.frameConsumerDecodesMarketData || this.feedBookListeners.size > 0, snapshot);
    } catch (error) {
      needsSnapshot = error instanceof FrameApplyError;
      if (error instanceof FrameApplyError && error.bookRejected) rejected('books', error);
      diagnosticConsole.error('Engine frame apply failed', error);
    }
    if (this.isDisposed) return;
    const read = <T>(section: () => T[], stream?: 'books' | 'candles'): T[] => {
      if (this.isDisposed) return [];
      try {
        return section();
      } catch (error) {
        needsSnapshot = true;
        if (stream) rejected(stream, error);
        diagnosticConsole.error('Engine frame section failed', error);
        return [];
      }
    };
    let receivedLoaded = this.nativeLoaded;
    try {
      receivedLoaded = frame.status()?.loaded ?? receivedLoaded;
      // A loaded section proves a real result; an HTTP 200 may only carry the venue's error.
      if (receivedLoaded & ~this.nativeLoaded) this.forgetLoadFailures();
      this.nativeLoaded = receivedLoaded;
    } catch (error) {
      needsSnapshot = true;
      diagnosticConsole.error('Engine status section failed', error);
    }
    const catalogChanged = previousMarkets !== this.store.markets;
    if (this.publicFeedObservers.size) {
      let publicChanged = catalogChanged;
      try {
        publicChanged ||= Boolean(frame.tickers() || frame.tickerDeltas() || frame.tickerObservations?.());
        if (frame.messageHandlerStats?.())
          for (const observer of this.publicFeedObservers)
            this.dispatchFrameEvent(() => observer.diagnostics?.(decoded));
      } catch (error) {
        needsSnapshot = true;
        diagnosticConsole.error('Engine public feed section failed', error);
      }
      if (publicChanged)
        for (const observer of this.publicFeedObservers) {
          this.dispatchFrameEvent(() => observer.updated(catalogChanged));
          if (this.isDisposed) return;
        }
    }
    let sharedFailure: Error | undefined;
    let sendSharedSnapshot = false;
    if (
      this.sharedPublicFeed &&
      receivedLoaded & LOADED_FLAG.MARKETS &&
      this.store.hasMarketIdentity &&
      (catalogChanged || !this.requestSharedSnapshot)
    ) {
      try {
        this.sharedPublicFeed.validateMarkets(this.store.markets);
        this.sharedValidatedMarkets = this.store.markets;
        const symbols = new Set(this.store.markets.map((market) => market.symbol));
        const gainedSymbols = [...symbols].some((symbol) => !this.sharedNativeSymbols.has(symbol));
        // Install before dispatch: a synchronous provider reply or recovery can
        // apply another frame with the same catalogue.
        this.sharedNativeSymbols = symbols;
        if (!this.requestSharedSnapshot || gainedSymbols) {
          this.requestSharedSnapshot = true;
          sendSharedSnapshot = true;
        }
      } catch (error) {
        sharedFailure = error instanceof Error ? error : new Error(String(error));
        this.startupFailure = sharedFailure;
      }
    }
    for (const fill of read(() => this.store.fills(decoded))) {
      this.dispatchFrameEvent(() => this.emitter.emit('fill', fill));
      if (this.isDisposed) return;
    }
    if (!this.frameConsumerDecodesMarketData || this.feedBookListeners.size) {
      for (const { symbol, orderbook } of read(() => this.store.books(decoded), 'books')) {
        const listeners = this.bookListeners.get(symbol);
        if (!this.capabilityRecord?.isolatedBookSubscriptions)
          listeners?.forEach((listener) => {
            if (this.isDisposed) return;
            if (!this.frameConsumerDecodesMarketData || this.feedBookListeners.has(listener))
              this.dispatchFrameEvent(() => listener(orderbook));
          });
        else if (listeners)
          for (const [id, listener] of [...listeners]) {
            if (this.isDisposed) return;
            if (listeners.has(id) && (!this.frameConsumerDecodesMarketData || this.feedBookListeners.has(listener)))
              this.dispatchFrameEvent(() =>
                listener({
                  bids: orderbook.bids.map((level) => ({ ...level })),
                  asks: orderbook.asks.map((level) => ({ ...level })),
                }),
              );
          }
        if (this.isDisposed) return;
      }
    }
    if (this.isDisposed) return;
    if (!this.frameConsumerDecodesMarketData || this.feedCandleListeners.size) {
      for (const { symbol, interval, candle } of read(() => this.store.candles(decoded), 'candles')) {
        this.candleListeners.get(`${symbol}:${interval}`)?.forEach((listener) => {
          if (this.isDisposed) return;
          if (!this.frameConsumerDecodesMarketData || this.feedCandleListeners.has(listener))
            this.dispatchFrameEvent(() => listener(candle));
        });
        if (this.isDisposed) return;
      }
    }
    if (this.isDisposed) return;
    this.dispatchFrameEvent(() => this.onFrame?.(buffer, snapshot));
    if (this.isDisposed) return;
    if (sharedFailure) {
      const failure = sharedFailure;
      this.dispatchFrameEvent(() => this.emitAndLogError(failure));
      markErrorReported(failure);
      this.dispose();
    } else {
      // Forward the catalog before a subscription can synchronously produce data.
      if (!this.publicDemandReady && this.nativeLoaded & LOADED_FLAG.MARKETS && !this.isDisposed) {
        this.publicDemandReady = true;
        const books = [...this.bookListeners];
        const candles = [...this.candleListeners];
        for (const [symbol, listeners] of books)
          if (this.bookListeners.get(symbol) === listeners && listeners.size) this.bookDemand(symbol, true);
        for (const [key, listeners] of candles)
          if (this.candleListeners.get(key) === listeners && listeners.size) {
            const separator = key.lastIndexOf(':');
            this.candleDemand(key.slice(0, separator), key.slice(separator + 1) as OHLCVOptions['interval'], true);
          }
      }
      if (sendSharedSnapshot) this.dispatchFrameEvent(() => this.sharedPublicFeed?.send({ op: 'snapshot' }));
    }
    for (const wake of this.startupWaiters) wake();
    return !needsSnapshot && !sharedFailure;
  }

  private recoverEngineFrame() {
    if (this.frameRecoveryPending || this.isDisposed || !this.host) return;
    this.frameRecoveryPending = true;
    try {
      const snapshot = this.captureEngineSnapshot();
      this.applyEngineFrame(snapshot.frame, false, true);
    } catch (error) {
      diagnosticConsole.error('Engine frame recovery failed', error);
    } finally {
      this.frameRecoveryPending = false;
    }
  }

  /**
   * A host-wide observer threw (TEALSTREET-NEXT-F87). Emitted as its own event, apart from this
   * exchange's log/error path, which may be what failed, and never as a toast: the order outcome is
   * unaffected. A worker bridges it as the `host-diagnostic` op.
   */
  private receiveHostDiagnostic = (diagnostic: HostObserverDiagnostic) => {
    // With no listener (CLI, MCP) the host's own fallback reports it: a warning through onLog.
    if (!this.emitter.hasListeners('host-diagnostic')) throw new Error('No host-diagnostic listener');
    this.emitter.emit('host-diagnostic', diagnostic);
  };

  private refusalNotices?: RefusalNotices;
  private isOrderStreamLive = false;

  /** A problem that is over must not be named by a later timeout. */
  private forgetLoadFailures = () => {
    this.lastLoadFailure = undefined;
    this.lastHttpFailure = undefined;
  };

  private noteLoadFailure = (event: EngineEvent) => {
    if (event.code === 'http.request_failed')
      this.lastHttpFailure = event.fields?.kind === 'timeout' ? 'HTTP request timed out' : 'HTTP request failed';
    else if (LOAD_FAILURE_CODES.has(event.code) && event.fields?.readKind !== 'referral')
      this.lastLoadFailure = loadFailureReason(event) ?? this.lastLoadFailure;
  };

  private receiveEvent = (event: EngineEvent) => {
    if (event.code === 'http.request_failed') event = { ...event, fields: { ...event.fields, venue: this.name } };

    if (event.code === 'startup.incomplete') {
      this.nativeStartupTags = startupDiagnosticTags(event);
      this.nativeStartupSampleAt = Date.now();
    }
    if (event.code === 'request.failed' || event.code === 'startup.incomplete')
      this.lastFailedPrivateReadKind =
        failedPrivateReadKind(event.fields?.lastFailedPrivateReadKind) ?? this.lastFailedPrivateReadKind;
    if (
      event.code === 'request.failed' &&
      failedPrivateReadKind(event.fields?.lastFailedPrivateReadKind) === 'discovery'
    )
      this.invalidateInfoCatalogue?.();
    // The referral read is no part of startup, so it never becomes a start timeout's reason.
    // Nor does a read that ran out of time: nobody answered, which is what a slow connection is.
    if (
      (event.code === 'request.failed' && event.fields?.readKind !== 'referral' && event.fields?.kind !== 'timeout') ||
      event.code === 'auth.rejected'
    )
      this.lastReadFailure = loadFailureReason(event) ?? this.lastReadFailure ?? event.message;
    this.noteLoadFailure(event);
    if (event.code === 'auth.rejected') this.noteAuthFailure();
    if (event.code === 'settings.held' && this.frameFed) this.refreshSourceSettings(event.fields?.symbol);
    if (event.code === 'orders.held' && this.frameFed) {
      this.askSourceForOrders(event.fields);
      this.heldOrdersKeeper?.save();
    }
    if (
      event.code === 'orders.cancel_check' &&
      this.frameFed &&
      typeof event.fields?.targets === 'string' &&
      event.fields.targets.length <= 32_768
    ) {
      try {
        const targets: unknown = JSON.parse(event.fields.targets);
        if (Array.isArray(targets) && targets.length <= 64) {
          for (const target of targets) {
            if (
              !target ||
              typeof target.id !== 'string' ||
              !target.id ||
              target.id.length > 128 ||
              typeof target.symbol !== 'string' ||
              !target.symbol ||
              target.symbol.length > 128
            )
              continue;
            this.sourceCancelChecks = this.sourceCancelChecks.filter(
              (c) => c.id !== target.id || c.symbol !== target.symbol,
            );
            this.sourceCancelChecks.push({ id: target.id, symbol: target.symbol });
            if (this.sourceCancelChecks.length > 64) this.sourceCancelChecks.shift();
          }
        }
      } catch {
        // An invalid control grants no confirmation and never suppresses the ordinary read.
      }
    }
    if (event.code === 'orders.refresh' && this.frameFed) {
      const named = typeof event.fields?.symbols === 'string' ? event.fields.symbols.split(',') : [''];
      this.refreshSourceOrders(named.includes('') ? undefined : named);
    }
    this.emitter.emit('engine-event', event);
    // Signals for whoever waits on a placement, not lines for the log.
    if (event.code === 'orders.stream_live') this.isOrderStreamLive = true;
    if (event.code === 'orders.stream_live' || event.code === 'order.accepted') return;
    // Only an explicit clock-advice listener replaces the generic info log.
    if (event.code === 'bybit.clock.corrected' && event.level === 'info' && this.emitter.hasListeners('clock-advice')) {
      this.emitter.emit('clock-advice', event);
      return;
    }
    // The venue cancelled the rest, so the user is told; a warning log alone is never shown.
    if (event.code === 'order.partially_filled' && this.emitter.hasListeners('warning')) {
      const partialFill = partialFillOf(event.fields);
      this.emitter.emit('warning', event.message, ...(partialFill ? [partialFill] : []));
      return;
    }
    // Their details are on the `engine-event` above; this is the text, for a host that does not read the code.
    if (SHOWN_WARNINGS.has(event.code) && this.emitter.hasListeners('warning')) {
      this.emitter.emit('warning', event.message);
      return;
    }
    if (event.level === 'error')
      this.emitAndLogError(
        event.code === 'ws.public_unavailable'
          ? `${exchangeMetadata[this.name]?.prettyName ?? this.name}: ${event.message}`
          : event.message,
        undefined,
        {
          engineEvent: event,
          classified: engineEventClassified(event),
          sentryTags: startupDiagnosticTags(event),
        },
      );
    else if (event.level !== 'debug') {
      // Browser logging consumes the string, not the optional structured third argument.
      const message =
        event.code === 'bitget.account.mode' || event.code === 'bitget.close.diagnostic'
          ? JSON.stringify(event)
          : event.message;
      this.log(message, event.level === 'warn' ? LogSeverity.Warning : LogSeverity.Info, event);
    }
  };

  get socketHost() {
    return this.host;
  }

  private startSocketHealthCheck = () => {
    if (this.isDisposed || this.socketHealthTimer !== undefined) return;
    let previousWall = Date.now();
    let previousEngine = this.socketHealthClock?.();
    const schedule = () => {
      this.socketHealthTimer = setTimeout(check, SOCKET_HEALTH_SYNC_MS);
      this.socketHealthTimer.unref?.();
    };
    const check = () => {
      this.socketHealthTimer = undefined;
      if (this.isDisposed) return;
      try {
        const now = Date.now();
        const engineNow = this.socketHealthClock?.();
        const engineElapsed =
          previousEngine !== undefined && engineNow !== undefined ? engineNow - previousEngine : undefined;
        const gap = engineElapsed === undefined ? 0 : now - previousWall - engineElapsed;
        // Receipts before the sample predate the pause. Within the sample,
        // a pause longer than all active time also proves receipts at least gap-old.
        const suspendedBefore =
          gap > 1_000
            ? Math.max(previousWall, engineElapsed !== undefined && gap > engineElapsed ? now - gap : previousWall)
            : undefined;
        previousWall = now;
        previousEngine = engineNow;
        // The host retains each physical socket's obligation across normal ticks;
        // aggregate channel handles cannot distinguish fresh/uninitialized siblings.
        this.host?.reconnectSockets(undefined, { staleBefore: now - RUST_SOCKET_STALE_MS, suspendedBefore });
        this.syncSocketHealthToStore();
      } finally {
        if (!this.isDisposed) schedule();
      }
    };
    schedule();
  };

  /** Publish engine socket observations; the engine still owns reconnection. */
  override syncSocketHealthToStore = () => {
    if (this.isDisposed) return;
    const shared = this.sharedPublicFeed
      ? { isInitialized: this.sharedPublicReady, isHealthy: this.sharedPublicReady }
      : undefined;
    const diagnostics = this.readReconnectDiagnostics?.();
    const health = {
      ...summarizeSocketHealth(this.getPublicSockets(), this.getPrivateSockets(), shared),
      ...(diagnostics ? { reconnectDiagnostics: diagnostics } : {}),
    };
    const current = this.store.socketHealth;
    // A private stream delivering again proves the key; later rejections still count.
    // Native health publication may lag a close, so track the transport transition here.
    const initialized = health.privateInitialized && !this.privateSocketInitialized;
    this.privateSocketInitialized = health.privateInitialized;
    if (initialized) this.recordAuthSuccess();
    if (current && (Object.keys(health) as (keyof typeof health)[]).every((key) => current[key] === health[key]))
      return;
    // Native socket-health sections own the published state.
  };

  private receiveLog = (level: 'info' | 'warning' | 'error', message: string) => {
    if (level === 'error') this.emitAndLogError(message);
    else this.log(message, level === 'warning' ? LogSeverity.Warning : LogSeverity.Info);
  };

  /** Private accounts need markets and account state; public-only sessions also need tickers. */
  private untilLoaded = () =>
    new Promise<void>((resolve, reject) => {
      const ready = () => {
        const loaded = (flags: number) => (this.nativeLoaded & flags) === flags;
        const account =
          this.isPublicDataOnly ||
          (loaded(LOADED_FLAG.BALANCE | LOADED_FLAG.ORDERS | LOADED_FLAG.POSITIONS) && this.store.hasAccountState);
        const publicReady = !this.isPublicDataOnly || (loaded(LOADED_FLAG.TICKERS) && this.store.hasTickerState);
        const sharedReady =
          !this.sharedPublicFeed || (this.sharedPublicReady && this.sharedValidatedMarkets === this.store.markets);
        return loaded(LOADED_FLAG.MARKETS) && this.store.hasMarketIdentity && publicReady && account && sharedReady;
      };
      const wake = () => {
        if (!this.startupFailure && !this.isDisposed && !ready()) return;
        this.startupWaiters.delete(wake);
        if (this.startupFailure || this.isDisposed)
          reject(this.startupFailure ?? new Error('Exchange disposed during startup'));
        else resolve();
      };
      this.startupWaiters.add(wake);
      wake();
    });

  /** Valid once the account's balance loads; the engine's first error says why not. */
  validateAccount = (): Promise<ValidateAccountResult> => {
    if (deriveSignerSetupMapping(this.name) === 'asterdex' && !this.isPublicDataOnly && this.asterApiVersion === 'v1') {
      return Promise.resolve({ error: ASTER_V1_RETIRED, kind: 'authInvalid' });
    }
    if (this.bridgeConstruction.apiKeyIndexRequired) {
      const index = parseLighterApiKeyIndex(this.options.apiKeyIndex);
      if (index === undefined || index < 0 || index > 255) {
        return Promise.resolve({ error: 'Invalid API key index. Expected an integer from 0 to 255.' });
      }
    }
    this.forgetLoadFailures();
    return new Promise((resolve) => {
      let settled = false;
      let started = false;
      const finish = (result: ValidateAccountResult) => {
        if (settled) return;
        settled = true;
        this.emitter.off('error', onError);
        unsubscribe();
        clearTimeout(timeout);
        resolve(result);
      };
      // Venues log the reason just before StartupFailed in the same batch; let the typed failure win.
      const onError = (message: unknown) =>
        queueMicrotask(() => {
          if (this.startupFailure) return loaded();
          finish({ error: typeof message === 'string' && message ? message : 'Invalid API key or secret' });
        });
      const loaded = () => {
        if (this.startupFailure) {
          const { kind } = this.startupFailure as { kind?: ExchangeErrorKind };
          return finish(kind ? { error: this.startupFailure.message, kind } : { error: this.startupFailure.message });
        }
        if (this.isDisposed) return finish({ error: 'Exchange disposed during account validation' });
        if (
          started &&
          (this.store.loaded.balance ||
            (this.capabilityRecord?.publicCatalogueValidation &&
              this.isPublicDataOnly &&
              this.store.loaded.markets &&
              this.store.loaded.tickers))
        )
          finish({ error: '', balance: this.store.balance });
      };
      this.emitter.on('error', onError);
      const unsubscribe = this.store.subscribe(loaded);
      // This covers the engine's load and a full startup, so it says nothing about the key.
      const timeout = setTimeout(() => {
        const reason = this.lastLoadFailure ?? this.lastHttpFailure;
        finish({
          error: reason ? `${VALIDATE_ACCOUNT_TIMEOUT} ${shownReason(reason)}` : VALIDATE_ACCOUNT_TIMEOUT,
          kind: 'timeout',
        });
      }, VALIDATE_ACCOUNT_TIMEOUT_MS);
      loaded();
      if (!settled)
        this.start().then(
          () => {
            started = true;
            loaded();
          },
          (error) =>
            error instanceof ExchangeError && error.kind
              ? finish({ error: error.message, kind: error.kind })
              : onError(String(error?.message ?? error)),
        );
    });
  };

  /** `op` is the failed command's, when known: only a listed read is tagged transient. */
  private reportCommandError = (error: unknown, op?: string, cancelRequestId?: string): void => {
    // The terminal engine notification already reports all interrupted commands.
    if (this.engineFailure) {
      markErrorReported(error);
      return;
    }
    if (this.isDisposed || isErrorReported(error)) return;
    markErrorReported(error);
    try {
      if (isPhemexTradingCapacityRefusal(error)) {
        this.emitter.emit('warning', error.message);
        return;
      }
      const transientRead =
        op !== undefined && TRANSIENT_READ_OPS.has(op) && isTransportFailure(classifiedError(error));
      const bracketLinks = (error as { bracketLinks?: BracketLinkFacts } | null | undefined)?.bracketLinks;
      this.emitAndLogError(error instanceof Error ? error : String(error), undefined, {
        ...(transientRead ? { transientRead, sentryTags: { transient_read_op: op } } : {}),
        ...(cancelRequestId ? { cancelRequestId } : {}),
        ...(bracketLinks
          ? {
              sentryTags: {
                bracket_links_restore: bracketLinks.outcome,
                ...(bracketLinks.refusal ? { bracket_links_refusal: bracketLinks.refusal } : {}),
              },
              sentryExtra: { bracketLinks },
            }
          : {}),
      });
    } catch {
      /* Diagnostic listeners cannot replace the original write outcome. */
    }
  };

  /** `report: false` is for background reads whose caller owns the failure's visibility. */
  private command = async <T>(
    command: { op: string; [field: string]: unknown },
    {
      report = true,
      timing,
      timeoutMs,
      assertCurrent,
      beforeSend,
      cancelRequestId,
      anyway = false,
    }: {
      report?: boolean;
      timing?: WriteTiming;
      timeoutMs?: number;
      assertCurrent?: () => void;
      beforeSend?: () => void;
      cancelRequestId?: string;
      /** The trader sends this held close anyway. */
      anyway?: boolean;
    } = {},
  ): Promise<T> => {
    // The admitted op: eligibility and reporting never re-read a caller-owned object.
    const { op } = command;
    // Unreported: the account has nothing to read, which is not an error the user caused.
    if (this.options.publicDataOnly === true && PRIVATE_HISTORY_OPS.has(op))
      return Promise.reject(notReadOnPublicData(op));
    // Both clocks at the first handoff: the host enforces its own, which an explicit transport owns.
    let firstHandoff: { monotonic: number; engine: number } | undefined;
    let heldWrites: HeldWrite[] = [];
    let answered = false;
    const send = async (wire: { op: string; [field: string]: unknown }, resend = false): Promise<T> => {
      if (resend && this.options.publicDataOnly === true && PRIVATE_HISTORY_OPS.has(op)) throw notReadOnPublicData(op);
      if (this.isDelegatedMirror) throw this.pageWriterUnavailable(op);
      if (this.engineFailure) throw this.engineFailure;
      if (this.isDisposed) throw new Error(`${this.name} was closed`);
      // A cold wasm fetch: the worker takes calls before its engine is built. Reads wait.
      if (!this.host && this.startupState === 'pending' && COLD_START_READS.test(op)) await this.ensureHost();
      this.refuseWriteBeforeEngine();
      if (!this.host) throw new Error(`${this.name} is still loading`);
      if (this.requireCapabilities('command').finiteCommandNumbers) {
        const invalid = (value: unknown): boolean =>
          typeof value === 'number'
            ? !Number.isFinite(value)
            : Boolean(value && typeof value === 'object' && Object.values(value).some(invalid));
        if (invalid(wire)) throw new Error('Coinbase command numbers must be finite');
      }
      // A call admitted before readiness must still belong to this engine at handoff.
      if (!this.algoOwnerCurrent(this.twapOwnerBinding)) {
        const message = `${this.name} ${op} was not sent: owner changed; recreate the account worker`;
        const error = new ExchangeError(message, { message, kind: 'invalidInput', outcome: 'notSent' });
        // Retire without algo cleanup cancels, including before startAlgos installs its check.
        this.host.dispose();
        this.receiveEngineFailure(error);
        throw error;
      }
      // One caller deadline covers both sends; the resend gets what is left of it at handoff.
      let waitMs = timeoutMs;
      if (resend) {
        const elapsedMs = firstHandoff
          ? Math.max(performance.now() - firstHandoff.monotonic, this.engineNow() - firstHandoff.engine, 0)
          : NaN;
        waitMs = Math.floor(timeoutMs! - elapsedMs);
        if (!(waitMs >= DISCONNECT_RESEND_MIN_MS && waitMs <= timeoutMs!)) throw RESEND_EXPIRED;
      } else firstHandoff = { monotonic: performance.now(), engine: this.engineNow() };
      const options = {
        ...(assertCurrent ? { assertCurrent } : {}),
        ...(beforeSend ? { beforeSend } : {}),
        ...(anyway ? { anyway } : {}),
        ...(timing ? { onStage: timing.mark } : {}),
        ...(waitMs !== undefined ? { timeoutMs: waitMs } : {}),
      };
      if (this.heldOrdersKeeper) {
        const orders = wire.op === 'placeOrders' ? (wire.orders as unknown[]).length : 0;
        const landsInMs = waitMs ?? commandWaitMs(this.commandTimeoutMs, orders);
        heldWrites = this.heldOrdersKeeper.sending(this.coinsWritten(wire), landsInMs);
      }
      const linked = RESTART_STATE_OPS.has(op);
      // Another tab may have placed the bracket this command is about.
      if (linked) this.saveRestartState();
      const sent = Object.keys(options).length ? this.host.command(wire, options) : this.host.command(wire);
      // A leg being moved is pending from here, so no other tab takes its cancelled order for a closed leg.
      if (linked) this.saveRestartState();
      return (await sent) as T;
    };
    try {
      try {
        const result = await send(command);
        answered = true;
        return result;
      } catch (error) {
        // Only a caller that states its own deadline (the page candle source) gets a resend: a
        // worker-served read cannot see its mirror's wait, which may already have ended.
        if (timeoutMs === undefined || !isReadLostToDisconnect(op, error) || this.isDisposed) throw error;
        // A plain copy whose op is still the admitted read; serialization runs no caller code later.
        let wire: { op: string; [field: string]: unknown };
        try {
          wire = JSON.parse(JSON.stringify(command));
        } catch {
          throw error;
        }
        if (wire?.op !== op) throw error;
        try {
          return await send(wire, true);
        } catch (resendError) {
          // Too little time left, or a shortened wait expiring before the engine's own request
          // budget (ED8): the read is still the one lost to the disconnect, not a wedged engine.
          let hostTimeout = resendError === RESEND_EXPIRED;
          try {
            hostTimeout ||= (resendError as { code?: unknown })?.code === 'COMMAND_TIMEOUT';
          } catch {
            /* An unreadable resend failure is reported as itself. */
          }
          throw hostTimeout ? error : resendError;
        }
      }
    } catch (error) {
      try {
        const outcome = classifiedError(error)?.outcome;
        answered = outcome === 'notSent' || outcome === 'rejected';
      } catch {
        /* An unreadable failure is no answer, and reaches the caller as itself. */
      }
      if (op === 'cancelOrders' || op === 'cancelOrdersWithSymbols') this.noteBracketLinks(error);
      // The web's placement failure names the order; a second raw report would only repeat it.
      const callerReports = op === 'placeOrders' && this.options.callerReportsPlacementFailures;
      // Nothing was sent and the caller gets the rejection: break-even tries again and may still succeed.
      const fencedPlacement = op === 'placeOrders' && isOrderFenced(error);
      // A history the venue cannot give (MEXC income other than funding) is no failure to show.
      const unsupportedHistory =
        PRIVATE_HISTORY_OPS.has(op) && error instanceof ExchangeError && error.kind === 'unsupported';
      // A venue's kline rate limit is paced by the caller's history backoff (ECD): a breadcrumb, not an error.
      const candleKind = op === 'fetchCandles' ? classifiedError(error)?.kind : undefined;
      const candleQueueFull =
        op === 'fetchCandles' &&
        candleKind === 'internal' &&
        error instanceof Error &&
        (error.message === 'The account’s request queue is full. Try again shortly.' ||
          error.message === "The account's request queue is full. Try again shortly.");
      // A market the venue does not list (another venue's id, a delisting): the chart shows no data.
      if (candleKind === 'rateLimited' || candleQueueFull || candleKind === 'unsupported') {
        markErrorReported(error);
        const label = candleKind === 'unsupported' ? 'candle read unavailable' : 'candle read rate limited';
        diagnosticConsole.warn(label, error);
      } else if (fencedPlacement) {
        diagnosticConsole.warn('placement waits for a fresh orders read', error);
      } else if (report && !callerReports && !unsupportedHistory) {
        if (cancelRequestId) this.reportCommandError(error, op, cancelRequestId);
        else this.reportCommandError(error, op);
      }
      throw error;
    } finally {
      if (RESTART_STATE_OPS.has(op)) {
        this.saveRestartState();
        this.heldOrdersKeeper?.settled(heldWrites, answered);
      }
    }
  };

  /** Put on a failed order cancel why this page engine may not know a bracket's legs (TEAL-501). */
  private noteBracketLinks(error: unknown) {
    const restore = this.restartRestore;
    if (!restore || !(error instanceof Error) || !Object.isExtensible(error)) return;
    const { at, ...facts } = restore;
    let links: { held?: number; droppedOpen?: number } | undefined;
    try {
      links = this.host?.restartLinks?.();
    } catch {
      /* A dead engine still reports its restore. */
    }
    const bracketLinks: BracketLinkFacts = {
      ...facts,
      ...(links?.held !== undefined ? { held: links.held } : {}),
      ...(links?.droppedOpen !== undefined ? { droppedOpen: links.droppedOpen } : {}),
      engineAgeSeconds: Math.round((this.engineNow() - at) / 1000),
    };
    Object.assign(error, { bracketLinks });
  }

  /** Hold a coin an earlier page engine of this account left without an answer. */
  private holdEarlierOrder = (
    coin: string,
    landsInMs: number,
    endsInMs: number,
    apart?: string[],
  ): boolean | 'busy' => {
    if (!this.host || this.isDisposed || this.engineFailure) return false;
    if (this.host.handingOffHttp) return 'busy';
    try {
      return this.host.holdOrders?.(coin, landsInMs, endsInMs, apart) ?? false;
    } catch (error) {
      this.log(`${this.name} could not hold an earlier unanswered order: ${String(error)}`, LogSeverity.Warning);
      return false;
    }
  };

  /** A source without read covers names no hold to ask for: only a snapshot it writes later lifts one. */
  private askForLaterSnapshot = (pause: number) => {
    clearTimeout(this.heldSnapshotTimer);
    this.heldSnapshotTimer = setTimeout(() => {
      this.heldOrdersKeeper?.save();
      if (this.isDisposed || !this.heldOrdersKeeper?.holding || this.heldOrders() !== undefined) return;
      if (this.pageBaseline) this.emitter.emit('frameFed:needsSnapshot');
      this.askForLaterSnapshot(Math.min(pause * 2, SOURCE_ORDERS_LONGEST_PAUSE_MS));
    }, pause);
  };

  /** The coins a command may place or change an order on; `''` when its order is unknown here. */
  private coinsWritten = (wire: { op: string; [field: string]: unknown }): string[] => {
    if (wire.op === 'placeOrders') return (wire.orders as { symbol: string }[]).map(({ symbol }) => symbol);
    if (wire.op === 'amendOrderWithSymbol') return [wire.symbol as string];
    if (wire.op !== 'amendOrder') return [];
    return [this.store.orders.find(({ id }) => id === wire.id)?.symbol ?? WHOLE_ACCOUNT];
  };

  /** Share this page engine's restart state with the account's other and later engines. */
  private saveRestartState() {
    const host = this.host;
    const scope = this.restartScope;
    if (!host || !scope) return;
    try {
      this.restartStateSaved = saveRestartState(host, scope, this.restartStateSaved);
      this.restartSaveError = undefined;
    } catch (error) {
      // A restarted engine then names this account's bracket legs instead of cancelling them.
      this.restartStateSaved = undefined;
      const reason = String(error);
      if (reason === this.restartSaveError) return;
      this.restartSaveError = reason;
      diagnosticConsole.warn(`${this.name} bracket links not saved for a restart`, error);
    }
  }

  /** A write that waited could go out after its caller timed out; failing lets the user retry. */
  private refuseWriteBeforeEngine() {
    if (this.host || this.startupState !== 'pending') return;
    const message = `${this.name} is still loading; nothing was sent. Try again once it loads.`;
    throw new ExchangeError(message, { message, kind: 'invalidInput', outcome: 'notSent' });
  }

  /** Stop placements and amendments while the connection is still available for cleanup.
   * A mirror closes its own admission at once and the worker's engine, which sends the writes. */
  stopAcceptingNewOrders = async (): Promise<void> => {
    this.acceptingNewOrders = false;
    if (this.routesToWorker) await this.callWorker('stopAcceptingNewOrders');
  };

  private assertAcceptingNewOrders(): void {
    if (this.acceptingNewOrders) return;
    const message = `${this.name} account is shutting down; no order was sent.`;
    throw new ExchangeError(message, { message, kind: 'invalidInput', outcome: 'notSent' });
  }

  /** A user write: its stages are stamped, and emitted here unless a caller in another thread owns them. */
  private writeCommand = async <T>(
    claimed: ReturnType<typeof claimWriteTiming>,
    command: { op: string; [field: string]: unknown },
    assertCurrent?: () => void,
    cancelRequestId?: string,
    beforeSend?: () => void,
    anyway = false,
  ): Promise<T> => {
    try {
      if (command.op === 'placeOrders' || command.op === 'amendOrder' || command.op === 'amendOrderWithSymbol') {
        this.assertAcceptingNewOrders();
      }
      const result = await this.command<T>(command, {
        timing: claimed.timing,
        assertCurrent,
        beforeSend,
        cancelRequestId,
        anyway,
      });
      if (claimed.owned) emitWriteTiming(this, claimed.timing, 'ok');
      return result;
    } catch (error) {
      if (claimed.owned) emitWriteTiming(this, claimed.timing, 'error');
      throw error;
    }
  };

  private subscriptionCommand = (command: { op: string; [field: string]: unknown }): void => {
    if (!this.host || this.isDisposed || this.engineFailure) return;
    void this.command(command).catch(() => {
      /* command() owns error reporting. */
    });
  };

  placeOrders = async (orders: AsterDEXPlaceOrderOpts[]) => {
    this.assertAcceptingNewOrders();
    const assertOwner = this.capturePageWriteAdmission('placeOrders', [orders]);
    const assertCurrentData = this.captureCurrentData('placeOrders', [orders]);
    const assertCurrent = () => {
      assertOwner();
      assertCurrentData?.();
    };
    const timing = claimWriteTiming('placeOrders');
    const ready = this.writeCapabilitiesFor('placeOrders');
    const capabilities = ready instanceof Promise ? await ready : ready;
    for (const order of orders) {
      if (order.impliedVolatility === undefined) continue;
      if (!this.capabilityRecord?.options) this.rejectPreflight('Options are not enabled on this account');
      if (
        typeof order.impliedVolatility !== 'number' ||
        !Number.isFinite(order.impliedVolatility) ||
        order.impliedVolatility <= 0
      ) {
        this.rejectPreflight('impliedVolatility must be finite and positive');
      }
    }
    if (!capabilities.stpControls && orders.some((order) => order.stpMode !== undefined)) {
      this.rejectPreflight(`${this.name} does not support AsterDEX stpMode`);
    }
    const isBybit = capabilities.bybitExecutionControls;
    if (!isBybit && orders.some((order) => 'bybitBbo' in order || 'bybitSlippageToleranceTicks' in order)) {
      this.rejectPreflight(`${this.name} does not support Bybit BBO or TickSize controls`);
    }
    if (!isBybit) {
      for (const order of orders) {
        for (const field of ['amount', 'price', 'triggerPrice', 'stopLoss', 'takeProfit', 'maxSlippagePct'] as const) {
          const value = order[field];
          if (value !== undefined && (typeof value !== 'number' || !Number.isFinite(value))) {
            this.rejectPreflight(`${this.name} ${field} must be finite`);
          }
        }
      }
    }
    this.assertCallerClientOrderIds(orders);
    if (isBybit) {
      for (const order of orders) {
        for (const field of ['amount', 'price', 'triggerPrice', 'stopLoss', 'takeProfit'] as const) {
          const value = order[field];
          if (value !== undefined && (typeof value !== 'number' || !Number.isFinite(value))) {
            this.rejectPreflight(`Bybit ${field} must be finite`);
          }
        }
        if (
          capabilities.rejectClientSlippage &&
          (order.maxSlippagePct !== undefined || 'bybitBbo' in order || 'bybitSlippageToleranceTicks' in order)
        ) {
          this.rejectPreflight('HyroTrader does not support client-defined slippage or Bybit execution controls');
        }
        const ticks = 'bybitSlippageToleranceTicks' in order ? order.bybitSlippageToleranceTicks : undefined;
        if (ticks !== undefined && (typeof ticks !== 'number' || !Number.isFinite(ticks))) {
          this.rejectPreflight('Bybit bybitSlippageToleranceTicks must be finite');
        }
        if (order.maxSlippagePct !== undefined && !Number.isFinite(order.maxSlippagePct)) {
          this.rejectPreflight('Bybit maxSlippagePct must be finite');
        }
      }
    }
    if (capabilities.stpControls) for (const order of orders) this.validateAsterStp(order.stpMode);
    for (const order of orders) this.attemptedPlacementSymbols.add(order.symbol);
    assertCurrent();
    const sendTimed = (claimed: typeof timing, anyway = false) =>
      this.writeCommand<string[]>(
        claimed,
        { op: 'placeOrders', orders },
        undefined,
        undefined,
        assertCurrentData,
        anyway,
      );
    const isConfirmed = this.frameFed ? confirmsOnPage(this.name) : this.options.confirmPlacements;
    const confirm = (deliver: () => Promise<string[]>) =>
      isConfirmed && decidesAfterAnswer(this.name) ? this.confirmPlaced(orders, deliver, assertCurrent) : deliver();
    // Long after this call returned, so it waits for the exchange's decision itself.
    const sendAnyway = async () => {
      assertCurrent();
      return confirm(() => sendTimed(claimWriteTiming('placeOrders'), true));
    };
    const onlyCloses = orders.length > 0 && orders.every((order) => order.reduceOnly || order.close);
    const send = async () => {
      try {
        return await sendTimed(timing);
      } catch (error) {
        if (!isOrderFenced(error)) throw error;
        // Nothing went out before: the engine refused it, and then sends no more than is open.
        const sendAgain = () => {
          assertCurrent();
          return sendTimed(claimWriteTiming('placeOrders'));
        };
        // A Spot sell closes too, but nothing needs reading: what is held may be sold twice, never short.
        if (orders.length > 0 && orders.every(this.isSpotSell) && this.host?.spotSellsOwnCoins?.()) {
          this.offerCloseAnyway(orders, error, sendAnyway);
          throw error;
        }
        if (!onlyCloses || !capabilities.freshPositions) throw error;
        // The engine lets a stop that can only close out after a read that failed as well.
        const areStops = orders.every(({ type }) => type === OrderType.StopLoss || type === OrderType.TakeProfit);
        if (!(await this.readForHeldClose()) && !areStops) {
          this.offerCloseAnyway(orders, error, sendAnyway);
          throw error;
        }
        return sendAgain().catch((refusal: unknown) => {
          if (isOrderFenced(refusal)) this.offerCloseAnyway(orders, refusal, sendAnyway);
          throw refusal;
        });
      }
    };
    return confirm(send);
  };

  private heldCloseRead: Promise<boolean> | undefined;

  /**
   * An unconfirmed order holds back every new one on its coin. A close needs no order list: what is open is
   * read afresh and handed to this engine, which then lets a close or a stop of that size out. Closes that
   * wait together share one read. False when nothing usable came in time.
   */
  private readForHeldClose = (): Promise<boolean> => {
    if (this.heldCloseRead) return this.heldCloseRead;
    const askedAt = this.engineNow();
    const step = ++this.closeSteps;
    let limit: ReturnType<typeof setTimeout> | undefined;
    const late = new Promise<undefined>((resolve) => {
      limit = setTimeout(() => resolve(undefined), HELD_CLOSE_READ_MS);
    });
    const read = Promise.race([this.readPositions(), late])
      .then(
        (answer) => {
          const usable = isFreshPositionsRead(answer) ? answer : null;
          const isUsable = this.host?.positionsRead?.(askedAt, usable) ?? false;
          if (isUsable) this.lastCloseRead = step;
          return isUsable;
        },
        (error: unknown) => {
          this.log(`${this.name} could not read positions for a close: ${errorMessage(error)}`, LogSeverity.Warning);
          this.host?.positionsRead?.(askedAt, null);
          return false;
        },
      )
      .finally(() => {
        clearTimeout(limit);
        this.heldCloseRead = undefined;
      });
    this.heldCloseRead = read;
    return read;
  };

  private isSpotSell = ({ symbol, side }: PlaceOrderOpts): boolean =>
    side === OrderSide.Sell && this.store.marketsBySymbol[symbol]?.isSpot === true;

  /** What each order would close now, as the position is listed: coins, or quote on an inverse market. As the
   * engine does it (`close_read.rs`): market and limit orders share what is open, and a cut size fits the lot. */
  private closeSizes = (orders: readonly PlaceOrderOpts[]): CloseSize[] => {
    const taken = new Map<string, number>();
    return orders.map(({ symbol, side, amount, type }) => {
      const market = this.store.marketsBySymbol[symbol];
      if (market?.isSpot) return { symbol, side, size: nativeToBase(amount, market), unit: market.base, isSpot: true };
      const closes = side === OrderSide.Sell ? PositionSide.Long : PositionSide.Short;
      const position = this.store.positions.find((row) => row.symbol === symbol && row.side === closes);
      const key = `${symbol}:${side}`;
      const shares = type === OrderType.Market || type === OrderType.Limit;
      const listed = (market && position && nativePositionSize(position, market)) || 0;
      const open = shares ? Math.max(0, listed - (taken.get(key) ?? 0)) : listed;
      const step = market?.precision.amount ?? 0;
      const whole = step > 0 ? adjust(Math.floor(open / step + 1e-9) * step, step) : open;
      // Zero is a whole-position stop's own size.
      const native = amount > 0 && amount <= open ? amount : amount > 0 && whole > 0 ? whole : open;
      if (shares) taken.set(key, (taken.get(key) ?? 0) + native);
      const size = market?.isInverse ? nativeToQuote(native, market) : market ? nativeToBase(native, market) : 0;
      return { symbol, side, size, unit: (market?.isInverse ? market.quote : market?.base) ?? '' };
    });
  };

  /** Numbers the steps below in the order they happen; a page's clock can stand still between two. */
  private closeSteps = 0;
  /** The step at which the last usable read for a held close was asked for. */
  private lastCloseRead = 0;
  /** The last close sent anyway by coin and side. */
  private closesSentAnyway = new Map<string, SentAnyway>();

  /** What is open for a close of that coin and side, as listed. */
  private listedOpen = (symbol: string, side: OrderSide): number => {
    const closes = side === OrderSide.Sell ? PositionSide.Long : PositionSide.Short;
    return this.store.positions.find((row) => row.symbol === symbol && row.side === closes)?.contracts ?? 0;
  };

  /**
   * Nobody knows what is open, or whether the unconfirmed order is a close itself, so only the trader can decide.
   * `close-held` carries `closeAnyway`, which sends the sizes the trader saw, or says what they are now. Of all the
   * offers for one coin and side that are open when one is sent, only that one goes out: a second press of the same
   * close gives its answer, and any other close is refused, as part of it may never have been sent.
   * A later one waits until the list shows that the earlier close took effect, or a read was asked for after it.
   */
  private offerCloseAnyway = (orders: PlaceOrderOpts[], refusal: unknown, sendAnyway: () => Promise<string[]>) => {
    if (!this.host?.takesAnyway) return;
    const offered = ++this.closeSteps;
    const sides = orders.map(({ symbol, side, type, price, triggerPrice }) => {
      const closesNow = type === OrderType.Market || type === OrderType.Limit;
      // A stop or take profit only waits, so each stands for itself.
      const key = [symbol, side, ...(closesNow ? [] : [type, price, triggerPrice])].join(':');
      return { key, symbol, side, closesNow };
    });
    const same = JSON.stringify(orders.map((order) => ({ ...order, clientOrderId: undefined })));
    let sent: SentAnyway | undefined;
    const send = (): Promise<CloseAnyway> => {
      const listed = new Map(sides.map(({ key, symbol, side }) => [key, this.listedOpen(symbol, side)]));
      const sending: SentAnyway = {
        orders: same,
        began: ++this.closeSteps,
        ended: Infinity,
        listed,
        answer: sendAnyway().then(
          (orderIds) => {
            sending.ended = ++this.closeSteps;
            return { orderIds };
          },
          (error: unknown) => {
            sending.ended = ++this.closeSteps;
            const outcome = classifiedError(error)?.outcome;
            // Nothing is out there, so it may be pressed again.
            if (outcome === 'notSent' || outcome === 'rejected') {
              if (sent === sending) sent = undefined;
              for (const { key } of sides)
                if (this.closesSentAnyway.get(key) === sending) this.closesSentAnyway.delete(key);
            }
            throw error;
          },
        ),
      };
      sent = sending;
      for (const { key } of sides) this.closesSentAnyway.set(key, sending);
      return sending.answer;
    };
    const closeAnyway = (shown: readonly CloseSize[]): Promise<CloseAnyway> => {
      if (sent) return sent.answer;
      for (const { key, symbol, side, closesNow } of sides) {
        const last = this.closesSentAnyway.get(key);
        if (!last) continue;
        const wasOpen = offered < last.began || last.ended === Infinity;
        if (wasOpen && last.orders === same) return last.answer;
        const isSeen = last.listed.get(key) !== this.listedOpen(symbol, side) || this.lastCloseRead > last.ended;
        if (wasOpen || (closesNow && !isSeen && !this.store.marketsBySymbol[symbol]?.isSpot)) {
          const message = EARLIER_CLOSE_UNCONFIRMED;
          return Promise.reject(new ExchangeError(message, { message, outcome: 'notSent', causeCode: 'ORDER_FENCED' }));
        }
      }
      const sizes = this.closeSizes(orders);
      const isSame = ({ size }: CloseSize, index: number) =>
        Math.abs(size - (shown[index]?.size ?? NaN)) <= Math.abs(size) * 1e-9;
      if (!sizes.every(isSame)) return Promise.resolve({ changed: sizes });
      return send();
    };
    const held: HeldClose = { orders, sizes: this.closeSizes(orders), reason: errorMessage(refusal), closeAnyway };
    this.emitter.emit('close-held', held);
  };

  /** Resolves once the order stream has connected, or the wait is over: the order is sent either way. */
  private orderStreamReady = () =>
    new Promise<void>((resolve) => {
      // A page's source had its stream before the page could write, and said so before it joined.
      if (this.isOrderStreamLive || this.frameFed) return resolve();
      const done = () => {
        clearTimeout(timer);
        this.emitter.off('engine-event', onEvent);
        resolve();
      };
      const onEvent = ({ code }: EngineEvent) => {
        if (code === 'orders.stream_live') done();
      };
      const timer = setTimeout(done, ORDER_STREAM_WAIT_MS);
      this.emitter.on('engine-event', onEvent);
    });

  /** Holds a placement's result until the venue has accepted or refused each order it acknowledged. */
  private confirmPlaced = async (
    orders: PlaceOrderOpts[],
    send: () => Promise<string[]>,
    assertCurrent: () => void,
  ): Promise<string[]> => {
    await this.orderStreamReady();
    assertCurrent();
    const watch = new PlacementWatch(this.name, orders);
    // The page hears its source engine's decisions here too; its own engine has no order stream.
    this.emitter.on('engine-event', watch.receiveEvent);
    this.emitter.on('fill', watch.receiveFill);
    const notices = this.frameFed ? this.pageRefusalNotices() : undefined;
    notices?.begin();
    let told: string[] = [];
    try {
      let failure: unknown;
      const ids = await send().catch((error: unknown) => {
        failure = error;
        return serializeCommandError(error).partialOrderIds ?? [];
      });
      if (!ids.length) {
        if (failure !== undefined) throw failure;
        return ids;
      }
      const venue = exchangeMetadata[this.name]?.prettyName ?? this.name;
      const decisions = await watch.settle(ids);
      told = decisions.refused.map(({ id }) => id);
      const result = placementFailure(venue, orders, ids, decisions, failure);
      if (result) throw result;
      return ids;
    } finally {
      this.emitter.off('engine-event', watch.receiveEvent);
      this.emitter.off('fill', watch.receiveFill);
      notices?.end(told);
    }
  };

  private pageRefusalNotices = () => {
    if (!this.refusalNotices) {
      this.refusalNotices = new RefusalNotices();
      this.emitter.on('engine-event', this.refusalNotices.receiveEvent);
      this.emitter.holdError = this.refusalNotices.hold;
    }
    return this.refusalNotices;
  };

  placeOrder = async (opts: AsterDEXPlaceOrderOpts) => {
    this.resolveCallerClientOrderId(opts);
    return this.placeOrders([opts]);
  };

  updateOrder = async (options: UpdateOrderOpts) => {
    const admitted = this.isWorkerMirror ? this.captureWorkerAdmission() : undefined;
    const assertCurrentData = this.captureCurrentData('updateOrder', [options]);
    const assertCurrent = admitted && (() => admitted('updateOrder', [options]));
    assertCurrent?.();
    assertCurrentData?.();
    const { order, update } = options;
    const timing = claimWriteTiming('amendOrder');
    const price = 'price' in update ? update.price : undefined;
    const amount = 'amount' in update ? update.amount : undefined;
    if (price === undefined && amount === undefined) throw new Error('Order amendment requires a price or amount');
    if ([price, amount].some((value) => value !== undefined && !Number.isFinite(value))) {
      throw new Error('Order amendment price and amount must be finite numbers');
    }
    const withSymbol = this.capabilityRecord?.amendWithSymbol;
    const result = await this.writeCommand<string[] | { orderIds: string[]; clientOrderId: string }>(
      timing,
      {
        op: withSymbol ? 'amendOrderWithSymbol' : 'amendOrder',
        id: order.id,
        ...(withSymbol ? { symbol: order.symbol } : {}),
        ...('price' in update ? { price: update.price } : {}),
        ...('amount' in update ? { amount: update.amount } : {}),
      },
      assertCurrent,
      undefined,
      assertCurrentData,
    );
    return Array.isArray(result) ? result : withReplacementClientOrderId(result.orderIds, result.clientOrderId);
  };

  cancelOrders = async (orders: Order[], telemetry?: CancelTelemetry | null, options?: CancelOrdersOptions) => {
    const timing = claimWriteTiming('cancelOrders');
    const cancelRequestId = cancelTelemetryId(telemetry);
    const descriptors = orders.map(({ id, symbol, type }) => ({ id, symbol, type }));
    if (this.capabilityRecord?.cancelWithSymbols) {
      await this.writeCommand(
        timing,
        { op: 'cancelOrdersWithSymbols', orders: descriptors },
        undefined,
        cancelRequestId,
      );
    } else
      await this.writeCommand(
        timing,
        {
          op: 'cancelOrders',
          ids: orders.map((order) => order.id),
          orders: descriptors,
          ...(options?.withoutStop ? { withoutStop: true } : {}),
        },
        undefined,
        cancelRequestId,
      );
  };

  /**
   * The partly filled entries due a stop of their own, where the attached one starts only once the entry
   * has filled whole (`attachedStopStartsWhenWhole`, TEAL-1292). Only the holder of the account's Auto SL lease asks.
   */
  filledPartsDue = (): Promise<FilledPartsDue> =>
    this.command<FilledPartsDue>({ op: 'filledPartsDue' }, { report: false });

  /**
   * Gives one entry's filled part that stop. The engine reads the venue again first and may place nothing.
   * The caller reports a failure, and never sends an unknown one again (`filledPartsDue` leaves it out).
   */
  coverFilledPart = async (id: string): Promise<void> => {
    const assertCurrent = this.capturePageWriteAdmission('coverFilledPart', [id]);
    await this.command({ op: 'coverFilledPart', id }, { report: false, assertCurrent });
  };

  cancelSymbolOrders = async (symbol: string) => {
    const assertCurrent = this.capturePageWriteAdmission('cancelSymbolOrders', [symbol]);
    const visible =
      this.frameFed &&
      this.capabilityRecord?.symbolCancelMissesUnseen &&
      (this.pageOrdersStale || this.pageOrdersLoaded === false)
        ? this.store.orders.filter((order) => order.symbol === symbol)
        : [];
    try {
      await this.writeCommand(claimWriteTiming('cancelSymbolOrders'), { op: 'cancelSymbolOrders', symbol });
    } finally {
      // The outer bulk operation drains these only after every main nuke leg settles.
      for (const order of visible) this.visibleCancels.set(order.id, { order, assertCurrent });
    }
  };

  nuke = async (_tries = 0) => this.runNativeNuke(true);

  nukePositions = async (_tries = 0) => this.runNativeNuke(false);

  override nukeOrders = async (): Promise<NukeResult> => {
    const assertCurrent = this.capturePageWriteAdmission('nukeOrders', []);
    this.assertEngineAlive();
    if (this.isNuking) this.rejectPreflight('A nuke is already in progress');
    this.isNuking = true;
    let warning: string | undefined;
    try {
      const { placedSymbols, ...stopped } = await this.stopAlgosForNuke();
      assertCurrent();
      warning = unseenOrdersWarning(await this.capabilitiesFor('nuke'));
      assertCurrent();
      await this.cancelNukeOrders(assertCurrent, placedSymbols);
      return warning ? { ...stopped, warning } : stopped;
    } catch (error) {
      throw withWarning(error, warning);
    } finally {
      this.isNuking = false;
    }
  };

  /**
   * Every traded symbol's cancel, then, where the venue has one, its account-wide cancel:
   * nuke means everything. Each runs whatever the other did; failures are named together.
   */
  private cancelNukeOrders = async (assertCurrent: () => void, placedSymbols?: string[]): Promise<void> => {
    const failures: unknown[] = [];
    const symbols = await this.nukeCancelSymbols(placedSymbols);
    assertCurrent();
    await this.cancelAllOrders(symbols).catch((error) => failures.push(error));
    assertCurrent();
    const capabilities = await this.capabilitiesFor('nuke');
    assertCurrent();
    if (capabilities.nukeAccountCancel)
      await this.command({ op: 'cancelAccountOrders' }).catch((error) =>
        failures.push(withWarning(error, NUKE_ORDERS_MAY_REMAIN)),
      );
    if (failures.length === 1) throw failures[0];
    if (failures.length) throw new Error(failures.map(errorMessage).join('; '));
  };

  /** Running chasers and TWAPs would place again behind the nuke: stop them first. */
  private stopAlgosForNuke = async (): Promise<AlgoStopWithPlacements> => {
    const stopped = this.isWorkerMirror
      ? ((await this.callWorker('stopAccountAlgos')) as AlgoStopWithPlacements)
      : await this.stopAccountAlgos();
    const count = stopped.stoppedChasers.length + stopped.stoppedTwaps.length;
    if (count)
      this.log(
        `Nuke stopped ${count} algo(s) first: chasers [${stopped.stoppedChasers.join(', ')}], TWAPs [${stopped.stoppedTwaps.join(', ')}]`,
        LogSeverity.Warning,
      );
    return stopped;
  };

  /** Beyond what cancel-all itself covers: open positions, and the stopping engine's placements. */
  private nukeCancelSymbols = async (placedSymbols: string[] = []): Promise<string[]> => [
    ...placedSymbols,
    ...(await this.fetchPositions().catch(() => this.store.positions))
      .filter((position) => position.contracts !== 0)
      .map((position) => position.symbol),
  ];

  private runNativeNuke = async (cancelOrders: boolean): Promise<NukeResult> => {
    const assertCurrent = this.capturePageWriteAdmission(cancelOrders ? 'nuke' : 'nukePositions', []);
    this.assertEngineAlive();
    if (this.isNuking) this.rejectPreflight('A nuke is already in progress');
    this.isNuking = true;
    let failed = false;
    let failure: unknown;
    try {
      const { placedSymbols, ...stopped } = await this.stopAlgosForNuke();
      assertCurrent();
      const leg = async (run: () => Promise<void>) => {
        try {
          await run();
        } catch (error) {
          this.reportCommandError(error);
          // Both legs failed: the final error names each.
          if (failed && failure instanceof Error) {
            if (failure.message !== errorMessage(error)) failure.message += `; ${errorMessage(error)}`;
          } else failure = error;
          failed = true;
        }
      };
      // Orders first: a market close otherwise fills against the user's own resting bid.
      if (cancelOrders) await leg(() => this.cancelNukeOrders(assertCurrent, placedSymbols));
      assertCurrent();
      await leg(() => this.closeUntilFlat(assertCurrent));
      const warning = cancelOrders ? unseenOrdersWarning(await this.capabilitiesFor('nuke')) : undefined;
      if (failed) {
        this.logNukeRemainder();
        throw withWarning(failure, warning);
      }
      return warning ? { ...stopped, warning } : stopped;
    } finally {
      this.isNuking = false;
    }
  };

  /** A missing row means closed: the engine keeps `positionsComplete` through a stream gap, whose rows are old. */
  private positionsProveAbsence = (): boolean =>
    this.store.loaded.positionsComplete === true && this.store.loaded.positionsStale !== true;

  /** What still needs closing; a position that cannot be sized counts as open. */
  private positionsStillOpen = async (): Promise<Position[]> =>
    (await this.fetchPositions()).filter((position) => {
      try {
        return Boolean(this.nukeCloseOrder(position));
      } catch {
        return true;
      }
    });

  /**
   * A positions read issued after this call; resolves with the rows it could not keep and
   * what it left open. On the engine's owner it flushes, so frames precede the answer.
   */
  readPositions = async (): Promise<FreshPositionsRead> => {
    const read = await this.command<FreshPositionsRead>({ op: 'readPositions' }, { report: false });
    this.host?.flush();
    return read;
  };

  /**
   * A close can succeed and leave a position (a fill against a resting order), so flat is
   * read, not assumed: a venue with `freshPositions` is flat only on a read issued at least
   * `NUKE_READ_SETTLE_MS` after the last close. If that read fails, no further close is sent.
   */
  private closeUntilFlat = async (assertCurrent: () => void): Promise<void> => {
    const capabilities = await this.capabilitiesFor('nuke');
    const held = capabilities.freshPositions ? (await this.fetchPositions()).filter(this.closeNeedsRead) : [];
    for (let round = 0; round < NUKE_FLAT_ROUNDS; round += 1) {
      assertCurrent();
      const first = round === 0 ? held : [];
      const closed = await this.closeAllPositions(assertCurrent, new Set(first.map(({ symbol }) => symbol)));
      assertCurrent();
      if (closed || !capabilities.freshPositions)
        await this.settleAfterClose(capabilities.freshPositions, assertCurrent);
      assertCurrent();
      if (this.isDisposed) return;
      if (capabilities.freshPositions) {
        const { skipped, open } = await this.freshNukeRead(first);
        if (!open.length) {
          if (skipped.length) throw new Error(`${NUKE_NOT_CONFIRMED}: ${skipped.join(', ')} on no listed market`);
          return;
        }
        if (round === NUKE_FLAT_ROUNDS - 1)
          throw new Error(`Nuke did not leave the account flat: ${describeOpen(open)} still open`);
        continue;
      }
      const left = await this.positionsStillOpen();
      if (!left.length) {
        if (!this.positionsProveAbsence()) throw new Error(NUKE_NOT_CONFIRMED);
        return;
      }
      if (round === NUKE_FLAT_ROUNDS - 1)
        throw new Error(`Nuke did not leave the account flat: ${describeOpen(left)} still open`);
    }
  };

  /** Up to the flat settle while the store shows open; before a proving read, at least the read settle. */
  private settleAfterClose = async (provingRead: boolean, assertCurrent: () => void): Promise<void> => {
    const closedAt = Date.now();
    if (provingRead) await new Promise((resolve) => setTimeout(resolve, NUKE_READ_SETTLE_MS));
    assertCurrent();
    while (
      Date.now() < closedAt + NUKE_FLAT_SETTLE_MS &&
      !this.isDisposed &&
      (await this.positionsStillOpen()).length
    ) {
      assertCurrent();
      await new Promise((resolve) => setTimeout(resolve, NUKE_CLOSE_RETRY_MS));
      assertCurrent();
    }
  };

  /**
   * The rows are out of date and the market takes no reduce-only order: the close is a plain one, and past the
   * position's size it opens the other side.
   */
  private closeNeedsRead = ({ symbol, contracts }: Position): boolean =>
    contracts !== 0 &&
    this.store.loaded.positionsStale === true &&
    !reduceOnlyMarket(this.store.marketsBySymbol[symbol]);

  /** `held` positions had no close sent: they wait for this read, no longer than its limit. */
  private freshNukeRead = async (held: readonly Position[]): Promise<FreshPositionsRead> => {
    let limit: ReturnType<typeof setTimeout> | undefined;
    try {
      const reads: Promise<unknown>[] = [this.readPositions()];
      if (held.length > 0)
        reads.push(
          new Promise((_, reject) => {
            limit = setTimeout(() => reject(new Error('the exchange didn’t answer in time')), NUKE_HELD_READ_MS);
          }),
        );
      const read: unknown = await Promise.race(reads);
      if (!isFreshPositionsRead(read)) throw new Error('unexpected positions read result');
      return read;
    } catch (error) {
      if (held.length > 0) {
        const symbols = held.map(({ symbol }) => symbol).join(', ');
        const message = `${NUKE_NOT_CONFIRMED}: ${symbols} close: not sent, ${errorMessage(error)}`;
        throw Object.assign(new Error(message), { cause: error });
      }
      const left = await this.positionsStillOpen().catch(() => []);
      const named = left.length ? `These positions may still be open: ${describeOpen(left)}. ` : '';
      throw Object.assign(new Error(`${NUKE_NOT_CONFIRMED}: ${named}${errorMessage(error)}`), { cause: error });
    } finally {
      clearTimeout(limit);
    }
  };

  /**
   * Closes one position at a time so a failure names its symbol, as legacy, and
   * retries only a failed close whose position still shows open: a close that
   * succeeded behind a lagging store is never sent again. Every close is reduce-only.
   * Resolves whether any close was attempted. `held` symbols are left for a later round.
   */
  private closeAllPositions = async (assertCurrent: () => void, held: ReadonlySet<string>): Promise<boolean> => {
    let attempted = false;
    const unusable: { symbol: string; error: unknown }[] = [];
    let failures = new Map<string, { symbol: string; error: unknown }>();
    for (let attempt = 0; attempt <= NUKE_CLOSE_RETRIES; attempt += 1) {
      if (attempt > 0) await new Promise((resolve) => setTimeout(resolve, NUKE_CLOSE_RETRY_MS));
      assertCurrent();
      const failedLast = failures;
      failures = new Map();
      const positions = await this.fetchPositions();
      assertCurrent();
      for (const position of positions) {
        assertCurrent();
        const key = `${position.symbol}:${position.side}`;
        if (this.isDisposed || held.has(position.symbol) || (attempt > 0 && !failedLast.has(key))) continue;
        let order: PlaceOrderOpts | undefined;
        try {
          order = this.nukeCloseOrder(position);
        } catch (error) {
          unusable.push({ symbol: position.symbol, error });
          continue;
        }
        try {
          const close = order;
          if (close) {
            attempted = true;
            // Algos are stopped and orders cancelled by now: a close-all that has begun must finish.
            await this.finishWrite(() => this.placeOrders([close]));
          }
        } catch (error) {
          failures.set(key, { symbol: position.symbol, error });
        }
      }
      if (!failures.size) break;
    }
    const open = new Set(
      (await this.fetchPositions())
        .filter((position) => position.contracts !== 0)
        .map((position) => `${position.symbol}:${position.side}`),
    );
    for (const key of failures.keys()) if (!open.has(key)) failures.delete(key);
    const failed = [...failures.values(), ...unusable];
    if (!failed.length) return attempted;
    const unknown = failed.find(({ error }) => (error as { outcome?: unknown })?.outcome === 'unknown');
    const details = (unknown ?? failed[0]).error;
    throw Object.assign(
      new Error(
        `Nuke could not close ${failed.map(({ symbol, error }) => `${symbol}: ${errorMessage(error)}`).join('; ')}`,
      ),
      details instanceof Error ? { ...details } : {},
    );
  };

  /** The reduce-only market close; undefined for a flat position, throws on an unusable one. */
  private nukeCloseOrder = (position: Position): PlaceOrderOpts | undefined => {
    const market = this.store.marketsBySymbol[position.symbol];
    if (!market) {
      if (position.contracts !== 0) throw new Error('market not found');
      return undefined;
    }
    const sized = market.isInverse ? position.notional : position.contracts;
    const native = position.extra?.contractsNative;
    if (
      sized === undefined ||
      !Number.isFinite(sized) ||
      (native !== undefined && !Number.isFinite(native)) ||
      (market.contractSize !== undefined && (!Number.isFinite(market.contractSize) || market.contractSize < 0))
    ) {
      throw new Error('invalid close size');
    }
    const amount = nativePositionSize(position, market);
    if (amount === null || !Number.isFinite(amount) || amount < 0) throw new Error('invalid close size');
    if (amount === 0) {
      // Zero is flat only when neither published quantity says otherwise.
      if (position.notional !== 0 || position.contracts !== 0) throw new Error('invalid close size');
      return undefined;
    }
    return {
      symbol: position.symbol,
      side: position.side === PositionSide.Long ? OrderSide.Sell : OrderSide.Buy,
      type: OrderType.Market,
      amount,
      reduceOnly: true,
    };
  };

  private logNukeRemainder = (): void => {
    this.syncAccountState();
    const ids = new Map<string, string[]>();
    for (const { symbol, id } of this.store.orders) ids.set(symbol, [...(ids.get(symbol) ?? []), id]);
    const orders = [...ids].map(([symbol, list]) => `${symbol}: ${list.join(', ')}`).join('; ');
    const positions = this.store.positions
      .filter((position) => position.contracts !== 0)
      .map((position) => position.symbol)
      .join(', ');
    // Unloaded or out-of-date rows are not "none": the failure may be that they never loaded.
    const { loaded } = this.store;
    const list = (rows: string, proven: boolean) => rows || (proven ? 'none' : 'unknown, not loaded');
    this.log(
      `Nuke incomplete. Open orders: ${list(orders, loaded.orders && loaded.ordersStale !== true)}. Open positions: ${list(positions, this.positionsProveAbsence())}.`,
      LogSeverity.Error,
    );
  };

  /** Engine health counters; undefined before the engine starts or after disposal. */
  getHealth = (): EngineHealth | undefined => (this.host && !this.isDisposed ? this.host.health() : undefined);

  /** The engine's clock now: the one `getHealth()` dates with. It follows the server's time, not `Date.now()`. */
  engineTime = (): number => this.engineNow();

  // Without an engine (a main-thread mirror) the open-order lookup still answers, non-definitively.
  // Unreported: it settles a send whose answer was lost, so its caller owns that unknown outcome
  // and a raw read failure beside it read as the order failing (TEAL-797).
  findOrderByClientOrderId = async (symbol: string, clientOrderId: string): Promise<ClientOrderLookup> =>
    this.capabilityRecord?.clientOrderLookup
      ? this.command<ClientOrderLookup>({ op: 'findOrderByClientOrderId', symbol, clientOrderId }, { report: false })
      : this.findOrderFromOpenOrders(symbol, clientOrderId);

  /**
   * `alsoSymbols` reach a nuke's traded symbols the store cannot show. A venue-wide cancel
   * covers them; otherwise each is cancelled with the native orders and attempted placements.
   */
  cancelAllOrders = async (alsoSymbols: string[] = []) => {
    const assertCurrent = this.capturePageWriteAdmission('cancelAllOrders', [alsoSymbols]);
    this.refuseWriteBeforeEngine();
    const ready = this.writeCapabilitiesFor('cancelAllOrders');
    const capabilities = ready instanceof Promise ? await ready : ready;
    assertCurrent();
    if (capabilities.cancelAll === 'native') {
      await this.command({ op: 'cancelSymbolOrders', symbol: '' });
      return;
    }
    // Native current orders, not a JS store that can lag the engine's flush; frames can
    // lag placement ACKs, so attempted scopes stay for the account's lifetime.
    const held = this.coinsHeldForCancelAll();
    const orders = capabilities.cancelAll === 'eachOpenSymbol' ? await this.fetchOrders() : this.store.orders;
    assertCurrent();
    await this.cancelEachSymbol(
      assertCurrent,
      new Set([
        ...orders.map((order) => order.symbol),
        ...this.store.orders.map((order) => order.symbol),
        ...this.attemptedPlacementSymbols,
        // Coins held since an earlier page: their order may be listed nowhere, and must not pass for cancelled.
        ...held.filter((coin) => coin !== WHOLE_ACCOUNT),
        ...alsoSymbols,
      ]),
    );
    if (!held.includes(WHOLE_ACCOUNT)) return;
    // The held order's coin is unknown, so no cancel above could speak for it.
    const error = new ExchangeError(UNCONFIRMED_AFTER_CANCEL_ALL, {
      message: UNCONFIRMED_AFTER_CANCEL_ALL,
      outcome: 'unknown',
    });
    this.reportCommandError(error);
    throw error;
  };

  /** Coins whose order has no answer yet; an engine that cannot tell may hold any of them. */
  private coinsHeldForCancelAll = (): string[] => {
    try {
      return this.host?.unansweredOrders?.()?.split(',') ?? [];
    } catch {
      return [WHOLE_ACCOUNT];
    }
  };

  /**
   * Coins with an order the exchange has not confirmed, asked of every engine that sends this account's writes:
   * the page's own sends manual ones, its worker or server the chases and TWAPs. It never rejects: an older server
   * or worker, one that gives no answer, or an exchange whose orders are not tracked, `cannotTell`. It speaks for this
   * page and its worker or server only: an empty answer says nothing of an order another open tab sent.
   */
  fetchUnconfirmedOrders = async (): Promise<UnconfirmedOrders> => {
    if (!this.routesToWorker) return this.pageUnconfirmedOrders();
    const source = this.sourceUnconfirmedOrders();
    if (!this.isWorkerMirror || this.isDelegatedMirror || this.isPublicDataOnly) return source;
    // Asked at once where it can be: an order answered while the source replies was still unconfirmed now.
    const page = this.frameFedSettled ? this.pageUnconfirmedOrders() : this.pageUnconfirmedOnceLoaded();
    return mergeUnconfirmedOrders(...(await Promise.all([page, source])));
  };

  /** After a reload the page engine still has to take over what earlier ones left unanswered. */
  private pageUnconfirmedOnceLoaded = async (): Promise<UnconfirmedOrders> => {
    try {
      await this.untilFrameFedSettled('fetchUnconfirmedOrders');
    } catch {
      return { kind: 'cannotTell' };
    }
    return this.pageUnconfirmedOrders();
  };

  private pageUnconfirmedOrders = (): UnconfirmedOrders => {
    // Where the page engine cannot send, the worker or server sends every write.
    if (this.isWorkerMirror && this.pageWriteSupported === false) return { kind: 'coins', coins: [] };
    try {
      return readUnconfirmedOrders(this.host?.unconfirmedOrders?.());
    } catch {
      return { kind: 'cannotTell' };
    }
  };

  private sourceUnconfirmedOrders = async (): Promise<UnconfirmedOrders> => {
    let timer: ReturnType<typeof setTimeout> | undefined;
    const late = new Promise<undefined>((resolve) => {
      timer = setTimeout(() => resolve(undefined), UNCONFIRMED_SOURCE_WAIT_MS);
    });
    try {
      return readUnconfirmedOrders(await Promise.race([this.callWorker('fetchUnconfirmedOrders'), late]));
    } catch {
      return { kind: 'cannotTell' };
    } finally {
      clearTimeout(timer);
    }
  };

  private cancelEachSymbol = async (assertCurrent: () => void, symbols: Set<string>) => {
    const failures: Array<{ symbol: string; error: unknown }> = [];
    for (const symbol of symbols) {
      assertCurrent();
      if (this.isDisposed) continue;
      try {
        await this.cancelSymbolOrders(symbol);
      } catch (error) {
        // A rejected scope must not prevent cancellation of later live orders.
        failures.push({ symbol, error });
      }
    }
    if (!failures.length) return;
    const outcomes = failures.map(({ error }) => classifiedError(error)?.outcome);
    // Nothing failed: every order known was cancelled, and the one reason why it is not confirmed says it all.
    const [{ error: first }] = failures;
    const sameReason = failures.every(({ error }) => errorMessage(error) === errorMessage(first));
    if (sameReason && outcomes.every((outcome) => outcome === 'unknown')) throw first;
    const reasons = failures.map(({ symbol, error }) => `${symbol}: ${errorMessage(error)}`).join('; ');
    const message = `${this.name} cancel-all failed: ${reasons}`;
    if (!outcomes.includes('unknown')) throw new Error(message);
    throw new ExchangeError(message, { message, outcome: 'unknown' });
  };

  /** Identity reads leave failure visibility to their caller. */
  getAccount = async (): Promise<ExchangeAccount> => {
    if (this.isWorkerMirror) return (await this.callWorker('getAccount')) as ExchangeAccount;
    this.assertEngineAlive();
    await this.ensureHost();
    const lookup = this.capabilityRecord?.account;
    if (lookup === 'afterLoad') await this.start();
    else if (lookup !== 'query') throw new Error('Not implemented');
    return this.command<ExchangeAccount>({ op: 'fetchAccount' }, { report: false });
  };

  setAllLeverage = async (leverage: number) => {
    const assertCurrent = this.capturePageWriteAdmission('setAllLeverage', [leverage]);
    this.refuseWriteBeforeEngine();
    if (this.capabilityRecord?.accountLeverage) await this.command({ op: 'setLeverage', symbol: '', leverage });
    else {
      const positions = await this.fetchPositions();
      assertCurrent();
      if (this.isDisposed) return;
      const liveSymbols = new Set(positions.map((position) => position.symbol));
      if (!this.store.loaded.positionsComplete)
        this.rejectPreflight('Positions are incomplete; no leverage changes were sent');
      const flatSymbols = new Set(
        Object.values(this.store.positionSettings ?? {})
          .map((settings) => settings.symbol)
          .filter((symbol) => !liveSymbols.has(symbol)),
      );
      for (const position of positions) {
        assertCurrent();
        if (this.isDisposed) return;
        await this.finishWrite(() => this.setLeverage(position.symbol, leverage, position.side));
      }
      for (const symbol of flatSymbols) {
        assertCurrent();
        if (this.isDisposed) return;
        await this.finishWrite(() => this.setLeverage(symbol, leverage));
      }
    }
  };

  setLeverage = async (symbol: string, leverage: number, side?: PositionSide) => {
    await this.command({ op: 'setLeverage', symbol, leverage, ...(side !== undefined ? { side } : {}) });
    // Publish the confirmed rails now rather than at the next store flush.
    this.host?.flush();
  };

  changeMarginType = async (isolated: boolean, symbol?: string) => {
    if (!symbol && !this.capabilityRecord?.accountMarginType) throw new Error('Symbol is required');
    await this.command({ op: 'setMarginType', symbol: symbol ?? '', isolated });
  };

  changePositionMode = async (hedged: boolean, symbol?: string) => {
    await this.command({ op: 'setPositionMode', hedged, ...(symbol !== undefined ? { symbol } : {}) });
  };

  private validateAsterStp = (mode?: AsterDEXStpMode): void => {
    if (mode === undefined) return;
    if (this.asterApiVersion !== 'v3') throw new Error('AsterDEX self-trade prevention requires API v3');
    if (!isAsterDEXStpMode(mode)) throw new Error(`Invalid AsterDEX self-trade-prevention mode: ${String(mode)}`);
  };

  fetchStpMode = async (): Promise<AsterDEXStpMode> => {
    const ready = this.capabilitiesFor('fetchStpMode');
    const capabilities = ready instanceof Promise ? await ready : ready;
    if (!capabilities.stpControls) throw new Error('Self-trade prevention is unavailable for this venue');
    this.validateAsterStp('EXPIRE_TAKER');
    return this.command<AsterDEXStpMode>({ op: 'fetchStpMode' });
  };

  changeStpMode = async (mode: AsterDEXStpMode): Promise<void> => {
    const assertCurrent = this.capturePageWriteAdmission('changeStpMode', [mode]);
    this.refuseWriteBeforeEngine();
    const ready = this.writeCapabilitiesFor('changeStpMode');
    const capabilities = ready instanceof Promise ? await ready : ready;
    if (!capabilities.stpControls) throw new Error('Self-trade prevention is unavailable for this venue');
    this.validateAsterStp('EXPIRE_TAKER');
    if (!isAsterDEXStpMode(mode)) throw new Error(`Invalid AsterDEX self-trade-prevention mode: ${String(mode)}`);
    assertCurrent();
    await this.command({ op: 'setStpMode', mode });
  };

  // The engine reconciles orders and positions itself; reads serve its state.
  /** A mirror's sections load from the worker's frames; it never starts its own engine. */
  private untilWorkerData = (flag: number, label: string): Promise<void> =>
    new Promise<void>((resolve, reject) => {
      const loaded = () => LOADED_SECTIONS.every(([section, key]) => !(flag & section) || this.store.loaded[key]);
      if (loaded()) return resolve();
      const finish = (error?: Error) => {
        clearTimeout(timeout);
        unsubscribe();
        this.startupWaiters.delete(wake);
        if (error) reject(error);
        else resolve();
      };
      // Disposal wakes startup waiters, so an idle mirror does not wait out the timeout.
      const wake = () => {
        if (this.isDisposed) finish(new Error('Exchange disposed during native read'));
        else if (loaded()) finish();
      };
      const unsubscribe = this.store.subscribe(wake);
      this.startupWaiters.add(wake);
      const timeout = setTimeout(() => finish(new Error(`Timed out waiting for worker ${label}`)), 30_000);
    });

  /** Reads wait only for their native sections, independently of unrelated reconciliation. */
  private untilNativeData = (flag: number, label: string): Promise<void> => {
    if (this.isWorkerMirror) return this.untilWorkerData(flag, label);
    const ready = new Promise<void>((resolve, reject) => {
      const finish = (error?: Error) => {
        clearTimeout(timeout);
        this.startupWaiters.delete(wake);
        if (error) reject(error);
        else resolve();
      };
      const wake = () => {
        const failure = this.engineFailure ?? this.startupFailure;
        if (failure || this.isDisposed) finish(failure ?? new Error('Exchange disposed during native read'));
        else if (
          this.isPublicDataOnly &&
          this.nativeLoaded & LOADED_FLAG.MARKETS &&
          (flag & (LOADED_FLAG.BALANCE | LOADED_FLAG.ORDERS | LOADED_FLAG.POSITIONS) & ~this.nativeLoaded) !== 0
        )
          finish(new Error(`Native ${label} is unavailable for a public-data-only account`));
        else if (
          (this.nativeLoaded & flag) === flag &&
          (!(flag & LOADED_FLAG.TICKERS) || !this.sharedPublicFeed || this.sharedPublicReady)
        )
          finish();
      };
      const waitMs = this.pageCandleSource ? PAGE_CANDLE_MARKETS_WAIT_MS : 30_000;
      const timeout = setTimeout(() => finish(new Error(`Timed out waiting for native ${label}`)), waitMs);
      this.startupWaiters.add(wake);
      wake();
    });
    // Own the background startup rejection even when one native section finishes first.
    const startup = this.start();
    void startup.catch((error: unknown) => {
      if (this.startup !== startup) return;
      this.startupFailure ??= error instanceof Error ? error : new Error(String(error));
      for (const wake of this.startupWaiters) wake();
    });
    return ready;
  };

  private marketRefreshPending?: Promise<{ added: Market[]; removed: Market[] }>;

  refreshMarkets = (): Promise<{ added: Market[]; removed: Market[] }> => {
    if (this.marketRefreshPending) return this.marketRefreshPending;
    const pending = this.refreshNativeMarkets().finally(() => {
      if (this.marketRefreshPending === pending) this.marketRefreshPending = undefined;
    });
    this.marketRefreshPending = pending;
    return pending;
  };

  private refreshNativeMarkets = async (): Promise<{ added: Market[]; removed: Market[] }> => {
    await this.untilNativeData(LOADED_FLAG.MARKETS | LOADED_FLAG.TICKERS, 'markets');
    this.assertEngineAlive();
    // Older/other engines retain their existing cached refresh behavior.
    if (!this.capabilityRecord?.marketRefresh) return { added: [], removed: [] };
    // A consumer may not diverge from its authoritative provider catalogue.
    // Provider-side refresh keeps the existing identity-change/restart protocol.
    if (this.publicFeedMode === 'shared')
      throw new Error('Refresh the shared public feed source, then restart provider and accounts');
    const previous = new Map(this.store.markets.map((market) => [market.id, market]));
    await this.command({ op: 'refreshMarkets' });
    this.host?.flush();
    this.assertEngineAlive();
    const current = this.store.markets;
    const currentIds = new Set(current.map((market) => market.id));
    const added = current.filter((market) => !previous.has(market.id));
    const removed = [...previous.values()].filter((market) => !currentIds.has(market.id));
    if (added.length || removed.length) this.emitter.emit('markets:changed', { added, removed });
    return { added, removed };
  };

  fetchMarkets = async () => {
    await this.untilNativeData(LOADED_FLAG.MARKETS, 'markets');
    this.assertEngineAlive();
    return this.store.markets;
  };

  fetchTickers = async () => {
    await this.untilNativeData(LOADED_FLAG.MARKETS | LOADED_FLAG.TICKERS, 'tickers');
    this.assertEngineAlive();
    return this.store.tickers;
  };

  private assertEngineAlive = () => {
    if (this.engineFailure || this.startupFailure) throw this.engineFailure ?? this.startupFailure;
    if (this.isDisposed) throw new Error('Exchange disposed');
  };

  /** Read native account state without consuming deltas or requesting network reconciliation. */
  override syncAccountState = (): void => {
    // A bridged mirror's store is kept current by the worker's frames.
    if (this.routesToWorker) return;
    this.assertEngineAlive();
    if (!this.host) throw new Error('The account is still loading');
    if (!(this.nativeLoaded & LOADED_FLAG.MARKETS)) throw new Error('Native market catalog is not ready');
    // Store state commits before notification; nested decision readers can use
    // that state without recursively publishing another account snapshot.
    if (this.syncingAccountState) return;
    this.syncingAccountState = true;
    try {
      this.receiveFrame(this.host.accountSnapshot());
    } finally {
      this.syncingAccountState = false;
    }
    this.assertEngineAlive();
  };

  fetchBalance = async () => {
    await this.untilNativeData(LOADED_FLAG.MARKETS | LOADED_FLAG.BALANCE, 'balance');
    this.syncAccountState();
    return this.store.balance;
  };

  fetchOptionChain = (query: OptionChainQuery): Promise<OptionChainRow[]> => {
    this.assertOptionQueries();
    for (const field of ['expiry', 'strikeMin', 'strikeMax'] as const) {
      const value = query[field];
      if (value !== undefined && (typeof value !== 'number' || !Number.isFinite(value))) {
        this.rejectPreflight(`Option query ${field} must be finite`);
      }
    }
    return this.command({ op: 'fetchOptionChain', query });
  };

  fetchOptionChains = (): Promise<OptionChainSummary[]> => {
    this.assertOptionQueries();
    return this.command({ op: 'fetchOptionChains' });
  };

  fetchAccountGreeks = (): Promise<AccountGreeks[]> => {
    this.assertOptionQueries();
    const tooNew = this.readTooNew('fetchAccountGreeks');
    if (tooNew) return Promise.reject(tooNew);
    return this.command({ op: 'fetchAccountGreeks' });
  };

  private assertOptionQueries = (): void => {
    if (!this.capabilityRecord?.options) this.rejectPreflight('Options are not enabled on this account');
  };

  fetchOrders = async (symbols?: string[]) => {
    await this.untilNativeData(LOADED_FLAG.MARKETS | LOADED_FLAG.ORDERS, 'orders');
    this.syncAccountState();
    return symbols ? this.store.orders.filter((order) => symbols.includes(order.symbol)) : this.store.orders;
  };

  fetchPositions = async (symbols?: string[]) => {
    await this.untilNativeData(LOADED_FLAG.MARKETS | LOADED_FLAG.POSITIONS, 'positions');
    this.syncAccountState();
    return symbols
      ? this.store.positions.filter((position) => symbols.includes(position.symbol))
      : this.store.positions;
  };

  fetchPositionMode = async () => {
    await this.untilNativeData(LOADED_FLAG.MARKETS | LOADED_FLAG.POSITIONS, 'position mode');
    this.syncAccountState();
    return Boolean(this.store.options.isHedged);
  };

  fetchSymbolMaxLeverage = async (symbol: string): Promise<number> => {
    const mirrored = this.routesToWorker;
    const admitted = this.captureWorkerAdmission();
    const ready = this.capabilitiesFor('fetchSymbolMaxLeverage');
    const capabilities = ready instanceof Promise ? await ready : ready;
    const source = capabilities.maxLeverage;
    if (source === 'unsupported') throw new Error('Not implemented');
    if (source === 'rails') {
      admitted?.('fetchSymbolMaxLeverage', [symbol]);
      if (mirrored) {
        const leverage = (await this.callWorkerForOwner(admitted, 'fetchSymbolMaxLeverage', symbol)) as number;
        admitted?.('fetchSymbolMaxLeverage', [symbol]);
        return leverage;
      }
      const rails = await this.command<FetchedLeverage | null>({ op: 'fetchLeverage', symbol });
      admitted?.('fetchSymbolMaxLeverage', [symbol]);
      if (!rails) throw new Error(`Leverage is not available for ${symbol}`);
      return Math.max(rails.buyLeverage, rails.sellLeverage);
    }
    const market = this.store.marketsBySymbol[symbol];
    if (!market) throw new Error(`Market not found for symbol: ${symbol}`);
    if (source === 'query' && !this.isPublicDataOnly) {
      admitted?.('fetchSymbolMaxLeverage', [symbol]);
      const leverage = mirrored
        ? ((await this.callWorkerForOwner(admitted, 'fetchSymbolMaxLeverage', symbol)) as number)
        : await this.command<number>({ op: 'fetchMaxLeverage', symbol });
      admitted?.('fetchSymbolMaxLeverage', [symbol]);
      if (!Number.isFinite(leverage) || leverage < 1) throw new Error('Invalid Bitrue maximum leverage');
      this.host?.flush();
      return leverage;
    }
    return market.limits.leverage.max;
  };

  override scheduleCancel = async (time?: number | null): Promise<void> => {
    // Validate before either bridge serializes: JSON would turn NaN/Infinity into a clear.
    if (time != null) {
      if (typeof time !== 'number' || !Number.isSafeInteger(time))
        throw new Error('Hyperliquid scheduleCancel time must be a safe integer UTC timestamp in milliseconds');
    }
    if (this.routesToWorker && !this.frameFed) {
      if (this.isWorkerMirror) return this.withPageWriter('scheduleCancel', [time], () => this.scheduleCancel(time));
      else {
        await this.callWorker('scheduleCancel', time);
        return;
      }
    }
    const assertCurrent = this.capturePageWriteAdmission('scheduleCancel', [time]);
    this.refuseWriteBeforeEngine();
    const ready = this.writeCapabilitiesFor('scheduleCancel');
    const capabilities = ready instanceof Promise ? await ready : ready;
    if (!capabilities.scheduleCancel) throw new Error('scheduleCancel is unavailable for this venue');
    if (time != null && time < this.utcNow() + 5_000)
      throw new Error('Hyperliquid scheduleCancel time must be at least 5 seconds in the future');
    assertCurrent();
    await this.command({ op: 'scheduleCancel', ...(time == null ? {} : { time }) });
  };

  fetchOrderBook = async (symbol: string, limit?: number): Promise<OrderBook> => {
    const ready = this.capabilitiesFor('fetchOrderBook');
    const capabilities = ready instanceof Promise ? await ready : ready;
    if (!capabilities.orderBookQuery) throw new Error('Orderbook snapshot queries are unavailable for this venue');
    const book = await this.command<OrderBook>({ op: 'fetchOrderBook', symbol, limit });
    return withBookSizes(book, this.store.marketsBySymbol[symbol]);
  };

  private candleSourceLease?: PageCandleLease<RustEngineExchange>;
  private readonly constructedAt = Date.now();
  private candleReadTimeouts = 0;

  /**
   * A source that failed to start, died or keeps timing out cannot serve a later read; one whose
   * markets are only slow (a big catalogue, a tunnel round trip, an instruments 429) keeps loading.
   */
  private get candleSourceBroken(): boolean {
    return Boolean(
      this.isDisposed ||
      this.engineFailure ||
      this.startupFailure ||
      this.candleReadTimeouts >= PAGE_CANDLE_WEDGED_TIMEOUTS ||
      (!(this.nativeLoaded & LOADED_FLAG.MARKETS) && Date.now() - this.constructedAt >= PAGE_CANDLE_MARKETS_STUCK_MS),
    );
  }

  // NaN/Infinity stays a refusal on a record with finiteCommandNumbers (Coinbase), and waits for the record.
  private skipsCandleWindow = (opts: OHLCVOptions): boolean => {
    const record = this.capabilityRecord;
    return invalidCandleWindow(opts, record !== undefined && record.finiteCommandNumbers !== true);
  };

  private fetchPageCandles = async (opts: OHLCVOptions) => {
    if (this.skipsCandleWindow(opts)) return [];
    if (this.isDisposed) throw new Error('Exchange disposed before candle read');
    // Frame-fed engines execute only writes; candles use the realm's credential-free public source.
    const options = pageCandleSourceOptions(this.engineOptions);
    this.candleSourceLease ??= pageCandleSources.hold(pageCandleSourceKey(this.name, options), this);
    const lease = this.candleSourceLease;
    let source: RustEngineExchange;
    try {
      source = lease.source(() => {
        const built = new RustEngineExchange(this.name, options, new FrameStore());
        built.pageCandleSource = true;
        // It only answers candle reads: unnamed, it would stream every ticker a second time.
        built.setTickerInterest([]);
        return built;
      });
    } catch (error) {
      // A persistently failing venue is rebuilt on a backoff, never spun; meanwhile the
      // chart sees a visible failure and retries.
      if (error instanceof PageCandleSourceRecovering) throw new Error(`${this.name} candle source is recovering`);
      throw error;
    }
    try {
      const candles = await source.fetchOHLCV(opts);
      // A soft-shape venue (OKX) answers a timed-out read with []: that read was not answered.
      const unansweredKind = (candles as { commandError?: { kind?: string } }).commandError?.kind;
      if (unansweredKind === 'timeout') {
        source.candleReadTimeouts += 1;
        lease.failed(source, source.candleSourceBroken);
        return candles;
      }
      // A network failure is not the engine wedging, but the read still went unanswered.
      if (unansweredKind === 'network') {
        lease.failed(source, source.candleSourceBroken);
        return candles;
      }
      source.candleReadTimeouts = 0;
      lease.succeeded();
      return candles;
    } catch (error) {
      const { kind, code, outcome, message } = (error ?? {}) as Record<string, unknown>;
      const admissionRefused = kind === 'timeout' && outcome === 'notSent' && message === INFO_ADMISSION_REFUSAL;
      if ((kind === 'timeout' && !admissionRefused) || code === 'COMMAND_TIMEOUT') source.candleReadTimeouts += 1;
      lease.failed(source, source.candleSourceBroken);
      throw error;
    }
  };

  fetchOHLCV = async (opts: OHLCVOptions) => {
    if (this.skipsCandleWindow(opts)) return [];
    // Before its market list an engine refuses the symbol or sends an unmapped id.
    if (!(this.nativeLoaded & LOADED_FLAG.MARKETS)) await this.untilNativeData(LOADED_FLAG.MARKETS, 'markets');
    if (this.skipsCandleWindow(opts)) return [];
    return this.command<Candle[]>(
      {
        op: 'fetchCandles',
        symbol: opts.symbol,
        interval: opts.interval,
        limit: opts.limit,
        from: opts.from,
        to: opts.to,
      },
      this.pageCandleSource ? { timeoutMs: PAGE_CANDLE_COMMAND_TIMEOUT_MS } : {},
    );
  };

  fetchHistoricalFills = async (opts: ExecutionsOptions) => {
    const ready = this.capabilitiesFor('fetchHistoricalFills');
    const capabilities = ready instanceof Promise ? await ready : ready;
    const tooNew = this.readTooNew('fetchHistoricalFills');
    if (tooNew) throw tooNew;
    const nonnegative = capabilities.fillHistoryTime === 'nonnegativeSecondsOrMilliseconds';
    if (
      capabilities.finiteHistoryBounds &&
      [opts.from, opts.to].some((value) => value !== undefined && !Number.isFinite(value))
    ) {
      return Promise.reject(new Error('Coinbase history bounds must be finite'));
    }
    const milliseconds = (value?: number) => {
      if (value === undefined || !Number.isFinite(value) || (nonnegative && value < 0)) return undefined;
      const alreadyMilliseconds = nonnegative ? value >= 1_000_000_000_000 : value > 1_000_000_000_000;
      return Math.floor(alreadyMilliseconds ? value : value * 1000);
    };
    return this.command<Execution[]>({
      op: 'fetchFills',
      ...opts,
      ...(capabilities.fillHistoryTime !== 'asProvided'
        ? { from: milliseconds(opts.from), to: milliseconds(opts.to) }
        : {}),
    });
  };

  resolveLeverageContext?: (symbol: string) => Promise<
    | {
        marginType: MarginType;
        positionMode: PositionMode;
        longLeverage: number;
        shortLeverage: number;
      }
    | undefined
  >;

  private resolvePhemexLeverageContext = async (
    symbol: string,
  ): ReturnType<NonNullable<RustEngineExchange['resolveLeverageContext']>> => {
    // Both hosted and browser workers already serve this raw leverage read.
    const mirrored = this.routesToWorker;
    const admitted = mirrored ? this.captureWorkerAdmission() : undefined;
    const args: [string, boolean] = [symbol, true];
    try {
      const rails = mirrored
        ? ((await this.callWorkerForOwner(admitted, 'fetchLeverageForSymbol', ...args)) as FetchedLeverage | null)
        : await this.command<FetchedLeverage | null>({ op: 'fetchLeverage', symbol }, { report: false });
      admitted?.('fetchLeverageForSymbol', args);
      if (this.isDisposed) return undefined;
      if (rails && rails.marginType !== undefined && rails.positionMode !== undefined) {
        return {
          marginType: rails.marginType,
          positionMode: rails.positionMode,
          longLeverage: rails.buyLeverage,
          shortLeverage: rails.sellLeverage,
        };
      }
    } catch (error) {
      admitted?.('fetchLeverageForSymbol', args);
      if ((error as { code?: string })?.code === 'WORKER_STOPPED') throw error;
      this.emitAndLogError(error instanceof Error ? error : String(error));
    }
    if (this.isDisposed) return undefined;
    const stored = this.store.positions.filter((position) => position.symbol === symbol);
    const marginType = stored[0]?.marginType;
    const positionMode = stored[0]?.positionMode;
    if (marginType === undefined || positionMode === undefined) return undefined;
    const long = stored.find((position) => position.side === PositionSide.Long) ?? stored[0];
    const short = stored.find((position) => position.side === PositionSide.Short) ?? stored[0];
    return { marginType, positionMode, longLeverage: Math.abs(long.leverage), shortLeverage: Math.abs(short.leverage) };
  };

  fetchLeverageForSymbol = async (symbol: string, fresh = false): Promise<FetchedLeverage | null> => {
    // Phemex metadata confirmation must bypass cached rails, including while flat.
    if (fresh && this.helperCapabilities.resolveLeverageContext === true) {
      if (this.routesToWorker) {
        const admitted = this.captureWorkerAdmission();
        const args: [string, boolean] = [symbol, true];
        const rails = await this.callWorkerForOwner(admitted, 'fetchLeverageForSymbol', ...args);
        admitted?.('fetchLeverageForSymbol', args);
        return rails as FetchedLeverage | null;
      }
      return this.command<FetchedLeverage | null>({ op: 'fetchLeverage', symbol }, { report: false });
    }
    const ready = this.capabilitiesFor('fetchLeverageForSymbol');
    const capabilities = ready instanceof Promise ? await ready : ready;
    try {
      this.host?.flush();
      const query = capabilities.leverageQuery;
      const cached = this.store.fetchedLeverage[symbol];
      const usable =
        cached &&
        Number.isFinite(cached.buyLeverage) &&
        cached.buyLeverage > 0 &&
        Number.isFinite(cached.sellLeverage) &&
        cached.sellLeverage > 0;
      if (query === 'settings') return usable ? cached : null;
      // Metadata-refreshed rails answer from settings once loaded; before the
      // first refresh (a flat, freshly selected symbol) the venue is read.
      if (query === 'onMetadata' && usable) return cached;
      // The venue read needs the engine; the worker's frames bring the result back.
      if (this.routesToWorker)
        return (await this.callWorker('fetchLeverageForSymbol', symbol)) as FetchedLeverage | null;
      const leverage = await this.command<FetchedLeverage | null>({ op: 'fetchLeverage', symbol }, { report: false });
      this.host?.flush();
      return leverage;
    } catch (error) {
      this.log(`Error fetching leverage for ${symbol}: ${error}`, LogSeverity.Warning);
      return null;
    }
  };

  fetchHistoricalOrders = async (opts?: OrderHistoryOptions) => {
    const ready = this.capabilitiesFor('fetchHistoricalOrders');
    const capabilities = ready instanceof Promise ? await ready : ready;
    if (capabilities.rejectOrderHistoryFilters && (opts?.orderId !== undefined || opts?.status !== undefined)) {
      return Promise.reject(
        new Error(
          `${this.clientOrderIdRule?.label ?? this.name} order history does not support orderId or status filters`,
        ),
      );
    }
    const command = {
      op: 'fetchOrderHistory',
      symbol: opts?.symbol,
      from: opts?.from,
      to: opts?.to,
      limit: opts?.limit,
    };
    return opts?.reportFailure === false
      ? this.command<HistoricalOrder[]>(command, { report: false })
      : this.command<HistoricalOrder[]>(command);
  };

  fetchIncomeHistory = (opts?: IncomeHistoryOptions) =>
    this.command<IncomeRecord[]>({
      op: 'fetchIncome',
      symbol: opts?.symbol,
      incomeType: opts?.incomeType,
      from: opts?.startTime,
      to: opts?.endTime,
      limit: opts?.limit,
    });

  fetchIncomeHistoryRange = (startTime: number, endTime: number, incomeType?: string) =>
    this.command<IncomeRecord[]>({ op: 'fetchIncome', incomeType, from: startTime, to: endTime });

  /** The venue's raw closed-position rows, for the same TS mappers the TS venue uses. */
  private fetchClosedPositionRows = (opts: { symbol?: string; from?: number; to?: number }, report = true) =>
    this.routesToWorker
      ? (this.callWorker('fetchClosedPositions', opts) as Promise<Array<Record<string, unknown>>>)
      : this.command<Array<Record<string, unknown>>>(
          { op: 'fetchClosedPositions', symbol: opts.symbol, from: opts.from, to: opts.to },
          { report },
        );

  /** Worker side of a mirror's journal read: the raw rows, which the mirror maps. */
  fetchClosedPositions = (opts: { symbol?: string; from?: number; to?: number }) => this.fetchClosedPositionRows(opts);

  /**
   * Journal paths read the reported closed axis and THROW on a failed read, as TS does: an
   * under-counted history presented as complete is the failure the journal refuses.
   */
  private bybitJournal = async (opts: { account: string; from?: number; to?: number }, joinedLifecycles: boolean) => {
    const to = opts.to ?? this.utcNow();
    const from = opts.from ?? to - 7 * 24 * 60 * 60 * 1000;
    if (this.isPublicDataOnly) return [];
    const resolveSettleCurrency = (symbol: string) => this.store.marketsBySymbol[symbol]?.quote || 'USDT';
    if (!joinedLifecycles) {
      const rows = await this.fetchClosedPositionRows({ from, to }, false);
      const legs = new Map<string, PositionSide | 'both'>();
      const orders = await this.readBybitLegs({ from, to }, legs);
      await this.searchBybitClosingOrders(rows, legs, from, to);
      const records = aggregateBybitClosedPnl(rows, {
        account: opts.account,
        resolveSettleCurrency,
        resolveLeg: (orderId: string) => legs.get(orderId),
      });
      return copyHistoryCompleteness(orders, copyHistoryCompleteness(rows, records));
    }
    const window = await this.readBybitEvidence({ from, to });
    const retry = (gap: BybitEvidence['gap']) => (typeof gap === 'object' ? gap.retry : undefined);
    if (retry(window.gap)) return withHistoryCompleteness([], retry(window.gap));
    const now = this.utcNow();
    const { evidence, reconstruction } = await proveBybitLifecycles(window, {
      from,
      now,
      read: (range) => this.readBybitSpan(range, now),
    });
    if (retry(evidence.gap)) return withHistoryCompleteness([], retry(evidence.gap));
    const records = aggregateBybitClosedLifecycles(evidence.rows, {
      ...reconstruction,
      account: opts.account,
      from,
      to,
      now,
      resolveSettleCurrency,
      resolveLeg: (orderId: string) => evidence.legs.get(orderId),
      unsettledLegs: evidence.unsettledLegs,
      isInverse: (symbol: string) => this.store.marketsBySymbol[symbol]?.isInverse === true,
      onOverfullOrder: this.reportOverfullBybitOrder,
    });
    // Closes Bybit itself left out of the window's read cannot be represented.
    return copyHistoryCompleteness(window.rows, records);
  };

  private overfullBybitOrderReported = false;
  /** Once per engine: replays and overlapping windows meet the same rows again. */
  private reportOverfullBybitOrder = () => {
    if (this.overfullBybitOrderReported) return;
    this.overfullBybitOrderReported = true;
    this.log(
      'Bybit listed several closed-PnL rows for one order that together exceed its size; only the newest was kept',
      LogSeverity.Info,
    );
  };

  /** Closed-PnL rows carry no hedge leg; the order axis does (see bybit.exchange.ts). */
  private readBybitLegs = async (
    range: { symbol?: string; from: number; to: number },
    legs: Map<string, PositionSide | 'both'>,
  ) => {
    try {
      const orders = await this.fetchHistoricalOrders(range);
      for (const order of orders) {
        if (order?.id && order.positionSide) legs.set(String(order.id), order.positionSide);
      }
      return orders;
    } catch {
      throw new Error('bybit: could not read the order axis to resolve hedge legs');
    }
  };

  /** One range of every Bybit history read a lifecycle needs. Failures a retry could fix still throw. */
  private readBybitEvidence = async (range: { symbol?: string; from: number; to: number }): Promise<BybitEvidence> => {
    const { symbol, from, to } = range;
    const rows = await this.fetchClosedPositionRows(range, false);
    const legs = new Map<string, PositionSide | 'both'>();
    const orders = await this.readBybitLegs(range, legs);
    let fills: Execution[] = [];
    let income: IncomeRecord[] = [];
    let unavailable = false;
    try {
      // No limit: a capped read would leave every busy account incomplete.
      fills = await this.fetchHistoricalFills(range);
      income = symbol
        ? ((await this.fetchIncomeHistory({ symbol, startTime: from, endTime: to })) ?? [])
        : await this.fetchIncomeHistoryRange(from, to);
    } catch (error) {
      if (!BYBIT_PERMANENT_REFUSALS.has(classifiedError(error)?.kind ?? '')) throw error;
      unavailable = true;
    }
    const passing = [rows, orders, fills, income].map(passingGap).find((gap) => gap !== undefined);
    if (passing)
      return { rows, orders, fills, income, legs, unsettledLegs: new Set<string>(), gap: { retry: passing } };
    if (unavailable || historyCompletenessOf(fills) || historyCompletenessOf(income)) {
      const unsettledLegs = await this.searchBybitClosingOrders(rows, legs, from, to, true);
      return { rows, orders, fills: [], income: [], legs, unsettledLegs, gap: 'unavailable' };
    }
    const unsettledLegs = await this.searchBybitClosingOrders([...rows, ...fills], legs, from, to, true);
    return { rows, orders, fills, income, legs, unsettledLegs };
  };

  /** Whole settled lookback spans, oldest first. History that old no longer changes. */
  private bybitSpans = new Map<string, BybitEvidence>();

  private readBybitSpan = async (range: { symbol: string; from: number; to: number }, now: number) => {
    const key = `${range.symbol}:${range.from}:${range.to}`;
    const kept = this.bybitSpans.get(key);
    if (kept) return kept;
    const span = await this.readBybitEvidence(range);
    const whole = range.to + 1 - range.from === BYBIT_EVIDENCE_SPAN_MS && range.to < now - BYBIT_SETTLE_MS;
    if (whole && span.gap === undefined && span.unsettledLegs.size === 0) {
      this.bybitSpans.set(key, span);
      if (this.bybitSpans.size > BYBIT_SPANS_KEPT)
        this.bybitSpans.delete(this.bybitSpans.keys().next().value as string);
    }
    return span;
  };

  /** `${from}:${to}:${orderId}` of each recent empty search, to its expiry (see `BYBIT_EMPTY_LEG_SEARCH_TTL_MS`). */
  private emptyBybitLegSearches = new Map<string, number>();

  /**
   * Join orders the window's order read missed (a close's, or any fill's on the lifecycle path),
   * by symbol, over widening spans before and after it. Returns the symbols a failed or partial
   * read left unsettled. `everyOrder` also looks back as far as Bybit keeps filled orders.
   */
  private searchBybitClosingOrders = async (
    rows: ReadonlyArray<{ orderId?: unknown; symbol?: unknown }>,
    legs: Map<string, PositionSide | 'both'>,
    from: number,
    to: number,
    everyOrder = false,
  ): Promise<ReadonlySet<string>> => {
    const searchedAt = this.utcNow();
    const oldest = searchedAt - BYBIT_HISTORY_MS;
    const keyOf = (row: { orderId?: unknown }) => `${from}:${to}:${String(row.orderId)}`;
    const searchedEmpty = (row: { orderId?: unknown }) => {
      const expiresAt = this.emptyBybitLegSearches.get(keyOf(row));
      if (expiresAt === undefined || expiresAt > searchedAt) return expiresAt !== undefined;
      this.emptyBybitLegSearches.delete(keyOf(row));
      return false;
    };
    const unjoined = () =>
      rows.filter((row) => row.orderId && row.symbol && !legs.has(String(row.orderId)) && !searchedEmpty(row));
    let symbols = new Set(unjoined().map((row) => String(row.symbol)));
    // A symbol with a failed or partial read: its missing orders may yet turn up, so they are not remembered.
    const unsettled = new Set<string>();
    const failures: unknown[] = [];
    let inner = 0;
    for (const outer of everyOrder ? BYBIT_EVERY_ORDER_SPANS_MS : BYBIT_LEG_SEARCH_SPANS_MS) {
      if (symbols.size === 0) break;
      const now = this.utcNow();
      const spans = [
        [everyOrder ? Math.max(from - outer, oldest) : from - outer, from - inner],
        [to + inner, Math.min(to + outer, now)],
      ].filter(([start, end]) => start < end);
      for (const symbol of symbols) {
        for (const [start, end] of spans) {
          try {
            // Unreported: a failure only leaves the window `unresolvedHedgeLeg`, which is already reported.
            const found = await this.fetchHistoricalOrders({ symbol, from: start, to: end, reportFailure: false });
            if (everyOrder ? passingGap(found) : filledOrderGap(found)) unsettled.add(symbol);
            for (const order of found) {
              if (order?.id && order.positionSide) legs.set(String(order.id), order.positionSide);
            }
          } catch (error) {
            // The order stays unjoined, so the window stays incomplete and is retried.
            if (!everyOrder || !BYBIT_PERMANENT_REFUSALS.has(classifiedError(error)?.kind ?? '')) unsettled.add(symbol);
            failures.push(error);
          }
        }
      }
      symbols = new Set(unjoined().map((row) => String(row.symbol)));
      inner = outer;
    }
    for (const row of unjoined()) {
      if (unsettled.has(String(row.symbol))) continue;
      const key = keyOf(row);
      this.emptyBybitLegSearches.delete(key);
      this.emptyBybitLegSearches.set(key, searchedAt + BYBIT_EMPTY_LEG_SEARCH_TTL_MS);
      if (this.emptyBybitLegSearches.size > BYBIT_EMPTY_LEG_SEARCHES_KEPT)
        this.emptyBybitLegSearches.delete(this.emptyBybitLegSearches.keys().next().value as string);
    }
    if (failures.length > 0) {
      const kind = classifiedError(failures[0])?.kind ?? 'unknown';
      const message =
        `Bybit hedge-leg search failed (${kind}, ${failures.length} reads); ` +
        'the positions window stays unresolvedHedgeLeg and is retried';
      this.log(message, LogSeverity.Info, {
        level: 'info',
        code: 'bybit.hedge_leg.search_failed',
        message,
        fields: { kind, failureCount: failures.length },
      });
    }
    return unsettled;
  };

  /** Reported rows only, newest close first; failures propagate so refreshes keep their last result. */
  private fetchReportedClosedPnl = async (opts: HistoricalTradeOptions): Promise<ClosedPnlEntry[]> => {
    if (this.routesToWorker) {
      return (await this.callWorker('fetchClosedPnl', opts)) as ClosedPnlEntry[];
    }
    if (this.isPublicDataOnly) return [];
    const ready = this.capabilitiesFor('fetchClosedPnl');
    const capabilities = ready instanceof Promise ? await ready : ready;
    const format = capabilities.closedPositionFormat;
    // OKX/Blofin treat an empty symbol as account-wide; Bybit and Bitunix send it as given.
    const symbol = format === 'okx' || format === 'blofin' ? opts.symbol || undefined : opts.symbol;
    return this.command<ClosedPnlEntry[]>({
      op: 'fetchClosedPnl',
      symbol,
      from: opts.from,
      to: opts.to,
      account: opts.accountName || '',
    });
  };

  fetchPublicTrades = (symbol: string, limit?: number) =>
    this.command<PublicTrade[]>({ op: 'fetchPublicTrades', symbol, limit });

  listenOrderBook = (
    symbol: string,
    callback: (book: OrderBook) => void,
    onRejection?: (signal: OrderBookFrameRejection) => void,
  ) => {
    const stopRejections = this.observeOrderBookFrameRejections(symbol, onRejection);
    if (onRejection) {
      const original = callback;
      callback = (book) => original(book);
    }
    let listeners = this.bookListeners.get(symbol);
    const first = !listeners;
    if (!listeners) {
      listeners = new Map();
      this.bookListeners.set(symbol, listeners);
    }
    const listenerId =
      (!this.bridgeConstruction.isolatedBookSubscriptions
        ? [...listeners].find(([, listener]) => listener === callback)?.[0]
        : undefined) ?? ++this.nextBookListenerId;
    listeners.set(listenerId, callback);
    const callbacks = listeners;
    if (first) this.bookDemand(symbol, true);
    return () => {
      stopRejections();
      if (!callbacks.delete(listenerId)) return;
      if (callbacks.size === 0 && this.bookListeners.get(symbol) === callbacks) {
        this.bookListeners.delete(symbol);
        this.bookDemand(symbol, false);
      }
    };
  };

  private bookDemand = (symbol: string, subscribe: boolean) => {
    if (!this.publicDemandReady || this.isDisposed) return;
    this.sharedPublicFeed?.send({ op: 'book', symbol, subscribe });
    this.subscriptionCommand({ op: subscribe ? 'subscribeOrderBook' : 'unsubscribeOrderBook', symbol });
  };

  /** Provider listeners still receive data when normal callbacks are handled by the frame consumer. */
  listenOrderBookForFeed = (symbol: string, callback: (book: OrderBook) => void) => {
    const listener = (book: OrderBook) => callback(book);
    this.feedBookListeners.add(listener);
    const stop = this.listenOrderBook(symbol, listener);
    return () => {
      this.feedBookListeners.delete(listener);
      stop();
    };
  };

  listenOHLCV = (
    opts: OHLCVOptions,
    callback: (candle: Candle) => void,
    onRejection?: (signal: OHLCVFrameRejection) => void,
  ) => {
    const stopRejections = this.observeOHLCVFrameRejections(opts, onRejection);
    if (onRejection) {
      const original = callback;
      callback = (candle) => original(candle);
    }
    const { interval } = opts;
    const key = `${opts.symbol}:${interval}`;
    let listeners = this.candleListeners.get(key);
    const first = !listeners;
    if (!listeners) {
      listeners = new Set();
      this.candleListeners.set(key, listeners);
    }
    listeners.add(callback);
    const callbacks = listeners;
    if (first) this.candleDemand(opts.symbol, interval, true);
    return () => {
      stopRejections();
      callbacks.delete(callback);
      if (callbacks.size === 0 && this.candleListeners.get(key) === callbacks) {
        this.candleListeners.delete(key);
        this.candleDemand(opts.symbol, interval, false);
      }
    };
  };

  private candleDemand = (symbol: string, interval: OHLCVOptions['interval'], subscribe: boolean) => {
    if (!this.publicDemandReady || this.isDisposed) return;
    this.sharedPublicFeed?.send({ op: 'candle', symbol, interval, subscribe });
    this.subscriptionCommand({ op: subscribe ? 'subscribeCandles' : 'unsubscribeCandles', symbol, interval });
  };

  /** The engine re-sends the venue's subscribe for this live stream; a venue that cannot logs why. */
  repairOHLCV = (opts: Pick<OHLCVOptions, 'symbol' | 'interval'>) => {
    const unsent = !this.publicDemandReady
      ? 'public data is not ready'
      : !this.candleListeners.has(`${opts.symbol}:${opts.interval}`) && 'no candle listener';
    if (unsent) {
      this.log(`${this.name} candles ${opts.symbol} ${opts.interval} repair not sent: ${unsent}`, LogSeverity.Warning);
      return;
    }
    // A shared-feed account holds no public topics; its source's socket carries the stream.
    if (this.sharedPublicFeed) {
      this.sharedPublicFeed.send({ op: 'repair', symbol: opts.symbol, interval: opts.interval });
      return;
    }
    this.subscriptionCommand({
      op: 'repairSubscription',
      topic: { kind: 'candles', symbol: opts.symbol, interval: opts.interval },
    });
  };

  listenOHLCVForFeed = (opts: OHLCVOptions, callback: (candle: Candle) => void) => {
    const listener = (candle: Candle) => callback(candle);
    this.feedCandleListeners.add(listener);
    const stop = this.listenOHLCV(opts, listener);
    return () => {
      this.feedCandleListeners.delete(listener);
      stop();
    };
  };

  dispose() {
    if (this.isWorkerMirror && this.declaredTickers !== undefined && !this.isDisposed)
      this.emitter.emit('ui:state', { page: this.pageId, tickerInterest: null });
    this.stopTimeSync?.();
    this.stopTimeSync = undefined;
    this.dropSourceOrdersAsk();
    this.settleSourceOrders();
    this.candleSourceLease?.release();
    this.candleSourceLease = undefined;
    this.algoControlWatch?.dispose();
    this.signerSetup?.dispose();
    this.stopWorkerCapabilitySync?.();
    this.stopWorkerCapabilitySync = undefined;
    this.stopSharedHeldOptions?.();
    this.stopSharedHeldOptions = undefined;
    this.stopAccountTickers?.();
    this.stopAccountTickers = undefined;
    this.sharedPublicFeed?.dispose();
    this.sharedPublicFeed = undefined;
    this.stopInProcessFeed?.();
    this.stopInProcessFeed = undefined;
    for (const observer of this.publicFeedObservers) this.dispatchFrameEvent(() => observer.closed());
    this.publicFeedObservers.clear();
    this.feedBookListeners.clear();
    this.feedCandleListeners.clear();
    this.stopPollingConfig?.();
    this.stopPollingConfig = undefined;
    clearTimeout(this.socketHealthTimer);
    this.socketHealthTimer = undefined;
    clearTimeout(this.referrerTimer);
    this.referrerTimer = undefined;
    this.socketHealthClock = undefined;
    this.privateSocketInitialized = false;
    this.flushTimers.forEach(clearInterval);
    this.flushTimers = [];
    clearTimeout(this.heldSnapshotTimer);
    this.saveRestartState();
    this.heldOrdersKeeper?.close();
    this.heldOrdersKeeper = undefined;
    const host = this.host;
    this.host = undefined;
    // Running chases cancel their resting orders first (bounded by the engine).
    if (host?.algosRunning) {
      let stopping: Promise<void>;
      try {
        stopping = host.algoDispose('account disposed');
      } catch {
        stopping = Promise.resolve();
      }
      void stopping.finally(() => host.dispose());
    } else host?.dispose();
    // Ops still waiting for the engine report it before the error listeners go.
    this.replayQueuedAlgoOps();
    super.dispose();
    for (const wake of this.startupWaiters) wake();
  }
}
