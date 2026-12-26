import { mkdirSync, writeFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

export const TEST_BUDGET_MS = 120_000;
const reportDirectory = fileURLToPath(new URL('../../.cache/test-durations/', import.meta.url));

export function durationRecord(test, env = process.env) {
  const duration = test.diagnostic()?.duration;
  if (duration === undefined) return;
  const exception = test.meta().testBudget;
  const record = { file: test.module.moduleId, name: test.fullName, durationMs: duration };
  if (exception !== undefined) {
    const { reason, runsEnv } = exception ?? {};
    if (typeof reason !== 'string' || !reason.trim() || typeof runsEnv !== 'string'
      || !/^[A-Z][A-Z0-9_]*_RUNS$/.test(runsEnv)) {
      return { ...record, failure: 'Invalid testBudget metadata: provide a reason and a named *_RUNS variable.' };
    }
    record.exception = { reason, runsEnv };
    const runs = Number(env[runsEnv]);
    if (Number.isSafeInteger(runs) && runs > 0) {
      return { ...record, fullSweep: true };
    }
  }
  if (duration > TEST_BUDGET_MS) {
    record.failure = 'Default-run test exceeded the 120 s test time budget. '
      + 'Keep property-test defaults near 60 s on CI; put full sweeps behind a named *_RUNS env var '
      + 'and explicit testBudget metadata with a reason (see CONTRIBUTING.md).';
  }
  return record;
}

export default class TestDurationReporter {
  records = [];

  onTestCaseResult(test) {
    const record = durationRecord(test);
    if (!record) return;
    this.records.push(record);
    if (record.failure) {
      console.error(`[test-time-budget] FAIL ${record.file} > ${record.name}: ${(record.durationMs / 1000).toFixed(3)} s. ${record.failure}`);
    } else if (record.fullSweep) {
      console.log(`[test-time-budget] FULL SWEEP ${record.name}: ${(record.durationMs / 1000).toFixed(3)} s; ${record.exception.runsEnv}: ${record.exception.reason}`);
    }
  }

  onTestRunEnd() {
    mkdirSync(reportDirectory, { recursive: true });
    writeFileSync(`${reportDirectory}${process.pid}.json`, `${JSON.stringify(this.records, null, 2)}\n`);
    if (this.records.some((record) => record.failure)) process.exitCode = 1;
  }
}
