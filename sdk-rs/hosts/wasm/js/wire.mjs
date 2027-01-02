// Reader for the engine's flush frame (docs/plans/RUST_REWRITE.md,
// "Data shapes: the flush frame"; encoder: engine/src/wire.rs).
// Readers return views over the transferred buffer unless ownership is requested.
// Numbers are typed-array columns; strings are decoded only when asked for.

export const SECTION = {
  STRINGS: 1,
  MARKETS: 2,
  TICKERS: 3,
  TICKER_DELTAS: 4,
  BOOK: 5,
  CANDLES: 6,
  ORDERS: 7,
  POSITIONS: 8,
  BALANCE: 9,
  STATUS: 10,
  FILLS: 11,
  SETTINGS: 12,
  PREDICTION_MARKETS: 13,
  PREDICTION_HOLDINGS: 14,
  BOOK_DELTA: 15,
  INSTRUMENT_CLASSIFICATIONS: 16,
  DERIVATIVE_PRODUCTS: 17,
  POSITION_GREEKS: 18,
  CAPABILITIES: 19,
  UNDERLYING_TOKENS: 20,
  ACCOUNT_READ: 21,
  VENUE_STATE: 22,
  ORDERS_READ: 23,
  TICKER_OBSERVATIONS: 24,
  MESSAGE_HANDLER_STATS: 25,
  SOCKET_HEALTH: 26,
  ACTIVE_CHASERS: 27,
  ACTIVE_TWAPS: 28,
  ORDERS_RISK: 29,
  DISPLAYED_POSITIONS: 30,
  DISPLAYED_MARGIN: 31,
  BALANCE_INFO: 32,
  MANAGED_ORDERS: 33,
  PUBLIC_MESSAGE_HANDLER_STATS: 34,
  REQUEST_STATS: 35,
  ORDERS_READ_TOKEN: 36,
  OPTION_TICKERS: 37,
  TICKER_RECEIPTS: 38,
  POSITIONS_COMPLETE_EXCEPT: 39,
  // Read by frame-fed engines only; a page store skips it.
  TICKER_REFERENCES: 40,
  ACTIVE_GRIDS: 41,
  ORDERS_STALE_SYMBOLS: 42,
};

export const NONE = 0xffffffff;

export const TICKER_FIELDS = [
  'bid', 'ask', 'last', 'mark', 'index', 'percentage',
  'openInterest', 'fundingRate', 'fundingTime', 'volume', 'quoteVolume', 'midPrice',
];

/** `wire::ticker_receipt_flag`: last is a trade print, and last itself was reported. */
export const TICKER_RECEIPT = Object.freeze({ LAST_IS_TRADE: 1, LAST_REPORTED: 2 });

const LEGACY_TICKER_FIELDS = TICKER_FIELDS.slice(0, 11);
const REVISED_SECTIONS = new Set([SECTION.MARKETS, SECTION.TICKERS, SECTION.TICKER_DELTAS, SECTION.ORDERS, SECTION.POSITIONS, SECTION.FILLS, SECTION.SETTINGS, SECTION.SOCKET_HEALTH, SECTION.ACTIVE_CHASERS, SECTION.ACTIVE_TWAPS, SECTION.ORDERS_RISK, SECTION.DISPLAYED_POSITIONS, SECTION.DISPLAYED_MARGIN, SECTION.BALANCE_INFO, SECTION.MANAGED_ORDERS, SECTION.ACTIVE_GRIDS]);
// ORDERS_READ, ORDERS_STALE_SYMBOLS, POSITIONS_COMPLETE_EXCEPT and VENUE_STATE are read leniently: another revision is absent, not a frame error.
const KNOWN_SECTIONS = new Set(Object.values(SECTION).filter((kind) => kind !== SECTION.ORDERS_READ && kind !== SECTION.ORDERS_READ_TOKEN && kind !== SECTION.POSITIONS_COMPLETE_EXCEPT && kind !== SECTION.ORDERS_STALE_SYMBOLS && kind !== SECTION.VENUE_STATE));
/** Native-store sections a negotiated client may receive as revision-2 patches (TEAL-406). */
const DELTA_SECTIONS = new Set([SECTION.SOCKET_HEALTH, SECTION.ACTIVE_CHASERS, SECTION.ACTIVE_TWAPS, SECTION.ORDERS_RISK, SECTION.DISPLAYED_POSITIONS, SECTION.DISPLAYED_MARGIN, SECTION.BALANCE_INFO, SECTION.MANAGED_ORDERS, SECTION.ACTIVE_GRIDS]);
export const NATIVE_DELTA_REVISION = 2;
/** POSITION_GREEKS convention codes (`Store::write_position_greeks`); NaN columns are unpublished. */
export const GREEK_CONVENTIONS = Object.freeze(['unmeasured', 'bsQuote', 'paPremium']);

export const MARKET_COLUMNS = [
  'precisionAmount', 'precisionPrice', 'minAmount', 'maxAmount', 'minLeverage',
  'maxLeverage', 'minPrice', 'contractSize', 'takerFee', 'makerFee',
];
// ORDERS' per-row trigger word (crate::model::order_trigger_word): bits 0-7 take-profit
// trigger, 8-15 stop-loss trigger, 16 the Rust-only native_algo routing flag, 17-18 the
// stop scope, 19 the venue's own "no stop-loss" (TEAL-963), 20-21 the hedge leg
// (TEAL-487). Each field is masked, so a bit this decoder does not know is ignored.
export const ORDER_TRIGGER_WORD = { TP_SHIFT: 0, SL_SHIFT: 8, TRIGGER_MASK: 0xff, NATIVE_ALGO: 1 << 16, STOP_SCOPE_SHIFT: 17, STOP_SCOPE_MASK: 3, STOP_LOSS_ABSENT: 1 << 19, POSITION_SIDE_SHIFT: 20, POSITION_SIDE_MASK: 3 };
export const MARKET_FLAG = { ACTIVE: 1, INVERSE: 2, SPOT: 4, PERPETUAL: 8, EXPIRING: 16, READ_ONLY: 32, ISOLATED_ONLY: 64, REDUCE_ONLY_MARKET: 128 };
// Bits 8..12 of a market's flags: how its order and position quantities are expressed.
export const QUANTITY_UNITS = ['base', 'nativePlacement', 'inverseNative', 'contractCount', 'inverseContractSized'];
export const marketQuantityUnits = (flags) => {
  const units = QUANTITY_UNITS[(flags >>> 8) & 0xf];
  if (!units) throw new Error(`unknown market quantity units ${(flags >>> 8) & 0xf}`);
  return units;
};
// CAPABILITIES: a flag word (bit order below), then four-bit enum fields.
// Null reserves the retired host-clock bit 14; later flags retain their positions.
const CAPABILITY_FLAGS = [
  'clientOrderLookup', 'fillHistory', 'orderHistory', 'incomeHistory', 'fillsByOrderId', 'accountLeverage',
  'accountMarginType', 'cancelWithSymbols', 'amendWithSymbol', 'orderBookQuery', 'options', 'accountTier',
  'closedPositions', 'balanceInfo', null, 'marketRefresh',
  'stpControls', 'bybitExecutionControls', 'rejectClientSlippage', 'finiteCommandNumbers',
  'finiteHistoryBounds', 'rejectOrderHistoryFilters', 'publicCatalogueValidation',
  'isolatedBookSubscriptions', 'inverseClosedPositions', 'scheduleCancel', 'orderHistoryNeedsSymbol',
  'freshPositions', 'nukeAccountCancel', 'symbolCancelMissesUnseen', 'orderReadCovers',
  'enforcesReduceOnly',
];
const CAPABILITY_ENUMS = [
  ['account', ['unsupported', 'query', 'afterLoad']],
  ['cancelAll', ['eachOpenSymbol', 'eachPlacedSymbol', 'native']],
  ['leverageQuery', ['settings', 'onRead', 'onMetadata', 'onReadAndMetadata']],
  ['maxLeverage', ['market', 'query', 'rails', 'unsupported']],
  ['quantityUnits', QUANTITY_UNITS],
  ['positionHistory', ['unsupported', 'fillsAccount', 'fillsSymbol', 'bybit', 'okx', 'blofin', 'wooOrders', 'bitunix', 'bybitLifecycles']],
  ['closedPositionFormat', ['unsupported', 'bybit', 'okx', 'blofin', 'bitunix']],
  ['fillHistoryTime', ['asProvided', 'secondsOrMilliseconds', 'nonnegativeSecondsOrMilliseconds']],
];
// A newer engine's value for these only turns off one history read, so the account still loads.
// `unknown` is no engine value: the fills read refuses it. Any other unknown value is refused.
const UNKNOWN_ENUMS = { positionHistory: 'unsupported', closedPositionFormat: 'unsupported', fillHistoryTime: 'unknown' };
// CAPABILITIES' optional third word: the option record, absent from older engines.
const OPTION_FLAGS = ['chain', 'ivOrders', 'marketOrders', 'triggerOrders', 'restingReduceOnly', 'nativeAmend'];
const OPTION_TIME_IN_FORCE = ['GoodTillCancel', 'ImmediateOrCancel', 'FillOrKill', 'PostOnly'];
const OPTION_GREEKS = ['none', 'venue', 'derived'];
const OPTION_RFQ = ['none', 'taker'];
const optionCapabilities = (word) => {
  const record = {};
  OPTION_FLAGS.forEach((name, bit) => {
    record[name] = ((word >>> bit) & 1) === 1;
  });
  record.timeInForce = OPTION_TIME_IN_FORCE.filter((_, bit) => ((word >>> (8 + bit)) & 1) === 1);
  // A newer engine's value is one this reader cannot use, so that feature is not available.
  record.accountGreeks = OPTION_GREEKS[(word >>> 12) & 0xf] ?? 'none';
  record.rfq = OPTION_RFQ[(word >>> 16) & 0xf] ?? 'none';
  return record;
};
/** The fields of a record received as JSON whose value this reader does not know and need not refuse. */
export const unknownCapabilityFields = (record) => {
  const options = record.optionCapabilities ?? {};
  const known = [
    ...CAPABILITY_ENUMS.filter(([name]) => name in UNKNOWN_ENUMS).map(([name, values]) => [name, values, record[name]]),
    ['accountGreeks', OPTION_GREEKS, options.accountGreeks],
    ['rfq', OPTION_RFQ, options.rfq],
  ];
  return known.filter(([, values, value]) => value !== undefined && !values.includes(value)).map(([name]) => name);
};
export const LOADED_FLAG = { BALANCE: 1, ORDERS: 2, MARKETS: 4, TICKERS: 8, POSITIONS: 16, POSITIONS_COMPLETE: 32, ORDERS_STALE: 64, POSITIONS_STALE: 128 };
export const STATUS_FLAG = { HEDGED: 1, LATENCY_MEASURED: 2 };

