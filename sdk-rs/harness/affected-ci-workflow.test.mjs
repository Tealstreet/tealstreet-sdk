import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { runInNewContext } from 'node:vm';
import { RUST_SCOPE_PATTERNS } from './ci-scope.mjs';

const source = readFileSync(new URL('../../.github/workflows/rust.yml', import.meta.url), 'utf8');
const job = (text, name) => {
  const match = new RegExp(`^  ${name}:\\n([\\s\\S]*?)(?=^  [a-z][a-z0-9-]*:\\n|$(?![\\s\\S]))`, 'm').exec(text);
  assert(match, `missing ${name}`); return match[1];
};

function check(text) {
  assert.match(text, /push:\n    branches: \[master\]/);
  const pushPaths = /^  push:\n    branches: \[master\]\n    paths:\n((?:      - '[^']+'\n)+)/m.exec(text);
  assert(pushPaths, 'push path filter');
  assert.deepEqual([...pushPaths[1].matchAll(/'([^']+)'/g)].map(match => match[1]), [...RUST_SCOPE_PATTERNS]);
  assert.match(text, /^  pull_request:\n    branches: \[master\]\n\n/m);
  assert.match(job(text, 'selection'), /needs: scope\n    if: needs.scope.outputs.relevant == 'true'/);
  assert.match(job(text, 'result').match(/^    needs:.*$/m)[0], /\[scope, selection,/);
  for (const name of ['gate']) {
    const value = job(text, name);
    assert.match(value, /runs-on: ubuntu-latest/);
    assert.doesNotMatch(value, /github\.event_name != 'pull_request'|continue-on-error/);
  }
  const gate = job(text, 'replay');
  assert.match(gate, /needs: \[selection, families, combined\]/);
  assert.doesNotMatch(gate.match(/^    needs:.*$/m)[0], /cpu-|bitget-paired/);
  assert.match(gate, /RUST_REPLAY_CORRECTNESS_ONLY: 'true'/);
  assert.match(gate, /RUST_REPLAY_CI_WASM: sdk-rs\/hosts\/wasm\/pkg\/ci-replay/);
  assert.doesNotMatch(gate, /--runs|RUST_REPLAY_PUBLIC_RUNS|cpu-ci\.mjs|cpu_prepare|cpu_collect/);
  assert.match(gate, /name: Verify complete correctness coverage\n        if: always\(\)/);
  assert.match(gate, /verify-gates\.mjs --suite '\$\{\{ matrix.venue \}\}' --mode correctness/);
  assert.match(gate, /include: \$\{\{ fromJSON\(needs.selection.outputs.replay\) \}\}/);
  assert.match(gate, /name: wasm-family-\$\{\{ matrix.family \}\}/);
  assert.match(gate, /ci-wasm\.mjs --venue.*--verify/);
  assert.match(gate, /name: Credentialed lifecycle runner \(scripted transport only\)\n        if: matrix.venue == 'binance'\n        run: corepack yarn rust:test-live-smoke/);
  assert.doesNotMatch(gate, /rust:build-wasm|rust:test-harness|capability-feature-control/);
  assert.doesNotMatch(text, /ref: \$\{\{ needs.selection.outputs.checkoutSha/);
  const required = job(text, 'result').match(/^    needs:.*$/m)[0];
  assert.match(required, /replay/); assert.doesNotMatch(required, /cpu-|bitget-paired|browser|, gate/);
  // Parallel combined producers must not publish the same immutable artifact.
  assert.match(job(text, 'combined'), /name: browser-wasm-combined/);
  assert.match(job(text, 'replay-consumers'), /name: measured-browser-wasm-combined/);
  assert.doesNotMatch(job(text, 'gate'), /name: browser-wasm-combined/);
  const families = job(text, 'families');
  assert.match(families, /if: needs.selection.outputs.sizeRequired == 'true'/);
  assert.match(families, /family: \$\{\{ fromJSON\(needs.selection.outputs.families\) \}\}/);
  assert.match(families, /rust:build-wasm --venue '\$\{\{ matrix.family \}\}'/);
  assert.match(families, /name: Lint the selected venue family with the pinned toolchain\n        working-directory: sdk-rs\n        run: cargo clippy --locked/);
  assert.doesNotMatch(families, /cargo clippy --manifest-path/);
  assert.match(families, /name: wasm-family-\$\{\{ matrix.family \}\}/);
  assert.match(families, /if-no-files-found: error/);
  assert.match(families, /name: MEXC missing command-feature negative control\n        if: matrix.family == 'mexc'\n        run: corepack yarn -s node sdk-rs\/harness\/capability-feature-control\.mjs/);
  assert(families.indexOf('uses: ./.github/actions/install-binaryen') < families.indexOf('capability-feature-control.mjs'));
  assert(families.indexOf('cargo install wasm-bindgen-cli') < families.indexOf('capability-feature-control.mjs'));
  assert.match(job(text, 'wasm'), /if: needs.selection.outputs.nativeFull == 'true'/);
  assert.match(job(text, 'combined'), /if: needs.selection.outputs.combinedRequired == 'true'/);
  assert.match(job(text, 'combined'), /CHANGED_INTEGRATION_TESTS: \$\{\{ needs.selection.outputs.integrationTests \}\}/);
  assert.match(job(text, 'combined'), /\['scripts\/node-test\.mjs', '--import', 'tsx', \.\.\.tests\]/);
  const native = job(text, 'native');
  // Fail-complete (AGT-24): `--no-fail-fast` joined every native cargo test so one
  // run reports all failures; the selection after it is unchanged.
  assert.match(native, /cargo test --locked --no-fail-fast --workspace/);
  assert.match(native, /python3 scripts\/test-http-plan-feature-modes.py/);
  assert.match(native, /check: mutation-barriers/);
  assert.match(job(text, 'result'), /if: always\(\)/);
  assert.match(job(text, 'result'), /CI_JOB_RESULTS: \$\{\{ toJSON\(needs\) \}\}/);
}

test('PR replay is affected-only and independent; CPU stays on calibrated landing runners', () => check(source));

// Model the GitHub status functions for the actual workflow condition: a failed
// byte ceiling retains an already sealed measurement on a PR only. On master the
// wasm-caps bot would raise a cap from it, so an over-cap family uploads nothing.
function checkSealedFamilyRetention(text) {
  const families = job(text, 'families');
  const seal = /      - name: Seal the selected family build\n([\s\S]*?)(?=      - )/.exec(families)?.[1];
  const upload = /      - name: Retain sealed same-run family build\n([\s\S]*?)(?=\n      - )/.exec(families)?.[1];
  assert(seal && upload, 'seal and upload steps must remain');
  const condition = /        if: (.+)/.exec(upload)?.[1]?.replace(/^\$\{\{\s*|\s*\}\}$/g, '') ?? 'success()';
  const sealId = /        id: (\w+)/.exec(seal)?.[1] ?? 'missing_seal';
  const refs = { pull_request: 'refs/pull/1/merge', push: 'refs/heads/master', workflow_dispatch: 'refs/heads/master' };
  for (const [event, outcome, earlierFailure, cancelled, expected] of [
    ['pull_request', 'success', true, false, true], // PR over-cap: sealed, cap check fails, author keeps the evidence
    ['push', 'success', true, false, false], // master over-cap: stays red with no artifact for the caps bot
    ['workflow_dispatch', 'success', true, false, false],
    ['pull_request', 'success', false, false, true],
    ['push', 'success', false, false, true],
    ['pull_request', 'failure', true, false, false],
    ['pull_request', 'skipped', true, false, false],
    ['push', 'failure', true, false, false],
    ['pull_request', 'success', false, true, false],
    ['push', 'success', false, true, false],
  ]) {
    const actual = runInNewContext(condition, {
      cancelled: () => cancelled,
      success: () => !earlierFailure && !cancelled,
      always: () => true,
      github: { event_name: event, ref: refs[event] },
      steps: { [sealId]: { outcome } },
    });
    assert.equal(actual, expected, `event=${event}, seal=${outcome}, earlierFailure=${earlierFailure}, cancelled=${cancelled}`);
  }
  const sizeStep = /      - name: Check family isolation, every alias and the shipped size\n([\s\S]*?)(?=      - )/.exec(families)?.[1];
  assert(sizeStep);
  assert.doesNotMatch(sizeStep, /continue-on-error|\bif:/);
  assert.match(job(text, 'replay'), /needs\.families\.result == 'success'/);
}

test('an over-cap family retains only its completed seal while size and replay gates stay strict', () => {
  checkSealedFamilyRetention(source);
});

test('sealed-family retention rejects success-only, unsealed, cancelled or master over-cap uploads', () => {
  const guard = "!cancelled() && steps.family_seal.outcome == 'success' && (success() || github.event_name == 'pull_request')";
  assert(source.includes(guard));
  for (const condition of [
    'success()',
    'always()',
    "steps.family_seal.outcome == 'success'",
    // The pre-2026-11-19 guard (aae395f1fa) uploaded master over-cap families too.
    "!cancelled() && steps.family_seal.outcome == 'success'",
  ]) {
    assert.throws(() => checkSealedFamilyRetention(source.replace(guard, condition)), /seal=/);
  }
});


function checkIsolatedTypes(text) {
  const native = job(text, 'native');
  const candle = /- check: candle-cache\n([\s\S]*?)(?=          - check:)/.exec(native)?.[1];
  assert(candle, 'missing isolated candle-cache lane');
  const command = candle.split('\n').find(line => /cargo test .* -p safe-cex-types /.test(line));
  assert(command, 'missing types test command');
  assert.match(command, /SAFE_CEX_TYPESCRIPT_PATH="\$GITHUB_WORKSPACE\/node_modules\/typescript"/);
  assert.match(command, /cargo test --locked --no-fail-fast -p safe-cex-types --tests\s*$/);
  assert.doesNotMatch(command, /--skip|--lib|--workspace/);
  assert.match(candle, /python3 scripts\/check-serde-json-features.py/);
  for (const action of ['actions/setup-node', './.github/actions/prepare-yarn', './.github/actions/install-yarn']) {
    const step = native.split('      - uses: ').find(value => value.startsWith(`${action}@`) || value.startsWith(`${action}\n`));
    assert(step, `missing ${action}`);
    const condition = /\n        if: ([^\n]+)/.exec(step)?.[1];
    assert(condition, `missing ${action} admission`);
    const lanes = [...condition.matchAll(/matrix.check == '([^']+)'/g)].map(match => match[1]);
    assert(lanes.includes('metadata'), `${action} must retain metadata admission`);
    assert(lanes.includes('candle-cache'), `${action} must admit isolated types`);
  }
  assert.equal((native.match(/\n        id: yarn\n/g) ?? []).length, 1, 'one shared Yarn preparation step');
  assert.match(native, /cargo test --locked --no-fail-fast --workspace --exclude safe-cex-candle-cache --exclude safe-cex-num --exclude safe-cex-types/);
}

test('complete types suite retains isolation and dependencies for both native oracle lanes', () => checkIsolatedTypes(source));

test('the released app’s reader checks current server records, with the SDK dependencies installed', () => {
  const native = job(source, 'native');
  const lane = /- check: released-reader\n([\s\S]*?)(?=          - check:)/.exec(native)?.[1];
  assert(lane, 'missing released-reader lane');
  const records = lane.indexOf('cargo run --locked -p safe-cex-native --example account-records -- harness/out/account-records');
  const check = lane.indexOf('node ../scripts/node-test.mjs --import tsx harness/released-reader.check.mjs harness/released-server.check.mjs');
  assert(records >= 0 && check > records, 'records are written before they are read');
  for (const action of ['actions/setup-node', './.github/actions/prepare-yarn', './.github/actions/install-yarn']) {
    const step = native.split('      - uses: ').find(value => value.startsWith(action));
    assert.match(step, /\n        if: [^\n]*matrix\.check == 'released-reader'/, action);
  }
});

test('types suite rejects a skipped audit, library-only selection or missing compiler', () => {
  for (const changed of [
    source.replace('cargo test --locked --no-fail-fast -p safe-cex-types --tests', 'cargo test --locked --no-fail-fast -p safe-cex-types --lib'),
    source.replace('cargo test --locked --no-fail-fast -p safe-cex-types --tests', 'cargo test --locked --no-fail-fast -p safe-cex-types --tests -- --skip position_record'),
    source.replace('SAFE_CEX_TYPESCRIPT_PATH="$GITHUB_WORKSPACE/node_modules/typescript" ', ''),
  ]) assert.throws(() => checkIsolatedTypes(changed));
});

// The workspace test excludes safe-cex-num and its lib run reaches no oracle, so this one line
// is the only CI execution of these TypeScript/lodash parity targets (TEAL-744).
const NUM_PARITY_TARGETS = ['get_key', 'get_key_unknown', 'lodash_case', 'lodash_random', 'order_policy', 'order_policy_market'];

function checkNumParity(text) {
  const native = job(text, 'native');
  const candle = /- check: candle-cache\n([\s\S]*?)(?=          - check:)/.exec(native)?.[1];
  assert(candle, 'missing isolated candle-cache lane');
  const command = candle.split('\n')
    .find(line => !line.trim().startsWith('#') && /cargo test .* -p safe-cex-num .*--test /.test(line));
  assert(command, 'missing num parity test command');
  assert.match(command, /SAFE_CEX_TYPESCRIPT_PATH="\$GITHUB_WORKSPACE\/node_modules\/typescript" cargo test/);
  const targets = [...command.matchAll(/--test (\S+)/g)].map(match => match[1]);
  assert.deepEqual(targets, NUM_PARITY_TARGETS, 'num parity targets');
  assert.match(command, / -- --include-ignored\s*$/);
  assert.doesNotMatch(command, /--skip|--lib|--exact|--ignored(?!\S)/);
  for (const target of NUM_PARITY_TARGETS) {
    readFileSync(new URL(`../safe-cex-num/tests/${target}.rs`, import.meta.url));
  }
}

test('safe-cex-num TypeScript parity oracles run with the compiler install', () => checkNumParity(source));

test('num parity guard rejects a dropped target, missing compiler, filter or ignored opt-out', () => {
  const line = /^.*-p safe-cex-num --test .*$/m.exec(source)[0];
  for (const changed of [
    line.replace(' --test order_policy_market', ''),
    line.replace(' --test get_key ', ' '),
    line.replace('SAFE_CEX_TYPESCRIPT_PATH="$GITHUB_WORKSPACE/node_modules/typescript" ', ''),
    line.replace(' -- --include-ignored', ''),
    line.replace('--include-ignored', '--include-ignored --skip market_order_policy'),
    `              # ${line.trim()}`,
  ]) assert.throws(() => checkNumParity(source.replace(line, changed)), changed);
});

function checkFailComplete(text) {
  const native = job(text, 'native');
  const tests = native.split('\n').filter((line) => /\bcargo test\b/.test(line) && !line.trim().startsWith('#'));
  assert(tests.length > 0, 'native cargo test commands');
  for (const line of tests) assert.match(line, /cargo test --locked --no-fail-fast /, line.trim());
  assert.doesNotMatch(native, /command: .*&&/, 'chained commands stop at the first failure');
  assert.match(native, /CHECK_COMMANDS: \$\{\{ matrix.command \}\}\n        run: node harness\/run-all-checks\.mjs/);
}

test('native checks are fail-complete: no cargo fail-fast, no chains, one summarising runner', () => checkFailComplete(source));

test('fail-complete guard rejects a fail-fast cargo test, a chain or a bare matrix command', () => {
  for (const [before, after] of [
    ['cargo test --locked --no-fail-fast -p safe-cex-num --lib', 'cargo test --locked -p safe-cex-num --lib'],
    ['command: cargo fmt --all --check', 'command: cargo fmt --all --check && cargo fmt --check'],
    ['run: node harness/run-all-checks.mjs', 'run: ${{ matrix.command }}'],
  ]) assert.throws(() => checkFailComplete(source.replace(before, after)), before);
});

test('adding types dependencies must not retire the existing metadata lane', () => {
  const native = job(source, 'native');
  for (const [before, after] of [
    ["matrix.check == 'metadata' || matrix.check == 'candle-cache'", "matrix.check == 'metadata'"],
    ["matrix.check == 'metadata' || matrix.check == 'candle-cache'", "matrix.check == 'candle-cache'"],
  ]) assert.throws(() => checkIsolatedTypes(source.replace(native, native.replaceAll(before, after))));
});

test('the Kraken hosted proof runs after the sealed family upload on selected and full builds', () => {
  const families = job(source, 'families');
  const proof = families.indexOf('name: Prove the shared operation channel through actual Kraken WASM engines');
  assert(proof > families.indexOf('name: Retain sealed same-run family build'));
  const step = families.slice(proof);
  assert.match(step, /if: matrix.family == 'kraken'/);
  assert.match(step, /CARGO_BUILD_JOBS: 4/);
  assert.match(step, /cargo build --locked.*--features hosted-operation-proof/);
  assert.match(step, /RUNNER_TEMP\/hosted-operation-proof/);
  assert.match(step, /node scripts\/node-test\.mjs --test-timeout=10000.*hosted-operation\.integration\.mjs/);
  assert.doesNotMatch(step, /continue-on-error|github\.event_name|pkg\/web/);
});

test('correctness commands cannot receive measurement flags or wait for CPU', () => {
  for (const [before, after] of [
    ["RUST_REPLAY_CORRECTNESS_ONLY: 'true'", "RUST_REPLAY_CORRECTNESS_ONLY: 'false'"],
    ['--mode correctness', '--mode collect'],
    ['needs: [selection, families, combined]', 'needs: [selection, families, combined, cpu-certify]'],
    ["if: needs.selection.outputs.sizeRequired == 'true'", 'if: always()'],
    ['include: ${{ fromJSON(needs.selection.outputs.replay) }}', 'include: []'],
    ['family: ${{ fromJSON(needs.selection.outputs.families) }}', 'family: [bitget]'],
    ['--verify sdk-rs/hosts/wasm/pkg/ci-replay', '--archive sdk-rs/hosts/wasm/pkg/ci-replay'],
    ['run: corepack yarn rust:test-live-smoke', 'run: true'],
  ]) {
    const changed = source.replaceAll(before, after); assert.notEqual(changed, source); assert.throws(() => check(changed));
  }
  assert.throws(() => check(source.replace(job(source, 'replay'), job(source, 'replay').replace('--books', '--runs 9 --books'))));
});
