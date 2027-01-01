import { readFileSync } from 'node:fs';
import { dirname, join, relative, resolve } from 'node:path';
import { describe, expect, it } from 'vitest';

// The router Worker bundles `orderCommandAllowlist.ts` (REALTIME_EVENTS_v1
// §13.5), so its runtime import graph must stay inside these files, none of
// which may import a package, Node, or anything that does.
const ENTRY = resolve(__dirname, 'orderCommandAllowlist.ts');
const ALLOWED = [
  'commands/parseArgs.ts',
  'order/orderCommandAllowlist.ts',
  'order/orderNumber.ts',
  'order/orderTokens.ts',
  'preprocess/tokenize.ts',
];
const SRC = resolve(__dirname, '..');

const runtimeImports = (file: string): string[] => {
  const source = readFileSync(file, 'utf8');
  const specifiers: string[] = [];
  for (const match of source.matchAll(/^\s*(?:import|export)\s+(type\s+)?[^'"]*?from\s+['"]([^'"]+)['"]/gm)) {
    if (!match[1]) specifiers.push(match[2]);
  }
  for (const match of source.matchAll(/\b(?:import|require)\s*\(\s*['"]([^'"]+)['"]/g)) specifiers.push(match[1]);
  for (const match of source.matchAll(/^\s*import\s+['"]([^'"]+)['"]/gm)) specifiers.push(match[1]);
  return specifiers;
};

describe('the order-command allowlist bundles for a Worker', () => {
  it('imports only import-free cli-core modules at runtime', () => {
    const seen = new Set<string>();
    const queue = [ENTRY];
    while (queue.length > 0) {
      const file = queue.pop()!;
      const name = relative(SRC, file);
      if (seen.has(name)) continue;
      seen.add(name);
      for (const specifier of runtimeImports(file)) {
        expect(specifier.startsWith('.'), `${name} imports ${specifier}`).toBe(true);
        queue.push(join(dirname(file), `${specifier}.ts`));
      }
    }
    expect([...seen].sort()).toEqual(ALLOWED);
  });

  it('uses no Node global', () => {
    for (const name of ALLOWED) {
      const source = readFileSync(join(SRC, name), 'utf8');
      expect(source, name).not.toMatch(/\b(process|Buffer|__dirname|require|global)\b\s*[.(]/);
    }
  });
});