export const ORDER_COLUMNS = ['price', 'amount', 'filled', 'remaining', 'lastUpdate', 'takeProfit', 'stopLoss'];
export const ORDER_STATUS = ['open', 'closed', 'canceled', 'creating', 'updating', 'canceling'];
export const ORDER_TYPE = ['market', 'limit', 'conditional', 'stop_market', 'take_profit_market', 'trailing_stop_market'];
export const ORDER_SIDE = ['buy', 'sell'];
export const TIME_IN_FORCE = [undefined, 'GoodTillCancel', 'ImmediateOrCancel', 'FillOrKill', 'PostOnly'];
export const TRIGGER_TYPE = [undefined, 'mark_price', 'last_price', 'index_price'];
export const REJECT_REASON = [undefined, 'PostOnly', 'InsufficientBalance', 'ReduceOnly'];

export const POSITION_COLUMNS = [
  'entryPrice', 'notional', 'leverage', 'unrealizedPnl', 'realizedPnl',
  'contracts', 'liquidationPrice', 'marginSize', 'lastUpdate', 'contractsNative', 'unrealizedPnlNative',
];
export const POSITION_SIDE = ['long', 'short'];
export const MARGIN_TYPE = [undefined, 'isolated', 'cross'];
export const POSITION_MODE = [undefined, 'hedged', 'oneway'];

/** Decode one order's packed enum word. */
export const orderEnums = (word) => {
  const flags = (word >>> 16) & 0xff;
  const last = word >>> 24;
  return {
    status: ORDER_STATUS[word & 0xff],
    type: ORDER_TYPE[(word >>> 8) & 0xff],
    side: ORDER_SIDE[flags & 1],
    reduceOnly: (flags & 2) !== 0,
    close: flags & 8 ? (flags & 4) !== 0 : undefined,
    rejectReason: REJECT_REASON[flags >>> 4],
    timeInForce: TIME_IN_FORCE[last & 0xf],
    triggerType: TRIGGER_TYPE[last >>> 4],
  };
};

/** Decode one position's packed enum word. */
export const positionEnums = (word) => ({
  side: POSITION_SIDE[word & 0xff],
  marginType: MARGIN_TYPE[(word >>> 8) & 0xff],
  positionMode: POSITION_MODE[(word >>> 16) & 0xff],
});

// Native registries may import before their host supplies text codecs.
let utf8 = typeof TextDecoder === 'function' ? new TextDecoder() : undefined;
let nativeText;
// Hermes uses a JS TextDecoder polyfill; short ASCII identities need no byte stream.
// `MAX_POSITIONS_EXCEPT` in engine/src/store.rs.
const MAX_POSITIONS_EXCEPT = 64;
const SHORT_TEXT_LIMIT = 128;
// Ids and keys repeat frame after frame (TEAL-391), so short text decodes once and is
// reused only when its exact encoded bytes match. Each cache is bounded and, when
// full, starts over; a hash collision is a miss that decodes normally. The cache is
// per realm, so the bound leaves room for a page holding several venues' symbols.
export const TEXT_CACHE_LIMIT = 16384;
const hasOwn = Object.prototype.hasOwnProperty;
class TextCache {
  constructor() {
    this.entries = new Map();
  }

  find(hash, bytes, start, end) {
    const entry = this.entries.get(hash);
    if (entry === undefined) return undefined;
    const known = entry.bytes;
    if (known.length !== end - start) return undefined;
    // Two bytes per step halves Hermes's loop overhead; an odd tail is checked alone.
    let i = 0, j = start;
    for (; j + 1 < end; i += 2, j += 2) if (known[i] !== bytes[j] || known[i + 1] !== bytes[j + 1]) return undefined;
    if (j < end && known[i] !== bytes[j]) return undefined;
    return entry.text;
  }

  remember(hash, bytes, start, end, text) {
    if (this.entries.size >= TEXT_CACHE_LIMIT) this.entries.clear();
    this.entries.set(hash, { bytes: bytes.slice(start, end), text });
  }
}
const asciiTexts = new TextCache();
const utf16Texts = new TextCache();
/** Entries held by each text cache; for tests of the bound. */
export const textCacheSizes = () => ({ ascii: asciiTexts.entries.size, utf16: utf16Texts.entries.size });
/** UTF-8 bytes that are short ASCII, which is also valid under a fatal decoder. */
const shortAsciiText = (bytes, start, end) => {
  if (end - start > SHORT_TEXT_LIMIT) return undefined;
  let hash = end - start;
  for (let i = start; i < end; i++) {
    const code = bytes[i];
    if (code > 127) return undefined;
    hash = (hash * 31 + code) | 0;
  }
  const known = asciiTexts.find(hash, bytes, start, end);
  if (known !== undefined) return known;
  let text = '';
  for (let i = start; i < end; i++) text += String.fromCharCode(bytes[i]);
  asciiTexts.remember(hash, bytes, start, end, text);
  return text;
};
/** Little-endian UTF-16 code units, preserving lone surrogates. */
const utf16Text = (bytes, start, units) => {
  const end = start + units * 2;
  if (units <= SHORT_TEXT_LIMIT) {
    // Low bytes only: half the loop, and find() still compares every byte.
    let hash = units;
    for (let i = start; i < end; i += 2) hash = (hash * 31 + bytes[i]) | 0;
    const known = utf16Texts.find(hash, bytes, start, end);
    if (known !== undefined) return known;
    let text = '';
    for (let i = start; i < end; i += 2) text += String.fromCharCode(bytes[i] | (bytes[i + 1] << 8));
    utf16Texts.remember(hash, bytes, start, end, text);
    return text;
  }
  // Bounded calls also support large retained venue info on Hermes.
  let out = '';
  for (let i = 0; i < units; i += 4096) {
    const chunk = [];
    for (let j = i; j < Math.min(i + 4096, units); j++) chunk.push(bytes[start + j * 2] | (bytes[start + j * 2 + 1] << 8));
    out += String.fromCharCode(...chunk);
  }
  return out;
};

/** The tagged native-store value grammar, read without per-call closures. */
class NativeReader {
  constructor(frame, at, end, utf8Text) {
    this.buffer = frame.buffer;
    this.bytes = frame.bytes;
    this.view = frame.view;
    this.at = at;
    this.end = end;
    this.utf8Text = utf8Text;
  }

  text() {
    const { bytes, end } = this;
    let at = this.at;
    if (at + 4 > end) throw new Error('truncated native store value');
    const n = this.view.getUint32(at, true);
    at += 4;
    if (this.utf8Text) {
      if (at + n > end) throw new Error('truncated native store value');
      this.at = at + n;
      return shortAsciiText(bytes, at, at + n) ??
        (nativeText ??= new TextDecoder('utf-8', { fatal: true })).decode(new Uint8Array(this.buffer, at, n));
    }
    if (at + n * 2 > end) throw new Error('truncated native store value');
    this.at = at + n * 2;
    return utf16Text(bytes, at, n);
  }

  value(depth) {
    if (depth > 128) throw new Error('native store nesting limit');
    const { end } = this;
    let at = this.at;
    if (at + 1 > end) throw new Error('truncated native store value');
    const tag = this.bytes[at++];
    this.at = at;
    switch (tag) {
      case 0: return undefined;
      case 1: return null;
      case 2: return false;
      case 3: return true;
      case 4:
        if (at + 8 > end) throw new Error('truncated native store value');
        this.at = at + 8;
        return this.view.getFloat64(at, true);
      case 5: return this.text();
      case 6: {
        if (at + 4 > end) throw new Error('truncated native store value');
        const n = this.view.getUint32(at, true);
        this.at = at += 4;
        if (n > end - at) throw new Error('invalid native store array length');
        const out = [];
        for (let i = 0; i < n; i++) out.push(this.value(depth + 1));
        return out;
      }
      case 7: {
        if (at + 4 > end) throw new Error('truncated native store value');
        const n = this.view.getUint32(at, true);
        this.at = at += 4;
        if (n > (end - at) / 5) throw new Error('invalid native store object length');
        const out = {};
        // Numbers are most values; reading them here saves Hermes a call each.
        const inline = depth < 128;
        for (let i = 0; i < n; i++) {
          const key = this.text();
          const known = key in out;
          if (known && hasOwn.call(out, key)) throw new Error('duplicate native store key');
          let value;
          at = this.at;
          if (inline && this.bytes[at] === 4 && at + 9 <= end) {
            this.at = at + 9;
            value = this.view.getFloat64(at + 1, true);
          } else value = this.value(depth + 1);
          // An inherited setter must never intercept a decoded own property.
          if (known) Object.defineProperty(out, key, { value, writable: true, enumerable: true, configurable: true });
          else out[key] = value;
        }
        return out;
      }
      default: throw new Error('invalid native store tag');
    }
  }
}

/** Sets an own enumerable property, as the reader does, even for `__proto__`. */
const putOwn = (out, key, value) => {
  if (key in out) Object.defineProperty(out, key, { value, writable: true, enumerable: true, configurable: true });
  else out[key] = value;
};
const patchError = () => new Error('invalid native store patch');

/** Revision-2 patches (engine/src/store_frame_wire/delta.rs): unchanged children keep their identity. */
class NativePatchReader extends NativeReader {
  /** A plain value, or tag 8: a patch of `old`. */
  update(old, depth) {
    return this.bytes[this.at] === 8 ? this.patch(old, depth) : this.value(depth);
  }

  /** LEB128, at most five bytes, no overlong form. */
  varint() {
    let n = 0;
    for (let i = 0; i < 5; i++) {
      if (this.at >= this.end) throw new Error('truncated native store value');
      const byte = this.bytes[this.at++];
      n += (byte & 127) * 2 ** (7 * i);
      if (byte < 128) {
        if ((i > 0 && byte === 0) || n > 0xffffffff) throw patchError();
        return n;
      }
    }
    throw patchError();
  }

