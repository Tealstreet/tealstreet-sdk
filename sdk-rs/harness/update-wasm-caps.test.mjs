import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { readWasmCaps, readWasmCapsShape } from './artifact-census.mjs';
import { collectMeasurements, formatCapsTable, planWasmCaps, serializeWasmCaps } from './update-wasm-caps.mjs';
import { WASM_CAPS_PATH } from './wasm-budget.mjs';

const KiB = 1024;
const SOURCE = 'a'.repeat(40);
const RUN = '123';
const current = () => readWasmCaps(readFileSync(WASM_CAPS_PATH, 'utf8'));
const sha256 = (bytes) => createHash('sha256').update(bytes).digest('hex');

test('a measured module below the floor is raised to measured + 128 KiB, rounded up', () => {
  const caps = current();
  const measured = caps.families.okx - 5;
  const plan = planWasmCaps(caps, [{ name: 'okx', bytes: measured }]);
  assert.equal(plan.changed, true);
  assert.equal(plan.caps.families.okx, Math.ceil((measured + 128 * KiB) / KiB) * KiB);
  assert.deepEqual(plan.rows, [{ name: 'okx', bytes: measured, before: caps.families.okx,
    target: plan.caps.families.okx, after: plan.caps.families.okx, reserve: plan.caps.families.okx - measured }]);
  for (const family of Object.keys(caps.families).filter((name) => name !== 'okx'))
    assert.equal(plan.caps.families[family], caps.families[family], `${family} unmeasured, unchanged`);
});

test('a smaller module never lowers its cap and leaves the file unchanged', () => {
  const caps = current();
  const plan = planWasmCaps(caps, Object.entries(caps.families).map(([name, cap]) => ({ name, bytes: cap - 200 * KiB })));
  assert.equal(plan.changed, false);
  assert.deepEqual(plan.caps, caps);
  assert.ok(plan.rows.every((row) => row.after === row.before && row.target < row.before));
});

test('a module with 32 KiB or more left keeps its cap, and one byte less restores the full reserve', () => {
  const caps = current();
  const at = (left) => planWasmCaps(caps, [{ name: 'okx', bytes: caps.families.okx - left }, { name: 'combined', bytes: caps.combined - left }]);
  for (const left of [128 * KiB - 1, 60 * KiB, 32 * KiB]) assert.equal(at(left).changed, false, `${left} B left`);
  const raised = at(32 * KiB - 1);
  assert.equal(raised.caps.families.okx, caps.families.okx + 97 * KiB);
  assert.equal(raised.caps.combined, caps.combined + 97 * KiB);
  assert.ok(raised.rows.every((row) => row.reserve >= 128 * KiB));
});

test('the combined package follows the same rule', () => {
  const caps = current();
  const plan = planWasmCaps(caps, [{ name: 'combined', bytes: caps.combined }]);
  assert.equal(plan.caps.combined, caps.combined + 128 * KiB);
  assert.equal(planWasmCaps(caps, [{ name: 'combined', bytes: caps.combined - 150 * KiB }]).changed, false);
});

test('unknown or duplicate measurements refuse instead of growing the census', () => {
  const caps = current();
  assert.throws(() => planWasmCaps(caps, [{ name: 'newvenue', bytes: 1 }]), /unknown wasm family: newvenue/);
  assert.throws(() => planWasmCaps(caps, [{ name: 'okx', bytes: 1 }, { name: 'okx', bytes: 2 }]), /duplicate measurement: okx/);
});

test('raises already proposed on the bot branch are kept, never lowered', () => {
  const caps = current();
  const proposed = { ...caps, combined: caps.combined + KiB, families: { ...caps.families, woo: caps.families.woo + 2 * KiB, okx: caps.families.okx - KiB } };
  const plan = planWasmCaps(caps, [{ name: 'bybit', bytes: caps.families.bybit }], [proposed]);
  assert.equal(plan.caps.families.woo, caps.families.woo + 2 * KiB);
  assert.equal(plan.caps.families.okx, caps.families.okx);
  assert.equal(plan.caps.combined, caps.combined + KiB);
  assert.equal(plan.caps.families.bybit, caps.families.bybit + 128 * KiB);
});

test('a bot lease written under the old 10 KiB reserve still merges', () => {
  const caps = current();
  const lease = readWasmCapsShape(serializeWasmCaps({ ...caps, reserveBytes: 10 * KiB, combined: caps.combined + KiB }));
  const plan = planWasmCaps(caps, [], [lease]);
  assert.equal(plan.caps.combined, caps.combined + KiB);
  assert.equal(plan.caps.reserveBytes, 128 * KiB);
});

