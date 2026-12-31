import { EventEmitter } from 'node:events';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { expect, it, vi } from 'vitest';
import { stopOnce } from './broken-pipe';
import { endReplSession, endReplSessionOnClose, isReplExitCommand, setReplSessionStop } from './repl-session-end';

it('waits for the shared stop before exiting, however many ends race it', async () => {
  const steps: string[] = [];
  const exits: number[] = [];
  setReplSessionStop(
    stopOnce(async () => {
      steps.push('stopping');
      await new Promise((resolve) => setTimeout(resolve, 20));
      steps.push('stopped');
    }),
    (code) => void exits.push(code),
  );
  const rl = new EventEmitter();
  let replacing = true;
  endReplSessionOnClose(
    rl,
    () => replacing,
    () => steps.push('goodbye'),
  );
  // Replacing the readline after a watch screen is not an end.
  rl.emit('close');
  expect(steps).toEqual([]);
  replacing = false;
  rl.emit('close');
  await endReplSession();
  expect(steps).toEqual(['goodbye', 'stopping', 'stopped']);
  await vi.waitFor(() => expect(exits).toEqual([0, 0]));
});

it('treats exit and quit as the end, and nothing else', () => {
  expect(isReplExitCommand('exit')).toBe(true);
  expect(isReplExitCommand('quit')).toBe(true);
  expect(isReplExitCommand('exit all')).toBe(false);
  expect(isReplExitCommand('close all')).toBe(false);
});

// Every readline the REPL builds ends the session here, so none exits around the stop again.
it('wires every readline in repl.ts through it, and exits the REPL nowhere else', () => {
  const repl = readFileSync(join(import.meta.dirname, 'repl.ts'), 'utf8');
  const readlines = repl.match(/readline\.createInterface\(/g) ?? [];
  expect(readlines.length).toBeGreaterThan(0);
  expect(repl.match(/endReplSessionOnClose\(/g)).toHaveLength(readlines.length);
  expect(repl).not.toMatch(/command === 'exit'/);
  // The REPL's own exits; `runSingleCommand` and `teardownOneShot` exit one-shot runs.
  const startRepl = repl.slice(
    repl.indexOf('export async function startRepl'),
    repl.indexOf('// Execute a single command and exit'),
  );
  const recreate = repl.slice(repl.indexOf('export function recreateReadline'), repl.indexOf('const sayGoodbyeAndEnd'));
  expect(startRepl).not.toMatch(/process\.exit\(/);
  expect(recreate).not.toMatch(/process\.exit\(/);
});