  /** `count` raw UTF-8 key bytes, as text() reads a key. */
  key(count) {
    if (this.at + count > this.end) throw new Error('truncated native store value');
    const start = this.at;
    this.at += count;
    return shortAsciiText(this.bytes, start, this.at) ??
      (nativeText ??= new TextDecoder('utf-8', { fatal: true })).decode(new Uint8Array(this.buffer, start, count));
  }

  patch(old, depth) {
    if (depth > 128) throw new Error('native store nesting limit');
    if (this.at + 2 > this.end) throw new Error('truncated native store value');
    const shape = this.bytes[this.at + 1];
    this.at += 2;
    if (shape > 2) throw patchError();
    // Old children by position: JS property order for a record, which is how it is held.
    const record = shape === 0;
    let keys;
    if (record) {
      if (!old || typeof old !== 'object' || Array.isArray(old)) throw patchError();
      keys = Object.keys(old);
    } else if (!Array.isArray(old)) throw patchError();
    const size = record ? keys.length : old.length;
    // values[position]: KEEP, DELETED or the child's new value. Hermes pays per
    // allocation, so there is one array here and the output, nothing per child.
    const values = new Array(size).fill(KEEP);
    let added;
    let addedKeys;
    let entries = 0;
    for (let n = this.varint(); n > 0; n--, entries++) {
      const reference = this.varint();
      if (reference % 2 === 0) {
        const position = reference / 2;
        if (position >= size || values[position] !== KEEP) throw patchError();
        const child = record ? old[keys[position]] : old[position];
        const value = this.bytes[this.at] === 8 ? this.patch(child, depth + 1) : this.value(depth + 1);
        if (shape === 1 && !sameRowId(value, child?.id)) throw patchError();
        values[position] = value;
      } else {
        if (shape === 2 || (shape === 1 && reference !== 1)) throw patchError();
        const key = record ? this.key((reference - 1) / 2) : undefined;
        if (this.bytes[this.at] === 8) throw patchError();
        const value = this.value(depth + 1);
        const id = record ? key : value?.id;
        if (shape === 1 && !sameRowId(value, id)) throw patchError();
        if (!addedKeys) {
          addedKeys = new Set(record ? keys : undefined);
          // Keyed rows need distinct string ids, as the native decoder checks.
          if (!record) {
            for (const row of old) {
              if (typeof row?.id !== 'string' || addedKeys.has(row.id)) throw patchError();
              addedKeys.add(row.id);
            }
          }
        }
        if (addedKeys.has(id)) throw patchError();
        addedKeys.add(id);
        // [entry index, key, value] triples, flat.
        (added ??= []).push(entries, key, value);
      }
    }
    let deletions = 0;
    for (let n = this.varint(); n > 0; n--) {
      const position = this.varint();
      if (shape === 2 || position >= size || values[position] !== KEEP) throw patchError();
      values[position] = DELETED;
      deletions++;
    }
    const additions = added ? added.length / 3 : 0;
    const declared = this.varint();
    const count = size - deletions + additions;
    const out = record ? {} : new Array(count);
    let next = 0;
    if (declared === 0) {
      for (let position = 0; position < size; position++) {
        const value = values[position];
        if (value === DELETED) continue;
        if (!record) out[next++] = value === KEEP ? old[position] : value;
        else {
          const key = keys[position];
          if (key === '__proto__') putOwn(out, key, value === KEEP ? old[key] : value);
          else out[key] = value === KEEP ? old[key] : value;
        }
      }
      for (let i = 0; i < additions; i++) putChild(out, record, next++, added[i * 3 + 1], added[i * 3 + 2]);
    } else {
      if (shape === 2 || declared - 1 !== count) throw patchError();
      const seen = new Uint8Array(size + entries);
      for (let n = count; n > 0; n--) {
        const reference = this.varint();
        if (reference % 2 === 0) {
          const position = reference / 2;
          if (position >= size || values[position] === DELETED || seen[position]) throw patchError();
          seen[position] = 1;
          const value = values[position];
          const key = record ? keys[position] : undefined;
          putChild(out, record, next++, key, value === KEEP ? (record ? old[key] : old[position]) : value);
        } else {
          const entry = (reference - 1) / 2;
          let at = -1;
          for (let i = 0; i < additions; i++) if (added[i * 3] === entry) at = i;
          if (at < 0 || seen[size + entry]) throw patchError();
          seen[size + entry] = 1;
          putChild(out, record, next++, added[at * 3 + 1], added[at * 3 + 2]);
        }
      }
    }
    return out;
  }
}

const KEEP = Symbol('keep');
const DELETED = Symbol('deleted');
/** One output child: a record's key, or an array's next slot. */
const putChild = (out, record, index, key, value) => {
  if (!record) out[index] = value;
  else if (key === '__proto__') putOwn(out, key, value);
  else out[key] = value;
};

/** A keyed row is a record whose own `id` is that text. */
const sameRowId = (row, id) =>
  typeof id === 'string' && !!row && typeof row === 'object' && !Array.isArray(row) && hasOwn.call(row, 'id') && row.id === id;

const align8 = (n) => Math.ceil(n / 8) * 8;
const requireEnd = (section, end) => {
  if (!Number.isSafeInteger(end) || end > section.offset + section.length) throw new Error(`truncated section ${section.kind}`);
};
const rowCount = (frame, section) => {
  requireEnd(section, section.offset + 4);
  return frame.view.getUint32(section.offset, true);
};
const requiredString = (frame, index) => {
  const value = frame.string(index);
  if (value === undefined) throw new Error('missing required string reference');
  return value;
};

class Strings {
  constructor(buffer, offset, length) {
    if (length < 8) throw new Error('invalid STRINGS section');
    const count = new Uint32Array(buffer, offset, 1)[0];
    const headerLength = 4 + 4 * (count + 1);
    if (headerLength > length) throw new Error('invalid STRINGS count');
    this.offsets = new Uint32Array(buffer, offset + 4, count + 1);
    this.bytes = new Uint8Array(buffer, offset + headerLength, length - headerLength);
    let previous = 0;
    for (const end of this.offsets) {
      if (end < previous || end > this.bytes.length) throw new Error('invalid STRINGS offset');
      previous = end;
    }
    if (this.offsets[0] !== 0) throw new Error('invalid STRINGS first offset');
    // Numeric-only readers never need slots for the frame's string table.
    this.cache = [];
  }

  get(index) {
    if (index === NONE) return undefined;
    this.validate(index);
    let value = this.cache[index];
    if (value === undefined) {
      value = shortAsciiText(this.bytes, this.offsets[index], this.offsets[index + 1]) ??
        (utf8 ??= new TextDecoder()).decode(this.bytes.subarray(this.offsets[index], this.offsets[index + 1]));
      this.cache[index] = value;
    }
    return value;
  }

  validate(index) {
    // Only a uint32 number survives `>>> 0` unchanged, as Number.isInteger with index >= 0
    // did; the typeof guard keeps BigInt and Symbol on this error rather than a TypeError.
    if (typeof index !== 'number' || (index >>> 0) !== index || index + 1 >= this.offsets.length) throw new Error('invalid string reference');
  }

  copy() {
    const buffer = this.bytes.buffer.slice(this.offsets.byteOffset - 4, this.bytes.byteOffset + this.bytes.byteLength);
    return new Strings(buffer, 0, buffer.byteLength);
  }
}

const tickerIdentity = (strings, refs, count) => (i) => ({
  symbol: strings.get(refs[i]), id: strings.get(refs[count + i]),
});

const ownedTickerIdentity = (strings, sourceRefs, count) => {
  const refs = sourceRefs.slice();
  for (const index of refs) {
    if (index === NONE) throw new Error('missing required string reference');
    if (!strings) throw new Error('missing STRINGS section for string reference');
    strings.validate(index);
  }
  return tickerIdentity(strings?.copy(), refs, count);
};

/** Float64 columns that follow `u32` data starting at `offset`. */
const columns = (buffer, offset, rows, names) => {
  const out = {};
  for (let i = 0; i < names.length; i++) {
    out[names[i]] = new Float64Array(buffer, offset + i * rows * 8, rows);
  }
  return out;
};

export class Frame {
  constructor(buffer) {
    if (buffer.byteLength < 16) throw new Error('truncated safe-cex frame');
    const header = new DataView(buffer);
    if (header.getUint32(0, true) !== 0x46584353) throw new Error('not a safe-cex frame');
    if (header.getUint16(4, true) !== 1) throw new Error(`unsupported frame format ${header.getUint16(4, true)}`);
    this.buffer = buffer;
    this.view = header;
    this.bytes = new Uint8Array(buffer);
    this.time = header.getFloat64(8, true);
    this.sections = [];
    let offset = 16;
    for (let i = header.getUint16(6, true); i > 0; i--) {
      if (offset + 8 > buffer.byteLength) throw new Error('truncated frame section header');
      const kind = header.getUint16(offset, true);
      const revision = header.getUint16(offset + 2, true);
      if (KNOWN_SECTIONS.has(kind) && revision > ((kind === SECTION.FILLS || kind === SECTION.POSITIONS || DELTA_SECTIONS.has(kind)) ? 2 : REVISED_SECTIONS.has(kind) ? 1 : 0)) {
        throw new Error(`unsupported section ${kind} revision ${revision}`);
      }
      const length = header.getUint32(offset + 4, true);
      const payload = offset + 8;
      if (payload + length > buffer.byteLength) throw new Error('truncated frame section payload');
      if (kind === SECTION.STRINGS) {
        if (this.strings) throw new Error('duplicate STRINGS section');
        this.strings = new Strings(buffer, payload, length);
      }
      else this.sections.push({ kind, revision, offset: payload, length });
      offset = payload + length;
    }
    if (offset !== buffer.byteLength) throw new Error('unexpected trailing frame bytes');
  }

  *of(kind) {
    for (const section of this.sections) if (section.kind === kind) yield section;
  }

  first(kind) {
    for (const section of this.sections) if (section.kind === kind) return section;
  }

  /** VENUE_STATE: a copy of the venue's own encoding; undefined when absent, malformed or another revision. */
  venueState() {
    const section = this.first(SECTION.VENUE_STATE);
    if (!section || section.revision !== 0 || section.length < 4) return undefined;
    const length = this.view.getUint32(section.offset, true);
    if (length > section.length - 4) return undefined;
    return this.bytes.slice(section.offset + 4, section.offset + 4 + length);
  }

  string(index) {
    if (index === NONE) return undefined;
    if (!this.strings) throw new Error('missing STRINGS section for string reference');
    return this.strings.get(index);
  }

