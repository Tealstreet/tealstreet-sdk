import { test } from 'node:test';
import assert from 'node:assert/strict';
import { transportFailureMessage } from './request-failure.mjs';

test('typed route refusal crosses the WASM boundary without provider text', () => {
  const error = Object.assign(new Error('private URL'), { name: 'UnsupportedVenueRouteError', code: 'UNSUPPORTED_VENUE_ROUTE' });
  assert.equal(transportFailureMessage(error), 'HTTP transport request failed (cause: unsupported-venue-route)');
  assert.equal(transportFailureMessage(Object.assign(new Error('HTTP request error: The URL is not allowed'), { name: 'TradeTunnelError' })), 'HTTP transport request failed (cause: tunnel)');
  assert.equal(transportFailureMessage(Object.assign(new Error('timeout'), { name: 'TradeTunnelTimeoutError' })), 'HTTP transport request failed (cause: timeout)');
});
