import assert from 'node:assert/strict';
import { test } from 'node:test';
import { runAuditedFixer } from './oracle-audit.mjs';
import { createTsFixes } from './ts-oracle.mjs';

const fix = (ts) => runAuditedFixer('blofin', ts, createTsFixes({ venue: 'blofin' }, []).applyTsCorrections);
const wire = (channel) => `WS wss://openapi.blofin.com/ws/private? {"args":[{"channel":"${channel}"}],"op":"subscribe"}`;
const sent = (channel) => `{"op":"subscribe","topic":{"channel":"${channel}"},"url":"wss://openapi.blofin.com/ws/private"}`;

test('the BloFin reference expects the USDC account channel beside the account one', () => {
  const ts = { subscriptions: [wire('account'), wire('positions')], wsRequests: [sent('account'), sent('positions')] };
  for (let run = 0; run < 2; run++) {
    assert.deepEqual(fix(ts).errors, []);
    assert.deepEqual(ts.subscriptions, ['account', 'positions', 'usdc-account'].map(wire));
    assert.deepEqual(ts.wsRequests, ['account', 'positions', 'usdc-account'].map(sent));
  }
});

test('a public BloFin replay expects no account channel', () => {
  const tickers = 'WS wss://openapi.blofin.com/ws/public? {"args":[{"channel":"tickers","instId":"BTC-USDT"}],"op":"subscribe"}';
  const ts = { subscriptions: [tickers], wsRequests: [] };
  assert.deepEqual(fix(ts).errors, []);
  assert.deepEqual(ts, { subscriptions: [tickers], wsRequests: [] });
});
