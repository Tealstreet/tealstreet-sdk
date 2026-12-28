const assert = require('node:assert/strict')
const { execFile } = require('node:child_process')
const fs = require('node:fs')
const http = require('node:http')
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

function check(text) {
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
