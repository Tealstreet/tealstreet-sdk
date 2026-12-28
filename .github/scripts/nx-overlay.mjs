import { execFileSync, spawnSync } from 'node:child_process';
import { appendFileSync, readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { publicLine } from './nx-command.mjs';

const git = (root, args, input) => execFileSync('git', args, {
  cwd: root, input, maxBuffer: 64 * 1024 * 1024, stdio: ['pipe', 'pipe', 'pipe'],
});
const text = (root, ...args) => git(root, args).toString();
const sha = (value) => {
  if (!/^[a-f0-9]{40}$/.test(value ?? '')) throw new Error('Expected an immutable full Git SHA');
  return value;
};

// Match Copybara's literal path grammar; unfamiliar syntax cannot drop a change.
export function pathSet(config, name) {
  const clean = config.replace(/#[^\n]*/g, '');
  const block = clean.match(new RegExp(`^${name}\\s*=\\s*glob\\(\\s*\\[([^\\]]*)\\]\\s*(?:,\\s*exclude\\s*=\\s*\\[([^\\]]*)\\]\\s*,?\\s*)?\\)`, 'm'));
  if (!block) throw new Error(`Unsupported Copybara path set: ${name}`);
  const list = (source = '') => {
    if (source.replace(/"[^"\\]*"|\s|,/g, '')) throw new Error(`Unsupported path list: ${name}`);
    return [...source.matchAll(/"([^"\\]+)"/g)].map(([, pattern]) => {
      if (pattern === '**') return () => true;
      const root = pattern.replace(/\/\*\*$/, '');
      if (!root || /[?*\[\]{}]/.test(root) || root.split('/').some((p) => !p || p === '.' || p === '..')) {
        throw new Error(`Unsupported Copybara path: ${pattern}`);
      }
      return (file) => file === root || (pattern.endsWith('/**') && file.startsWith(`${root}/`));
    });
  };
  const included = list(block[1]);
  const excluded = list(block[2]);
  if (!included.length) throw new Error(`Empty Copybara path set: ${name}`);
  return (file) => included.some((matches) => matches(file)) && !excluded.some((matches) => matches(file));
}

const count = (root, range) => Number(text(root, 'rev-list', '--count', range).trim());
const commits = (root, range, file) => text(root, 'rev-list', '--max-count=3', '--abbrev-commit', range, '--', file).split('\n').filter(Boolean);
const blob = (root, ref, file) => text(root, 'ls-tree', ref, '--', file).split(/\s+/)[2] ?? '';

// Public facts only: the NX baseline SHA, SDK revisions and commit IDs, and mirrored paths.
export function describeConflict({ sdk, nx, nxSha, ancestor, head, prefix, files, stderr }) {
  const unmerged = new Set(text(nx, 'diff', '--name-only', '-z', '--diff-filter=U').split('\0').filter(Boolean));
  const mapped = (file) => (prefix ? `${prefix}/${file}` : file);
  // A refused (non-three-way) apply leaves no unmerged entries; only Git's refusal records name its paths.
  // Git C-quotes unusual paths in those records; a record must fill its whole stderr line.
  const quoted = (path) => `"${path.replace(/[\\"]/g, '\\$&').replace(/\n/g, '\\n').replace(/\t/g, '\\t')}"`;
  const records = new Set(stderr.split('\n').map((line) => line.replace(/^(error: patch failed: .+):\d+$/, '$1:')));
  const refused = (path) => [...(/[\n\t"\\]/.test(path) ? [] : [path]), quoted(path)].some((name) => [`error: patch failed: ${name}:`,
    `error: ${name}: patch does not apply`, `error: ${name}: does not exist in index`, `error: ${name}: already exists in index`]
    .some((record) => records.has(record)));
  // Git prints some paths raw, so a path with a line break can forge another path's record.
  const forgeable = files.some((file) => /[\x00-\x1f\x7f\x85\u2028\u2029]/.test(file));
  const named = files.filter((file) => (unmerged.size ? unmerged.has(mapped(file)) : !forgeable && refused(mapped(file))));
  const trailer = text(nx, 'log', '-1', '--first-parent', '--format=%(trailers:key=SdkMirror-RevId,valueonly)',
    '--grep=^SdkMirror-RevId: ', nxSha).split('\n').map((line) => line.trim()).find((line) => /^[a-f0-9]{40}$/.test(line));
  const nxImport = trailer && spawnSync('git', ['cat-file', '-e', `${trailer}^{commit}`], { cwd: sdk }).status === 0 ? trailer : null;
  return {
    identified: named.length > 0, nxSha, nxImport, missingImport: trailer && !nxImport ? trailer : null, sdkBase: ancestor, sdkHead: head,
    prBehind: nxImport ? count(sdk, `${ancestor}..${nxImport}`) : 0,
    nxBehind: nxImport ? count(sdk, `${nxImport}..${ancestor}`) : 0,
    files: (named.length ? named : files).map((file) => ({
      path: mapped(file),
      prBehind: nxImport ? commits(sdk, `${ancestor}..${nxImport}`, file) : [],
      nxBehind: nxImport ? commits(sdk, `${nxImport}..${ancestor}`, file) : [],
      nxEdited: nxImport ? blob(nx, nxSha, mapped(file)) !== blob(sdk, nxImport, file) : null,
    })),
  };
}

// Git allows newlines in paths; a raw one could start an Actions workflow command line.
const printable = (path) => (/^[\x20-\x7e]+$/.test(path) ? path : JSON.stringify(path));
export const markdownCode = (value) => `\`${value.replace(/`/g, "'")}\``;