  /**
   * Decode one native replacement section without a JSON/wasm round trip. A
   * revision-2 patch needs the section it applies to: pass the stream's
   * `NativeSectionState`, which every frame of that stream must go through.
   */
  nativeStoreSection(kind, state) {
    if (state) return state.read(this, kind);
    return this.nativeSection(kind, undefined)?.value;
  }

  /** `{ value, version }` of a native section; `held` is what a patch applies to. */
  nativeSection(kind, held) {
    const section = this.first(kind);
    if (!section) return undefined;
    let sections = 0;
    for (const candidate of this.sections) if (candidate.kind === kind) sections++;
    if (sections !== 1) throw new Error('duplicate native store section');
    const { bytes } = this;
    let at = section.offset;
    requireEnd(section, at + 4);
    const end = at + 4 + this.view.getUint32(at, true);
    at += 4;
    requireEnd(section, end);
    if (align8(end) !== section.offset + section.length) throw new Error('invalid native store section length');
    let value;
    let version = 0;
    let whole = true;
    if (section.revision === NATIVE_DELTA_REVISION && DELTA_SECTIONS.has(kind)) {
      if (end < at + 8) throw new Error('truncated native store value');
      const base = this.view.getUint32(at, true);
      whole = base === 0;
      version = this.view.getUint32(at + 4, true);
      if (version === 0) throw patchError();
      const reader = new NativePatchReader(this, at + 8, end, true);
      // The same patch read again (one frame, two readers) is what it gave before,
      // once its framing checks as the native decoder checks it.
      if (base !== 0 && held?.version === version) {
        for (let pad = end; pad < section.offset + section.length; pad++) {
          if (bytes[pad] !== 0) throw new Error('invalid native store padding');
        }
        return { value: held.value, version, revision: section.revision, whole: false };
      }
      if (base === 0) value = reader.value(0);
      else if (held?.version !== base) throw new Error('native store patch base mismatch; snapshot required');
      else value = reader.update(held.value, 0);
      if (reader.at !== end) throw new Error('trailing native store value bytes');
    } else {
      const reader = new NativeReader(this, at, end, section.revision === 1);
      value = reader.value(0);
      if (reader.at !== end) throw new Error('trailing native store value bytes');
    }
    for (at = end; at < section.offset + section.length; at++) {
      if (bytes[at] !== 0) throw new Error('invalid native store padding');
    }
    return { value, version, revision: section.revision, whole };
  }

  socketHealth(state) { return this.nativeStoreSection(SECTION.SOCKET_HEALTH, state); }
  activeChasers(state) { return this.nativeStoreSection(SECTION.ACTIVE_CHASERS, state); }
  activeTWAPs(state) { return this.nativeStoreSection(SECTION.ACTIVE_TWAPS, state); }
  /** Absent until the account has had a grid. */
  activeGrids(state) { return this.nativeStoreSection(SECTION.ACTIVE_GRIDS, state); }
  ordersRisk(state) { return this.nativeStoreSection(SECTION.ORDERS_RISK, state); }
  displayedPositions(state) { return this.nativeStoreSection(SECTION.DISPLAYED_POSITIONS, state); }
  displayedMargin(state) { return this.nativeStoreSection(SECTION.DISPLAYED_MARGIN, state); }
  balanceInfo(state) { return this.nativeStoreSection(SECTION.BALANCE_INFO, state); }
  requestStats() {
    const section = this.first(SECTION.REQUEST_STATS);
    if (!section) return undefined;
    if (section.length !== 24) throw new Error('invalid native request stats');
    const values = new Uint32Array(this.buffer, section.offset, 5);
    return { ok: values[0], rateLimit: values[1], auth: values[2], network: values[3], other: values[4] };
  }
  managedOrders(state) {
    const rows = this.nativeStoreSection(SECTION.MANAGED_ORDERS, state);
    if (rows === undefined) return undefined;
    if (!rows || typeof rows !== 'object' || Array.isArray(rows)) throw new Error('invalid managed orders');
    for (const owner of Object.values(rows)) {
      if (!owner || typeof owner !== 'object' || Array.isArray(owner)) throw new Error('invalid managed order owner');
      if (owner.isFromChaser !== true && owner.isFromTwap !== true) throw new Error('empty managed order owner');
      if (owner.isFromChaser === true && (typeof owner.chaserId !== 'string' || !Number.isFinite(owner.chaserAttempts) || !Number.isFinite(owner.chaserMaxAttempts)))
        throw new Error('incomplete chaser ownership');
      if (owner.isFromTwap === true && typeof owner.twapId !== 'string') throw new Error('incomplete TWAP ownership');
      for (const [key, value] of Object.entries(owner)) {
        if (key === 'isFromChaser' || key === 'isFromTwap') {
          if (value !== true) throw new Error('invalid managed order flag');
        } else if (key === 'chaserId' || key === 'twapId') {
          if (typeof value !== 'string') throw new Error('invalid managed order id');
        } else if (key === 'chaserAttempts' || key === 'chaserMaxAttempts') {
          if (!Number.isFinite(value)) throw new Error('invalid managed order attempts');
        } else throw new Error('unknown managed order field');
      }
    }
    return rows;
  }


  /** A synchronous read does not represent a fresh streaming observation. */
  accountRead() {
    const markers = this.of(SECTION.ACCOUNT_READ);
    const first = markers.next().value;
    if (!first) return false;
    if (first.revision !== 0 || first.length !== 0 || !markers.next().done) {
      throw new Error('Invalid account read marker');
    }
    return true;
  }

  /**
   * ORDERS_READ revision 1 (`Store::write_orders_read`): orders read send times, source clock.
   * Malformed or another revision reads as absent, never a frame error: withheld, never invented.
   */
  ordersRead() {
    const section = this.first(SECTION.ORDERS_READ);
    if (!section || section.revision !== 1 || section.length < 16) return undefined;
    const { view } = this;
    const count = view.getUint32(section.offset, true);
    if (count > Math.floor(section.length / 12)) return undefined;
    const refs = section.offset + 16;
    const covers = refs + align8(count * 4);
    if (covers + count * 8 !== section.offset + section.length) return undefined;
    const account = view.getFloat64(section.offset + 8, true);
    if (!Number.isNaN(account) && !Number.isFinite(account)) return undefined;
    const symbols = new Map();
    for (let i = 0; i < count; i++) {
      let symbol;
      try {
        symbol = this.string(view.getUint32(refs + 4 * i, true));
      } catch {
        return undefined;
      }
      const sent = view.getFloat64(covers + 8 * i, true);
      if (!symbol || !Number.isFinite(sent)) return undefined;
      if (!symbols.has(symbol)) symbols.set(symbol, sent);
    }
    return { account: Number.isNaN(account) ? undefined : account, symbols };
  }

  /** A causal cover carried beside ORDERS. */
  ordersReadToken() {
    return this.ordersReadTokens()[0];
  }

  ordersReadTokens() {
    const orders = this.of(SECTION.ORDERS);
    const first = orders.next().value;
    if (!first || !orders.next().done) return [];
    const covers = [];
    const seen = new Set();
    for (const section of this.of(SECTION.ORDERS_READ_TOKEN)) {
      if (section.offset <= first.offset) return [];
      const cover = this.readOrdersReadToken(section);
      if (!cover || seen.has(cover.token)) return [];
      seen.add(cover.token);
      covers.push(cover);
    }
    return covers;
  }

