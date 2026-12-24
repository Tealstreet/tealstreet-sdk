import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { gzipSync } from 'node:zlib';
import { build } from 'esbuild';
import ts from 'typescript';
import { afterAll, beforeAll, describe, expect, it } from 'vitest';
import type { classifyOrderCommand as Classify } from './orderCommandAllowlist';
import { TEAL_566_FILLED, TEAL_566_PLAIN_SIZE_EXAMPLE } from './teal566Examples';

// Cloudflare's Workers Free limits, the tighter plan: 3 MB compressed script, 10 ms CPU per request.
const WORKER_SCRIPT_LIMIT_BYTES = 3 * 1000 * 1000;
const WORKER_CPU_LIMIT_MS = 10;
// Ours, far inside the Worker's: a jump means the classifier picked up a dependency.
const BUNDLE_BUDGET_BYTES = 16 * 1024;
const PARSES_PER_SAMPLE = 200;
// `splitChain`'s own CLI errors (with `Unterminated … string`): the classifier refuses `(`, `)` and quotes first.
const UNREACHABLE_CLI_PHRASES = ['Unmatched ) in command', 'Unmatched ( in command'];

function stringLiterals(code: string): string[] {
  const literals: string[] = [];
  const visit = (node: ts.Node): void => {
    if (ts.isStringLiteral(node) || ts.isNoSubstitutionTemplateLiteral(node) || ts.isTemplateLiteralToken(node)) {
      literals.push(node.text);
    }
    ts.forEachChild(node, visit);
  };
  visit(ts.createSourceFile('classifier.mjs', code, ts.ScriptTarget.Latest, false, ts.ScriptKind.JS));
  return literals;
}

// The router Worker's build: a neutral platform fails on any Node built-in.
async function bundle(): Promise<string> {
  const result = await build({
    entryPoints: [resolve(__dirname, 'orderCommandAllowlist.ts')],
    bundle: true,
    write: false,
    format: 'esm',
    platform: 'neutral',
    target: 'es2022',
    minify: true,
    logLevel: 'silent',
  });
  return result.outputFiles[0].text;
}

describe('the order-command classifier inside a Worker', () => {
  let code = '';
  let classify: typeof Classify;
  let dir = '';

  beforeAll(async () => {
    code = await bundle();
    dir = mkdtempSync(join(tmpdir(), 'order-command-worker-'));
    const file = join(dir, 'classifier.mjs');
    writeFileSync(file, code);
    ({ classifyOrderCommand: classify } = await import(/* @vite-ignore */ pathToFileURL(file).href));
  });

  afterAll(() => {
    if (dir) rmSync(dir, { recursive: true, force: true });
  });

  it('bundles within the Worker script limit and its own budget', () => {
    const compressed = gzipSync(code).byteLength;
    expect(compressed).toBeLessThan(WORKER_SCRIPT_LIMIT_BYTES);
    expect(code.length, `minified ${code.length} B, gzip ${compressed} B`).toBeLessThan(BUNDLE_BUDGET_BYTES);
  });

  // Hosts word a refusal from its reason: a phrase in the bundle is UI text in the wrong place.
  it('carries no UI text', () => {
    const phrases = stringLiterals(code).filter((text) => /[A-Za-z]{2,}\s+[A-Za-z]{2,}/.test(text));
    expect(phrases).toEqual(UNREACHABLE_CLI_PHRASES);
  });

  it.each(TEAL_566_FILLED)('classifies %s within the CPU limit', (text) => {
    expect(classify(text).ok).toBe(true);
    for (let i = 0; i < 20; i++) classify(text);
    const started = performance.now();
    for (let i = 0; i < PARSES_PER_SAMPLE; i++) classify(text);
    const perParseMs = (performance.now() - started) / PARSES_PER_SAMPLE;
    expect(perParseMs, `${perParseMs.toFixed(4)} ms per parse`).toBeLessThan(WORKER_CPU_LIMIT_MS);
  });

  it('classifies the plain-size example as a typed refusal', () => {
    expect(classify(TEAL_566_PLAIN_SIZE_EXAMPLE)).toEqual({
      ok: false,
      refusal: { reason: 'plainSize', segment: 0, token: '0.01' },
    });
  });
});
