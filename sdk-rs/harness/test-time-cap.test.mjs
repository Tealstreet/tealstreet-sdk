import assert from 'node:assert/strict';
import { mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { listCommands, run, summarize } from './run-all-checks.mjs';
import { createTestClock, overBudgetMessage, TEST_TIME_CAP_SECONDS, unreportedTests } from './test-time-cap.mjs';

const SINK = { write() {} };
const HEADER = '     Running unittests src/lib.rs (target/debug/deps/demo-0013b4f8ed64625c)\n';

test('the cap is 120 s and the message names the test, its duration and the *_RUNS convention', () => {
  assert.equal(TEST_TIME_CAP_SECONDS, 120);
  const message = overBudgetMessage({ target: 'Running tests/x.rs', name: 'sweep', seconds: 130.25, terminated: false });
  assert.match(message, /^TEST TIME CAP: Running tests\/x\.rs sweep took 130\.3 s \(cap 120 s\)/);
  assert.match(message, /\*_RUNS/);
  assert.match(message, /#\[ignore/);
});

test('threaded libtest: a warned test is timed from its 60 s warning', () => {
  const clock = createTestClock();
  clock.feed(HEADER, 0);
  clock.feed('test fast ... ok\ntest slow has been running for over 60 seconds\n', 60);
  clock.feed('test ok_slow has been running for over 60 seconds\n', 61);
  clock.feed('test ok_slow ... ok\n', 120);
  assert.deepEqual(clock.violations, []);
  assert.deepEqual(clock.overdue(119), []);
  clock.feed('test slow ... FAILED\n', 135);
  assert.deepEqual(clock.violations, [{ target: 'Running unittests src/lib.rs (target/debug/deps/demo-0013b4f8ed64625c)',
    name: 'slow', seconds: 135, terminated: false, cap: 120 }]);
});

test('threaded libtest: a test still running past the cap is overdue and terminated', () => {
  const clock = createTestClock();
  clock.feed(HEADER, 0);
  clock.feed('test hang has been running for over 60 seconds\n', 60);
  assert.deepEqual(clock.overdue(120), []);
  assert.deepEqual(clock.overdue(121).map(({ name, terminated }) => [name, terminated]), [['hang', true]]);
  clock.terminate(121);
  assert.equal(clock.violations.length, 1);
});

test('single-threaded libtest: a test is timed from its partial start line, across chunks', () => {
  const clock = createTestClock();
  clock.feed(HEADER, 0);
  clock.feed('test a ... ', 0);
  clock.feed('ok\ntest b - should panic ', 10);
  clock.feed('... ', 11);
  assert.deepEqual(clock.overdue(131), []);
  assert.deepEqual(clock.overdue(132).map(({ name }) => name), ['b']);
  clock.feed('ok\n', 140);
  assert.deepEqual(clock.violations.map(({ name, seconds }) => [name, seconds]), [['b', 129]]);
});

test('doctest names with spaces and ignored results are tracked; a new binary resets state', () => {
  const clock = createTestClock();
  clock.feed('   Doc-tests demo\ntest src/lib.rs - d (line 17) has been running for over 60 seconds\n', 60);
  clock.feed('test src/lib.rs - d (line 17) ... ignored, needs a venue\n', 200);
  assert.deepEqual(clock.violations.map(({ target, name }) => [target, name]), [['Doc-tests demo', 'src/lib.rs - d (line 17)']]);
  clock.feed('test gone has been running for over 60 seconds\n', 300);
  clock.feed(HEADER, 301);
  assert.deepEqual(clock.overdue(1000), []);
});

test('a no_run or compile_fail doctest result clears its warning', () => {
  for (const mode of ['compile', 'compile fail']) {
    const clock = createTestClock();
    clock.feed('   Doc-tests demo\ntest src/lib.rs - d (line 3) has been running for over 60 seconds\n', 60);
    clock.feed(`test src/lib.rs - d (line 3) - ${mode} ... ok\n`, 61);
    assert.deepEqual(clock.overdue(500), [], mode);
    assert.deepEqual(clock.violations, [], mode);
  }
});

test('a warned threaded result split after its name keeps its warning time', () => {
  const clock = createTestClock();
  clock.feed(HEADER, 0);
  clock.feed('test slow has been running for over 60 seconds\n', 60);
  clock.feed('test slow ... ', 121.4);
  clock.feed('ok\n', 121.5);
  assert.deepEqual(clock.violations.map(({ name, seconds }) => [name, seconds]), [['slow', 121.5]]);
});

test('the runner kills an over-cap test and fails the command with the cap message', async () => {
  const command = `printf 'test probe ... '; sleep 30; echo ok`;
  const started = performance.now();
  const result = await run(command, createTestClock(1), SINK);
  assert.ok(performance.now() - started < 10_000, 'terminated well before the sleep ended');
  assert.notEqual(result.code, 0);
  assert.equal(result.overBudget.length, 1);
  assert.equal(result.overBudget[0].terminated, true);
  assert.match(summarize([result]), /TEST TIME CAP: \(unknown test binary\) probe was still running at \d+\.\d s and was terminated \(cap 1 s\)/);
});

test('a stopped run names every test without a result, later binaries included, but no ignored one', () => {
  const other = '     Running tests/later.rs (target/debug/deps/later-1)\n';
  const listing = `${HEADER}a: test\nb: test\nc: test\nskipped: test\n\n4 tests, 0 benchmarks\n${other}a: test\n`;
  const output = `${HEADER}running 4 tests\ntest a ... ok\ntest c has been running for over 60 seconds\ntest b ... FAILED\n`;
  const target = HEADER.trim();
  assert.deepEqual(unreportedTests({ listing, ignored: `${HEADER}skipped: test\n`, output }),
    [{ target, names: ['c'] }, { target: other.trim(), names: ['a'] }]);
});

test('only a plain cargo test command is listed again', () => {
  assert.deepEqual(listCommands('RUSTFLAGS=-Dwarnings cargo test --locked -p x'),
    { list: 'RUSTFLAGS=-Dwarnings cargo test --locked -p x -- --list',
      ignored: 'RUSTFLAGS=-Dwarnings cargo test --locked -p x -- --list --ignored' });
  assert.deepEqual(listCommands('cargo test -p x -- --include-ignored'), { list: 'cargo test -p x -- --include-ignored --list', ignored: undefined });
  for (const command of ['python3 modes.py', 'cargo test -p x | tee log', 'cargo build && cargo test']) assert.equal(listCommands(command), undefined);
});

test('a stopped command reads as incomplete, with what had failed, in the log and the summary', async () => {
  // a `cargo` on PATH that hangs in its second test and answers --list
  const bin = mkdtempSync(join(tmpdir(), 'capped-cargo-'));
  try {
    writeFileSync(join(bin, 'cargo'), `#!/bin/bash
printf '     Running tests/x.rs (target/debug/deps/x-1)\\n'
case "$*" in *--list*) printf 'a: test\\nb: test\\nc: test\\n'; exit;; esac
printf 'test a ... FAILED\\ntest b ... '; sleep 30
`, { mode: 0o755 });
    let log = '';
    const result = await run(`PATH="${bin}:$PATH" cargo test -p x -- --include-ignored`, createTestClock(1), { write: (text) => { log += text; } });
    for (const text of [log, summarize([result])]) {
      assert.match(text, /INCOMPLETE RUN: stopped by the time cap; 2 test\(s\) gave no result:/);
      assert.match(text, /Running tests\/x\.rs \(target\/debug\/deps\/x-1\): b, c/);
      assert.match(text, /failed before the stop \(1\): a/);
    }
    const other = await run(`printf 'test probe ... '; sleep 30`, createTestClock(1), SINK);
    assert.match(summarize([other]), /INCOMPLETE RUN: stopped by the time cap; the tests without a result could not be listed/);
  } finally {
    rmSync(bin, { recursive: true, force: true });
  }
});

test('the runner fails an otherwise passing command whose test finished over the cap', async () => {
  const result = await run(`echo 'test probe has been running for over 60 seconds'; echo 'test probe ... ok'`, createTestClock(30), SINK);
  assert.equal(result.code, 1);
  assert.match(summarize([result]), /probe took 6\d\.\d s/);
});

// Every CI `cargo test` must run under the cap: a matrix `command` or `CHECK_COMMANDS`
// value executed by run-all-checks.mjs, in libtest's default output format.
function uncappedCargoTests(workflow) {
  const lines = workflow.split('\n');
  const key = (text) => /^(\s*)(?:- )?([A-Za-z_][\w-]*):(?: |$)/.exec(text);
  const problems = [];
  lines.forEach((line, index) => {
    if (!/\bcargo test\b/.test(line) || /^\s*#/.test(line)) return;
    // The YAML key owning this line: its own `key: value`, else the nearest less-indented key.
    let owner = key(line)?.[2];
    for (let up = index - 1; up >= 0 && !owner; up -= 1) {
      const found = key(lines[up]);
      if (found && found[1].length < line.search(/\S/)) owner = found[2];
    }
    const job = lines.slice(0, index + 1).findLastIndex((text) => /^  [A-Za-z][\w-]*:$/.test(text));
    const end = lines.findIndex((text, at) => at > job && /^  [A-Za-z][\w-]*:$/.test(text));
    const body = lines.slice(job, end < 0 ? undefined : end).join('\n');
    const runner = /run: node (?:sdk-rs\/)?harness\/run-all-checks\.mjs/.test(body);
    const viaMatrix = owner === 'command' && /CHECK_COMMANDS: \$\{\{ matrix\.command \}\}/.test(body);
    if (!runner || !(owner === 'CHECK_COMMANDS' || viaMatrix)) problems.push(`line ${index + 1}: ${line.trim()}`);
    else if (/\s(?:-q|--quiet|--format\b|--nocapture)/.test(line)) problems.push(`line ${index + 1} hides libtest progress: ${line.trim()}`);
  });
  return problems;
}

test('every CI cargo test runs through the capped runner', () => {
  const directory = new URL('../../.github/workflows/', import.meta.url);
  // The master-only image workflows run after merge and repeat tests the native test row
  // already capped; NX's unrolled-server-changes reader pins the exchange workflow's bytes.
  const postMerge = ['docker-candle-server-native.yml', 'docker-exchange-server-native.yml'];
  for (const name of postMerge) {
    assert.match(readFileSync(new URL(name, directory), 'utf8'), /^  test:\n    if: github\.ref == 'refs\/heads\/master'\n/m, name);
  }
  const files = readdirSync(directory).filter((name) => name.endsWith('.yml') && !postMerge.includes(name));
  let count = 0;
  for (const name of files) {
    const workflow = readFileSync(new URL(name, directory), 'utf8');
    count += workflow.split('\n').filter((line) => /\bcargo test\b/.test(line) && !/^\s*#/.test(line)).length;
    assert.deepEqual(uncappedCargoTests(workflow), [], name);
  }
  assert.ok(count >= 16, `found ${count} cargo test commands`);
  const modes = readFileSync(new URL('../scripts/test-http-plan-feature-modes.py', import.meta.url), 'utf8');
  assert.match(modes, /command = \['cargo', check, '--locked', '-p', ENGINE, '--all-targets',\n\s+'--no-default-features', \*flags\]\n/);
});

test('the guard rejects a bare run step, a run block and a quiet cargo test', () => {
  const capped = `jobs:
  a:
    steps:
      - env:
          CHECK_COMMANDS: |
            cargo test -p x
        run: node harness/run-all-checks.mjs
`;
  assert.deepEqual(uncappedCargoTests(capped), []);
  assert.equal(uncappedCargoTests(`jobs:\n  a:\n    steps:\n      - run: cargo test -p x\n`).length, 1);
  assert.equal(uncappedCargoTests(`jobs:\n  a:\n    steps:\n      - run: |\n          cargo test -p x\n`).length, 1);
  assert.equal(uncappedCargoTests(capped.replace('cargo test -p x', 'cargo test -q -p x')).length, 1);
  assert.equal(uncappedCargoTests(capped.replace('run: node harness/run-all-checks.mjs', 'run: $CHECK_COMMANDS')).length, 1);
});
