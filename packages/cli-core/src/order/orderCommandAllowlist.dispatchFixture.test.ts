import { readFileSync, writeFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { describe, expect, it } from 'vitest';
import { classifyOrderCommand } from './orderCommandAllowlist';
import { TEAL_566_FILLED } from './teal566Examples';

// The box's automation dispatch route reads these actions as its wire (TEAL-656 checkbox 3):
// `automation_tests.rs` parses and plans every one. Regenerate with WRITE_DISPATCH_FIXTURE=1.
const FIXTURE = resolve(__dirname, '../../../../sdk-rs/hosts/server/tests/data/automation-dispatch-v1.json');

function current() {
  return {
    examples: TEAL_566_FILLED.map((command) => {
      const classified = classifyOrderCommand(command);
      if (!classified.ok) throw new Error(`${command}: ${classified.refusal.reason}`);
      return { command, actions: classified.actions };
    }),
  };
}

describe('automation dispatch fixture', () => {
  it('records the classifier output the resident runs, for every TEAL-566 example', () => {
    const expected = `${JSON.stringify(current(), null, 2)}\n`;
    if (process.env.WRITE_DISPATCH_FIXTURE === '1') writeFileSync(FIXTURE, expected);
    expect(readFileSync(FIXTURE, 'utf8')).toBe(expected);
  });
});
