const assert = require('node:assert/strict')
const { execFileSync } = require('node:child_process')
const { cpSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, readlinkSync, rmSync, statSync, writeFileSync } = require('node:fs')
const { homedir, tmpdir } = require('node:os')
const path = require('node:path')
const test = require('node:test')
const { pathToFileURL } = require('node:url')

const load = () => import(pathToFileURL(path.join(__dirname, '../scripts/fast-yarn.mjs')).href)
const root = path.join(__dirname, '../..')

// Corepack's own copy of the pinned Yarn, as the action uses it.
const pinnedYarn = () => {
  const run = { cwd: root, encoding: 'utf8' }
  assert.equal(execFileSync('corepack', ['yarn', '--version'], run).trim(), '1.22.21')
  return path.join(process.env.COREPACK_HOME ?? path.join(homedir(), '.cache/node/corepack'), 'v1/yarn/1.22.21')
}

const tree = (directory, prefix = '') => readdirSync(path.join(directory, prefix), { withFileTypes: true })
  .filter(entry => entry.name !== '.yarn-integrity')
  .flatMap(entry => {
    const name = path.join(prefix, entry.name)
    if (entry.isDirectory()) return tree(directory, name)
    if (entry.isSymbolicLink()) return [`${name} -> ${readlinkSync(path.join(directory, name))}`]
    return [`${name} ${statSync(path.join(directory, name)).mode} ${readFileSync(path.join(directory, name), 'base64')}`]
  }).sort()

test('the edited Yarn installs the same files as the pinned one, linked to its cache', async t => {
  const { prepareYarn } = await load()
  const work = mkdtempSync(path.join(tmpdir(), 'fast-yarn-'))
  t.after(() => rmSync(work, { recursive: true, force: true }))
  const yarn = pinnedYarn()
  prepareYarn(yarn, path.join(work, 'fast'))

  // Local packages keep the test offline: one plain, one nested, one with a command.
  const pack = (name, manifest, files) => {
    const directory = path.join(work, 'src', name)
    mkdirSync(path.join(directory, 'lib'), { recursive: true })
    writeFileSync(path.join(directory, 'package.json'), JSON.stringify({ name, version: '1.0.0', ...manifest }))
    for (const [file, text] of Object.entries(files)) writeFileSync(path.join(directory, file), text, { mode: file.endsWith('.sh') ? 0o755 : 0o644 })
    execFileSync('tar', ['czf', path.join(work, `${name}.tgz`), '-C', path.dirname(directory), name])
    return `file:${path.join(work, `${name}.tgz`)}`
  }
  const many = Object.fromEntries(Array.from({ length: 300 }, (_, i) => [`lib/${i}.js`, `module.exports = ${i}\n`]))
  const plain = pack('plain', {}, many)
  const tool = pack('tool', { bin: { tool: 'run.sh' }, dependencies: { plain } }, { 'run.sh': '#!/bin/sh\necho ran\n' })
  const install = (name, command) => {
    const directory = path.join(work, name)
    const cache = path.join(work, `${name}-cache`)
    mkdirSync(directory)
    writeFileSync(path.join(directory, 'package.json'), JSON.stringify({ name: 'app', version: '1.0.0', dependencies: { plain, tool } }))
    execFileSync(command[0], [...command.slice(1), 'install', '--offline', '--non-interactive', '--no-lockfile', '--cache-folder', cache],
      { cwd: directory, stdio: 'pipe', env: { ...process.env, YARN_CACHE_FOLDER: cache } })
    return path.join(directory, 'node_modules')
  }
  const before = install('before', ['node', path.join(yarn, 'bin/yarn.js')])
  const after = install('after', [path.join(work, 'fast/bin/yarn')])
  assert.ok(tree(before).length > 300)
  assert.deepEqual(tree(after), tree(before))
  assert.equal(statSync(path.join(before, 'plain/lib/0.js')).nlink, 1)
  assert.ok(statSync(path.join(after, 'plain/lib/0.js')).nlink > 1)
  assert.equal(execFileSync(path.join(after, '.bin/tool'), { encoding: 'utf8' }), 'ran\n')
})

test('any other Yarn is refused', async t => {
  const { patchYarn, prepareYarn } = await load()
  assert.throws(() => patchYarn('function queue() {}'), /not the one these edits were written for/)
  const work = mkdtempSync(path.join(tmpdir(), 'fast-yarn-'))
  t.after(() => rmSync(work, { recursive: true, force: true }))
  cpSync(pinnedYarn(), path.join(work, 'yarn'), { recursive: true })
  const manifest = path.join(work, 'yarn/package.json')
  writeFileSync(manifest, JSON.stringify({ ...JSON.parse(readFileSync(manifest, 'utf8')), version: '1.22.22' }))
  assert.throws(() => prepareYarn(path.join(work, 'yarn'), path.join(work, 'fast')), /Expected Yarn 1\.22\.21/)
})
