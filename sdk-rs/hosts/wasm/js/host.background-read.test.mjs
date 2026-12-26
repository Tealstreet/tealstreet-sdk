import assert from 'node:assert/strict';
import test from 'node:test';
import { EngineHost } from './host.mjs';

test('background issuance waits outside HTTP preparation and releases its exact slot', async () => {
  const calls = [];
  let grant;
  let releaseCount = 0;
  const engine = {
    start() { return JSON.stringify([{ op: 'backgroundRead', token: 7, weight: 20, core: true, url: 'https://venue.example/info' }]); },
    backgroundReadAdmission(token, expiresAt, now) {
      calls.push({ token, expiresAt, now });
      return '[]';
    },
  };
  const host = new EngineHost(engine, {
    now: () => 100,
    backgroundReadAdmission(url, weight, core, signal) {
      assert.equal(url, 'https://venue.example/info');
      assert.equal(weight, 20);
      assert.equal(core, true);
      assert.equal(signal.aborted, false);
      return new Promise(resolve => { grant = resolve; });
    },
  });
  host.start();
  await Promise.resolve();
  assert.deepEqual(calls.map(row => row.token), [0]);
  grant({ remainingMs: () => 30_000, release: async () => { releaseCount++; } });
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(calls.map(row => row.token), [0, 7]);
  assert(calls[1].expiresAt > 100 && calls[1].expiresAt <= 30_100);
  host.run(JSON.stringify([{ op: 'backgroundRead', token: 7, weight: 0, core: false, url: null }]));
  await Promise.resolve();
  assert.equal(releaseCount, 1);
  host.dispose();
  assert.equal(releaseCount, 1);
});

test('a late background slot is released after host retirement without native work', async () => {
  let grant;
  let signal;
  let nativeGrants = 0;
  let releaseCount = 0;
  const host = new EngineHost({
    start: () => JSON.stringify([{ op: 'backgroundRead', token: 1, weight: 2, core: false, url: 'https://venue.example/info' }]),
    backgroundReadAdmission(token) { if (token) nativeGrants++; return '[]'; },
  }, {
    now: () => 1,
    backgroundReadAdmission(_url, _weight, _core, abort) {
      signal = abort;
      return new Promise(resolve => { grant = resolve; });
    },
  });
  host.start();
  await Promise.resolve();
  host.dispose();
  assert.equal(signal.aborted, true);
  grant({ remainingMs: () => 30_000, release: async () => { releaseCount++; } });
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(nativeGrants, 0);
  assert.equal(releaseCount, 1);
});

test('retiring an unissued intent cancels its slot wait without retiring the host', async () => {
  let grant;
  let signal;
  let nativeGrants = 0;
  let releases = 0;
  const host = new EngineHost({
    start: () => JSON.stringify([{ op: 'backgroundRead', token: 4, weight: 20, core: false, url: 'https://venue.example/info' }]),
    backgroundReadAdmission(token) { if (token) nativeGrants++; return '[]'; },
  }, {
    now: () => 1,
    backgroundReadAdmission(_url, _weight, _core, abort) {
      signal = abort;
      return new Promise(resolve => { grant = resolve; });
    },
  });
  host.start();
  await Promise.resolve();
  host.run(JSON.stringify([{ op: 'backgroundRead', token: 4, weight: 0, core: false, url: null }]));
  assert.equal(signal.aborted, true);
  grant({ remainingMs: () => 30_000, release: async () => { releases++; } });
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(nativeGrants, 0);
  assert.equal(releases, 1);
  assert.equal(host.disposed, false);
  host.dispose();
});
