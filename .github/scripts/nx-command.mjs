import { spawnSync } from 'node:child_process';
import { appendFileSync, closeSync, fchmodSync, openSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

const LIMIT = 20;
const cap = (values) => {
  const list = [...values];
  return list.length > LIMIT ? [...list.slice(0, LIMIT), `... and ${list.length - LIMIT} more`] : list;
};
// Turbo prefixes each task line with `package:task:`; the task must start with a letter
// so a pretty tsc location (`src/a.ts:12:3`) is not mistaken for one.
const TURBO_LINE = /^([@a-z0-9][\w./@-]*):([a-z][\w-]*(?::[a-z][\w-]*)*): ?(.*)$/i;
const TASK = /^[@a-z0-9][\w./@-]*#[a-z][\w:-]*$/i;
const INFRA = [
  ['out of memory', /JavaScript heap out of memory|\bENOMEM\b/],
  ['disk full', /\bENOSPC\b|No space left on device/],
  ['network', /\b(?:ECONNRESET|ETIMEDOUT|ENOTFOUND|EAI_AGAIN|ECONNREFUSED)\b|socket hang up/],
  ['registry or download server error', /Request failed "5\d\d|\b50[234] (?:Bad Gateway|Service Unavailable|Gateway Time-?out)/],
];

// Names and paths only: messages, stacks and values can quote private NX source.
export function diagnoseOutput(output, root = '') {
  const tests = new Set(); const packages = new Set(); const typeErrors = new Set(); const lint = new Set();
  const infra = new Set();
  const lintFiles = new Map();
  const relative = (path) => (root && path.startsWith(`${root}/`) ? path.slice(root.length + 1) : path);
  for (const raw of output.replace(/\x1b\[[0-9;]*m/g, '').split('\n')) {
    const turbo = TURBO_LINE.exec(raw);
    const scope = turbo ? `${turbo[1]}#${turbo[2]}` : '';
    const line = turbo ? turbo[3] : raw;
    const test = /^\s*(?:FAIL\s+(\S.*\S)|not ok \d+ - (\S.*\S))\s*$/.exec(line);
    if (test) tests.add((test[1] ?? test[2]).replace(/\s+(?:\d+m?s|\[ \S+ \])$/, ''));
    const type = /^\s*([\w./@-]+\.[cm]?[jt]sx?)(?:\((\d+),(\d+)\): | ?:(\d+):(\d+) - )error (TS\d+):/.exec(line);
    if (type) typeErrors.add(`${scope ? `${turbo[1]} ` : ''}${relative(type[1])}:${type[2] ?? type[4]}:${type[3] ?? type[5]} ${type[6]}`);
    if (/^\/\S+\.[cm]?[jt]sx?$/.test(line.trim())) lintFiles.set(scope, relative(line.trim()));
    const rule = /^\s+\d+:\d+\s+error\s+.+?\s{2,}(@?[a-z0-9][\w-]*(?:\/[\w-]+)*)\s*$/.exec(line);
    if (rule && lintFiles.has(scope)) lint.add(`${lintFiles.get(scope)} ${rule[1]}`);
    const failed = /^\s*Failed:\s+(.+)$/.exec(line);
    if (failed && !turbo) for (const task of failed[1].split(',').map((name) => name.trim())) if (TASK.test(task)) packages.add(task);
    const exited = /^\s*(?:ERROR:?\s+)?([@a-z0-9][\w./@-]*#[a-z][\w:-]*): command \(/i.exec(line);
    if (exited) packages.add(exited[1]);
    for (const [name, pattern] of INFRA) if (pattern.test(line)) infra.add(name);
  }
  return { tests: cap(tests), packages: cap(packages), typeErrors: cap(typeErrors), lint: cap(lint), infra: [...infra] };
}

// Failing test IDs only (file and title), kept for callers that need just the tests.
export const failingTests = (output) => diagnoseOutput(output).tests;

export function classifyFailure(child, diagnosis) {
  if (child.error) return `infra failure (could not start: ${child.error.code ?? 'spawn error'})`;
  if (child.signal) return `infra failure (killed by ${child.signal})`;
  if (child.status === 137 || child.status === 143) return `infra failure (killed, exit ${child.status})`;
  const { tests, packages, typeErrors, lint, infra } = diagnosis;
  if (tests.length || typeErrors.length || lint.length) return 'consumer break';
  // Turbo also reports a task failed when its process ran out of memory or network.
  if (infra.length) return `infra failure (${infra.join(', ')})`;
  if (packages.length) return 'consumer break';
  return 'unclassified (no failing test, package, type error or known infra signature found)';
}

// The runner splits lines on CR as well as LF and parses `::cmd` after .NET whitespace
// (which includes U+0085) and legacy `##[cmd]` anywhere, so breaks are escaped first.
export const publicLine = (value) => String(value)
  .replace(/[\x00-\x08\x0a-\x1f\x7f\x85\u2028\u2029]/g, (c) => `\\u${c.charCodeAt(0).toString(16).padStart(4, '0')}`)
  .replace(/##\[/g, '# #[').replace(/^(\s*)::/, '$1: :');
const code = (value) => `\`${value.replace(/`/g, "'")}\``;
export function reportFailure(label, kind, diagnosis, summary = process.env.GITHUB_STEP_SUMMARY) {
  const rows = [
    ...diagnosis.packages.map((value) => ['failing package', value]),
    ...diagnosis.typeErrors.map((value) => ['type error', value]),
    ...diagnosis.lint.map((value) => ['lint error', value]),
    ...diagnosis.tests.map((value) => ['failing', value]),
  ];
  console.error(publicLine(`NX ${label} diagnosis: ${kind}`));
  for (const [name, value] of rows) console.error(publicLine(`NX ${label} ${name}: ${value}`));
  if (summary) {
    appendFileSync(summary, `### NX \`${label}\` failed: ${kind}\n\n${rows.map(([name, value]) => `- ${name} ${code(value)}\n`).join('')}\n`);
  }
}

// NX is private even though this workflow runs on a public mirror.
export function runNxCommand(root, label, command, args, directory = process.env.RUNNER_TEMP) {
  if (!directory || !/^[a-z][a-z0-9-]*$/.test(label)) throw new Error('Missing private log directory or invalid gate label');
  const log = openSync(join(directory, `nx-${label}.log`), 'w', 0o600);
  fchmodSync(log, 0o600);
  let child;
  try {
    child = spawnSync(command, args, { cwd: root, stdio: ['ignore', log, log] });
  } finally {
    closeSync(log);
  }
  if (child.error || child.status !== 0) {
    const diagnosis = diagnoseOutput(readFileSync(join(directory, `nx-${label}.log`), 'utf8'), root);
    reportFailure(label, classifyFailure(child, diagnosis), diagnosis);
    throw new Error(`NX ${label} failed (${child.error?.code ?? child.status ?? child.signal}); private output is retained only in the runner temporary directory`);
  }
  console.log(`NX ${label}: success`);
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? '').href) {
  try {
    const [root, label, command, ...args] = process.argv.slice(2);
    runNxCommand(root, label, command, args);
  } catch (error) {
    console.error(error.message);
    process.exitCode = 1;
  }
}