export function conflictLines(c, quote = (path) => path) {
  const short = (value) => value.slice(0, 12);
  const lines = [c.identified === false
    ? `NX overlay conflict: Git named no path; ${c.files.length} file(s) were in the refused patch for NX baseline ${short(c.nxSha)}`
    : `NX overlay conflict: ${c.files.length} file(s) do not apply onto NX baseline ${short(c.nxSha)}`];
  if (c.nxImport) {
    lines.push(`NX baseline carries SDK import ${short(c.nxImport)}; this PR's delta starts at SDK ${short(c.sdkBase)} (head ${short(c.sdkHead)})`);
    if (c.prBehind) lines.push(`the PR base lacks ${c.prBehind} SDK commit(s) NX already has: merge SDK master into the PR`);
    if (c.nxBehind) lines.push(`NX lacks ${c.nxBehind} SDK commit(s) on the PR base: NX import lag`);
  } else {
    lines.push(c.missingImport ? `NX baseline names SDK import ${short(c.missingImport)}, which this SDK checkout lacks`
      : 'NX baseline has no SdkMirror-RevId import trailer');
    lines.push(`this PR's delta starts at SDK ${short(c.sdkBase)} (head ${short(c.sdkHead)})`);
  }
  for (const file of c.files) {
    const causes = [];
    if (file.prBehind.length) causes.push(`changed on SDK master after the PR base by ${file.prBehind.join(', ')}`);
    if (file.nxBehind.length) causes.push(`changed by ${file.nxBehind.join(', ')}, not yet imported into NX`);
    if (file.nxEdited) causes.push('NX copy differs from the SDK at its import (NX-side edit)');
    if (file.nxEdited === false && !causes.length) causes.push('no SDK-side cause found');
    lines.push(`${c.identified === false ? 'patch file' : 'conflicted file'} ${quote(printable(file.path))}${causes.length ? `: ${causes.join('; ')}` : ''}`);
  }
  return lines;
}

