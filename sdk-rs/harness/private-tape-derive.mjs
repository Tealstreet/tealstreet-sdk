// Documented Derive v3 payloads. The session key is the PUBLIC disposable
// signing-vector key and the wallet is a placeholder; nothing here contacts or
// funds an account. Socket 0 is the public feed, socket 1 the private feed.
import { mkdirSync, writeFileSync } from 'node:fs';
import { dirname } from 'node:path';
import { parseArgs } from 'node:util';

const { values } = parseArgs({ options: { out: { type: 'string', default: 'sdk-rs/harness/tapes/derive-private.jsonl' } } });
const REST = 'https://api.derive.xyz/v3';
const WS = 'wss://api.derive.xyz/v3/ws';
const EPOCH = 1_796_221_963_000;
const WALLET = '0x1111111111111111111111111111111111111111';
const SUBACCOUNT = 9;
// The session key's address; the owner wallet is the Application ID.
const SESSION = '0xe239cdc5fbe977a8a141B72194D3CF8c41bC5BC6';
const records = [
  { type: 'meta', venue: 'derive', private: true, t: 0, epoch: EPOCH },
  { type: 'config', private: true, t: 0, options: { applicationId: WALLET, key: SESSION, secret: '0x' + 'ab'.repeat(32) } },
];
const http = (method, requestBody, result, extra = {}) => records.push({
  type: 'http', t: 0, method: 'POST', url: `${REST}/${method}`,
  requestBody: JSON.stringify(requestBody), status: 200, body: JSON.stringify({ result }), ...extra,
});
const ws = (t, socket, channel, data) => records.push({
  type: 'ws', t, url: WS, socket, text: JSON.stringify({ method: 'subscription', params: { channel, data } }),
});

const instrument = (base, tick, step, minimum, leverage, address) => ({
  instrument_type: 'perp', instrument_name: `${base}-PERP`, is_active: true, base_currency: base, quote_currency: 'USDC',
  tick_size: tick, amount_step: step, minimum_amount: minimum, maximum_amount: '100000',
  maker_fee_rate: '0.0001', taker_fee_rate: '0.0003', base_fee: '0.01',
  base_asset_address: address, base_asset_sub_id: '0',
  perp_details: { srm_perp_margin_requirements: { im_perp_req: '0.05', max_leverage: leverage } },
});
http('public/get_all_instruments', { instrument_type: 'perp', expired: false, page_size: 1000, page: 1 }, {
  instruments: [
    instrument('BTC', '0.1', '0.0001', '0.001', '20', '0xDBa83C0C654DB1cd914FA2710bA743e925B53086'),
    instrument('ETH', '0.01', '0.001', '0.01', '20', '0xAf65752C4643E25C02F693f9D4FE19cF23a095E3'),
  ],
  pagination: { count: 2, num_pages: 1 },
});
const ticker = (price) => ({
  t: EPOCH, b: String(price - 1), a: String(price + 1), M: String(price), I: String(price),
  f: '0.0000125', minp: String(price * 0.98), maxp: String(price * 1.02),
  stats: { c: '10', v: String(price * 10), oi: '100', p: '0.01' },
});
http('public/get_tickers', { instrument_type: 'perp' }, { tickers: { 'BTC-PERP': ticker(90000), 'ETH-PERP': ticker(3000) } });
http('private/get_subaccounts', { wallet: WALLET }, { subaccount_ids: [SUBACCOUNT], wallet: WALLET });

