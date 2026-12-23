import type { Family } from './families';

import { writeSync } from 'node:fs';
import { CORE_FAMILIES } from './families';
import { AMEND_FAMILIES } from './amendFamilies';
import { autoStopDifference, drawsAutoStop } from './autoStopInvariance';
import { CLI_FAMILIES } from './cliFamilies';
import { LEAF_FAMILIES } from './leafFamilies';
import { RESERVATION_FAMILIES } from './reservationFamilies';
import { rngOf } from './generate';

/**
 * The TypeScript side of the enforced-risk parity suite: draws every family's cases from a fixed seed,
 * runs the TS oracle on each and writes one JSON line per case to stdout for `tests/parity.rs`.
 * Nothing it prints is committed. Non-finite numbers travel as `{"$f": "Infinity" | "-Infinity" | "NaN"}`.
 * `ENFORCED_RISK_PARITY_SCALE` multiplies every family's case count; `ENFORCED_RISK_PARITY_SEED` moves the draw.
 */

const FAMILIES: Record<string, Family> = {
  ...LEAF_FAMILIES,
  ...CORE_FAMILIES,
  ...AMEND_FAMILIES,
  ...RESERVATION_FAMILIES,
  ...CLI_FAMILIES,
};

const scale = Number(process.env.ENFORCED_RISK_PARITY_SCALE ?? '1');
const seed = Number(process.env.ENFORCED_RISK_PARITY_SEED ?? '657');
const only = process.env.ENFORCED_RISK_PARITY_ONLY?.split(',').filter(Boolean);

const encode = (value: unknown) =>
  JSON.stringify(value, (_key, v: unknown) => (typeof v === 'number' && !Number.isFinite(v) ? { $f: String(v) } : v));

const hash = (text: string) => {
  let h = 2166136261;
  for (let i = 0; i < text.length; i += 1) h = Math.imul(h ^ text.charCodeAt(i), 16777619);
  return h >>> 0;
};

const write = (line: string) => {
  const bytes = Buffer.from(`${line}\n`);
  let offset = 0;
  while (offset < bytes.length) {
    try {
      offset += writeSync(1, bytes, offset);
    } catch (error) {
      // a full non-blocking pipe: the reader drains it, so try again
      if ((error as NodeJS.ErrnoException).code !== 'EAGAIN') throw error;
    }
  }
};

const autoStopFailures: string[] = [];
let autoStopCases = 0;

for (const [family, { cases, input, run }] of Object.entries(FAMILIES)) {
  if (only && !only.includes(family)) continue;
  const count = Math.max(1, Math.round(cases * scale));
  for (let i = 0; i < count; i += 1) {
    const rng = rngOf(hash(`${seed}:${family}:${i}`));
    const drawn = input(rng);
    const text = encode(drawn);
    // the oracle reads the case back from its own encoding, so both sides see the same input
    const decoded = JSON.parse(text, (_key, v: unknown) =>
      v !== null && typeof v === 'object' && Object.keys(v).length === 1 && '$f' in v
        ? Number((v as { $f: string }).$f)
        : v,
    );
    let output: unknown;
    try {
      output = run(decoded as never);
    } catch {
      output = { $error: true };
    }
    if (drawsAutoStop(decoded)) {
      autoStopCases += 1;
      const difference = autoStopDifference(decoded, output, run);
      if (difference) autoStopFailures.push(`${family}#${i}: autoStopLoss ${difference}\n  input: ${text}`);
    }
    write(`{"family":${JSON.stringify(family)},"id":${i},"input":${text},"output":${encode(output ?? null)}}`);
  }
}

if (autoStopFailures.length > 0) {
  console.error(autoStopFailures.slice(0, 5).join('\n'));
  console.error(`autoStopLoss: ${autoStopFailures.length} of ${autoStopCases} cases differ`);
  process.exitCode = 1;
}
