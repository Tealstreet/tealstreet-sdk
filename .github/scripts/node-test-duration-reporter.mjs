// node:test reporter for the 120 s per-test budget (TEAL-544). It sits beside spec,
// times leaf tests only (a parent's duration includes its subtests), and fails the
// run after the last test; like the Vitest reporter it cannot interrupt a hung test.
import { TEST_BUDGET_MS } from './test-duration-reporter.mjs';

export function overBudget(events) {
  const parents = new Set();
  const failures = [];
  for (const { type, data } of events) {
    if (type !== 'test:pass' && type !== 'test:fail') continue;
    const level = `${data.file}\0${data.nesting}`;
    if (data.nesting > 0) parents.add(`${data.file}\0${data.nesting - 1}`);
    if (parents.delete(level) || data.details?.type === 'suite') continue;
    const duration = data.details?.duration_ms;
    if (duration > TEST_BUDGET_MS) failures.push({ file: data.file, name: data.name, durationMs: duration });
  }
  return failures;
}

export function failureMessage({ file, name, durationMs }) {
  return `[test-time-budget] FAIL ${file} > ${name}: ${(durationMs / 1000).toFixed(3)} s. `
    + 'Default-run test exceeded the 120 s test time budget. Keep property-test defaults near 60 s on CI; '
    + 'put full sweeps behind a named *_RUNS env var (see CONTRIBUTING.md).\n';
}

export default async function* nodeTestDurationReporter(source) {
  const events = [];
  for await (const event of source) events.push({ type: event.type, data: event.data });
  const failures = overBudget(events);
  for (const failure of failures) yield failureMessage(failure);
  if (failures.length) process.exitCode = 1;
}
