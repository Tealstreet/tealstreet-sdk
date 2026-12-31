/** Hosted transport framing. Account state is applied once by the account's FrameStore. */
import type { OrderBookOrders } from '@tealstreet/safe-cex/src/types';
import { diagnosticConsole as console } from '@tealstreet/service-telemetry/diagnostic-redaction';
import { Frame } from '@tealstreet/safe-cex-wasm/wire';

const SNAPSHOT_REQUEST_TIMEOUT_MS = 10_000;
const FRAME_RECOVERY_INITIAL_MS = 500;
const FRAME_RECOVERY_MAX_MS = 30_000;

interface AccountFrames {
  seq?: number;
  snapshotRequestedAt?: number;
  pendingSnapshot?: ArrayBuffer;
  recovery?: { timer?: ReturnType<typeof setTimeout>; retry(): void };
  orderBookState: Map<string, { bids: Map<number, number>; asks: Map<number, number> }>;
}
const accounts = new Map<string, AccountFrames>();
let sendSnapshotRequest: (accountName: string) => boolean = () => false;

export function configureFrameClient(sink: { requestSnapshot: (accountName: string) => boolean }): void {
  sendSnapshotRequest = sink.requestSnapshot;
}

export function registerFrameAccount(
  accountName: string,
  _exchangeName: string,
  _options: Record<string, unknown> | undefined,
): void {
  forgetFrameAccount(accountName);
  accounts.set(accountName, { orderBookState: new Map() });
}

function stopRecovery(state: AccountFrames): void {
  clearTimeout(state.recovery?.timer);
  state.recovery = undefined;
  state.snapshotRequestedAt = undefined;
}

/** Only the current owning decoder can finish repair; envelope validity is insufficient. */
export function acceptFrameAccountSnapshot(accountName: string, buffer: ArrayBuffer): void {
  const state = accounts.get(accountName);
  if (!state || state.pendingSnapshot !== buffer) return;
  state.pendingSnapshot = undefined;
  stopRecovery(state);
}

export function forgetFrameAccount(accountName: string): void {
  const state = accounts.get(accountName);
  if (state) stopRecovery(state);
  accounts.delete(accountName);
}

export function resetAllFrameState(): void {
  for (const [name, state] of accounts) {
    stopRecovery(state);
    accounts.set(name, { orderBookState: new Map() });
  }
}

/** One bounded retry clock for source gaps and consumer decode failures. */
export function requestFrameAccountSnapshot(accountName: string, _expectsNativeFrame = true, defer = false): void {
  const state = accounts.get(accountName);
  if (!state) return;
  if (!state.recovery) {
    let ceilingMs = FRAME_RECOVERY_INITIAL_MS;
    let nextRequestAt = 0;
    const recovery: NonNullable<AccountFrames['recovery']> = {
      retry() {
        if (accounts.get(accountName) !== state || state.recovery !== recovery) return;
        clearTimeout(recovery.timer);
        recovery.timer = undefined;
        const now = Date.now();
        const pendingUntil = state.snapshotRequestedAt === undefined ? now : state.snapshotRequestedAt + SNAPSHOT_REQUEST_TIMEOUT_MS;
        if (now >= Math.max(nextRequestAt, pendingUntil)) {
          nextRequestAt = now + Math.ceil(ceilingMs * (0.5 + Math.random() * 0.5));
          ceilingMs = Math.min(ceilingMs * 2, FRAME_RECOVERY_MAX_MS);
          state.snapshotRequestedAt = now;
          let delivered = false;
          try {
            delivered = sendSnapshotRequest(accountName);
          } catch (error) {
            console.warn(`[hostedFrameClient] Snapshot request failed for ${accountName}`, error);
          }
          if (!delivered && state.snapshotRequestedAt === now) state.snapshotRequestedAt = undefined;
        }
        if (accounts.get(accountName) !== state || state.recovery !== recovery) return;
        const deadline = state.snapshotRequestedAt === undefined ? nextRequestAt : state.snapshotRequestedAt + SNAPSHOT_REQUEST_TIMEOUT_MS;
        recovery.timer = setTimeout(recovery.retry, Math.max(0, Math.max(nextRequestAt, deadline) - Date.now()));
        if (typeof recovery.timer === 'object') recovery.timer.unref?.();
      },
    };
    state.recovery = recovery;
  }
  if (defer) {
    clearTimeout(state.recovery.timer);
    state.recovery.timer = setTimeout(state.recovery.retry, 0);
  } else state.recovery.retry();
}

