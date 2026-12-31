// Deterministic SCXF account stream for the wire benchmark and equivalence test.
// It reproduces the tealstreet-mobile torture harness's account axis (scripts/torture
// frames.mjs and storeFixtures.mjs at d5fe01fc, the TEAL-388 profiling build): orders,
// positions and the native derived sections, one frame per 60 ms native flush.
// Revision 0 native text is UTF-16, as that harness writes it; revision 1 is UTF-8, as
// engine/src/store_frame_wire.rs writes it in production.
const align = (n) => Math.ceil(n / 8) * 8;
const ORDER_COLUMNS = ['price', 'amount', 'filled', 'remaining', 'lastUpdate', 'takeProfit', 'stopLoss'];
const POSITION_COLUMNS = [
  'entryPrice', 'notional', 'leverage', 'unrealizedPnl', 'realizedPnl',
  'contracts', 'liquidationPrice', 'marginSize', 'lastUpdate', 'contractsNative', 'unrealizedPnlNative',
];
const utf8 = new TextEncoder();

export function nativeValue(value, revision) {
  const bytes = [];
  const numberBytes = new Uint8Array(8);
  const numberView = new DataView(numberBytes.buffer);
  const u32 = (n) => {
    for (let i = 0; i < 4; i++) bytes.push((n >>> (i * 8)) & 255);
  };
  const text = (s) => {
    if (revision === 1) {
      const encoded = utf8.encode(s);
      u32(encoded.length);
      for (const b of encoded) bytes.push(b);
      return;
    }
    u32(s.length);
    for (let i = 0; i < s.length; i++) {
      const n = s.charCodeAt(i);
      bytes.push(n & 255, n >>> 8);
    }
  };
  const write = (v) => {
    if (v === undefined) bytes.push(0);
    else if (v === null) bytes.push(1);
    else if (typeof v === 'boolean') bytes.push(v ? 3 : 2);
    else if (typeof v === 'number') {
      bytes.push(4);
      numberView.setFloat64(0, v, true);
      for (let i = 0; i < 8; i++) bytes.push(numberBytes[i]);
    } else if (typeof v === 'string') {
      bytes.push(5);
      text(v);
    } else if (Array.isArray(v)) {
      bytes.push(6);
      u32(v.length);
      v.forEach(write);
    } else {
      const entries = Object.entries(v);
      bytes.push(7);
      u32(entries.length);
      for (const [k, x] of entries) {
        text(k);
        write(x);
      }
    }
  };
  write(value);
  const output = new Uint8Array(align(4 + bytes.length));
  new DataView(output.buffer).setUint32(0, bytes.length, true);
  output.set(bytes, 4);
  return output;
}

/** Assemble format-1 sections (`{ kind, revision, bytes }`) into one frame. */
export function assembleFrame(sections, time) {
  const buffer = new ArrayBuffer(16 + sections.reduce((n, s) => n + 8 + s.bytes.length, 0));
  const view = new DataView(buffer);
  view.setUint32(0, 0x46584353, true);
  view.setUint16(4, 1, true);
  view.setUint16(6, sections.length, true);
  view.setFloat64(8, time, true);
  let offset = 16;
  for (const section of sections) {
    view.setUint16(offset, section.kind, true);
    view.setUint16(offset + 2, section.revision ?? 0, true);
    view.setUint32(offset + 4, section.bytes.length, true);
    new Uint8Array(buffer, offset + 8, section.bytes.length).set(section.bytes);
    offset += 8 + section.bytes.length;
  }
  return buffer;
}

function stringsSection(strings) {
  const encoded = strings.map((s) => utf8.encode(s));
  const start = 4 + (encoded.length + 1) * 4;
  const bytes = new Uint8Array(align(start + encoded.reduce((n, s) => n + s.length, 0)));
  const view = new DataView(bytes.buffer);
  view.setUint32(0, encoded.length, true);
  let offset = 0;
  encoded.forEach((s, i) => {
    view.setUint32(4 + i * 4, offset, true);
    bytes.set(s, start + offset);
    offset += s.length;
  });
  view.setUint32(4 + encoded.length * 4, offset, true);
  return { kind: 1, bytes };
}

