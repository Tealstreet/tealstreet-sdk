// Only the output of a successful invocation is eligible for public upload.
const fs = require('node:fs');
const path = require('node:path');
const { VALID_EXCHANGES } = require('../config/exchangeLists.js');

function stageArtifacts(web, exchange, config, output) {
  if (
    !VALID_EXCHANGES.includes(exchange) ||
    !Array.isArray(config?.allAccounts) ||
    !config.allAccounts.some((account) => account?.exchange === exchange)
  ) {
    throw new Error('Missing exchange credentials');
  }
  const values = new Set();
  const labels = new Set(['name', 'color', 'exchange']);
  function collect(value, key) {
    if (Array.isArray(value)) value.forEach((item) => collect(item, key));
    else if (value && typeof value === 'object') {
      for (const [field, item] of Object.entries(value)) collect(item, field);
    } else if (typeof value === 'string' && value && !labels.has(key)) {
      values.add(value);
      values.add(JSON.stringify(value).slice(1, -1));
      values.add(encodeURIComponent(value));
    }
  }
  collect(config.allAccounts.find((account) => account?.exchange === exchange));
  if (!values.size) throw new Error('Empty redaction set');
  collect(config);
  const secrets = [...values].sort((a, b) => b.length - a.length);
  function redact(text) {
    for (const secret of secrets) text = text.replaceAll(secret, '[redacted]');
    if (secrets.some((secret) => text.includes(secret))) throw new Error('Redaction incomplete');
    return text;
  }
  // Never reuse an earlier staging directory or copy arbitrary filenames.
  fs.mkdirSync(output);
  for (const [dir, name] of [
    ['results', exchange + '.json'],
    ['logs', exchange + '-api.log'],
  ]) {
    const file = path.join(web, 'cypress', dir, name);
    const stat = fs.lstatSync(file, { throwIfNoEntry: false });
    if (!stat) continue;
    if (!stat.isFile()) throw new Error('Unexpected artifact type');
    const raw = fs.readFileSync(file, 'utf8');
    // Decode before filtering. Error strings can themselves contain serialized
    // API payloads, so matching only the outer JSON misses escaped values.
    const text =
      dir === 'results'
        ? JSON.stringify(JSON.parse(raw), (_key, value) => (typeof value === 'string' ? redact(value) : value))
        : redact(raw);
    if (dir === 'results' && (JSON.parse(text).exchange !== exchange || redact(text) !== text)) {
      throw new Error('Invalid or unsafe result');
    }
    fs.mkdirSync(path.join(output, dir));
    fs.writeFileSync(path.join(output, dir, name), text, { flag: 'wx' });
  }
}

if (require.main === module) {
  try {
    stageArtifacts(process.cwd(), process.env.EXCHANGE, JSON.parse(process.env.CYPRESS_ENV_JSON), process.argv[2]);
  } catch {
    // Parser exceptions can contain excerpts of the secret blob or diagnostic.
    console.error('Cannot safely stage E2E artifacts. Skipping public uploads.');
    process.exitCode = 1;
  }
}
module.exports = { stageArtifacts };
