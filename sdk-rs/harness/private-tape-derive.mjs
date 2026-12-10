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
const records = [
  { type: 'meta', venue: 'derive', private: true, t: 0, epoch: EPOCH },
  { type: 'config', private: true, t: 0, options: { key: WALLET, secret: '0x' + 'ab'.repeat(32) } },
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

mkdirSync(dirname(values.out), { recursive: true });
writeFileSync(values.out, records.map((record) => JSON.stringify(record)).join('\n') + '\n');
console.log(JSON.stringify({ out: values.out, events: records.filter((r) => r.type === 'ws').length, expectedExecutions: 1 }));
