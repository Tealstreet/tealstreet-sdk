import { chmodSync, cpSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';

// Yarn 1.22.21 takes each of ~430,000 files off the front of one array, which moves the whole array every time.
// Reversed and read from the end, the order is the same and the cost is gone.
const VERSION = '1.22.21';
const EDITS = [
  ['  arr = arr.slice();\n\n  var results = [];', '  arr = arr.slice().reverse();\n\n  var results = [];'],
  ['      var item = arr.shift();\n      var promise = promiseProducer(item);', '      var item = arr.pop();\n      var promise = promiseProducer(item);'],
];

export function patchYarn(source) {
  for (const [before, after] of EDITS) {
    if (source.split(before).length !== 2) throw new Error('This Yarn does not have the expected queue');
    source = source.replace(before, () => after);
  }
  return source;
}

// Writes a patched copy with a `yarn` command to `target`; the copy Corepack verified stays as it is.
export function prepareYarn(yarn, target) {
  if (JSON.parse(readFileSync(join(yarn, 'package.json'), 'utf8')).version !== VERSION) throw new Error(`Expected Yarn ${VERSION}`);
  cpSync(yarn, join(target, 'yarn'), { recursive: true });
  const cli = join(target, 'yarn/lib/cli.js');
  writeFileSync(cli, patchYarn(readFileSync(cli, 'utf8')));
  mkdirSync(join(target, 'bin'), { recursive: true });
  const command = join(target, 'bin/yarn');
  writeFileSync(command, `#!/bin/sh\nexec node "${join(target, 'yarn/bin/yarn.js')}" "$@"\n`);
  chmodSync(command, 0o755);
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? '').href) prepareYarn(resolve(process.argv[2]), resolve(process.argv[3]));