export function processFrame(
  msg: Record<string, unknown>,
  accountName: string,
  instanceId: string | undefined,
): Record<string, unknown>[] {
  const state = accounts.get(accountName);
  if (!state) return [];
  // `msg` may be the envelope's shared parse (`parseHostedFrame`): read it, never write it.
  let processed: Record<string, unknown> | null;
  if (msg.op === 'frame') processed = sourceFrame(msg, accountName, state);
  else {
    const { accountName: _accountName, ...rest } = msg;
    processed = processIncomingMessage(rest, accountName, state);
  }
  if (!processed) return [];
  if (instanceId && !processed.instanceId) processed.instanceId = instanceId;
  return [processed];
}

// A dropped frame after a baseline tells the account store its orders-read proof is void.
const lostBaseline = (state: AccountFrames) => (state.seq === undefined ? null : { op: 'frame:gap' });

function sourceFrame(msg: Record<string, unknown>, accountName: string, state: AccountFrames): Record<string, unknown> | null {
  const seq = msg.seq;
  if (typeof seq !== 'number' || !Number.isSafeInteger(seq) || seq < 0 ||
      (msg.snapshot !== true && (state.seq === undefined || seq !== state.seq + 1)) ||
      typeof msg.data !== 'string') {
    const gap = lostBaseline(state);
    state.seq = undefined;
    state.pendingSnapshot = undefined;
    requestFrameAccountSnapshot(accountName);
    return gap;
  }
  try {
    const bytes = decodeHostedFrameData(msg.data);
    // Validate the wire envelope here; only the owning FrameStore decodes sections.
    new Frame(bytes.buffer);
    state.seq = seq;
    state.pendingSnapshot = msg.snapshot === true ? bytes.buffer : undefined;
    return { op: 'frame', data: bytes.buffer, snapshot: msg.snapshot === true };
  } catch {
    const gap = lostBaseline(state);
    state.seq = undefined;
    state.pendingSnapshot = undefined;
    requestFrameAccountSnapshot(accountName);
    return gap;
  }
}

const BASE64_ALPHABET = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';
/** Above every 12-bit pair value: OR-ed across a frame, it marks a character outside the alphabet. */
const INVALID_BASE64_PAIR = 0x1000;
let base64Pairs: Uint16Array | undefined;
let asciiEncoder: TextEncoder | undefined;
const littleEndian = new Uint8Array(new Uint16Array([1]).buffer)[0] === 1;
// A polyfilled TextEncoder can lack encodeInto; its throw would read as a bad frame.
const canEncodeInto = typeof TextEncoder === 'function' && typeof TextEncoder.prototype.encodeInto === 'function';

/** Two base64 characters, read as one little-endian 16-bit word, to their 12 bits (128 KB, built once). */
function base64PairTable(): Uint16Array {
  if (base64Pairs) return base64Pairs;
  const table = new Uint16Array(0x10000).fill(INVALID_BASE64_PAIR);
  for (let first = 0; first < 64; first++)
    for (let second = 0; second < 64; second++)
      table[BASE64_ALPHABET.charCodeAt(first) | (BASE64_ALPHABET.charCodeAt(second) << 8)] = (first << 6) | second;
  return (base64Pairs = table);
}

/** `atob` and a per-byte `charCodeAt` loop: the reference, and the path for anything the fast one declines. */
function decodeBase64ViaAtob(data: string): Uint8Array<ArrayBuffer> {
  const binary = atob(data);
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i++) bytes[i] = binary.charCodeAt(i);
  return bytes;
}

/** Decodes plain padded base64 exactly as `atob` does, or answers null for anything else. */
export type HostedFrameBase64Decoder = (data: string) => Uint8Array<ArrayBuffer> | null;
let hostBase64Decoder: HostedFrameBase64Decoder | undefined;

/** The mobile app installs its native decoder here (TEAL-473); web installs none. */
export function setHostedFrameBase64Decoder(decoder: HostedFrameBase64Decoder | undefined): void {
  hostBase64Decoder = decoder;
}

/** A frame's base64 to its bytes, exactly as `atob` decodes it. Without a JIT the byte loop was most of a
 *  frame's transport cost on Hermes (TEAL-407); here each 4-character group is one 32-bit read and two pair
 *  lookups. Anything but plain padded base64 takes the `atob` path, which accepts or throws as before. */
