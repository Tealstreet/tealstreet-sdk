import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { appendFileSync, copyFileSync, lstatSync, mkdirSync, readdirSync, readFileSync, unlinkSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { publicLine } from './nx-command.mjs';

// The beta WASM of an SDK PR, built in jobs that never hold NX, so its files may be cached and shared.
// `select` runs beside NX and names the public commits that give the candidate's Rust tree; the rest run without NX.
export const GROUPS = 4;
const INPUTS = ['packages/safe-cex/src/exchange-display-policy.json', 'sdk-rs'];
const digest = (bytes) => createHash('sha256').update(bytes).digest('hex');
const isSha = (value) => /^[a-f0-9]{40}$/.test(value ?? '');
const git = (cwd, args) => {
  const child = spawnSync('git', args, { cwd, encoding: 'utf8', maxBuffer: 64 * 1024 * 1024 });
  if (child.error || child.status !== 0) throw new Error(`git ${args[0]} failed: ${child.stderr?.trim() || child.error?.message}`);
  return child.stdout.trim();
};
export const wasmToolchain = (bindgen) => ({ wasmBindgen: bindgen, wasmOpt: 'required', profile: 'release', target: 'wasm32-unknown-unknown' });

const load = (root, path) => import(pathToFileURL(resolve(root, path)).href);

export async function planWasm(root) {
  const pin = JSON.parse(readFileSync(join(root, 'scripts/rust-beta-wasm.pin.json'), 'utf8'));
  const { betaVenueFamilies: families } = await load(root, 'sdk-rs/hosts/wasm/js/beta-venues.mjs');
  const { betaWasmInputs } = await load(root, 'sdk-rs/harness/beta-wasm-inputs.mjs');
  const { validatePin } = await load(root, 'scripts/fetch-rust-beta-wasm.mjs');
  // A malformed published pin is an error, never a reason to select a fallback.
  const publishedFamilies = Object.keys(pin.families ?? {});
  if (!publishedFamilies.length) throw new Error('Published pin has no beta families');
  validatePin(pin, publishedFamilies, pin.inputs);
  const workflow = readFileSync(join(root, 'mirrors/tealstreet-sdk/.github/workflows/rust.yml'), 'utf8');
  const versions = [...workflow.matchAll(/WASM_BINDGEN_VERSION:\s*([\d.]+)/g)].map((m) => m[1]);
  if (!versions.length || new Set(versions).size !== 1) throw new Error('Missing or conflicting wasm-bindgen pin');
  const inputs = betaWasmInputs(root, wasmToolchain(versions[0]));
  const mode = inputs.fingerprint === pin.inputs.fingerprint ? 'published' : 'candidate';
  if (mode === 'published') validatePin(pin, families, inputs);
  return { mode, inputs, families, pin, bindgen: versions[0] };
}

const inputTrees = (root, ref) => git(root, ['ls-tree', ref, '--', ...INPUTS]);

// The PR's delta put on `onto`, as the NX overlay does; null where it conflicts.
export function candidateTree(sdk, { onto, ancestor, head }) {
  for (const value of [onto, ancestor, head]) if (!isSha(value)) throw new Error('Expected an immutable full Git SHA');
  const merge = spawnSync('git', ['merge-tree', '--write-tree', '--no-messages', `--merge-base=${ancestor}`, onto, head], { cwd: sdk, encoding: 'utf8' });
  if (merge.status === 1) return null;
  const tree = merge.stdout?.trim().split('\n')[0];
  if (merge.status !== 0 || !isSha(tree)) throw new Error(`SDK merge failed: ${merge.stderr?.trim()}`);
  return tree;
}

// Equal Git trees mean equal bytes, so a build of these public commits holds nothing of NX's.
export function publicSource({ sdk, nx, sdkBase, head }) {
  const wanted = inputTrees(nx, 'HEAD');
  if (wanted.split('\n').length !== INPUTS.length) throw new Error('NX candidate lacks a WASM input');
  const ancestor = git(sdk, ['merge-base', sdkBase, head]);
  const imported = git(nx, ['log', '-1', '--first-parent', '--format=%(trailers:key=SdkMirror-RevId,valueonly)', '--grep=^SdkMirror-RevId: ', 'HEAD'])
    .split('\n').map((line) => line.trim()).find(isSha);
  for (const onto of new Set([sdkBase, imported])) {
    if (!onto || spawnSync('git', ['cat-file', '-e', `${onto}^{commit}`], { cwd: sdk }).status !== 0) continue;
    const tree = candidateTree(sdk, { onto, ancestor, head });
    if (tree && inputTrees(sdk, tree) === wanted) return { onto, ancestor };
  }
  return null;
}

export const familyGroups = (families) => Array.from({ length: Math.min(GROUPS, families.length) },
  (_, index) => families.filter((_family, at) => at % GROUPS === index).join(' '));

const familyName = (family) => {
  if (!/^[a-z][a-z0-9]*$/.test(family)) throw new Error('Invalid beta family name');
  return family;
};

// Refuses anything but the asked families, each whole and built from these exact inputs.
export function verifyShared(directory, families, fingerprint) {
  const expected = families.flatMap((family) => [familyName(family), `${family}.json`]).sort();
  if (!families.length || JSON.stringify(readdirSync(directory).sort()) !== JSON.stringify(expected)) {
    throw new Error('Shared WASM families differ from the plan');
  }
  for (const family of families) {
    const record = JSON.parse(readFileSync(join(directory, `${family}.json`), 'utf8'));
    if (record.fingerprint !== fingerprint) throw new Error(`Shared WASM ${family} was built from other inputs`);
    const entries = readdirSync(join(directory, family)).sort();
    if (!['safe_cex_wasm.js', 'safe_cex_wasm_bg.wasm'].every((name) => entries.includes(name)) ||
        JSON.stringify(entries) !== JSON.stringify(Object.keys(record.hashes).sort())) {
      throw new Error(`Shared WASM ${family} is incomplete`);
    }
    for (const name of entries) {
      const file = join(directory, family, name);
      if (!lstatSync(file).isFile() || digest(readFileSync(file)) !== record.hashes[name]) throw new Error(`Shared WASM ${family} changed`);
    }
  }
}

export function installShared(root, directory, families, fingerprint) {
  verifyShared(directory, families, fingerprint);
  for (const family of families) {
    const target = join(root, 'sdk-rs/hosts/wasm/pkg/web', family);
    mkdirSync(target, { recursive: true });
    for (const name of readdirSync(join(directory, family))) copyFileSync(join(directory, family, name), join(target, name));
  }
}

export async function checkoutSource(sdk, { onto, ancestor, head, bindgen, fingerprint }) {
  const tree = candidateTree(sdk, { onto, ancestor, head });
  if (!tree) throw new Error('The selected SDK commits conflict');
  git(sdk, ['read-tree', '--reset', '-u', tree]);
  const { betaWasmInputs } = await load(sdk, 'sdk-rs/harness/beta-wasm-inputs.mjs');
  const actual = betaWasmInputs(sdk, wasmToolchain(bindgen)).fingerprint;
  if (actual !== fingerprint) throw new Error(`Public SDK inputs ${actual} are not the candidate's ${fingerprint}`);
}

// The same per-family command as the beta release and NX's candidate builder; the web build reads pkg/web alone.
export function buildFamilies(sdk, directory, families, fingerprint) {
  const built = join(sdk, 'sdk-rs/hosts/wasm/pkg/web');
  mkdirSync(directory, { recursive: true });
  for (const family of families) {
    const child = spawnSync('bash', ['sdk-rs/harness/build.sh', '--venue', familyName(family)],
      { cwd: sdk, stdio: 'inherit', env: { ...process.env, CARGO_BUILD_JOBS: '4', SAFE_CEX_WASM_OPT: 'required' } });
    if (child.error || child.status !== 0) throw new Error(`WASM build failed for ${family} (${child.error?.code ?? child.status ?? child.signal})`);
    const hashes = {};
    mkdirSync(join(directory, family), { recursive: true });
    for (const entry of readdirSync(built, { withFileTypes: true })) {
      if (!entry.isFile()) continue;
      hashes[entry.name] = digest(readFileSync(join(built, entry.name)));
      copyFileSync(join(built, entry.name), join(directory, family, entry.name));
      unlinkSync(join(built, entry.name));
    }
    writeFileSync(join(directory, `${family}.json`), `${JSON.stringify({ fingerprint, hashes })}\n`);
  }
  verifyShared(directory, families, fingerprint);
}

async function select(sdk, nx, sdkBase, head) {
  const plan = await planWasm(nx);
  const found = plan.mode === 'candidate' ? publicSource({ sdk, nx, sdkBase, head }) : null;
  const source = plan.mode === 'published' ? 'published' : found ? 'shared' : 'private';
  // Only the shared build needs the inputs hash and the families.
  const { fingerprint } = plan.inputs;
  const line = `NX beta WASM: ${source}${found ? `, inputs ${fingerprint}, public SDK ${head} on ${found.onto}` : ''}`;
  console.log(line);
  if (process.env.GITHUB_STEP_SUMMARY) appendFileSync(process.env.GITHUB_STEP_SUMMARY, `${line}\n`);
  const outputs = { source, bindgen: plan.bindgen, ...(found && { fingerprint, onto: found.onto, ancestor: found.ancestor,
    groups: JSON.stringify(familyGroups(plan.families)) }) };
  appendFileSync(process.env.GITHUB_OUTPUT, Object.entries(outputs).map(([name, value]) => `${name}=${value}\n`).join(''));
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? '').href) {
  try {
    const [command, ...args] = process.argv.slice(2);
    const { ONTO: onto, ANCESTOR: ancestor, SDK_HEAD: head, WASM_BINDGEN_VERSION: bindgen, FINGERPRINT: fingerprint } = process.env;
    const families = (process.env.FAMILIES ?? '').split(' ').filter(Boolean);
    if (command === 'select') await select(resolve(args[0]), resolve(args[1]), args[2], head);
    else if (command === 'source') await checkoutSource(resolve(args[0]), { onto, ancestor, head, bindgen, fingerprint });
    else if (command === 'build') buildFamilies(resolve(args[0]), resolve(args[1]), families, fingerprint);
    else if (command === 'verify') verifyShared(resolve(args[0]), families, fingerprint);
    else throw new Error('Unknown NX WASM command');
  } catch (error) {
    for (const line of error.message.split('\n')) console.error(publicLine(line));
    process.exitCode = 1;
  }
}
