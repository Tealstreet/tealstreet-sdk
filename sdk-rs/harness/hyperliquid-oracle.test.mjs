import assert from 'node:assert/strict';
import { test } from 'node:test';
import { runAuditedFixer } from './oracle-audit.mjs';
import { createTsFixes } from './ts-oracle.mjs';

const user = '0x0000000000000000000000000000000000000001';
const socket = 'WS wss://api-ui.hyperliquid.xyz/ws?';
const orderUpdates = `${socket} {"method":"subscribe","subscription":{"type":"orderUpdates","user":"${user}"}}`;
const openOrders = `${socket} {"method":"subscribe","subscription":{"dex":"ALL_DEXS","type":"openOrders","user":"${user}"}}`;
const allMids = `${socket} {"method":"subscribe","subscription":{"type":"allMids"}}`;

const fix = (venue, ts) => runAuditedFixer(venue, ts, createTsFixes({ venue }, []).applyTsCorrections);

test('the Hyperliquid reference expects the live trigger feed on the account socket', () => {
  const observed = [orderUpdates, allMids];
  const ts = { subscriptions: [...observed] };
  const expected = [...observed, openOrders].sort();

  assert.deepEqual(fix('hyperliquid', ts).errors, []);
  assert.deepEqual(ts.subscriptions, expected);
  assert.deepEqual(fix('hyperliquid', ts).errors, []);
  assert.deepEqual(ts.subscriptions, expected);
});

test('the live trigger feed is absent from public and spot-only reference expectations', () => {
  const publicReplay = { subscriptions: [allMids] };
  assert.deepEqual(fix('hyperliquid', publicReplay).errors, []);
  assert.deepEqual(publicReplay.subscriptions, [allMids]);

  const spotReplay = { requests: [], subscriptions: [orderUpdates] };
  assert.deepEqual(fix('hyperliquidspot', spotReplay).errors, []);
  assert.deepEqual(spotReplay.subscriptions, [orderUpdates]);
});