export function decodeHostedFrameData(data: string): Uint8Array<ArrayBuffer> {
  if (hostBase64Decoder) {
    // A host decoder that fails is no reason to refuse the frame: the JS path decodes it.
    try {
      const bytes = hostBase64Decoder(data);
      if (bytes) return bytes;
    } catch {}
  }
  const length = data.length;
  if (length === 0 || length % 4 !== 0 || !littleEndian || !canEncodeInto)
    return decodeBase64ViaAtob(data);
  const chars = new Uint8Array(length);
  const { read, written } = (asciiEncoder ??= new TextEncoder()).encodeInto(data, chars);
  if (read !== length || written !== length) return decodeBase64ViaAtob(data);
  const padding = chars[length - 1] === 61 ? (chars[length - 2] === 61 ? 2 : 1) : 0;
  const words = new Uint32Array(chars.buffer);
  const pairs = base64PairTable();
  const bytes = new Uint8Array((length / 4) * 3 - padding);
  const groups = length / 4 - (padding ? 1 : 0);
  let invalid = 0;
  let out = 0;
  for (let group = 0; group < groups; group++) {
    const word = words[group];
    const high = pairs[word & 0xffff];
    const low = pairs[word >>> 16];
    invalid |= high | low;
    bytes[out++] = high >> 4;
    bytes[out++] = ((high & 15) << 4) | (low >> 8);
    bytes[out++] = low & 255;
  }
  if (padding) {
    const at = groups * 4;
    const high = pairs[chars[at] | (chars[at + 1] << 8)];
    invalid |= high;
    bytes[out++] = high >> 4;
    if (padding === 1) {
      // The third character with 'A' (zero bits) as its partner.
      const low = pairs[chars[at + 2] | (65 << 8)];
      invalid |= low;
      bytes[out] = ((high & 15) << 4) | (low >> 8);
    }
  }
  return invalid & INVALID_BASE64_PAIR ? decodeBase64ViaAtob(data) : bytes;
}

function processIncomingMessage(msg: Record<string, unknown>, acctName: string, ds: AccountFrames): Record<string, unknown> | null {
  // --- Orderbook delta reconstruction ---
  if (msg.op === 'listenOrderBook') {
    // Full snapshot — store baseline for future deltas
    const data = msg.data as
      | {
          symbol?: string;
          orderbook?: {
            bids: Pick<OrderBookOrders, 'price' | 'amount'>[];
            asks: Pick<OrderBookOrders, 'price' | 'amount'>[];
          };
        }
      | undefined;
    const sym = data?.symbol;
    const ob = data?.orderbook;
    if (ob && sym) {
      const bids = new Map<number, number>();
      const asks = new Map<number, number>();
      for (const level of ob.bids) {
        bids.set(level.price, level.amount);
      }
      for (const level of ob.asks) {
        asks.set(level.price, level.amount);
      }
      ds.orderBookState.set(sym, { bids, asks });
    }
    return msg;
  }

  if (msg.op === 'listenOrderBook:delta') {
    const data = msg.data as
      { symbol?: string; subId?: string; bids?: [number, number][]; asks?: [number, number][] } | undefined;
    const sym = data?.symbol;
    const state = sym ? ds.orderBookState.get(sym) : undefined;
    if (!state) {
      // Nothing schedules a full orderbook on its own: the server's 60s periodic
      // snapshot covers the store only, and it resends a full book solely when
      // lastSentOrderBooks has no entry. sendSnapshot calls resetDeltaState(),
      // which clears that map too — so the store request heals the book as well.
      requestFrameAccountSnapshot(acctName);
      return null;
    }

    // Apply delta tuples
    const deltaBids = data?.bids || [];
    const deltaAsks = data?.asks || [];
    for (const [price, amount] of deltaBids) {
      if (amount === 0) {
        state.bids.delete(price);
      } else {
        state.bids.set(price, amount);
      }
    }
    for (const [price, amount] of deltaAsks) {
      if (amount === 0) {
        state.asks.delete(price);
      } else {
        state.asks.set(price, amount);
      }
    }

    // Reconstruct full orderbook
    const bidsArr = reconstructOrderBookSide(state.bids, 'desc');
    const asksArr = reconstructOrderBookSide(state.asks, 'asc');

    // Rewrite as full listenOrderBook message for downstream transparency
    return {
      op: 'listenOrderBook',
      data: {
        symbol: sym,
        subId: data?.subId,
        orderbook: { bids: bidsArr, asks: asksArr },
      },
    };
  }

  // All other messages — pass through
  return msg;
}

/**
 * Reconstruct OrderBookOrders[] from a price->amount Map.
 * Sorts by price (desc for bids, asc for asks) and computes running totals.
 */
function reconstructOrderBookSide(
  map: Map<number, number>,
  sortDir: 'asc' | 'desc',
): OrderBookOrders[] {
  const entries = Array.from(map.entries());
  entries.sort((a, b) => (sortDir === 'desc' ? b[0] - a[0] : a[0] - b[0]));
  let runningTotal = 0;
  return entries.map(([price, amount]) => {
    runningTotal += amount;
    return { price, amount, total: runningTotal };
  });
}
