// Per-test wall-clock cap for libtest output (TEAL-544): any default-run Rust test
// over 120 s fails CI, and one still running at 120 s is terminated. Stable libtest
// reports no durations, so the clock reads its own progress lines:
// - threaded runs print `test NAME has been running for over 60 seconds` at 60 s;
// - single-threaded runs print `test NAME ... ` when the test starts.
export const TEST_TIME_CAP_SECONDS = 120;
// libtest's fixed TEST_WARN_TIMEOUT_S; the warning line names it.
const WARN_SECONDS = 60;
const ANSI = /\u001b\[[0-9;]*m/g;
const HEADER = /^\s+(Running .+|Doc-tests .+)$/;
const WARNED = /^test (.+) has been running for over (\d+) seconds$/;
// libtest appends its test-mode suffix to the result name but not to the warning name.
const MODE = '(?: - (?:should panic|compile fail|compile))?';
const RESULT = new RegExp(`^test (.+?)${MODE} \\.\\.\\. (ok|FAILED|ignored\\b.*)$`);
const STARTED = new RegExp(`^test (.+?)${MODE} \\.\\.\\. $`);

export const BUDGET_GUIDANCE = 'Default-run tests must finish within 120 s (TEAL-544). Keep every assertion: '
  + 'lower the default case count and put the full sweep behind a *_RUNS env var, or mark the test '
  + '#[ignore = "<reason and how to run it>"] (see CONTRIBUTING.md, Testing budgets).';

export function overBudgetMessage({ target, name, seconds, terminated, cap = TEST_TIME_CAP_SECONDS }) {
  const what = terminated
    ? `was still running at ${seconds.toFixed(1)} s and was terminated`
    : `took ${seconds.toFixed(1)} s`;
  return `TEST TIME CAP: ${target} ${name} ${what} (cap ${cap} s). ${BUDGET_GUIDANCE}`;
}

// Feed output chunks as they arrive with the arrival time in seconds; `overdue`
// returns tests already past the cap so the caller can terminate the command.
export function createTestClock(capSeconds = TEST_TIME_CAP_SECONDS) {
  let target = '(unknown test binary)';
  let partial = '';
  let serial;
  const warned = new Map();
  const violations = [];
  const record = (name, seconds, terminated) => {
    if (seconds > capSeconds) violations.push({ target, name, seconds, terminated, cap: capSeconds });
  };
  const line = (raw, now) => {
    const text = raw.replace(ANSI, '').trimEnd();
    const header = HEADER.exec(text);
    if (header) {
      target = header[1];
      warned.clear();
      serial = undefined;
      return;
    }
    const warning = WARNED.exec(text);
    if (warning) {
      warned.set(warning[1], now - Number(warning[2]));
      return;
    }
    const result = RESULT.exec(text);
    if (!result) return;
    const started = serial?.name === result[1] ? serial.started : warned.get(result[1]);
    if (started !== undefined) record(result[1], now - started, false);
    warned.delete(result[1]);
    serial = undefined;
  };
  return {
    feed(chunk, now) {
      const lines = (partial + chunk).split('\n');
      partial = lines.pop();
      for (const raw of lines) line(raw, now);
      const start = STARTED.exec(partial.replace(ANSI, ''));
      // A threaded result can arrive split after its name; a warned test keeps its warning time.
      if (start && serial?.name !== start[1] && !warned.has(start[1])) serial = { name: start[1], started: now };
    },
    overdue(now) {
      const running = [...warned].map(([name, started]) => ({ name, started }));
      if (serial) running.push(serial);
      return running.filter(({ started }) => now - started > capSeconds)
        .map(({ name, started }) => ({ target, name, seconds: now - started, terminated: true, cap: capSeconds }));
    },
    terminate(now) {
      const overdue = this.overdue(now);
      violations.push(...overdue);
      return overdue;
    },
    violations,
  };
}

const byTarget = (output, pattern) => {
  const found = [];
  let target = '(unknown test binary)';
  for (const raw of output.split('\n')) {
    const text = raw.replace(ANSI, '').trimEnd();
    target = HEADER.exec(text)?.[1] ?? target;
    const match = pattern.exec(text);
    if (match) found.push({ target, name: match[1], result: match[2] });
  }
  return found;
};

export const reportedTests = (output) =>
  byTarget(output, RESULT).map(({ target, name, result }) => ({ target, name, ok: result !== 'FAILED' }));

// Tests libtest lists (`NAME: test`) that gave no result, per binary: later binaries never started.
export function unreportedTests({ listing, ignored, output }) {
  const LISTED = new RegExp(`^(.+?)${MODE}: test$`);
  const key = ({ target, name }) => `${target}\n${name}`;
  const settled = new Set([...reportedTests(output), ...byTarget(ignored, LISTED)].map(key));
  const missing = new Map();
  for (const entry of byTarget(listing, LISTED)) {
    if (settled.has(key(entry))) continue;
    missing.set(entry.target, [...missing.get(entry.target) ?? [], entry.name]);
  }
  return [...missing].map(([target, names]) => ({ target, names }));
}