const order = (id, instrument, direction, price, amount, filled, status, label, t) => ({
  order_id: id, subaccount_id: SUBACCOUNT, instrument_name: instrument, direction, order_type: 'limit',
  order_status: status, time_in_force: 'gtc', amount: String(amount), filled_amount: String(filled),
  limit_price: String(price), average_price: filled ? String(price) : '0', label, trigger_price: null, trigger_type: null,
  creation_timestamp: EPOCH + t, last_update_timestamp: EPOCH + t, max_fee: '10', nonce: String((EPOCH + t) * 1e6),
  signer: WALLET, signature: '0x', signature_expiry_sec: Math.floor(EPOCH / 1000) + 86_400, mmp: false,
  is_transfer: false, order_fee: '0', extra_fee: '0', quote_id: null, replaced_order_id: null, signed_limit_price: null,
  cancel_reason: '',
});
const position = (instrument, amount, price, mark) => ({
  instrument_name: instrument, instrument_type: 'perp', amount: String(amount), average_price: String(price),
  mark_price: String(mark), mark_value: String(amount * mark), unrealized_pnl: String(amount * (mark - price)),
  liquidation_price: amount > 0 ? String(price * 0.5) : String(price * 1.5), leverage: '2.5', initial_margin: '-100',
  maintenance_margin: '-50', index_price: String(mark), delta: String(amount), gamma: '0', theta: '0', vega: '0',
  cumulative_funding: '0', pending_funding: '0', net_settlements: '0', realized_pnl: '0', realized_pnl_excl_fees: '0',
  total_fees: '0', unrealized_pnl_excl_fees: '0', average_price_excl_fees: String(price), amount_step: '0.001',
  creation_timestamp: EPOCH, open_orders_margin: '0',
});
const subaccount = (orders, positions, value) => ({
  subaccount_id: SUBACCOUNT, subaccount_value: String(value), initial_margin: String(value * 0.8),
  maintenance_margin: String(value * 0.9), collaterals: [], collaterals_value: String(value),
  collaterals_initial_margin: '0', collaterals_maintenance_margin: '0', positions, open_orders: orders,
  positions_value: '0', positions_initial_margin: '0', positions_maintenance_margin: '0',
  open_orders_margin: '0', label: '', currency: ['USDC'], margin_type: 'SM', manager_id: 1,
  is_under_liquidation: false, failed_to_fetch: false, mm_credits: '0', projected_margin_change: '0',
  risk_universe_id: 0, vault_deposit_holds: [],
});
const resting = order('o-1', 'ETH-PERP', 'buy', 2900, 1.5, 0, 'open', 'caller-1', 0);
let orders = [resting];
let positions = [position('BTC-PERP', -0.02, 91000, 90000)];
const snapshot = (extra = {}) => http('private/get_subaccount', { subaccount_id: SUBACCOUNT }, subaccount(orders, positions, 10_000), extra);
snapshot();
const triggers = (rows, extra = {}) => http('private/get_trigger_orders', { subaccount_id: SUBACCOUNT }, { subaccount_id: SUBACCOUNT, orders: rows }, extra);
triggers([]);

// A partial fill streams the order and its trade; the next snapshot carries the new position.
const partial = { ...resting, filled_amount: '0.5', average_price: '2900', last_update_timestamp: EPOCH + 1200 };
ws(1200, 1, `${SUBACCOUNT}.orders`, [partial]);
const trade = {
  trade_id: 't-1', order_id: 'o-1', subaccount_id: SUBACCOUNT, instrument_name: 'ETH-PERP', direction: 'buy',
  trade_price: '2900', trade_amount: '0.5', trade_fee: '0.15', realized_pnl: '0', liquidity_role: 'maker',
  timestamp: EPOCH + 1200, mark_price: '2900', index_price: '2900', is_transfer: false, tx_hash: null,
  expected_rebate: '0', extra_fee: '0', op_uuid: 'op-1', quote_id: null, rfq_id: null, block_trade_id: null,
  batch_status: null, label: 'caller-1', realized_pnl_excl_fees: '0',
};
orders = [partial];
positions = [...positions, position('ETH-PERP', 0.5, 2900, 3000)];
snapshot({ effectiveAt: 1300 });
ws(1300, 1, `${SUBACCOUNT}.trades`, [trade]);
// A replayed trade frame is the same execution, never a second fill.
ws(1400, 1, `${SUBACCOUNT}.trades`, [trade]);
ws(1500, 1, `${SUBACCOUNT}.balances`, [{ name: 'USDC', update_type: 'trade', previous_balance: '10000', new_balance: '9999.85' }]);

// The resting remainder is cancelled; its terminal row leaves the open list.
const cancelled = { ...partial, order_status: 'cancelled', cancel_reason: 'user_request', last_update_timestamp: EPOCH + 2000 };
orders = [];
snapshot({ effectiveAt: 2100 });
ws(2000, 1, `${SUBACCOUNT}.orders`, [cancelled]);

