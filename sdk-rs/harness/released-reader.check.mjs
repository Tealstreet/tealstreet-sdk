// Phone apps people have must load the account record this checkout's server sends (TEAL-1307).
// Records come from `cargo run -p safe-cex-native --example account-records -- harness/out/account-records`.
import assert from 'node:assert/strict';
import { readdirSync, readFileSync } from 'node:fs';
import test from 'node:test';
import { readerAt, setRawCapability } from './released-reader.mjs';

const RECORDS = new URL('./out/account-records/', import.meta.url);
const released = JSON.parse(readFileSync(new URL('./released-app.json', import.meta.url), 'utf8'));

const WAY_OUT = `
A phone app people have cannot load this server's account record, so this change cannot ship yet.
A phone learns a new value only from a reader that is already on SDK master. In this order:
  1. a PR where the readers accept the value and nothing sends it;
  2. a phone update that contains that reader;
  3. the new commit in sdk-rs/harness/released-app.json;
  4. the PR that sends the value.
A fresh install starts on the "oldest" app there, so a value it refuses also waits for a new store build,
or the server keeps sending the old value (sdk-rs/hosts/native/src/app_record.rs).`;

const names = readdirSync(RECORDS).filter((file) => file.endsWith('.scxf')).map((file) => file.slice(0, -5)).sort();
const expected = (name) => JSON.parse(readFileSync(new URL(`${name}.json`, RECORDS), 'utf8'));
const load = (read, name) =>
  read(name, readFileSync(new URL(`${name}.scxf`, RECORDS)), expected(name)).map((problem) => `${name}: ${problem}`);

for (const { app, sdkCommit } of [released, released.oldest, released.oldestInUse])
  test(`app ${app} loads every exchange’s account record`, async () => {
    assert(names.includes('bybit') && names.length > 40, `account records for every exchange, got ${names.length}`);
    const read = await readerAt(sdkCommit, `app ${app}`);
    const problems = names.flatMap((name) => load(read, name));
    assert.equal(problems.length, 0, `\n${problems.join('\n')}\n${WAY_OUT}`);
  });

test('the check names the exchange, field and value the oldest app refuses', async () => {
  const read = await readerAt(released.oldest.sdkCommit, `app ${released.oldest.app}`);
  const record = Buffer.from(readFileSync(new URL('bybit.scxf', RECORDS)));
  // The newer Bybit history value, which the server does not send.
  setRawCapability(record, 'positionHistory', 8);
  assert.deepEqual(read('bybit', record, expected('bybit')), [
    `positionHistory = 8 is not readable by app ${released.oldest.app}`,
  ]);
});