function accountStore(n, { orders: orderCount, positions: positionCount }, context) {
  const { price, symbol, account, exchange, id, selected, time } = context;
  const p = price + Math.sin(n / 7) * price * 0.001;
  const positions = Array.from({ length: positionCount }, (_, i) => ({
    id: `${id}-position-${i}`,
    symbol: selected[i % selected.length],
    side: i % 2 ? 'short' : 'long',
    contracts: 0.01,
    entryPrice: price,
    notional: p * 0.01,
    unrealizedPnl: (p - price) * 0.01,
    realizedPnl: 0,
    leverage: 10,
    marginType: 'cross',
    marginSize: p * 0.001,
    lastUpdate: time,
  }));
  const orders = Array.from({ length: orderCount }, (_, i) => ({
    id: `${id}-order-${i}`,
    clientOrderId: `${id}-client-${i}`,
    symbol,
    status: 'open',
    type: 'limit',
    side: i % 2 ? 'sell' : 'buy',
    price: price * (i % 2 ? 1.1 + i / 10000 : 0.9 - i / 10000),
    amount: 0.001,
    filled: 0,
    remaining: 0.001,
    reduceOnly: false,
    timeInForce: 'PostOnly',
    lastUpdate: time,
  }));
  const displayedPositions = positions.map((row) => ({
    ...row,
    account,
    exchangeName: exchange,
    hasFullStop: true,
    hasFullTP: true,
    hasActiveChaser: true,
    hasActiveTWAP: true,
  }));
  const ordersRisk = Object.fromEntries(
    orders.map((order) => [
      order.id,
      [{ orderPnl: (order.price - p) * order.amount, positionSize: 0.01, fee: p * 0.000001, isLookingLikeAFullStop: false }],
    ]),
  );
  return {
    orders,
    positions,
    displayedPositions,
    ordersRisk,
    displayedMargin: { longExposure: p, shortExposure: p / 2, totalNotional: p * 1.5 },
  };
}

function accountFrame(store, marketIndexes, revision, time) {
  const sections = [];
  const strings = [];
  const stringIndexes = new Map();
  const ref = (value) => {
    if (value === undefined || value === null) return 0xffffffff;
    let index = stringIndexes.get(value);
    if (index === undefined) {
      index = strings.push(value) - 1;
      stringIndexes.set(value, index);
    }
    return index;
  };
  const market = (row) => marketIndexes.get(row.symbol);
  {
    const rows = store.orders;
    const at = align(4 + rows.length * 20);
    const tail = at + rows.length * ORDER_COLUMNS.length * 8;
    const bytes = new Uint8Array(tail + rows.length * 40);
    const view = new DataView(bytes.buffer);
    view.setUint32(0, rows.length, true);
    rows.forEach((row, i) => {
      [row.id, row.clientOrderId, row.parentId].forEach((s, j) => view.setUint32(4 + (i * 3 + j) * 4, ref(s), true));
      view.setUint32(4 + rows.length * 12 + i * 4, market(row), true);
      view.setUint32(4 + rows.length * 16 + i * 4, (1 << 8) | ((row.side === 'sell' ? 1 : 0) << 16) | (4 << 24), true);
      ORDER_COLUMNS.forEach((key, col) => view.setFloat64(at + (col * rows.length + i) * 8, row[key] ?? NaN, true));
      ['remainingNative', 'filledInPlacementUnits', 'remainingNotional', 'conditionalOrderPrice'].forEach(
        (key, col) => view.setFloat64(tail + (col * rows.length + i) * 8, row[key] ?? NaN, true),
      );
      view.setUint32(tail + rows.length * 36 + i * 4, ref(row.symbol), true);
    });
    sections.push({ kind: 7, revision: 1, bytes });
  }
  {
    const rows = store.positions;
    const at = align(4 + rows.length * 8);
    const tail = at + rows.length * POSITION_COLUMNS.length * 8;
    const bytes = new Uint8Array(tail + rows.length * 8);
    const view = new DataView(bytes.buffer);
    view.setUint32(0, rows.length, true);
    rows.forEach((row, i) => {
      view.setUint32(4 + i * 4, market(row), true);
      view.setUint32(4 + rows.length * 4 + i * 4, (row.side === 'short' ? 1 : 0) | (2 << 8), true);
      POSITION_COLUMNS.forEach((key, col) => view.setFloat64(at + (col * rows.length + i) * 8, row[key] ?? NaN, true));
      view.setUint32(tail + i * 4, ref(row.id), true);
      view.setUint32(tail + (rows.length + i) * 4, ref(row.symbol), true);
    });
    sections.push({ kind: 8, revision: 2, bytes });
  }
  for (const [key, kind] of [['ordersRisk', 29], ['displayedPositions', 30], ['displayedMargin', 31]])
    sections.push({ kind, revision, bytes: nativeValue(store[key], revision) });
  sections.push(stringsSection(strings));
  return assembleFrame(sections, time);
}

/**
 * `frames` account frames at the TEAL-388 p3 load (200 orders, 25 positions).
 * Revision 0 matches the harness; revision 1 matches the production encoder.
 */
export function accountStream({ frames = 1000, orders = 200, positions = 25, revision = 1 } = {}) {
  const selected = Array.from({ length: 50 }, (_, i) => `SYM${i}USDT`);
  const marketIndexes = new Map(selected.map((symbol, i) => [symbol, i]));
  const context = {
    price: 0.0123, symbol: selected[0], account: 'Bybit Main', exchange: 'bybit', id: 'torture-9f2c', selected,
  };
  const start = Date.UTC(2026, 11, 8);
  return Array.from({ length: frames }, (_, n) => {
    const time = start + n * 60;
    return accountFrame(accountStore(n, { orders, positions }, { ...context, time }), marketIndexes, revision, time);
  });
}