// Trading. Signed bodies are exact: the nonce is floor(ms) x 10^6 and the expiry is
// the dispatch second plus the order's lifetime; the signature is compared out.
const REFERRAL = 'tealstreet';
let commands = 0;
const command = (t, op, args) => { records.push({ type: 'command', t, op, ...args }); commands += 1; };
const write = (t, method, body, result) => records.push({
  type: 'http', t, method: 'POST', url: `${REST}/${method}`, requestBody: JSON.stringify(body),
  status: 200, body: JSON.stringify({ result }),
});
const signed = (t, fields, lifetime) => ({
  ...fields, subaccount_id: SUBACCOUNT, referral_code: REFERRAL,
  nonce: String(BigInt(EPOCH + t) * 1_000_000n),
  signature_expiry_sec: Math.floor((EPOCH + t) / 1000) + lifetime,
  signer: SESSION, signature: '0x',
});
const RESTING = 100 * 86_400;

// A post-only limit buy rests; its reply carries the venue id.
command(3000, 'placeOrders', { orders: [{ symbol: 'ETHUSDC', type: 'limit', side: 'buy', amount: 0.5, price: 2900.5, timeInForce: 'PostOnly', clientOrderId: 'caller-7' }] });
const placed = order('o-7', 'ETH-PERP', 'buy', 2900.5, 0.5, 0, 'open', 'caller-7', 3000);
write(3000, 'private/order', signed(3000, {
  instrument_name: 'ETH-PERP', direction: 'buy', order_type: 'limit', time_in_force: 'post_only',
  amount: '0.5', limit_price: '2900.5', max_fee: '1.82', label: 'caller-7',
}, RESTING), { order: { ...placed, time_in_force: 'post_only' }, trades: [] });
orders = [{ ...placed, time_in_force: 'post_only' }];
snapshot({ effectiveAt: 3000 });

// An amend replaces the open size, guarded by the fill so far; the venue issues a new id.
command(3200, 'amendOrder', { id: 'o-7', price: 2910 });
const moved = { ...order('o-9', 'ETH-PERP', 'buy', 2910, 0.5, 0, 'open', 'caller-7', 3200), time_in_force: 'post_only' };
write(3200, 'private/replace', signed(3200, {
  instrument_name: 'ETH-PERP', direction: 'buy', order_type: 'limit', time_in_force: 'post_only',
  amount: '0.5', limit_price: '2910', max_fee: '1.82', label: 'caller-7',
  order_id_to_cancel: 'o-7', expected_filled_amount: '0',
}, RESTING), { cancelled_order: { ...orders[0], order_status: 'cancelled', cancel_reason: 'user_request' }, order: moved, trades: [], create_order_error: null });
orders = [moved];
snapshot({ effectiveAt: 3200 });

// A reduce-only market sell is bounded by minp and fills at once.
command(3400, 'placeOrders', { orders: [{ symbol: 'ETHUSDC', type: 'market', side: 'sell', amount: 0.25, reduceOnly: true }] });
write(3400, 'private/order', signed(3400, {
  instrument_name: 'ETH-PERP', direction: 'sell', order_type: 'market',
  amount: '0.25', limit_price: '2940', max_fee: '1.84', reduce_only: true,
}, 300), { order: { ...order('o-8', 'ETH-PERP', 'sell', 2940, 0.25, 0.25, 'filled', '', 3400), order_type: 'market', time_in_force: 'gtc' }, trades: [] });
positions = [positions[0], position('ETH-PERP', 0.25, 2900, 3000)];
snapshot({ effectiveAt: 3400 });

// A reduce-only stop is a mark trigger; its limit is the band scaled to the trigger price.
// Its label says it only closes: no Derive order row does (TEAL-1145).
command(3600, 'placeOrders', { orders: [{ symbol: 'ETHUSDC', type: 'stop_market', side: 'sell', amount: 0.25, triggerPrice: 2800, reduceOnly: true }] });
const stop = { ...order('s-1', 'ETH-PERP', 'sell', 2744, 0.25, 0, 'untriggered', 'tsro:', 3600), order_type: 'market', trigger_type: 'stoploss', trigger_price: '2800' };
write(3600, 'private/order', signed(3600, {
  instrument_name: 'ETH-PERP', direction: 'sell', order_type: 'market', amount: '0.25', limit_price: '2744',
  max_fee: '1.84', reduce_only: true, label: 'tsro:', trigger_type: 'stoploss', trigger_price_type: 'mark', trigger_price: '2800',
}, 60 * 86_400), { order: stop, trades: [] });
snapshot({ effectiveAt: 3600 });
triggers([stop], { effectiveAt: 3600 });

