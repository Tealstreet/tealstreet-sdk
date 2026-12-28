const assert = require('node:assert/strict')
const { execFile } = require('node:child_process')
const fs = require('node:fs')
const http = require('node:http')
const net = require('node:net')
const os = require('node:os')
const path = require('node:path')
const test = require('node:test')

const github = path.join(__dirname, '..')
// This file's exact text is pinned by a reviewed hash elsewhere, so it keeps the plain checkout.
const EXEMPT = 'docker-exchange-server-native.yml'
const workflows = fs.readdirSync(path.join(github, 'workflows'))
  .filter(name => name !== EXEMPT)
  .map(name => [name, fs.readFileSync(path.join(github, 'workflows', name), 'utf8')])
  .filter(([, text]) => /actions\/checkout@/.test(text))
const actions = fs.readdirSync(path.join(github, 'actions'))
  .filter(name => /actions\/checkout@/.test(fs.readFileSync(path.join(github, 'actions', name, 'action.yml'), 'utf8')))

// The step that ends a stuck fetch: written out in each workflow's first job, and repeated by the others.
const limitStep = text => /^      - &git-limit\n(?:        .*\n)+/m.exec(text)?.[0]
const shared = limitStep(Object.fromEntries(workflows)['ci.yml'])

function check(text) {
  assert.ok(shared)
  assert.equal(limitStep(text), shared, 'every workflow has the same limit step')
  const jobs = text.split(/^jobs:\n/m)[1].split(/^(?=  [\w-]+:\n)/m)
  for (const job of jobs.filter(value => /uses: actions\/checkout@/.test(value))) {
    const limit = /^      - [&*]git-limit$/m.exec(job)?.index ?? Infinity
    assert.ok(limit < job.indexOf('uses: actions/checkout@'), 'the limit comes before the checkout')
  }
  const env = /^env:\n((?: .*\n|\n)+)/m.exec(text)?.[1] ?? ''
  assert.match(env, /^  GIT_HTTP_LOW_SPEED_LIMIT: 1000$/m)
  assert.match(env, /^  GIT_HTTP_LOW_SPEED_TIME: 45$/m)
  assert.equal(text.match(/GIT_HTTP_LOW_SPEED_/g).length, 2, 'no job overrides the shared limit')
  const steps = text.split(/^(?= +- )/m)
  for (const step of steps.filter(value => /^ +(?:- )?uses: actions\/checkout@/m.test(value))) {
    assert.match(step, /^ +(?:- )?timeout-minutes: 5$/m, step)
    assert.doesNotMatch(step, /continue-on-error/, 'a checkout that fails for good fails the job')
  }
  // A composite action cannot limit its own steps, so the step that calls it does.
  for (const step of steps.filter(value => actions.some(name => new RegExp(`uses: .*/actions/${name}$`, 'm').test(value)))) {
    const minutes = Number(/^ +(?:- )?timeout-minutes: (\d+)$/m.exec(step)?.[1])
    assert.ok(minutes > 0 && minutes <= 20, step)
  }
}

test('every checkout has the shared stall limit and a step limit', () => {
  assert.ok(workflows.length > 10)
  assert.deepEqual(actions, ['nx-candidate'])
  for (const [name, text] of workflows) assert.doesNotThrow(() => check(text), name)
})

test('the check rejects a checkout without its limits', () => {
  const rust = Object.fromEntries(workflows)['rust.yml']
  const checkout = 'timeout-minutes: 5\n        uses: actions/checkout@v7'
  for (const [before, after] of [
    ['  GIT_HTTP_LOW_SPEED_TIME: 45\n', ''],
    ['  GIT_HTTP_LOW_SPEED_LIMIT: 1000\n', '  GIT_HTTP_LOW_SPEED_LIMIT: 1\n'],
    [checkout, 'uses: actions/checkout@v7'],
    ['      - *git-limit\n', ''],
    ['{GIT_LIMIT_SECONDS:-75}', '{GIT_LIMIT_SECONDS:-750}'],
    [checkout, checkout.replace('\n', '\n        continue-on-error: true\n')],
  ]) {
    assert.ok(rust.includes(before))
    assert.throws(() => check(rust.replace(before, after)))
  }
})

// GitHub can prepare a full history for a minute before it sends any, so these wait longer, at the same speed limit.
test('the full-history fetches wait longer than a checkout, and try three times', () => {
  const [history, candidate] = ['fetch-rust-history', 'nx-candidate']
    .map(name => fs.readFileSync(path.join(github, 'actions', name, 'action.yml'), 'utf8'))
  for (const text of [history, candidate]) {
    assert.deepEqual(text.match(/GIT_HTTP_LOW_SPEED_.*/g), ['GIT_HTTP_LOW_SPEED_TIME: 90'])
    assert.match(text, /GIT_LIMIT_SECONDS: 120\n/)
  }
  assert.match(history, /for _ in 1 2; do\n +python3 "\$GITHUB_ACTION_PATH\/fetch-history\.py" && exit 0\n/)
  assert.match(candidate, /GIT_SSH_COMMAND="timeout -k 10 150 ssh /, 'the HTTP limits do not reach SSH')
})

// `every` is the pause between Git's 5-byte keep-alives, which a stuck server goes on sending; 0 sends nothing.
async function lsRemote(t, every, limit) {
  const timers = []
  const server = http.createServer((request, response) => {
    if (!every) return
    response.writeHead(200, { 'content-type': 'application/x-git-upload-pack-advertisement' })
    response.write('001e# service=git-upload-pack\n0000')
    const beat = () => { response.write('0005\x01'); timers.push(setTimeout(beat, every)) }
    timers.push(setTimeout(beat, every))
  })
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve))
  t.after(() => { timers.forEach(clearTimeout); server.closeAllConnections(); server.close() })
  return new Promise(resolve => execFile('git',
    ['ls-remote', `http://127.0.0.1:${server.address().port}/stuck.git`],
    { timeout: 12_000, env: { ...process.env, GIT_HTTP_LOW_SPEED_LIMIT: limit, GIT_HTTP_LOW_SPEED_TIME: '3' } },
    (error, stdout, stderr) => resolve({ killed: error?.killed, stderr })))
}

