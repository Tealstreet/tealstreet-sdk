// Fail-complete native CI runner: every command line runs after earlier failures,
// then one summary names each failing test per crate. PR #3640 surfaced ~124
// failures across 14 crates over four runs because the first failure hid the rest.
import { execFile, spawn } from 'node:child_process';
import { appendFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { createTestClock, overBudgetMessage, reportedTests, unreportedTests } from './test-time-cap.mjs';

const ANSI = /\u001b\[[0-9;]*m/g;

// One command per non-blank, non-comment line; continuations would be split silently.
export function commandLines(script) {
  const lines = script.split('\n').map((line) => line.trim()).filter((line) => line && !line.startsWith('#'));
  for (const line of lines) {
    if (line.endsWith('\\')) throw new Error(`line continuation is not supported: ${line}`);
  }
  if (!lines.length) throw new Error('no commands to run');
  return lines;
}

// Folds cargo/libtest output into failing tests per crate and target, keyed by
// cargo's own `to rerun pass` hint, plus compile errors that ran no tests.
export function cargoFailures(output) {
  const crates = new Map();
  const compile = [];
  let pending = [];
  const add = (crate, target, names) => {
    if (!crates.has(crate)) crates.set(crate, new Map());
    const targets = crates.get(crate);
    const list = targets.get(target) ?? [];
    for (const name of names) if (!list.includes(name)) list.push(name);
    targets.set(target, list);
  };
  for (const raw of output.split('\n')) {
    const line = raw.replace(ANSI, '').trimEnd();
    if (/^\s+(Running|Doc-tests) /.test(line)) pending = [];
    const failed = /^test (.+) \.\.\. FAILED$/.exec(line);
    if (failed) pending.push(failed[1]);
    const rerun = /to rerun pass `([^`]+)`/.exec(line);
    if (rerun) {
      const pkg = /(?:^|\s)-p (\S+)/.exec(rerun[1]);
      const target = rerun[1].replace(/(?:^|\s)-p \S+/, '').trim() || '(all targets)';
      add(pkg ? pkg[1] : '(root package)', target, pending.length ? pending : ['(binary exited without per-test results)']);
      pending = [];
    }
    const broken = /^error: could not compile `([^`]+)`(.*)$/.exec(line);
    if (broken) compile.push(`${broken[1]}${broken[2].replace(/ due to .*$/, '')}`);
  }
  return { crates, compile };
}

export function summarize(results) {
  const failed = results.filter((result) => result.code !== 0);
  const lines = [`Fail-complete summary: ${failed.length} of ${results.length} command(s) failed`];
  for (const result of failed) {
    lines.push('', `FAILED (exit ${result.code}): ${result.command}`);
    const { crates, compile } = cargoFailures(result.output);
    for (const entry of compile) lines.push(`  compile error: ${entry}`);
    for (const [crate, targets] of crates) {
      for (const [target, names] of targets) {
        lines.push(`  ${crate} ${target}: ${names.length} failing`);
        for (const name of names) lines.push(`    ${name}`);
      }
    }
    for (const line of result.incomplete ?? []) lines.push(`  ${line}`);
    for (const violation of result.overBudget ?? []) lines.push(`  ${overBudgetMessage(violation)}`);
    if (!crates.size && !compile.length && !result.overBudget?.length) {
      lines.push('  (no cargo test failures parsed; see this command\'s log above)');
    }
  }
  return lines.join('\n');
}

const LISTING_TIMEOUT_MS = 300_000;

// The tests a command would have run, from libtest's own listing. Only a plain `cargo test`
// line can be asked again with `--list`; anything else reports that its names are unknown.
export function listCommands(command) {
  if (!/^(?:[A-Z_][A-Z0-9_]*=(?:"[^"]*"|\S*) )*cargo test\b[^;&|<>]*$/.test(command)) return undefined;
  const list = command.includes(' -- ') ? `${command} --list` : `${command} -- --list`;
  // libtest lists ignored tests too; a default run skips them, so they are not missing.
  const all = / --(?:include-)?ignored\b/.test(command);
  return { list, ignored: all ? undefined : `${list} --ignored` };
}

const capture = (command) => new Promise((resolve) => {
  execFile('bash', ['-ec', `exec 2>&1\n${command}`], { timeout: LISTING_TIMEOUT_MS, maxBuffer: 64 * 1024 * 1024 },
    (error, stdout) => resolve(error ? undefined : stdout));
});

// A run the cap stopped looks like a short, finished one: say what it left out, and what had failed by then.
async function incompleteRun(command, output) {
  const failed = reportedTests(output).filter(({ ok }) => !ok).map(({ name }) => name);
  const lines = failed.length ? [`failed before the stop (${failed.length}): ${failed.join(', ')}`] : [];
  const commands = listCommands(command);
  const [listing, ignored] = commands
    ? [await capture(commands.list), commands.ignored ? await capture(commands.ignored) : '']
    : [];
  if (listing === undefined || ignored === undefined) {
    return ['INCOMPLETE RUN: stopped by the time cap; the tests without a result could not be listed.', ...lines];
  }
  const missing = unreportedTests({ listing, ignored, output });
  const count = missing.reduce((sum, { names }) => sum + names.length, 0);
  return [`INCOMPLETE RUN: stopped by the time cap; ${count} test(s) gave no result:`,
    ...missing.map(({ target, names }) => `  ${target}: ${names.join(', ')}`), ...lines];
}

const seconds = () => performance.now() / 1000;

// `out` receives the command's output and annotations; tests pass a sink so their
// deliberate violations add no error annotations to a passing job.
export function run(command, clock = createTestClock(), out = process.stdout) {
  return new Promise((resolve) => {
    // One pipe keeps cargo's stderr headers ordered with libtest's stdout. Its own
    // process group lets the time cap kill cargo and the running test binary together.
    const child = spawn('bash', ['-o', 'pipefail', '-ec', `exec 2>&1\n${command}`], {
      stdio: ['ignore', 'pipe', 'inherit'], detached: true,
    });
    const chunks = [];
    const decoder = new TextDecoder();
    let terminated = false;
    child.stdout.on('data', (chunk) => {
      out.write(chunk);
      chunks.push(chunk);
      clock.feed(decoder.decode(chunk, { stream: true }), seconds());
    });
    const timer = setInterval(() => {
      if (terminated || !clock.overdue(seconds()).length) return;
      terminated = true;
      clock.terminate(seconds());
      try { process.kill(-child.pid, 'SIGKILL'); } catch (error) { if (error.code !== 'ESRCH') throw error; }
    }, 1000);
    child.on('close', async (code, signal) => {
      clearInterval(timer);
      const overBudget = clock.violations;
      // A terminated single-threaded test leaves `test NAME ... ` without a newline.
      if (terminated) out.write('\n');
      for (const violation of overBudget) out.write(`::error title=Test time cap::${overBudgetMessage(violation)}\n`);
      const output = Buffer.concat(chunks).toString('utf8');
      const incomplete = terminated ? await incompleteRun(command, output) : [];
      if (terminated) out.write(`::error title=Incomplete test run::${incomplete.join('%0A')}\n`);
      const exit = code ?? (signal ? 128 : 1);
      resolve({ command, code: exit === 0 && overBudget.length ? 1 : exit, output, overBudget, incomplete });
    });
  });
}

async function main() {
  const script = process.env.CHECK_COMMANDS;
  if (!script) throw new Error('CHECK_COMMANDS is required');
  const results = [];
  for (const command of commandLines(script)) {
    console.log(`::group::${command}`);
    results.push(await run(command));
    console.log('::endgroup::');
  }
  const summary = summarize(results);
  console.log(`\n${summary}`);
  if (process.env.GITHUB_STEP_SUMMARY) {
    const title = process.env.CHECK_NAME ? `### ${process.env.CHECK_NAME}\n\n` : '';
    appendFileSync(process.env.GITHUB_STEP_SUMMARY, `${title}\`\`\`\n${summary}\n\`\`\`\n`);
  }
  if (results.some((result) => result.code !== 0)) process.exitCode = 1;
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  main().catch((error) => { console.error(error); process.exitCode = 1; });
}