test('a bot lease from an older census still merges its shared families', () => {
  const caps = current();
  const [dropped, ...kept] = Object.keys(caps.families);
  const families = Object.fromEntries(kept.map((name) => [name, caps.families[name]]));
  const lease = readWasmCapsShape(serializeWasmCaps({ ...caps, families: { ...families, [kept[0]]: families[kept[0]] + KiB, retired: 64 * KiB } }));
  assert.throws(() => readWasmCaps(serializeWasmCaps(lease)), /missing budget venues/);
  const plan = planWasmCaps(caps, [], [lease]);
  assert.equal(plan.caps.families[kept[0]], caps.families[kept[0]] + KiB);
  assert.equal(plan.caps.families[dropped], caps.families[dropped]);
  assert.equal(Object.hasOwn(plan.caps.families, 'retired'), false);
  assert.throws(() => readWasmCapsShape(serializeWasmCaps({ ...lease, reserveBytes: 0 })), /rule 17/);
});

test('serialization is canonical and round-trips through the census reader', () => {
  const caps = current();
  const shuffled = { ...caps, families: Object.fromEntries(Object.entries(caps.families).reverse()) };
  assert.equal(serializeWasmCaps(shuffled), readFileSync(WASM_CAPS_PATH, 'utf8'));
  assert.deepEqual(readWasmCaps(serializeWasmCaps(caps)), caps);
});

test('the table marks raised rows', () => {
  const table = formatCapsTable([{ name: 'okx', bytes: 1, before: 11 * KiB, target: 11 * KiB, after: 11 * KiB, reserve: 11 * KiB - 1 },
    { name: 'woo', bytes: 2 * KiB, before: 11 * KiB, target: 12 * KiB, after: 12 * KiB, reserve: 10 * KiB }]);
  assert.match(table, /^\| module \| measured B/);
  assert.match(table, /\| okx \| 1 \| 11264 \| 11264 \| 11264 \|/);
  assert.match(table, /\| woo \| 2048 \| 11264 \| 12288 \| \*\*12288\*\* \(\+1024\) \| 10240 \|/);
});

