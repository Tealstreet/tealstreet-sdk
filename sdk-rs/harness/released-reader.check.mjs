// The released phone app must load the account record this checkout's server sends (TEAL-1307).
// Records come from `cargo run -p safe-cex-native --example account-records -- harness/out/account-records`.
import assert from 'node:assert/strict';
import { readdirSync, readFileSync } from 'node:fs';
import test from 'node:test';
import { readerAt } from './released-reader.mjs';

const RECORDS = new URL('./out/account-records/', import.meta.url);
const released = JSON.parse(readFileSync(new URL('./released-app.json', import.meta.url), 'utf8'));
// The last reader that knows `positionHistory` 0 to 7 only; Bybit's record carries 8.
const OLDER_READER = '3daee9e7b0624f1771846291f5622901cc6c7520';

const WAY_OUT = `
The phone app people have today cannot load this server's account record, so this change cannot ship yet.
A phone learns a new value only from a reader that is already on SDK master. In this order:
  1. a PR where the readers accept the value and nothing sends it;
  2. a phone update that contains that reader;
  3. the new commit in sdk-rs/harness/released-app.json;
  4. the PR that sends the value.`;

const names = readdirSync(RECORDS).filter((file) => file.endsWith('.scxf')).map((file) => file.slice(0, -5)).sort();
const load = (read, name) =>
  read(
    name,
    readFileSync(new URL(`${name}.scxf`, RECORDS)),
    JSON.parse(readFileSync(new URL(`${name}.json`, RECORDS), 'utf8')),
  ).map((problem) => `${name}: ${problem}`);

test('the released app loads every exchange’s account record', async () => {
  assert(names.includes('bybit') && names.length > 40, `account records for every exchange, got ${names.length}`);
  const read = await readerAt(released.sdkCommit);
  const problems = names.flatMap((name) => load(read, name));
  assert.equal(problems.length, 0, `\n${problems.join('\n')}\n${WAY_OUT}`);
});

test('the check names the exchange, field and value an older reader refuses', async () => {
  const read = await readerAt(OLDER_READER);
  assert.deepEqual(load(read, 'bybit'), ['bybit: positionHistory = 8 is not readable by the released app']);
});
