// Yarn 1 copies every file from its cache into node_modules. This runner's cache is used once, so hard links do.
const fs = require('node:fs');

const copyFile = fs.copyFile;
const cache = `${process.argv[process.argv.indexOf('--cache-folder') + 1]}/`;
fs.copyFile = (source, target, flags, done) => {
  if (!String(source).startsWith(cache)) return copyFile(source, target, flags, done);
  fs.link(source, target, (error) => (error ? copyFile(source, target, flags, done) : done(null)));
};
