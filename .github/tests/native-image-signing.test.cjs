const assert = require('node:assert/strict');
const { spawnSync } = require('node:child_process');
const { mkdtempSync, readFileSync, rmSync, writeFileSync } = require('node:fs');
const { tmpdir } = require('node:os');
const { join } = require('node:path');
const test = require('node:test');

const workflow = readFileSync(join(__dirname, '../workflows/docker-exchange-server-native.yml'), 'utf8');
const steps = [...workflow.matchAll(/^      - name: (.+)\n(?:        [^\n]+\n)*?        run: \|\n((?:          [^\n]*\n|\n)+)/gm)]
  .map(([, name, run]) => ({ name, run: run.replace(/^          /gm, '') }));
const publishing = steps.filter(({ name }) => [
  'Sign the pushed digest (keyless)',
  "Verify against this workflow's exact identity",
  'Promote the verified digest',
  'Verify the published sdk tag',
].includes(name));

function runPublishing(env = {}) {
  const dir = mkdtempSync(join(tmpdir(), 'native-image-signing-'));
  const image = 'ghcr.io/example/native-server';
  const digest = `sha256:${'b'.repeat(64)}`;
  const sha = 'a'.repeat(40);
  try {
    writeFileSync(join(dir, 'cosign'), `#!/usr/bin/env bash
set -euo pipefail
printf 'cosign %s\\n' "$*" >> "$CALLS"
if [[ $1 == sign ]]; then
  n=0
  if [[ -f $COUNT ]]; then read -r n < "$COUNT"; fi
  n=$((n + 1))
  printf '%s\\n' "$n" > "$COUNT"
  if ((n <= \${FAIL_SIGNS:-0})); then
    echo 'Rekor upload: transient network failure' >&2
    exit 1
  fi
else
  if [[ \${FAIL_VERIFY:-} == "$2" || \${FAIL_VERIFY:-} == all ]]; then exit 1; fi
  if [[ \${FAIL_TAG_VERIFY:-0} == 1 && \${!#} == *:sdk-* ]]; then exit 1; fi
  printf '[{"critical":{"image":{"docker-manifest-digest":"%s"}}}]\\n' "\${SIGNED_DIGEST:-$DIGEST}"
fi
`, { mode: 0o755 });
    writeFileSync(join(dir, 'sleep'), '#!/bin/sh\nprintf "sleep %s\\n" "$*" >> "$CALLS"\n', { mode: 0o755 });
    writeFileSync(join(dir, 'docker'), '#!/bin/sh\nprintf "docker %s\\n" "$*" >> "$CALLS"\nexit "${FAIL_PROMOTE:-0}"\n', { mode: 0o755 });
    const result = spawnSync('bash', ['--noprofile', '--norc', '-e', '-o', 'pipefail', '-c', publishing.map(({ run }) => run).join('\n')], {
      encoding: 'utf8',
      env: { ...process.env, PATH: `${dir}:${process.env.PATH}`, RUNNER_TEMP: dir,
        CALLS: join(dir, 'calls'), COUNT: join(dir, 'count'), IMAGE: image, DIGEST: digest,
        GITHUB_SHA: sha, GITHUB_REPOSITORY: 'example/sdk', ...env },
    });
    const calls = readFileSync(join(dir, 'calls'), 'utf8').trim().split('\n');
    return { ...result, calls, image, digest, sha };
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

test('publishes only a staged, signed and verified digest with the exact identity', () => {
  assert.deepEqual(publishing.map(({ name }) => name), [
    'Sign the pushed digest (keyless)', "Verify against this workflow's exact identity",
    'Promote the verified digest', 'Verify the published sdk tag',
  ]);
  const build = steps.find(({ name }) => name === 'Build and push staging image').run;
  assert.match(build, /--tag "\$IMAGE:staging-\$\{GITHUB_SHA\}-\$\{GITHUB_RUN_ID\}-\$\{GITHUB_RUN_ATTEMPT\}"/);
  assert.doesNotMatch(build, /--tag "\$IMAGE:sdk-/);
  assert.doesNotMatch(workflow, /continue-on-error/);
  const r = runPublishing();
  assert.equal(r.status, 0, r.stderr);
  assert.equal(r.calls.length, 4);
  assert.equal(r.calls[0], `cosign sign --yes ${r.image}@${r.digest}`);
  assert.match(r.calls[1], /--certificate-identity https:\/\/github.com\/example\/sdk\/\.github\/workflows\/docker-exchange-server-native.yml@refs\/heads\/master --certificate-oidc-issuer https:\/\/token.actions.githubusercontent.com/);
  assert.equal(r.calls[2], `docker buildx imagetools create --prefer-index=false --tag ${r.image}:sdk-${r.sha} ${r.image}@${r.digest}`);
  assert.ok(r.calls[3].endsWith(`${r.image}:sdk-${r.sha}`));
  assert.equal(r.calls[1].slice(0, r.calls[1].lastIndexOf(' ')), r.calls[3].slice(0, r.calls[3].lastIndexOf(' ')));
});

test('transient signing failures back off and recover before publishing', () => {
  const r = runPublishing({ FAIL_SIGNS: '2' });
  assert.equal(r.status, 0, r.stderr);
  assert.deepEqual(r.calls.filter((call) => call.startsWith('sleep ')), ['sleep 5', 'sleep 10']);
  assert.equal(r.calls.filter((call) => call.startsWith('cosign sign ')).length, 3);
  assert.equal(r.calls.filter((call) => call.startsWith('docker ')).length, 1);
});

test('exhausted signing retries fail loudly without verification or promotion', () => {
  const r = runPublishing({ FAIL_SIGNS: '5' });
  assert.notEqual(r.status, 0);
  assert.match(r.stdout, /::error::Image signing failed after 5 attempts/);
  assert.deepEqual(r.calls.filter((call) => call.startsWith('sleep ')), ['sleep 5', 'sleep 10', 'sleep 20', 'sleep 40']);
  assert.equal(r.calls.filter((call) => call.startsWith('cosign sign ')).length, 5);
  assert.ok(r.calls.every((call) => !call.startsWith('cosign verify ') && !call.startsWith('docker ')));
});

test('the fifth signing attempt can still publish successfully', () => {
  const r = runPublishing({ FAIL_SIGNS: '4' });
  assert.equal(r.status, 0, r.stderr);
  assert.equal(r.calls.filter((call) => call.startsWith('cosign sign ')).length, 5);
  assert.equal(r.calls.filter((call) => call.startsWith('docker ')).length, 1);
});

test('digest verification failure blocks promotion', () => {
  const r = runPublishing({ FAIL_VERIFY: 'all' });
  assert.notEqual(r.status, 0);
  assert.ok(r.calls.every((call) => !call.startsWith('docker ')));
});

test('promotion failure and final tag verification failure fail the workflow', () => {
  for (const env of [{ FAIL_PROMOTE: '1' }, { FAIL_TAG_VERIFY: '1' }, { SIGNED_DIGEST: `sha256:${'c'.repeat(64)}` }]) {
    const r = runPublishing(env);
    assert.notEqual(r.status, 0, JSON.stringify(env));
    assert.doesNotMatch(r.stdout, /signed, verified and published/);
  }
});
