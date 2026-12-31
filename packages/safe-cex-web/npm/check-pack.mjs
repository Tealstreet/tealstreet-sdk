// Lists a packed tarball and refuses anything that should not be public.
import { execFileSync } from 'node:child_process';
import { statSync } from 'node:fs';

const tar = (argv, encoding) => execFileSync('tar', argv, { encoding, maxBuffer: 64 * 1024 * 1024 });

const FORBIDDEN = [
  ['a source map', /sourceMappingURL=/],
  ['a private key block', /-----BEGIN [A-Z ]*PRIVATE KEY-----\\?n?[A-Za-z0-9+/]{16}/],
  ['a credential', /\b(gh[pousr]_[A-Za-z0-9]{36}|npm_[A-Za-z0-9]{36}|AKIA[0-9A-Z]{16}|eyJhbGciOi[\w-]+\.[\w-]+\.[\w-]+)/],
  [
    'a private network address',
    /(?<![\d.])(10\.\d{1,3}|192\.168|172\.(1[6-9]|2\d|3[01])|100\.(6[4-9]|[7-9]\d|1[01]\d|12[0-7]))\.\d{1,3}\.\d{1,3}(?![\d.])/,
  ],
  ['a private host', /\b[a-z0-9-]+\.(ts\.net|internal|svc\.cluster\.local)\b/],
  ['a deployment host', /\b[a-z0-9-]+\.(workers\.dev|vercel\.app|pages\.dev)\b/],
  ['a home directory', /(\/Users\/|\/home\/(?!runner\/\.cargo\/registry\/))[a-z]/],
];
const INTERNAL_IMPORT = /(from|import|require)\s*\(?\s*["']@tealstreet\//;

/** `release` is the version of a tarball meant for npm; any other must be one npm refuses. */
export function checkPack(tarball, venues, release) {
  const files = tar(['-tzf', tarball], 'utf8').trim().split('\n').map((name) => name.replace(/^package\//, '')).sort();
  const expected = new Set([
    ...['LICENSE', 'README.md', 'THIRD_PARTY_LICENSES.md', 'index.d.ts', 'index.js', 'package.json'],
    ...venues.flatMap((family) => [
      `${family}.d.ts`,
      `${family}.js`,
      `wasm/${family}/safe_cex_wasm.js`,
      `wasm/${family}/safe_cex_wasm_bg.wasm`,
    ]),
  ]);
  const problems = [];
  for (const file of files)
    if (!expected.has(file) && !/^chunks\/[\w.-]+-[A-Z0-9]{8}\.js$/.test(file)) problems.push(`unexpected file ${file}`);
  for (const file of expected) if (!files.includes(file)) problems.push(`missing file ${file}`);

  let unpacked = 0;
  for (const file of files) {
    const bytes = tar(['-xzOf', tarball, `package/${file}`]);
    unpacked += bytes.length;
    console.log(`${String(bytes.length).padStart(9)}  ${file}`);
    const text = bytes.toString('latin1');
    // The README shows imports of this package itself.
    const rules = file.endsWith('.md') ? FORBIDDEN : [...FORBIDDEN, ['an internal package import', INTERNAL_IMPORT]];
    for (const [what, pattern] of rules) {
      const found = text.match(pattern);
      if (found) problems.push(`${file} contains ${what}: ${found[0].slice(0, 80)}`);
    }
  }
  const manifest = JSON.parse(tar(['-xzOf', tarball, 'package/package.json'], 'utf8'));
  // npm refuses to publish a private package, and never lets a version be reused.
  if (!release && manifest.private !== true) problems.push('package.json is not private');
  if (release && manifest.private !== undefined) problems.push('package.json is private');
  if (release && manifest.version !== release) problems.push(`package.json is ${manifest.version}, not ${release}`);
  if (manifest.license !== 'MIT') problems.push('package.json is not MIT');
  for (const field of ['dependencies', 'peerDependencies', 'optionalDependencies', 'scripts'])
    if (manifest[field]) problems.push(`package.json has ${field}`);
  if (problems.length) throw new Error(`The package cannot ship:\n${problems.map((line) => `- ${line}`).join('\n')}`);
  console.log(`${files.length} files, ${statSync(tarball).size} bytes packed, ${unpacked} unpacked`);
}