  readOrdersReadToken(section) {
    if (!section || section.revision !== 0 || section.length < 16) return undefined;
    const { view } = this;
    const { offset } = section;
    const account = view.getUint32(offset + 4, true);
    const count = view.getUint32(offset + 8, true);
    if (account > 1 || (account === 1) === (count > 0) ||
        count > (section.length - 12) / 4 || align8(12 + count * 4) !== section.length) return undefined;
    try {
      const token = this.string(view.getUint32(offset, true));
      if (!/^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}-[0-9a-f]{12}$/.test(token)) return undefined;
      const symbols = new Set();
      for (let i = 0; i < count; i++) {
        const symbol = this.string(view.getUint32(offset + 12 + i * 4, true));
        if (!symbol) return undefined;
        symbols.add(symbol);
      }
      return { token, account: account === 1, symbols };
    } catch {
      return undefined;
    }
  }

  /** Markets, replacing any earlier table: row i is market index i. */
  markets() {
    const section = this.first(SECTION.MARKETS);
    if (!section) return undefined;
    const { buffer } = this;
    const count = rowCount(this, section);
    requireEnd(section, align8(section.offset + 4 + count * 20) + count * MARKET_COLUMNS.length * 8);
    const refs = new Uint32Array(buffer, section.offset + 4, count * 4);
    const flags = new Uint32Array(buffer, section.offset + 4 + count * 16, count);
    const data = align8(section.offset + 4 + count * 20);
    const tail = data + count * MARKET_COLUMNS.length * 8;
    requireEnd(section, tail + (section.revision === 1 ? count * 4 : 0));
    const pretty = section.revision === 1 ? new Uint32Array(buffer, tail, count) : undefined;
    const frame = this;
    return {
      count,
      flags,
      ...(pretty && { prettySymbol: (i) => frame.string(pretty[i]) }),
      ...columns(buffer, data, count, MARKET_COLUMNS),
      id: (i) => requiredString(frame, refs[i * 4]),
      symbol: (i) => requiredString(frame, refs[i * 4 + 1]),
      base: (i) => requiredString(frame, refs[i * 4 + 2]),
      quote: (i) => requiredString(frame, refs[i * 4 + 3]),
    };
  }

  /** Native labels preserve absent and explicitly empty values independently. */
  instrumentClassifications() {
    const section = this.first(SECTION.INSTRUMENT_CLASSIFICATIONS);
    if (!section) return undefined;
    const count = rowCount(this, section);
    if (4 + count * 16 > section.length) throw new Error('Truncated instrument classifications');
    const market = new Uint32Array(this.buffer, section.offset + 4, count);
    const refs = new Uint32Array(this.buffer, section.offset + 4 + count * 4, count * 3);
    return { count, market,
      symbolType: (i) => this.string(refs[i * 3]),
      marketRegion: (i) => this.string(refs[i * 3 + 1]),
      underlyingTicker: (i) => this.string(refs[i * 3 + 2]),
    };
  }

  /** The venue token behind a market (Hyperliquid UBTC behind BTC/USDC). */
  underlyingTokens() {
    const section = this.first(SECTION.UNDERLYING_TOKENS);
    if (!section) return undefined;
    const count = rowCount(this, section);
    if (4 + count * 12 > section.length) throw new Error('Truncated underlying tokens');
    const market = new Uint32Array(this.buffer, section.offset + 4, count);
    const refs = new Uint32Array(this.buffer, section.offset + 4 + count * 4, count * 2);
    return { count, market,
      name: (i) => requiredString(this, refs[i * 2]),
      fullName: (i) => this.string(refs[i * 2 + 1]),
    };
  }

  derivativeProducts() {
    const section = this.first(SECTION.DERIVATIVE_PRODUCTS);
    if (!section) return undefined;
    const count = rowCount(this, section);
    const data = align8(section.offset + 4 + count * 28);
    if (data + count * 16 > section.offset + section.length) throw new Error('Truncated derivative products');
    const market = new Uint32Array(this.buffer, section.offset + 4, count);
    const kind = new Uint32Array(this.buffer, section.offset + 4 + count * 4, count);
    const refs = new Uint32Array(this.buffer, section.offset + 4 + count * 8, count * 5);
    // Option chain columns are appended; an older producer's section ends at strike.
    const appended = data + count * 32 <= section.offset + section.length;
    const settlementPrice = appended ? new Float64Array(this.buffer, data + count * 16, count) : undefined;
    const optionRefs = appended ? new Uint32Array(this.buffer, data + count * 24, count * 2) : undefined;
    return { count, market, kind,
      expiry: new Float64Array(this.buffer, data, count),
      strike: new Float64Array(this.buffer, data + count * 8, count),
      settlementPrice,
      underlying: (i) => requiredString(this, refs[i * 5]),
      settleAsset: (i) => this.string(refs[i * 5 + 1]),
      premiumAsset: (i) => this.string(refs[i * 5 + 2]),
      style: (i) => this.string(refs[i * 5 + 3]),
      settlement: (i) => this.string(refs[i * 5 + 4]),
      chain: (i) => (optionRefs ? this.string(optionRefs[i * 2]) : undefined),
      index: (i) => (optionRefs ? this.string(optionRefs[i * 2 + 1]) : undefined),
    };
  }

  positionGreeks() {
    const section = this.first(SECTION.POSITION_GREEKS);
    if (!section) return undefined;
    const count = rowCount(this, section);
    const data = align8(section.offset + 4 + count * 8);
    if (data + count * 32 > section.offset + section.length) throw new Error('Truncated position Greeks');
    const refs = new Uint32Array(this.buffer, section.offset + 4, count * 2);
    // Rho and convention codes trail the original columns; an older frame reads unpublished, unmeasured.
    const tail = data + count * 32;
    const extended = tail + count * 12 <= section.offset + section.length;
    const rho = extended ? new Float64Array(this.buffer, tail, count) : new Float64Array(count).fill(NaN);
    const codes = extended ? new Uint32Array(this.buffer, tail + count * 8, count) : undefined;
    return { count, ...columns(this.buffer, data, count, ['delta', 'gamma', 'vega', 'theta']), rho,
      positionId: (i) => requiredString(this, refs[i * 2]),
      units: (i) => requiredString(this, refs[i * 2 + 1]),
      convention: (i) => GREEK_CONVENTIONS[codes?.[i] ?? 0] ?? 'unmeasured',
    };
  }

  /** Optional outcome identity/signing metadata, keyed by current market index. */
  predictionMarkets() {
    const section = this.first(SECTION.PREDICTION_MARKETS);
    if (!section) return undefined;
    const { buffer } = this;
    const count = rowCount(this, section);
    requireEnd(section, align8(section.offset + 4 + count * 32) + count * 8);
    const market = new Uint32Array(buffer, section.offset + 4, count);
    const refs = new Uint32Array(buffer, section.offset + 4 + count * 4, count * 6);
    const flags = new Uint32Array(buffer, section.offset + 4 + count * 28, count);
    const tickSize = new Float64Array(buffer, align8(section.offset + 4 + count * 32), count);
    return { count, market, flags, tickSize,
      conditionId: (i) => requiredString(this, refs[i * 6]),
      outcome: (i) => requiredString(this, refs[i * 6 + 1]),
      question: (i) => requiredString(this, refs[i * 6 + 2]),
      description: (i) => requiredString(this, refs[i * 6 + 3]),
      endDate: (i) => requiredString(this, refs[i * 6 + 4]),
      slug: (i) => requiredString(this, refs[i * 6 + 5]),
    };
  }

  /** Optional holding settlement flags; an empty table clears previous flags. */
  predictionHoldings() {
    const section = this.first(SECTION.PREDICTION_HOLDINGS);
    if (!section) return undefined;
    const count = rowCount(this, section);
    requireEnd(section, section.offset + 4 + count * 8);
    return { count,
      market: new Uint32Array(this.buffer, section.offset + 4, count),
      flags: new Uint32Array(this.buffer, section.offset + 4 + count * 4, count),
    };
  }

  /** Tickers replace the earlier table; owned copies survive source transfer. */
  tickers(owned = false) {
    const section = this.first(SECTION.TICKERS);
    if (!section) return undefined;
    const { buffer } = this;
    const count = rowCount(this, section);
    const at = align8(section.offset + 4 + count * 4);
    const fields = section.revision === 1 ? TICKER_FIELDS : LEGACY_TICKER_FIELDS;
    const tail = at + count * fields.length * 8;
    requireEnd(section, tail + (section.revision === 1 ? count * 8 : 0));
    const market = new Uint32Array(buffer, section.offset + 4, count);
    const table = { count, market: owned ? market.slice() : market,
      ...columns(owned ? buffer.slice(at, tail) : buffer, owned ? 0 : at, count, fields) };
    if (section.revision === 1 || (count > 0 && tail + count * 8 <= section.offset + section.length)) {
      const refs = new Uint32Array(buffer, tail, count * 2);
      table.identity = owned ? ownedTickerIdentity(this.strings, refs, count)
        : (i) => ({ symbol: requiredString(this, refs[i]), id: requiredString(this, refs[count + i]) });
    }
    return table;
  }

  /** Packed `[ticker, mask, ...values]` deltas against the current ticker table. */
  tickerDeltas() {
    const section = this.first(SECTION.TICKER_DELTAS);
    if (!section) return undefined;
    if (section.length % 8) throw new Error('invalid ticker delta length');
    const values = new Float64Array(this.buffer, section.offset, section.length / 8);
    const allowed = (1 << (section.revision === 1 ? TICKER_FIELDS.length : LEGACY_TICKER_FIELDS.length)) - 1;
    for (let i = 0; i < values.length;) {
      const row = values[i++], mask = values[i++];
      if (!Number.isInteger(row) || row < 0 || !Number.isInteger(mask) || mask < 0 || mask > allowed) throw new Error('invalid ticker delta header');
      let width = 0;
      for (let bits = mask; bits; bits &= bits - 1) width++;
      i += width;
      if (i > values.length) throw new Error('truncated ticker delta');
    }
    return values;
  }

  /** Subscription snapshot or changed rows; ages use the engine clock. */
  publicMessageHandlerStats() {
    return this.messageHandlerStats(SECTION.PUBLIC_MESSAGE_HANDLER_STATS);
  }

  messageHandlerStats(kind = SECTION.MESSAGE_HANDLER_STATS) {
    const section = this.first(kind);
    if (!section) return undefined;
    if (section.length < 8) throw new Error('truncated message handler stats');
    const count = this.view.getUint32(section.offset, true);
    const mode = this.view.getUint32(section.offset + 4, true);
    if (mode > 1) throw new Error('invalid message handler stats mode');
    if (count > 8192 * 512 || section.length !== 8 + count * 24) throw new Error('invalid message handler stats length');
    const at = (i) => section.offset + 8 + i * 24;
    const group = (i) => this.view.getUint32(at(i), true);
    const flags = (i) => this.view.getUint32(at(i) + 8, true);
    const ageMs = (i) => this.view.getFloat64(at(i) + 16, true);
    for (let i = 0; i < count; i++) {
      requiredString(this, this.view.getUint32(at(i) + 4, true));
      const age = ageMs(i);
      if (group(i) > (kind === SECTION.PUBLIC_MESSAGE_HANDLER_STATS ? 2 : 3) || flags(i) > 3 || (!Number.isNaN(age) && (!Number.isFinite(age) || age < 0)) ||
          ((flags(i) & 2) && (!(flags(i) & 1) || Number.isNaN(age)))) throw new Error('invalid message handler stats row');
    }
    return { count, replace: Boolean(mode), group, topic: (i) => requiredString(this, this.view.getUint32(at(i) + 4, true)),
      subscribed: (i) => Boolean(flags(i) & 1), active: (i) => Boolean(flags(i) & 2), ageMs };
  }

  /** Watched rows the venue delivered since the last frame, changed or not: [row, TICKER_RECEIPT flags]. */
  tickerReceipts() {
    const section = this.first(SECTION.TICKER_RECEIPTS);
    if (!section) return undefined;
    if (section.length % 8) throw new Error('invalid ticker receipt length');
    return new Uint32Array(this.buffer, section.offset, section.length / 4);
  }

  /** Source receipt times, independent of price changes: [row, last, mark, index]. */
  tickerObservations() {
    const section = this.first(SECTION.TICKER_OBSERVATIONS);
    if (!section) return undefined;
    if (section.length % 32) throw new Error('invalid ticker observation length');
    const values = new Float64Array(this.buffer, section.offset, section.length / 8);
    for (let i = 0; i < values.length; i += 4) {
      if (!Number.isInteger(values[i]) || values[i] < 0) throw new Error('invalid ticker observation row');
      for (let j = 1; j < 4; j++) {
        if (values[i + j] !== -Infinity && (!Number.isFinite(values[i + j]) || values[i + j] < 0)) throw new Error('invalid ticker observation time');
      }
    }
    return values;
  }

  /** Sparse Ticker.option rows, on the same baseline as ticker deltas. */
  optionTickers() {
    const section = this.first(SECTION.OPTION_TICKERS);
    if (!section || section.revision !== 0) return undefined;
    const rowSize = 128;
    if (section.length % rowSize) throw new Error('invalid option ticker length');
    const rows = [];
    for (let offset = section.offset; offset < section.offset + section.length; offset += rowSize) {
      const row = this.view.getUint32(offset, true);
      const code = this.view.getUint32(offset + 4, true);
      const units = this.view.getUint32(offset + 8, true);
      const value = (index) => {
        const number = this.view.getFloat64(offset + 16 + index * 8, true);
        if (Number.isNaN(number)) return null;
        if (!Number.isFinite(number)) throw new Error('invalid option ticker value');
        return number;
      };
      rows.push([row, {
        markIv: value(0), bidIv: value(1), askIv: value(2), bidSize: value(3),
        askSize: value(4), underlyingPrice: value(5), forwardPrice: value(6),
        minPrice: value(7), maxPrice: value(8),
        greeks: code === NONE ? null : {
          delta: value(9), gamma: value(10), theta: value(11), vega: value(12), rho: value(13),
          convention: GREEK_CONVENTIONS[code] ?? 'unmeasured',
          units: requiredString(this, units),
        },
      }]);
    }
    return rows;
  }

  /** Full books: `bids`/`asks` are rows of `[price, amount, total]`. */
  books() {
    return this.bookSections(SECTION.BOOK, 3);
  }

  /** Changed `[price, amount]` levels; zero amount deletes a price. */
  bookDeltas() {
    return this.bookSections(SECTION.BOOK_DELTA, 2);
  }

  *bookSections(kind, width) {
    for (const section of this.sections) {
      if (section.kind !== kind) continue;
      if (section.offset % 8 || section.length < 16) throw new Error('invalid book section header');
      const market = this.view.getUint32(section.offset, true);
      const bids = this.view.getUint32(section.offset + 4, true);
      const asks = this.view.getUint32(section.offset + 8, true);
      if (this.view.getUint32(section.offset + 12, true) !== 0
        || section.length !== 16 + (bids + asks) * width * 8) throw new Error('invalid book section length');
      const rows = section.offset + 16;
      yield {
        market,
        bids: new Float64Array(this.buffer, rows, bids * width),
        asks: new Float64Array(this.buffer, rows + bids * width * 8, asks * width),
      };
    }
  }

  candles() {
    const section = this.first(SECTION.CANDLES);
    if (!section) return undefined;
    const { buffer } = this;
    const count = rowCount(this, section);
    requireEnd(section, align8(section.offset + 4 + count * 8) + count * 48);
    const market = new Uint32Array(buffer, section.offset + 4, count);
    const interval = new Uint32Array(buffer, section.offset + 4 + count * 4, count);
    const rows = new Float64Array(buffer, align8(section.offset + 4 + count * 8), count * 6);
    return { count, market, interval: (i) => requiredString(this, interval[i]), rows };
  }

  orders() {
    const section = this.first(SECTION.ORDERS);
    if (!section) return undefined;
    const { buffer } = this;
    const count = rowCount(this, section);
    requireEnd(section, align8(section.offset + 4 + count * 20) + count * ORDER_COLUMNS.length * 8);
    const refs = new Uint32Array(buffer, section.offset + 4, count * 3);
    const market = new Uint32Array(buffer, section.offset + 4 + count * 12, count);
    const enums = new Uint32Array(buffer, section.offset + 4 + count * 16, count);
    const data = align8(section.offset + 4 + count * 20);
    const native = data + count * ORDER_COLUMNS.length * 8;
    const revised = section.revision === 1;
    requireEnd(section, native + (revised ? count * 40 : 0));
    const brackets = revised ? new Uint32Array(buffer, native + count * 32, count) : undefined;
    const symbols = revised ? new Uint32Array(buffer, native + count * 36, count) : undefined;
    const frame = this;
    return {
      count,
      market,
      enums,
      ...columns(buffer, data, count, ORDER_COLUMNS),
      ...(revised && {
        remainingNotional: new Float64Array(buffer, native + count * 16, count),
        conditionalOrderPrice: new Float64Array(buffer, native + count * 24, count),
        stopScope: (i) => [undefined, 'position', 'standalone'][(brackets[i] >>> ORDER_TRIGGER_WORD.STOP_SCOPE_SHIFT) & ORDER_TRIGGER_WORD.STOP_SCOPE_MASK],
        stopLossAbsent: (i) => (brackets[i] & ORDER_TRIGGER_WORD.STOP_LOSS_ABSENT) !== 0,
        positionSide: (i) => [undefined, 'long', 'short'][(brackets[i] >>> ORDER_TRIGGER_WORD.POSITION_SIDE_SHIFT) & ORDER_TRIGGER_WORD.POSITION_SIDE_MASK],
        tpTriggerType: (i) =>
          TRIGGER_TYPE[(brackets[i] >>> ORDER_TRIGGER_WORD.TP_SHIFT) & ORDER_TRIGGER_WORD.TRIGGER_MASK],
        slTriggerType: (i) =>
          TRIGGER_TYPE[(brackets[i] >>> ORDER_TRIGGER_WORD.SL_SHIFT) & ORDER_TRIGGER_WORD.TRIGGER_MASK],
        symbol: (i) => requiredString(frame, symbols[i]),
      }),
      ...(count && native + count * 8 <= section.offset + section.length
        ? { remainingNative: new Float64Array(buffer, native, count) }
        : {}),
      ...(count && native + count * 16 <= section.offset + section.length
        ? { filledInPlacementUnits: new Float64Array(buffer, native + count * 8, count) }
        : {}),
      id: (i) => requiredString(frame, refs[i * 3]),
      clientOrderId: (i) => frame.string(refs[i * 3 + 1]),
      parentId: (i) => frame.string(refs[i * 3 + 2]),
    };
  }

  positions() {
    const section = this.first(SECTION.POSITIONS);
    if (!section) return undefined;
    if (section.revision !== 2) throw new Error('unsupported POSITIONS revision; expected 2');
    const { buffer } = this;
    const count = rowCount(this, section);
    const data = align8(section.offset + 4 + count * 8);
    const idsAt = data + count * 8 * POSITION_COLUMNS.length;
    requireEnd(section, idsAt + count * 8);
    const market = new Uint32Array(buffer, section.offset + 4, count);
    const enums = new Uint32Array(buffer, section.offset + 4 + count * 4, count);
    const ids = new Uint32Array(buffer, idsAt, count);
    const symbols = new Uint32Array(buffer, idsAt + count * 4, count);
    const values = columns(buffer, data, count, POSITION_COLUMNS);
    // NaN is the packed encoding for a nullable/optional number. Display policy
    // (finite/positive/zero) belongs to the native producer, not this decoder.
    const optional = key => Array.from(values[key], value => {
      if (Number.isNaN(value)) return undefined;
      if (!Number.isFinite(value)) throw new Error(`invalid Position ${key}`);
      return value;
    });
    const native = (key, bit) => Array.from(values[key], (value, i) => {
      if (!(enums[i] & (1 << bit))) return undefined;
      if (!Number.isFinite(value)) throw new Error(`invalid Position ${key}`);
      return value;
    });
    for (const key of ['leverage', 'unrealizedPnl']) {
      if (values[key].some(value => !Number.isFinite(value))) throw new Error(`invalid Position ${key}`);
    }
    const liquidationPrice = Array.from(values.liquidationPrice, value => {
      if (Number.isNaN(value)) return null;
      if (!Number.isFinite(value) || value <= 0) throw new Error('invalid Position liquidationPrice');
      return value;
    });
    return { count, market, enums, ...values,
      liquidationPrice,
      realizedPnl: optional('realizedPnl'), marginSize: optional('marginSize'),
      lastUpdate: optional('lastUpdate'), contractsNative: native('contractsNative', 24),
      unrealizedPnlNative: native('unrealizedPnlNative', 25),
      symbol: i => requiredString(this, symbols[i]),
      id: i => requiredString(this, ids[i]) };
  }

  balance() {
    const section = this.first(SECTION.BALANCE);
    if (!section) return undefined;
    requireEnd(section, section.offset + 32);
    const [used, free, total, upnl] = new Float64Array(this.buffer, section.offset, 4);
    if (section.length <= 32) return { used, free, total, upnl };
    requireEnd(section, section.offset + 36);
    const count = new Uint32Array(this.buffer, section.offset + 32, 1)[0];
    requireEnd(section, align8(section.offset + 36 + count * 4) + count * 16);
    const refs = new Uint32Array(this.buffer, section.offset + 36, count);
    const at = align8(section.offset + 36 + count * 4);
    const amounts = new Float64Array(this.buffer, at, count);
    const notionals = new Float64Array(this.buffer, at + count * 8, count);
    const coins = {};
    for (let i = 0; i < count; i++) {
      const base = requiredString(this, refs[i]);
      Object.defineProperty(coins, base, { value: { base, amount: amounts[i], notional: notionals[i] }, enumerable: true, configurable: true });
    }
    const tail = at + count * 16;
    if (tail >= section.offset + section.length) return { used, free, total, upnl, coins };
    requireEnd(section, tail + 8);
    const n = new Uint32Array(this.buffer, tail, 1)[0];
    requireEnd(section, align8(tail + 8 + n * 4) + n * 32);
    const flags = new Uint32Array(this.buffer, tail + 4, 1)[0];
    const names = new Uint32Array(this.buffer, tail + 8, n);
    const data = align8(tail + 8 + n * 4);
    const totals = new Float64Array(this.buffer, data, n);
    const available = new Float64Array(this.buffer, data + n * 8, n);
    const held = new Float64Array(this.buffer, data + n * 16, n);
    const unrealized = new Float64Array(this.buffer, data + n * 24, n);
    const currencies = {};
    for (let i = 0; i < n; i++) {
      Object.defineProperty(currencies, requiredString(this, names[i]), {
        value: { total: totals[i], free: available[i], used: held[i], upnl: unrealized[i] },
        enumerable: true, configurable: true,
      });
    }
    return { used, free, total, upnl, ...(flags & 1 ? {} : { coins }), currencies };
  }

  /** The venue's capability record; snapshot frames only. */
  capabilities() {
    const section = this.first(SECTION.CAPABILITIES);
    if (!section) return undefined;
    requireEnd(section, section.offset + 8);
    const [flags, enums] = new Uint32Array(this.buffer, section.offset, 2);
    const record = {};
    CAPABILITY_FLAGS.forEach((name, bit) => {
      if (name !== null) record[name] = ((flags >>> bit) & 1) === 1;
    });
    CAPABILITY_ENUMS.forEach(([name, values], field) => {
      const value = values[(enums >>> (field * 4)) & 0xf] ?? UNKNOWN_ENUMS[name];
      if (value === undefined) throw new Error(`unknown capability ${name}`);
      record[name] = value;
    });
    if (section.length >= 12) {
      const word = this.view.getUint32(section.offset + 8, true);
      record.optionCapabilities = record.options ? optionCapabilities(word) : null;
    }
    const extra = section.length >= 16 ? this.view.getUint32(section.offset + 12, true) : 0;
    record.reduceOnlyMarket = (extra & 1) !== 0;
    record.refusesRestingEntryLegs = (extra & 2) !== 0;
    record.attachedStopStartsWhenWhole = (extra & 4) !== 0;
    record.linkedSellExits = (extra & 8) !== 0;
    record.linksRestingExits = (extra & 16) !== 0;
    record.closingOrdersOnlyClose = (extra & 32) !== 0;
    record.closingStopsOnlyClose = (extra & 256) !== 0;
    record.closingSizedStopsOnlyClose = (extra & 512) !== 0;
    // Never framed: a mirror never asks for the referral code, only the engine that signs does.
    record.referrer = false;
    return record;
  }

  /** The fields `capabilities()` read as not available because their number is newer than this reader. */
  unknownCapabilities() {
    const section = this.first(SECTION.CAPABILITIES);
    if (!section) return [];
    requireEnd(section, section.offset + 8);
    const enums = this.view.getUint32(section.offset + 4, true);
    const numbers = CAPABILITY_ENUMS.map(([name, values], field) => [name, values, (enums >>> (field * 4)) & 0xf])
      .filter(([name]) => name in UNKNOWN_ENUMS);
    if (section.length >= 12 && (this.view.getUint32(section.offset, true) >>> CAPABILITY_FLAGS.indexOf('options')) & 1) {
      const word = this.view.getUint32(section.offset + 8, true);
      numbers.push(['accountGreeks', OPTION_GREEKS, (word >>> 12) & 0xf], ['rfq', OPTION_RFQ, (word >>> 16) & 0xf]);
    }
    return numbers.filter(([, values, value]) => values[value] === undefined).map(([field, , value]) => ({ field, value }));
  }

  status() {
    const section = this.first(SECTION.STATUS);
    if (!section) return undefined;
    requireEnd(section, section.offset + 16);
    const [loaded, flags] = new Uint32Array(this.buffer, section.offset, 2);
    const latency = new Float64Array(this.buffer, section.offset + 8, 1)[0];
    return {
      loaded, hedged: (flags & STATUS_FLAG.HEDGED) !== 0,
      latency: (flags & STATUS_FLAG.LATENCY_MEASURED) !== 0 || latency > 0 ? latency : null,
    };
  }

  /** The only symbols a STATUS with ORDERS_STALE is stale for; undefined means the whole account. */
  ordersStaleSymbols() {
    const section = this.first(SECTION.ORDERS_STALE_SYMBOLS);
    if (!section || section.revision !== 0 || section.length < 8) return undefined;
    const count = this.view.getUint32(section.offset, true);
    if (count === 0 || count > (section.length - 4) / 4) return undefined;
    const symbols = [];
    try {
      for (let i = 0; i < count; i++) {
        const symbol = this.string(this.view.getUint32(section.offset + 4 + i * 4, true));
        if (!symbol) return undefined;
        symbols.push(symbol);
      }
    } catch {
      return undefined;
    }
    return symbols;
  }

  /** The venue's names for the only symbols a STATUS without POSITIONS_COMPLETE misses; undefined proves nothing. */
  positionsCompleteExcept() {
    const section = this.first(SECTION.POSITIONS_COMPLETE_EXCEPT);
    if (!section || section.revision !== 0 || section.length < 8) return undefined;
    const count = this.view.getUint32(section.offset, true);
    if (count === 0 || count > MAX_POSITIONS_EXCEPT || count > (section.length - 4) / 4) return undefined;
    const names = [];
    try {
      for (let i = 0; i < count; i++) {
        const name = this.string(this.view.getUint32(section.offset + 4 + i * 4, true));
        if (!name) return undefined;
        names.push(name);
      }
    } catch {
      return undefined;
    }
    return names;
  }

  /** Per-market account settings, replacing any earlier table. */
  settings() {
    const section = this.first(SECTION.SETTINGS);
    if (!section) return undefined;
    const { buffer } = this;
    const count = rowCount(this, section);
    requireEnd(section, align8(section.offset + 4 + count * 8) + count * (section.revision === 1 ? 28 : 8));
    const market = new Uint32Array(buffer, section.offset + 4, count);
    const margin = new Uint32Array(buffer, section.offset + 4 + count * 4, count);
    const data = align8(section.offset + 4 + count * 8);
    const leverage = new Float64Array(buffer, data, count);
    const end = section.offset + section.length;
    const buyLeverage = data + count * 16 <= end ? new Float64Array(buffer, data + count * 8, count) : leverage;
    const sellLeverage = data + count * 24 <= end ? new Float64Array(buffer, data + count * 16, count) : leverage;
    const symbols = section.revision === 1 ? new Uint32Array(buffer, data + count * 24, count) : undefined;
    return { count, market, leverage, buyLeverage, sellLeverage,
      ...(symbols && { symbol: (i) => requiredString(this, symbols[i]) }),
      marginType: (i) => MARGIN_TYPE[margin[i]] };
  }

  fills() {
    const section = this.first(SECTION.FILLS);
    if (!section) return undefined;
    const { buffer } = this;
    const count = rowCount(this, section);
    const data = align8(section.offset + 4 + count * 12);
    const numericEnd = data + count * 16;
    // Revision 1 has optional financial tails; revision 2 explicitly adds
    // execution refs and always carries the aligned financial columns.
    const baselineEnd = numericEnd + (section.revision >= 1 ? count * 4 : 0);
    requireEnd(section, baselineEnd);
    const end = section.offset + section.length;
    const idsEnd = baselineEnd + (section.revision === 2 ? count * 4 : 0);
    const financialAt = align8(idsEnd);
    const financials = section.revision === 2 || (end !== baselineEnd && end !== financialAt);
    if (financials && end !== financialAt + count * 16) throw new Error('invalid fill section length');
    const orderId = new Uint32Array(buffer, section.offset + 4, count);
    const market = new Uint32Array(buffer, section.offset + 4 + count * 4, count);
    const side = new Uint32Array(buffer, section.offset + 4 + count * 8, count);
    const rows = new Float64Array(buffer, data, count * 2);
    const symbols = section.revision >= 1 ? new Uint32Array(buffer, numericEnd, count) : undefined;
    const ids = section.revision === 2 ? new Uint32Array(buffer, baselineEnd, count) : undefined;
    return { count, market, side, rows,
      ...(symbols && { symbol: (i) => requiredString(this, symbols[i]) }),
      orderId: (i) => requiredString(this, orderId[i]),
      ...(ids && { fillId: (i) => this.string(ids[i]) }),
      ...(financials ? {
        realizedPnl: new Float64Array(buffer, financialAt, count),
        fee: new Float64Array(buffer, financialAt + count * 8, count),
      } : {}),
    };
  }
}