// Cancel by id names the instrument; cancel by symbol clears the rest, stops included.
command(3800, 'cancelOrders', { ids: ['o-9'] });
write(3800, 'private/cancel', { order_id: 'o-9', subaccount_id: SUBACCOUNT, instrument_name: 'ETH-PERP' },
  { ...orders[0], order_status: 'cancelled', cancel_reason: 'user_request' });
orders = [];
snapshot({ effectiveAt: 3800 });
command(4200, 'cancelSymbolOrders', { symbol: 'ETHUSDC' });
write(4200, 'private/cancel_by_instrument', { subaccount_id: SUBACCOUNT, instrument_name: 'ETH-PERP' }, 0);
write(4200, 'private/cancel_trigger_order', { order_id: 's-1', subaccount_id: SUBACCOUNT }, { ...stop, order_status: 'cancelled', cancel_reason: 'user_request' });
triggers([], { effectiveAt: 4200 });

// History reads walk numbered pages under the command time as the window end.
// Funding pages name the subaccount on each event, never on the page.
const page = (method, body, field, rows, numPages, t) => records.push({
  type: 'http', t: 0, method: 'POST', url: `${REST}/${method}`,
  requestBody: JSON.stringify({ subaccount_id: SUBACCOUNT, ...body, page_size: 1000 }), status: 200,
  body: JSON.stringify({ result: {
    ...(field === 'events' ? {} : { subaccount_id: SUBACCOUNT }), [field]: rows,
    pagination: { count: rows.length, num_pages: numPages },
  } }),
  effectiveAt: t,
});
const filled = { ...trade, trade_id: 't-2', order_id: 'o-8', direction: 'sell', trade_price: '2940', trade_amount: '0.25',
  trade_fee: '0.22', realized_pnl_excl_fees: '10', liquidity_role: 'taker', timestamp: EPOCH + 3400, label: '' };
const range = { from: EPOCH, limit: 50 };
command(4600, 'fetchFills', { symbol: 'ETHUSDC', ...range });
page('private/get_trade_history', { instrument_name: 'ETH-PERP', from_timestamp: EPOCH, to_timestamp: EPOCH + 4600, page: 1 }, 'trades', [filled], 2, 4600);
// The second page repeats the first page's execution, which stays one fill.
page('private/get_trade_history', { instrument_name: 'ETH-PERP', from_timestamp: EPOCH, to_timestamp: EPOCH + 4600, page: 2 }, 'trades', [filled, trade], 2, 4600);
command(4800, 'fetchOrderHistory', { symbol: 'ETHUSDC', ...range });
page('private/get_order_history', { from_timestamp: EPOCH, to_timestamp: EPOCH + 4800, page: 1 }, 'orders', [
  { ...order('o-8', 'ETH-PERP', 'sell', 2940, 0.25, 0.25, 'filled', '', 3400), order_type: 'market', average_price: '2940', order_fee: '0.22' },
  { ...order('b-1', 'BTC-PERP', 'buy', 89000, 0.01, 0, 'cancelled', '', 2500), cancel_reason: 'user_request' },
  cancelled,
], 1, 4800);
command(5000, 'fetchIncome', { ...range });
page('private/get_trade_history', { from_timestamp: EPOCH, to_timestamp: EPOCH + 5000, page: 1 }, 'trades', [filled, trade], 1, 5000);
page('private/get_funding_history', { start_timestamp: EPOCH, end_timestamp: EPOCH + 5000, page: 1 }, 'events', [
  { batch_uuid: 'b-7', instrument_name: 'BTC-PERP', funding: '0.04', pnl: '-2', subaccount_id: SUBACCOUNT, timestamp: EPOCH + 3600, batch_status: 'Settled', tx_hash: null },
  // Only a settled batch has reached the account; a failed or unfinished one is not income.
  { batch_uuid: 'b-8', instrument_name: 'BTC-PERP', funding: '0.04', pnl: '-2', subaccount_id: SUBACCOUNT, timestamp: EPOCH + 3700, batch_status: 'SettlingError', tx_hash: null },
  { batch_uuid: 'b-9', instrument_name: 'BTC-PERP', funding: '0.02', pnl: '0', subaccount_id: SUBACCOUNT, timestamp: EPOCH + 3800, batch_status: 'Proving' },
], 1, 5000);

mkdirSync(dirname(values.out), { recursive: true });
writeFileSync(values.out, records.map((record) => JSON.stringify(record)).join('\n') + '\n');
console.log(JSON.stringify({ out: values.out, events: records.filter((r) => r.type === 'ws').length, commands, expectedExecutions: 1 }));