test('git gives up on a server that is stuck, whether silent or still sending keep-alives', async t => {
  for (const every of [0, 1000]) {
    const { killed, stderr } = await lsRemote(t, every, '1000')
    assert.equal(killed, false)
    assert.match(stderr, /too slow/i)
  }
})

test('a limit of 1 byte a second never ends a fetch that only gets keep-alives', async t => {
  assert.equal((await lsRemote(t, 1000, '1')).killed, true)
})

const start = (command, args) => new Promise(resolve => execFile(command, args, { timeout: 30_000 },
  (error, stdout, stderr) => resolve({ code: error ? error.code : 0, stdout, stderr })))
const temporary = t => {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'git-limit-'))
  t.after(() => fs.rmSync(directory, { recursive: true, force: true }))
  return directory
}
// Runs the workflows' own step, then gives the `git` that later steps find, with a 2-second limit. `bin` can
// hold a stand-in for the real Git.
async function limitedGit(t, bin = '/nonexistent') {
  const directory = temporary(t)
  const script = path.join(directory, 'step.sh')
  fs.writeFileSync(script, shared.split('        run: |\n')[1].replace(/^ {10}/gm, ''))
  const step = await start('bash', ['-c', 'export PATH="$1:$PATH" RUNNER_TEMP="$2" GITHUB_PATH="$2/path"; bash -eo pipefail "$2/step.sh"', '-', bin, directory])
  assert.equal(step.code, 0, step.stderr)
  const added = fs.readFileSync(path.join(directory, 'path'), 'utf8').trim()
  return (...args) => start('bash', ['-c', 'export PATH="$1:$PATH" GIT_LIMIT_SECONDS=2; shift; exec git "$@"', '-', added, ...args])
}
const FETCH = ['-c', 'protocol.version=2', 'fetch', '--no-tags', '--prune', '--no-recurse-submodules', 'origin']

test('a fetch whose connection hangs is ended, and the next try completes the checkout', async t => {
  const git = await limitedGit(t)
  const [origin, clone] = ['origin', 'clone'].map(name => path.join(temporary(t), name))
  await git('init', '-q', '-b', 'master', origin)
  const commit = await git('-C', origin, '-c', 'user.name=t', '-c', 'user.email=t@example.invalid', '-c', 'commit.gpgsign=false',
    'commit', '-q', '--allow-empty', '-m', 'one')
  assert.equal(commit.code, 0, commit.stderr)
  await git('-C', origin, 'update-server-info')
  const files = http.createServer((request, response) => {
    fs.readFile(path.join(origin, '.git', new URL(request.url, 'http://x').pathname),
      (error, data) => response.writeHead(error ? 404 : 200).end(data))
  })
  // The first connection is accepted and then ignored, so TLS never starts and curl's stall limits never run.
  const sockets = []
  const server = net.createServer(socket => {
    socket.on('error', () => {})
    if (sockets.push(socket) > 1) files.emit('connection', socket)
  })
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve))
  t.after(() => { for (const socket of sockets) socket.destroy(); server.close() })
  const address = `127.0.0.1:${server.address().port}/`
  await git('init', '-q', clone)
  await git('-C', clone, 'remote', 'add', 'origin', `https://${address}`)
  const first = await git('-C', clone, ...FETCH)
  assert.equal(first.code, 124)
  assert.match(first.stderr, /Git was stuck, so it was ended/)
  await git('-C', clone, 'remote', 'set-url', 'origin', `http://${address}`)
  const second = await git('-C', clone, ...FETCH)
  assert.equal(second.code, 0, second.stderr)
  const checkedOut = await git('-C', clone, 'checkout', '--progress', '--force', '-B', 'master', 'refs/remotes/origin/master')
  assert.equal(checkedOut.code, 0, checkedOut.stderr)
  const head = async root => (await git('-C', root, 'rev-parse', 'HEAD')).stdout
  assert.equal(await head(clone), await head(origin))
})

test('a stuck file step is repeated up to three times; other failures and other commands are left alone', async t => {
  const bin = temporary(t)
  const [calls, stuck] = ['calls', 'stuck'].map(name => path.join(bin, name))
  fs.writeFileSync(path.join(bin, 'git'), `#!/bin/sh
printf '%s|' "$@" >> '${calls}'; echo >> '${calls}'
if [ "$(($(wc -l < '${calls}')))" -le "$(head -1 '${stuck}')" ]; then exec sleep 20; fi
exit 7
`, { mode: 0o755 })
  const git = await limitedGit(t, bin)
  const run = async (hangs, ...args) => {
    fs.writeFileSync(calls, '')
    fs.writeFileSync(stuck, `${hangs}\n`)
    const { code } = await git(...args)
    return { code, calls: fs.readFileSync(calls, 'utf8').split('\n').filter(Boolean) }
  }
  const checkout = ['checkout', '--progress', '--force', 'a b']
  const line = 'checkout|--progress|--force|a b|'
  assert.deepEqual(await run(1, ...checkout), { code: 7, calls: [line, line] })
  assert.deepEqual(await run(9, ...checkout), { code: 124, calls: [line, line, line] })
  assert.deepEqual(await run(0, ...FETCH), { code: 7, calls: [`${FETCH.join('|')}|`] })
  assert.deepEqual(await run(0, 'status'), { code: 7, calls: ['status|'] })
})