/** Values equal by `Object.is` at the leaves, with the same own keys in the same order. */
const sameNative = (a, b) => {
  if (Object.is(a, b)) return true;
  if (!a || !b || typeof a !== 'object' || typeof b !== 'object' || Array.isArray(a) !== Array.isArray(b)) return false;
  const keys = Object.keys(a);
  const other = Object.keys(b);
  if (keys.length !== other.length) return false;
  for (let i = 0; i < keys.length; i++) {
    if (keys[i] !== other[i] || !sameNative(a[keys[i]], b[keys[i]])) return false;
  }
  return true;
};

/** `next` with each top-level child equal to the old one (by key, row `id`, or index) replaced by the old one. */
const keepEqualChildren = (old, next) => {
  if (!old || !next || typeof old !== 'object' || typeof next !== 'object' || Array.isArray(old) !== Array.isArray(next)) return next;
  if (!Array.isArray(next)) {
    for (const key of Object.keys(next)) {
      if (key !== '__proto__' && hasOwn.call(old, key) && sameNative(old[key], next[key])) next[key] = old[key];
    }
    return next;
  }
  const byId = new Map();
  for (const row of old) if (typeof row?.id === 'string') byId.set(row.id, row);
  for (let i = 0; i < next.length; i++) {
    const before = typeof next[i]?.id === 'string' ? byId.get(next[i].id) : old[i];
    if (before !== undefined && sameNative(before, next[i])) next[i] = before;
  }
  return next;
};