function artifactTree(t, families, { webExtra = 0, nodeTamper = false, combined = true } = {}) {
  const root = mkdtempSync(join(tmpdir(), 'wasm-caps-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  for (const [family, size] of Object.entries(families)) {
    const base = join(root, `wasm-family-${family}`);
    const node = Buffer.alloc(size, 1);
    for (const [target, bytes] of [['node', nodeTamper ? Buffer.alloc(size, 2) : node], ['web', Buffer.alloc(size + webExtra, 1)]]) {
      mkdirSync(join(base, target, family), { recursive: true });
      writeFileSync(join(base, target, family, 'safe_cex_wasm_bg.wasm'), bytes);
    }
    mkdirSync(join(base, 'ci-replay'), { recursive: true });
    writeFileSync(join(base, 'ci-replay', 'build.json'), JSON.stringify({ family, sourceHead: SOURCE, runId: RUN, hashes: { 'safe_cex_wasm_bg.wasm': sha256(node) } }));
  }
  if (combined) for (const target of ['node', 'web']) {
    mkdirSync(join(root, 'replay-combined-package', target), { recursive: true });
    writeFileSync(join(root, 'replay-combined-package', target, 'safe_cex_wasm_bg.wasm'), Buffer.alloc(target === 'web' ? 300 : 200));
  }
  return root;
}
const seal = (calls) => ({ directory, venue }) => {
  calls?.push(venue);
  return { metadata: JSON.parse(readFileSync(join(directory, 'build.json'), 'utf8')) };
};

test('measurements validate every sealed family and take the larger of web and Node', (t) => {
  const calls = [];
  const artifacts = artifactTree(t, { okx: 100, woo: 50 }, { webExtra: 7 });
  const measurements = collectMeasurements({ artifacts, root: '.', sourceHead: SOURCE, runId: RUN, validate: seal(calls) });
  assert.deepEqual(calls, ['okx', 'woo']);
  assert.deepEqual(measurements.map(({ name, bytes }) => [name, bytes]), [['combined', 300], ['okx', 107], ['woo', 57]]);
});

test('a Node module that differs from its seal, or a seal from another run, refuses', (t) => {
  assert.throws(() => collectMeasurements({ artifacts: artifactTree(t, { okx: 10 }, { nodeTamper: true }), root: '.', validate: seal() }),
    /okx: Node module differs from its sealed build/);
  const artifacts = artifactTree(t, { okx: 10 });
  assert.throws(() => collectMeasurements({ artifacts, root: '.', sourceHead: 'b'.repeat(40), validate: seal() }), /sealed source differs/);
  assert.throws(() => collectMeasurements({ artifacts, root: '.', runId: '999', validate: seal() }), /sealed run differs/);
});

test('the default validator is validateCiWasm and refuses an unsealed directory', (t) => {
  const artifacts = artifactTree(t, { okx: 10 });
  rmSync(join(artifacts, 'wasm-family-okx', 'ci-replay', 'build.json'));
  assert.throws(() => collectMeasurements({ artifacts, root: '.' }), /ENOENT|build\.json/);
});

test('stray directories and combined-only downloads refuse', (t) => {
  const stray = artifactTree(t, { okx: 10 });
  mkdirSync(join(stray, 'something-else'));
  assert.throws(() => collectMeasurements({ artifacts: stray, root: '.', validate: seal() }), /unexpected artifact directory/);
  assert.throws(() => collectMeasurements({ artifacts: artifactTree(t, {}), root: '.', validate: seal() }), /no sealed family artifacts/);
});

test('the bot workflow measures master Rust runs, pushes only changed caps and dispatches their checks', () => {
  const workflow = readFileSync(new URL('../../.github/workflows/wasm-caps.yml', import.meta.url), 'utf8');
  const rust = readFileSync(new URL('../../.github/workflows/rust.yml', import.meta.url), 'utf8');
  assert.match(rust, /^name: Rust SDK$/m);
  assert.match(workflow, /workflow_run:\n\s+workflows: \[Rust SDK\]\n\s+types: \[completed\]\n\s+branches: \[master\]/);
  assert.match(workflow, /github\.event\.workflow_run\.event == 'push'/);
  // Artifact names must match what rust.yml uploads.
  assert.match(rust, /name: wasm-family-\$\{\{ matrix\.family \}\}/);
  assert.match(rust, /name: replay-combined-package/);
  assert.match(workflow, /pattern: wasm-family-\*/);
  // A single-artifact download extracts flat, so the combined package needs its own named directory (#3689).
  assert.match(workflow, /name: replay-combined-package\n\s+path: \$\{\{ runner\.temp \}\}\/wasm-caps\/replay-combined-package\n/);
  assert.match(workflow, /run-id: \$\{\{ github\.event\.workflow_run\.id \}\}/);
  assert.match(workflow, /node sdk-rs\/harness\/update-wasm-caps\.mjs[\s\S]*--root measured[\s\S]*--source-head "\$MEASURED_SHA" --run-id "\$MEASURED_RUN"/);
  assert.match(workflow, /ref: \$\{\{ github\.event\.workflow_run\.head_sha \}\}\n\s+path: measured/);
  assert.match(workflow, /chore\(wasm\): restore rule-17 reserve/);
  assert.match(workflow, /git commit [^\n]*\n[^\n]*Measured by Rust SDK run \$RUN_URL[^\n]*-- sdk-rs\/harness\/wasm-caps\.json/);
  // Actions may not create or approve PRs in this repo (coordinator, #3686): push the bot branch only.
  assert.match(workflow, /BOT_BRANCH: bot\/wasm-caps/);
  const pushes = [...workflow.matchAll(/^\s*git push\b.*$/gm)].map(([line]) => line.trim());
  assert.deepEqual(pushes, ['git push --force-with-lease="refs/heads/$BOT_BRANCH:${BOT_LEASE:-}" origin "HEAD:refs/heads/$BOT_BRANCH"']);
  assert.match(workflow, />> "\$GITHUB_STEP_SUMMARY"/);
  assert.doesNotMatch(workflow, /\bgh\s+pr\b|pulls|pull-requests:/, 'no PR API and no PR permission');
  // A bot push queues the PR's runs as action_required; they shadow dispatched checks, so the job approves them (#3690 at 16b8c590).
  const ghCalls = [...workflow.matchAll(/\bgh\s+(?:run|api|workflow)\b[^\n]*/g)].map(([call]) => call.trim());
  assert.deepEqual(ghCalls, [
    'gh run list --branch "$BOT_BRANCH" --commit "$head" --event pull_request \\',
    'gh run list --branch "$BOT_BRANCH" --commit "$head" --event pull_request \\',
    'gh api --method POST "repos/$GITHUB_REPOSITORY/actions/runs/$run/approve"',
  ]);
  assert.doesNotMatch(workflow, /gh workflow run/, 'dispatched runs are shadowed by the queued PR runs');
  assert.match(workflow, /if: env\.PUSHED == 'true'/);
  // Only a bot head equal to current master plus these caps skips the push, so an open PR's
  // head stays put; matching caps on a stale master base still repush (#3737 conflicted).
  assert.match(workflow, /BOT_TREE=\$\(git rev-parse 'FETCH_HEAD\^\{tree\}'\)/);
  assert.match(workflow, /git commit [\s\S]*\[ "\$\(git rev-parse 'HEAD\^\{tree\}'\)" = "\$\{BOT_TREE:-\}" \][\s\S]*exit 0[\s\S]*git push/);
  assert.doesNotMatch(workflow, /cmp -s/);
  assert.match(workflow, /permissions:\n\s+contents: write\n(\s+#[^\n]*\n)?\s+actions: write\n\n/);
  assert.doesNotMatch(workflow, /secrets\./, 'GITHUB_TOKEN only');
  for (const [, action] of workflow.matchAll(/uses: ([^@\s]+)@/g)) assert.match(action, /^actions\//, 'GitHub-owned actions only');
});
