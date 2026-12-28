const assert = require('node:assert/strict')
const { execFile } = require('node:child_process')
const fs = require('node:fs')
const net = require('node:net')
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
  assert.match(env, /^  GIT_HTTP_LOW_SPEED_LIMIT: 1$/m)
  assert.match(env, /^  GIT_HTTP_LOW_SPEED_TIME: 60$/m)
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
    ['  GIT_HTTP_LOW_SPEED_TIME: 60\n', ''],
    [checkout, 'uses: actions/checkout@v7'],
    [checkout, checkout.replace('\n', '\n        continue-on-error: true\n')],
  ]) {
    assert.ok(rust.includes(before))
    assert.throws(() => check(rust.replace(before, after)))
  }
})

test('git gives up on a server that accepts the fetch and then says nothing', async t => {
  const sockets = []
  const server = net.createServer(socket => { sockets.push(socket); socket.on('error', () => {}) })
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve))
  t.after(() => { for (const socket of sockets) socket.destroy(); server.close() })
  const result = await new Promise(resolve => execFile('git',
    ['ls-remote', `http://127.0.0.1:${server.address().port}/silent.git`],
    { timeout: 20_000, env: { ...process.env, GIT_HTTP_LOW_SPEED_LIMIT: '1', GIT_HTTP_LOW_SPEED_TIME: '1' } },
    (error, stdout, stderr) => resolve({ error, stderr })))
  assert.equal(result.error?.killed, false)
  assert.match(result.stderr, /too slow/i)
})