/**
 * One stream's native-store sections, for revision-2 patches (TEAL-406). Every
 * frame of the stream must be read through it, in order. A revision-1 section
 * replaces what it holds; a patch it cannot apply throws and forgets that kind,
 * so the caller asks for a snapshot. `reset()` on every snapshot.
 */
export class NativeSectionState {
  constructor() {
    this.held = new Map();
  }

  reset() {
    this.held.clear();
  }

  read(frame, kind) {
    try {
      const section = frame.nativeSection(kind, this.held.get(kind));
      if (section === undefined) return undefined;
      if (section.revision !== NATIVE_DELTA_REVISION) {
        this.held.delete(kind);
        return section.value;
      }
      const previous = this.held.get(kind);
      // The periodic whole section keeps every equal row's identity, as a patch would.
      const value = section.whole && previous ? keepEqualChildren(previous.value, section.value) : section.value;
      this.held.set(kind, { version: section.version, value });
      return value;
    } catch (error) {
      this.held.delete(kind);
      throw error;
    }
  }
}

/**
 * Owned ticker columns and identities survive transferring source frames.
 * Read `state.columns.last[i]` for ticker row i.
 */
export class TickerState {
  constructor() {
    this.count = 0;
    this.market = new Uint32Array(0);
    this.columns = {};
    this.identity = undefined;
  }

  apply(frame) {
    const table = frame.tickers(true);
    if (table) {
      this.count = table.count;
      this.market = table.market;
      this.identity = table.identity;
      for (const field of TICKER_FIELDS) {
        if (table[field]) this.columns[field] = table[field];
        else delete this.columns[field];
      }
    }
    const deltas = frame.tickerDeltas();
    if (!deltas) return;
    for (let i = 0; i < deltas.length; ) {
      const row = deltas[i];
      const mask = deltas[i + 1];
      if (row >= this.count) throw new Error('ticker delta has no baseline row');
      i += 2;
      for (let bits = mask; bits; bits &= bits - 1) {
        const name = TICKER_FIELDS[31 - Math.clz32(bits & -bits)];
        this.columns[name] ??= new Float64Array(this.count).fill(NaN);
        this.columns[name][row] = deltas[i++];
      }
    }
  }
}

