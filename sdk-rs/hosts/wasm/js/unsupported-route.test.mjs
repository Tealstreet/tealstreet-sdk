import { test } from 'node:test';
import assert from 'node:assert/strict';
import { EngineHost } from './host.mjs';
import { transportFailureMessage } from './request-failure.mjs';

test('typed route refusal crosses the WASM boundary without provider text', () => {
  const error = Object.assign(new Error('private URL'), { name: 'UnsupportedVenueRouteError', code: 'UNSUPPORTED_VENUE_ROUTE' });
  assert.equal(transportFailureMessage(error), 'HTTP transport request failed (cause: unsupported-venue-route)');
  assert.equal(transportFailureMessage(Object.assign(new Error('HTTP request error: The URL is not allowed'), { name: 'TradeTunnelError' })), 'HTTP transport request failed (cause: tunnel)');
  assert.equal(transportFailureMessage(Object.assign(new Error('timeout'), { name: 'TradeTunnelTimeoutError' })), 'HTTP transport request failed (cause: timeout)');
});

test('explicit route reconnect reaches an engine with no sockets and stops after disposal', () => {
  const calls = [];
  const host = new EngineHost({ reconnectRoutes: (now) => { calls.push(now); return ''; } }, { now: () => 10 });
  host.reconnectRouteReads();
  assert.deepEqual(calls, [10]);
  host.dispose();
  host.reconnectRouteReads();
  assert.deepEqual(calls, [10]);
});
