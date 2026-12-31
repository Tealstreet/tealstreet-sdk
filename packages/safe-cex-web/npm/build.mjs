// Packs the browser COSIGNED client: node build.mjs [--newest-wasm | --release <x.y.z>]
// Writes dist/package (what npm packs) and dist/*.tgz. Only --release makes one npm would accept.
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import {
  appendFileSync,
  cpSync,
  existsSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from 'node:fs';
import { builtinModules } from 'node:module';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';

import { build } from 'esbuild';

import { betaWasmInputs } from '../../../sdk-rs/harness/beta-wasm-inputs.mjs';
import { betaVenueFamilies } from '../../../sdk-rs/hosts/wasm/js/beta-venues.mjs';
import { checkPack } from './check-pack.mjs';

/** The venues in the package. Each adds one subpath, `<package>/<family>`, and one wasm file. */
export const VENUES = ['hyperliquid'];

const HERE = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(HERE, '../../..');
const DIST = path.join(HERE, 'dist');
const OUT = path.join(DIST, 'package');
const METAFILE = path.join(DIST, 'metafile.json');
/** Venues with more to offer than their engine: `src/<family>.ts` goes into their subpath too. */
const WITH_EXTRAS = VENUES.filter((family) => existsSync(path.join(HERE, `src/${family}.ts`)));
const SDK = 'Tealstreet/tealstreet-sdk';
const { values: args } = parseArgs({
  options: { 'newest-wasm': { type: 'boolean', default: false }, release: { type: 'string' } },
});
if (args.release !== undefined && !/^\d+\.\d+\.\d+$/.test(args.release))
  throw new Error(`The release version must be X.Y.Z, got ${args.release}`);
if (args.release && args['newest-wasm']) throw new Error('A release takes the wasm built from its own commit');
const run = (command, argv, options = {}) =>
  execFileSync(command, argv, { cwd: ROOT, stdio: ['ignore', 'pipe', 'inherit'], encoding: 'utf8', ...options });

async function download(url) {
  const response = await fetch(url, { signal: AbortSignal.timeout(60_000) });
  if (!response.ok) throw new Error(`${url} returned HTTP ${response.status}`);
  return Buffer.from(await response.arrayBuffer());
}

/** The certified release built from exactly this checkout's engine sources. */
async function wasmRelease() {
  const token = process.env.GH_TOKEN;
  if (!token) throw new Error('GH_TOKEN is required to look up wasm releases');
  if (args['newest-wasm']) {
    const response = await fetch(`https://api.github.com/repos/${SDK}/releases?per_page=30`, {
      headers: { Authorization: `Bearer ${token}` },
      signal: AbortSignal.timeout(60_000),
    });
    if (!response.ok) throw new Error(`Listing releases returned HTTP ${response.status}`);
    const newest = (await response.json()).find((release) => /^rust-beta-wasm-[0-9a-f]{11}$/.test(release.tag_name));
    if (!newest) throw new Error('No rust-beta-wasm release found');
    return newest.tag_name;
  }
  const { fingerprint } = betaWasmInputs(ROOT, {
    // The toolchain rust-beta-wasm-release.yml builds and fingerprints with.
    wasmBindgen: '0.2.129',
    wasmOpt: 'required',
    profile: 'release',
    target: 'wasm32-unknown-unknown',
  });
  const guard = 'sdk-rs/harness/beta-wasm-release-guard.mjs';
  const tag = run('node', [guard, 'published', SDK, fingerprint]).trim();
  if (!tag)
    throw new Error(`No wasm release matches this checkout (${fingerprint}). Wait for it, or test --newest-wasm`);
  return tag;
}

async function fetchWasm(tag) {
  const base = `https://github.com/${SDK}/releases/download/${tag}`;
  const pin = JSON.parse(await download(`${base}/rust-beta-wasm.pin.json`));
  if (pin.tag !== tag) throw new Error(`The pin of ${tag} names ${pin.tag}`);
  await Promise.all(
    VENUES.map(async (family) => {
      if (!betaVenueFamilies.includes(family)) throw new Error(`${family} is not a released wasm family`);
      mkdirSync(path.join(OUT, 'wasm', family), { recursive: true });
      for (const file of ['safe_cex_wasm.js', 'safe_cex_wasm_bg.wasm']) {
        const bytes = await download(`${base}/beta-wasm-${family}-${file}`);
        if (createHash('sha256').update(bytes).digest('hex') !== pin.families[family].files[file])
          throw new Error(`${family}/${file} does not match the pin of ${tag}`);
        writeFileSync(path.join(OUT, 'wasm', family, file), bytes);
      }
    }),
  );
}

const packaging = {
  name: 'packaging',
  setup(pluginBuild) {
    // Only venues the app imports may load, so the all-venue loader is replaced.
    pluginBuild.onResolve({ filter: /^@tealstreet\/safe-cex-wasm\/engine(\/web)?$/ }, () => ({
      path: path.join(HERE, 'src/engine.ts'),
    }));
    // Imported while loading by JWT and hash helpers, which subclass it.
    pluginBuild.onResolve({ filter: /^stream$/ }, ({ resolveDir, kind }) =>
      pluginBuild.resolve('readable-stream', { resolveDir, kind }),
    );
    // Other Node built-ins are reached only by server and other venues' code.
    pluginBuild.onResolve({ filter: /^(node:)?[a-z_]+$/ }, ({ path: name, kind }) =>
      kind !== 'entry-point' && ['crypto', 'fs', 'path', 'module'].includes(name.replace('node:', ''))
        ? { path: name, namespace: 'node-builtin' }
        : undefined,
    );
    pluginBuild.onLoad({ filter: /.*/, namespace: 'node-builtin' }, () => ({ contents: 'module.exports = {}' }));
    // safe-cex's index only re-exports, so the helpers this client never uses can drop out.
    pluginBuild.onResolve({ filter: /^\./ }, async ({ path: name, pluginData, importer, resolveDir, kind }) => {
      if (pluginData?.resolved || importer !== path.join(ROOT, 'packages/safe-cex/src/index.ts')) return undefined;
      const found = await pluginBuild.resolve(name, { importer, resolveDir, kind, pluginData: { resolved: true } });
      return { ...found, sideEffects: false };
    });
  },
};

async function bundle() {
  const { metafile } = await build({
    absWorkingDir: HERE,
    entryPoints: ['index', ...WITH_EXTRAS].map((name) => `src/${name}.ts`),
    outdir: OUT,
    chunkNames: 'chunks/[name]-[hash]',
    bundle: true,
    splitting: true,
    minify: true,
    format: 'esm',
    platform: 'browser',
    target: 'es2022',
    metafile: true,
    legalComments: 'none', // THIRD_PARTY_LICENSES.md carries them
    logOverride: { 'tsconfig.json': 'silent' },
    inject: ['src/nodeGlobals.ts'],
    define: { 'process.env.NODE_ENV': '"production"' },
    plugins: [packaging],
  });
  const builtin = Object.values(metafile.outputs)
    .flatMap(({ imports }) => imports)
    .find(({ path: name, external }) => external || builtinModules.includes(name));
  if (builtin) throw new Error(`The bundle still imports ${builtin.path}`);
  for (const family of WITH_EXTRAS) checkNoEngine(metafile, `${family}.js`);
  writeFileSync(METAFILE, JSON.stringify(metafile));
}

/** Every exchange class builds on it, so it stands for the engine's code. */
const ENGINE = 'safe-cex/src/exchanges/base.ts';

/** A page may import a venue long before it needs the engine, so nothing that loads at once may hold it. */
function checkNoEngine({ outputs }, entry) {
  const holdsEngine = (name) => Object.keys(outputs[name].inputs).some((input) => input.endsWith(ENGINE));
  if (!Object.keys(outputs).some(holdsEngine))
    throw new Error(`${ENGINE} is not in the bundle: name the engine's file here`);
  const loaded = new Set([Object.keys(outputs).find((name) => path.basename(name) === entry)]);
  // A set also visits what is added on the way.
  for (const name of loaded)
    for (const { path: next, kind } of outputs[name].imports) if (kind === 'import-statement') loaded.add(next);
  if ([...loaded].some(holdsEngine)) throw new Error(`${entry} loads the engine at once`);
}

function types(name) {
  run('node_modules/.bin/dts-bundle-generator', [
    '--silent',
    '--no-check',
    '--no-banner',
    '--export-referenced-types=false',
    '--external-inlines=axios',
    '--external-inlines=tiny-emitter',
    `--project=${path.join(HERE, 'tsconfig.json')}`,
    `--out-file=${path.join(OUT, `${name}.d.ts`)}`,
    path.join(HERE, `src/${name}.ts`),
  ]);
  // A renamed re-export comes out as an alias of itself, a page has no Node types, and
  // our ticket numbers mean nothing outside.
  const file = path.join(OUT, `${name}.d.ts`);
  const text = readFileSync(file, 'utf8')
    .replace(/^type (\S+) = \1;\n/gm, '')
    .replaceAll('NodeJS.Timeout', 'ReturnType<typeof setTimeout>')
    .replace(/ \((TEAL|AGT)-\d+\)/g, '');
  writeFileSync(file, text);
}

/** Added to what `src/<family>.ts` exports, if the venue has that. */
function venueEntries() {
  for (const family of VENUES) {
    appendFileSync(
      path.join(OUT, `${family}.js`),
      `export const ${family} = { family: '${family}', load: () => import('./wasm/${family}/safe_cex_wasm.js') };\n`,
    );
    appendFileSync(
      path.join(OUT, `${family}.d.ts`),
      `import type { CosignedVenue } from './index.js';\n\nexport declare const ${family}: CosignedVenue;\n`,
    );
  }
}

function manifest(wasmRelease) {
  const entry = (name) => ({ types: `./${name}.d.ts`, default: `./${name}.js` });
  const source = JSON.parse(readFileSync(path.join(HERE, 'package.json'), 'utf8'));
  if (args.release) {
    source.version = args.release;
    delete source.private;
  }
  const exports = { '.': entry('index') };
  for (const family of VENUES) exports[`./${family}`] = entry(family);
  writeFileSync(path.join(OUT, 'package.json'), `${JSON.stringify({ ...source, exports, wasmRelease }, null, 2)}\n`);
  for (const file of ['README.md', 'LICENSE']) cpSync(path.join(HERE, file), path.join(OUT, file));
}

function licences() {
  run('node', [
    'packages/exchange-mcp/scripts/third-party-licenses.mjs',
    `--metafile=${METAFILE}`,
    `--base=${HERE}`,
    `--output=${path.join(OUT, 'THIRD_PARTY_LICENSES.md')}`,
    // index.d.ts declares this class; the bundled code does not use it.
    '--header=packages/data-structures/src/RingBuffer.ts',
  ]);
}

rmSync(DIST, { recursive: true, force: true });
mkdirSync(OUT, { recursive: true });
const tag = await wasmRelease();
await Promise.all([fetchWasm(tag), bundle()]);
for (const name of ['index', ...WITH_EXTRAS]) types(name);
venueEntries();
manifest(tag);
licences();
run('npm', ['pack', '--silent', `--pack-destination=${DIST}`, OUT]);
const tarball = path.join(
  DIST,
  readdirSync(DIST).find((name) => name.endsWith('.tgz')),
);
checkPack(tarball, VENUES, args.release);
console.log(`wasm: ${tag}\n${tarball}`);