/** An ORDERS table's raw words, for comparing rows across frames; the section must already read. */
function orderWords(buffer, section, count) {
  const data = align8(section.offset + 4 + count * 20);
  const native = data + count * ORDER_COLUMNS.length * 8;
  const end = section.offset + section.length;
  const revised = section.revision === 1;
  // The native-unit tails `Frame.orders` reads: all four on revision 1, else as length allows.
  const tails = revised ? 4 : count && native + count * 16 <= end ? 2 : count && native + count * 8 <= end ? 1 : 0;
  return {
    count,
    revision: section.revision,
    tails,
    refs: new Uint32Array(buffer, section.offset + 4, count * 3),
    // Market indexes, then enum words.
    words: new Uint32Array(buffer, section.offset + 4 + count * 12, count * 2),
    // Every number column as two words, so NaN payloads and -0 compare exactly.
    numbers: new Uint32Array(buffer, data, count * (ORDER_COLUMNS.length + tails) * 2),
    brackets: revised ? new Uint32Array(buffer, native + count * 32, count) : undefined,
    symbols: revised ? new Uint32Array(buffer, native + count * 36, count) : undefined,
  };
}

/** Whether two references name byte-identical text; any reference the reader would refuse is not. */
function sameText(strings, index, held, heldIndex) {
  if (index === NONE || heldIndex === NONE) return index === heldIndex;
  if (!strings || !held || index + 1 >= strings.offsets.length) return false;
  let at = strings.offsets[index];
  const end = strings.offsets[index + 1];
  let heldAt = held.offsets[heldIndex];
  if (end - at !== held.offsets[heldIndex + 1] - heldAt) return false;
  const bytes = strings.bytes;
  const heldBytes = held.bytes;
  for (; at < end; at++, heldAt++) if (bytes[at] !== heldBytes[heldAt]) return false;
  return true;
}

/**
 * How many leading strings two STRINGS tables share byte for byte: a reference below it
 * names the same text in both. An engine frame interns ORDERS text before every later
 * section's, so those sections' strings do not disturb it.
 */
function sharedStrings(strings, held) {
  if (!strings || !held) return 0;
  const offsets = strings.offsets;
  const heldOffsets = held.offsets;
  let count = Math.min(offsets.length, heldOffsets.length) - 1;
  for (let t = 1; t <= count; t++) {
    if (offsets[t] !== heldOffsets[t]) {
      count = t - 1;
      break;
    }
  }
  const bytes = strings.bytes;
  const heldBytes = held.bytes;
  const end = offsets[count];
  // Bytes before `at` are equal. Four a step where both tables allow it: Hermes pays per step.
  let at = 0;
  if (bytes.byteOffset % 4 === 0 && heldBytes.byteOffset % 4 === 0) {
    const words = new Uint32Array(bytes.buffer, bytes.byteOffset, end >>> 2);
    const heldWords = new Uint32Array(heldBytes.buffer, heldBytes.byteOffset, words.length);
    while (at < words.length && words[at] === heldWords[at]) at++;
    at *= 4;
  }
  while (at < end && bytes[at] === heldBytes[at]) at++;
  // The strings that end by `at`: the most `t` with offsets[t] <= at.
  let low = 0;
  let high = count;
  while (low < high) {
    const middle = (low + high + 1) >>> 1;
    if (offsets[middle] <= at) low = middle;
    else high = middle - 1;
  }
  return low;
}

/**
 * Decoded ORDERS rows kept across one stream's frames (TEAL-388). A row whose bytes and
 * text equal a row of the last table read keeps that decoded row; one whose text alone
 * is equal is decoded again with that row's text, so its strings are not. Equality is
 * exact bytes, so every row is what decoding the frame afresh would give. Copies what it
 * keeps, so source frames may be transferred.
 */
export class OrderRows {
  constructor() {
    this.clear();
  }

  clear() {
    // `kept` is what rows are reused from; callers only ever get `published`, a copy.
    this.kept = [];
    this.published = [];
    this.held = undefined;
  }

  /** The last array returned, or a new copy of the kept rows if a caller changed it. */
  publish() {
    const kept = this.kept;
    const published = this.published;
    if (published.length === kept.length) {
      let i = 0;
      while (i < kept.length && published[i] === kept[i]) i++;
      if (i === kept.length) return published;
    }
    return (this.published = kept.slice());
  }

  /**
   * The frame's orders, or undefined without an ORDERS section. `decode(table, i, text)`
   * builds row `i`, taking its strings from `text` when given. Returns the previous array
   * when every row is unchanged and in place, unless the caller changed that array, which
   * the rows it keeps never share. A decode that throws keeps the last table.
   * Revision-0 rows name their market by index: `context` is the catalogue they are read
   * against, and rows read against another are not reused.
   */
  read(frame, decode, context) {
    const table = frame.orders();
    if (!table) return undefined;
    const count = table.count;
    // A table without section bytes (a structural test frame) reads whole and is not kept.
    const section = frame.first?.(SECTION.ORDERS);
    if (!section || frame.buffer === undefined) {
      this.clear();
      return Array.from({ length: count }, (_, i) => decode(table, i, undefined));
    }
    const next = orderWords(frame.buffer, section, count);
    const held = this.held;
    const previous = this.kept;
    const comparable =
      held !== undefined &&
      held.revision === next.revision &&
      held.tails === next.tails &&
      (next.revision === 1 || held.context === context);
    const shared = comparable ? sharedStrings(frame.strings, held.strings) : 0;
    // Usually every order is where it was: compare whole columns, then decode only changed rows.
    const changed = comparable && held.count === count ? changedInPlace(next, shared, held) : undefined;
    let rows;
    if (changed) {
      const first = changed.indexOf(1);
      if (first < 0) return this.publish();
      rows = previous.slice();
      for (let i = first; i < count; i++) if (changed[i]) rows[i] = decode(table, i, previous[i]);
    } else {
      rows = [];
      const used = comparable ? new Uint8Array(held.count) : undefined;
      let shift = 0;
      for (let i = 0; i < count; i++) {
        const j = comparable ? matchRow(next, frame.strings, shared, i, held, used, shift) : -1;
        if (j >= 0) {
          used[j] = 1;
          shift = j - i;
        }
        rows.push(j >= 0 && sameRow(next, i, held, j) ? previous[j] : decode(table, i, j >= 0 ? previous[j] : undefined));
      }
    }
    // Same alignment as the source, so the copy's columns sit where `orderWords` expects them.
    const pad = section.offset % 8;
    const copy = new ArrayBuffer(pad + section.length);
    new Uint8Array(copy, pad).set(new Uint8Array(frame.buffer, section.offset, section.length));
    this.held = {
      ...orderWords(copy, { ...section, offset: pad }, count),
      strings: frame.strings?.copy(),
      // Only revision-0 rows depend on the catalogue; keep no other.
      context: next.revision === 1 ? undefined : context,
    };
    this.kept = rows;
    return (this.published = rows.slice());
  }
}

/**
 * Per row, whether its words or numbers changed, when every row keeps its place and its
 * text by reference below `shared`; undefined otherwise.
 */
function changedInPlace(next, shared, held) {
  const { count, refs, symbols } = next;
  for (let k = 0; k < refs.length; k++) {
    const index = refs[k];
    if (index !== held.refs[k] || (index >= shared && index !== NONE)) return undefined;
  }
  if (symbols) {
    for (let i = 0; i < count; i++) if (symbols[i] !== held.symbols[i] || symbols[i] >= shared) return undefined;
  }
  const changed = new Uint8Array(count);
  const { words, numbers, brackets } = next;
  const heldWords = held.words;
  const heldNumbers = held.numbers;
  for (let k = 0; k < count; k++) if (words[k] !== heldWords[k]) changed[k] = 1;
  for (let k = count; k < words.length; k++) if (words[k] !== heldWords[k]) changed[k - count] = 1;
  if (brackets) for (let k = 0; k < count; k++) if (brackets[k] !== held.brackets[k]) changed[k] = 1;
  // Column-major: two words a number, `count` numbers a column.
  for (let base = 0; base < numbers.length; base += count * 2) {
    for (let k = 0; k < count * 2; k += 2) {
      if (numbers[base + k] !== heldNumbers[base + k] || numbers[base + k + 1] !== heldNumbers[base + k + 1])
        changed[k >>> 1] = 1;
    }
  }
  return changed;
}

/** Whether row `i` has held row `j`'s words and numbers. */
function sameRow(next, i, held, j) {
  const n = next.count;
  const m = held.count;
  if (next.words[i] !== held.words[j] || next.words[n + i] !== held.words[m + j]) return false;
  if (next.brackets && next.brackets[i] !== held.brackets[j]) return false;
  const columns = ORDER_COLUMNS.length + next.tails;
  for (let c = 0; c < columns; c++) {
    const a = (c * n + i) * 2;
    const b = (c * m + j) * 2;
    if (next.numbers[a] !== held.numbers[b] || next.numbers[a + 1] !== held.numbers[b + 1]) return false;
  }
  return true;
}

// One inserted or removed order shifts every later row by one; a match re-centres the search.
const MATCH_STEPS = [0, 1, -1, 2, -2];

/**
 * The unused held row whose text row `i` repeats, near where the last match was; -1 if
 * none. An equal reference below `shared` names the same text in both tables.
 */
function matchRow(next, strings, shared, i, held, used, shift) {
  const refs = next.refs;
  const heldRefs = held.refs;
  const symbols = next.symbols;
  const heldSymbols = held.symbols;
  const heldStrings = held.strings;
  for (let s = 0; s < MATCH_STEPS.length; s++) {
    const j = i + shift + MATCH_STEPS[s];
    if (j < 0 || j >= held.count || used[j]) continue;
    let k = 0;
    for (; k < 4; k++) {
      const index = k < 3 ? refs[i * 3 + k] : symbols ? symbols[i] : NONE;
      const heldIndex = k < 3 ? heldRefs[j * 3 + k] : symbols ? heldSymbols[j] : NONE;
      if (index === heldIndex && (index < shared || index === NONE)) continue;
      if (!sameText(strings, index, heldStrings, heldIndex)) break;
    }
    if (k === 4) return j;
  }
  return -1;
}
