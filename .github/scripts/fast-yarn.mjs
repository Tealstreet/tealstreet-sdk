import { chmodSync, cpSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';

const VERSION = '1.22.21';
const EDITS = [
  // Yarn takes each of ~430,000 files off the front of one array, which moves the whole array every time.
  // Reversed and read from the end, the order is the same and that cost is gone.
  ['  arr = arr.slice();\n\n  var results = [];', '  arr = arr.slice().reverse();\n\n  var results = [];'],
  ['      var item = arr.shift();\n      var promise = promiseProducer(item);', '      var item = arr.pop();\n      var promise = promiseProducer(item);'],
  // This runner uses its Yarn cache once, so node_modules links to those files instead of copying them.
  ['      return (_fs || _load_fs()).default.copyFile(src, dest, flags, function (err) {', `      var fs = (_fs || _load_fs()).default;
      var linkOrCopy = function (from, to, how, done) {
        if (!from.startsWith(process.env.YARN_CACHE_FOLDER + '/')) return fs.copyFile(from, to, how, done);
        fs.link(from, to, function (error) { return error ? fs.copyFile(from, to, how, done) : done(null); });
      };
      return linkOrCopy(src, dest, flags, function (err) {`],
];

export function patchYarn(source) {
  for (const [before, after] of EDITS) {
    if (source.split(before).length !== 2) throw new Error('This Yarn is not the one these edits were written for');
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