export function overlaySdk({ sdk, nx, base, head }) {
  sha(base); sha(head);
  if (resolve(sdk) === resolve(nx)) throw new Error('SDK and NX must be separate checkouts');
  if (text(sdk, 'rev-parse', 'HEAD').trim() !== head) throw new Error('SDK checkout moved');
  if (text(nx, 'status', '--porcelain', '--untracked-files=all').trim()) throw new Error('NX checkout is dirty');
  const nxSha = sha(text(nx, 'rev-parse', 'HEAD').trim());
  const ancestor = sha(text(sdk, 'merge-base', base, head).trim());
  const config = readFileSync(resolve(nx, 'mirrors/copy.bara.sky'), 'utf8');
  const destination = pathSet(config, 'TEALSTREET_SDK_FILES');
  const origin = pathSet(config, 'TEALSTREET_SDK_MIRROR_FILES');
  const scaffolding = pathSet(config, 'ROOT_SCAFFOLDING');
  const groups = new Map([['', []], ['mirrors/tealstreet-sdk', []]]);
  const files = text(sdk, 'diff', '--no-renames', '--name-only', '-z', ancestor, head, '--').split('\0').filter(Boolean);
  // The SDK checkout has no file contents yet. A diff that needs them fetches all in one request, not one by one.
  git(sdk, ['diff', '--no-renames', '--numstat', ancestor, head, '--']);
  for (const file of files) {
    if (!origin(file)) throw new Error(`SDK change is excluded from its mirror: ${file}`);
    const prefix = scaffolding(file) ? 'mirrors/tealstreet-sdk' : '';
    const mapped = prefix ? `${prefix}/${file}` : file;
    if (!destination(mapped)) throw new Error(`SDK change has no NX destination: ${file}`);
    let headEntry = '';
    // Only the old/new blobs are needed by git apply's three-way merge.
    for (const ref of [ancestor, head]) {
      const entry = text(sdk, 'ls-tree', '-z', ref, '--', file);
      if (!entry) continue;
      const match = /^(100644|100755) blob ([a-f0-9]{40})\t([^\0]+)\0$/.exec(entry);
      if (!match || match[3] !== file) throw new Error(`SDK changes require regular files: ${file}`);
      if (ref === head) headEntry = `${match[1]} ${match[2]}`;
      const bytes = git(sdk, ['cat-file', 'blob', match[2]]);
      const actual = git(nx, ['hash-object', '-w', '--stdin'], bytes).toString().trim();
      if (actual !== match[2]) throw new Error('Git object format differs between SDK and NX');
    }
    const current = text(nx, 'ls-tree', '-z', nxSha, '--', mapped);
    const target = current ? /^(\d+) blob ([a-f0-9]{40})\t/.exec(current) : null;
    const currentEntry = target ? `${target[1]} ${target[2]}` : '';
    if (current && !target) throw new Error(`NX destination is not a file: ${mapped}`);
    if (currentEntry !== headEntry) groups.get(prefix).push(`:(literal)${file}`);
  }
  for (const [prefix, paths] of groups) {
    if (!paths.length) continue;
    const patch = git(sdk, ['diff', '--binary', '--full-index', '--no-renames', ancestor, head, '--', ...paths]);
    try {
      git(nx, ['apply', '--index', '--3way', '--binary', '--whitespace=nowarn', ...(prefix ? [`--directory=${prefix}`] : [])], patch);
    } catch (error) {
      const files = paths.map((path) => path.slice(':(literal)'.length));
      // A failed description must not replace Git's own refusal.
      try {
        error.conflict = describeConflict({ sdk, nx, nxSha, ancestor, head, prefix, files, stderr: error.stderr?.toString() ?? '' });
      } catch {}
      throw error;
    }
  }
  if (text(nx, 'diff', '--cached', '--name-only', '-z')) {
    git(nx, ['-c', 'user.name=SDK integration CI', '-c', 'user.email=sdk-integration@example.invalid', '-c', 'commit.gpgsign=false',
      '-c', 'core.hooksPath=/dev/null', 'commit', '-m', `Ephemeral SDK caller check ${head}`]);
  }
  return { nxSha, sdkBase: ancestor, sdkHead: head, candidateSha: text(nx, 'rev-parse', 'HEAD').trim(), changed: files.length };
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? '').href) {
  try {
    const [sdk, nx, base, head] = process.argv.slice(2);
    console.log(JSON.stringify(overlaySdk({ sdk, nx, base, head })));
  } catch (error) {
    if (error.conflict) {
      for (const line of conflictLines(error.conflict)) console.error(publicLine(line));
      if (process.env.GITHUB_STEP_SUMMARY) {
        const [title, ...details] = conflictLines(error.conflict, markdownCode);
        appendFileSync(process.env.GITHUB_STEP_SUMMARY, `### ${title}\n\n${details.map((line) => `- ${line}\n`).join('')}\n`);
      }
    } else {
      for (const line of (error.stderr?.toString() || error.message).split('\n')) console.error(publicLine(line));
    }
    process.exitCode = 1;
  }
}
