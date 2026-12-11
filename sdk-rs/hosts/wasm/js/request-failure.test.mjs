import assert from 'node:assert/strict';
import test from 'node:test';
import { preparationDetail, requestFailureFields } from './request-failure.mjs';

test('path templates retain only fixed API words, including for escaped or secret-bearing segments', () => {
  for (const secret of ['SECRET', 'a61b5421-uuid', '0x123456789', '%53ECRET', 'key=SECRET', '%7B%22token%22%3A%22SECRET%22%7D']) {
    const facts = requestFailureFields({ method: 'GET', url: `https://USER:SECRET@api.bybit.com/v5/order/${secret}?signature=SECRET&timestamp=123#SECRET` });
    assert.deepEqual(facts, { method: 'GET', path: '/v5/order/:segment' });
    assert.doesNotMatch(JSON.stringify(facts), /SECRET|bybit\.com|USER|timestamp|signature/);
  }
});
test('malformed URLs, methods and arbitrarily deep paths stay bounded without caller text', () => {
  assert.deepEqual(requestFailureFields({ method: 'SECRET', url: 'not an URL SECRET' }), { method: 'OTHER', path: '/:unknown' });
  const facts = requestFailureFields({ method: 'POST', url: 'https://venue.test/' + 'instruments-info/'.repeat(1000) + 'SECRET' });
  assert.ok(facts.path.length <= 160);
  assert.equal(facts.path.split('/').filter(Boolean).length, 9);
  assert.ok(facts.path.endsWith('/:more'));
  assert.doesNotMatch(facts.path, /SECRET/);
});

test('the real BloFin startup order families remain distinct without their cursor or signature', () => {
  for (const endpoint of ['orders-pending', 'orders-tpsl-pending', 'orders-algo-pending'])
    assert.deepEqual(requestFailureFields({ method: 'GET', url: `https://openapi.blofin.com/api/v1/trade/${endpoint}?after=SECRET&signature=SECRET` }),
      { method: 'GET', path: `/api/v1/trade/${endpoint}` });
  assert.ok(requestFailureFields({ method: 'GET', url: 'https://venue.test/' + 'batch-leverage-info/'.repeat(100) }).path.length <= 160);
});

test('preparation detail keeps the class and plain words, never credential-shaped text', () => {
  const secret = `${'a1'.repeat(40)}`;
  for (const [message, words] of [
    [`signature=${secret} Bearer ${secret}`, 'signature=:redacted Bearer :redacted'],
    [`Authorization: Bearer abc.def`, 'Authorization: :redacted'],
    [`token: short-one, api_key=XYZ`, 'token: :redacted, api_key=:redacted'],
    [`POST https://h.test/x?sig=${secret} failed`, 'POST https://h.test/x?:query failed'],
    ['nonce 123456789 too low', 'nonce :n too low'],
    ['{"passphrase":"MyPass12"} secretKey=Ab12Cd34Ef56', '{"passphrase"::redacted"} secretKey=:redacted'],
    ['https://user:hunter2pw@proxy.test/x failed', 'https://:redacted@proxy.test/x failed'],
    ['authorization Bearer abcdef', 'authorization Bearer :redacted'],
    ['Headers.append: "abcDEF12" is invalid for "X-BAPI-API-KEY"', 'Headers.append: :redacted is invalid for :redacted'],
    ["Failed to execute 'fetch' on 'Window'", "Failed to execute 'fetch' on 'Window'"],
    ['refused (/api/v1/accountInactiveOrders) orders-tpsl-pending-algorithmic', 'refused (/api/v1/accountInactiveOrders) orders-tpsl-pending-algorithmic'],
    [`key run x${'Ab'.repeat(25)}`, 'key run :redacted'],
    ['line\nbreak\u0000and\u2028more', 'line break and more'],
  ]) assert.equal(preparationDetail(Object.assign(new Error(message), { name: 'ProviderError' })), `ProviderError: ${words}`);
  assert.equal(preparationDetail(new RangeError('word '.repeat(100))).length, 'RangeError: '.length + 160);
  assert.equal(preparationDetail(Object.assign(new Error(''), { name: '<script>' })), 'Error');
  assert.equal(preparationDetail(Object.assign(new Error(''), { name: 'sk_live_ABC123' })), 'Error');
  assert.equal(preparationDetail('text'), undefined);
  const hostile = new Proxy({}, { getOwnPropertyDescriptor() { throw new Error(`leak ${secret}`); } });
  assert.equal(preparationDetail(hostile), undefined);
  let read = false;
  const accessor = Object.defineProperty(new Error('safe'), 'message', { get() { read = true; return 'SECRET'; } });
  assert.equal(preparationDetail(accessor), 'Error');
  assert.equal(read, false);
});
