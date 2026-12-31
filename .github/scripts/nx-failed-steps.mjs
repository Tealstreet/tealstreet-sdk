import { appendFileSync, existsSync, readFileSync } from 'node:fs';
import { join } from 'node:path';

// Checkout and setup failures print nothing of the gate's own, so each failed step is named with its kind.
const INFRA = 'infra: runner setup, checkout or NX baseline selection failed';
const STEP = 'NX step failed: see its diagnosis above';
// How far the nx-candidate action came, as it wrote to `nx-stage`.
const STAGES = {
  admission: 'configuration: not a maintainer branch, or NX_INTEGRATION_DEPLOY_KEY is missing',
  checkout: INFRA,
  overlay: 'overlay refused: see the overlay diagnosis above',
  tree: 'infra: this job did not rebuild the NX candidate the base job checked',
};
const SETUP = new Set(['gate', 'wasm-tools', 'wasm-assets']);

const { STEPS, RUNNER_TEMP, GITHUB_STEP_SUMMARY } = process.env;
const stageFile = join(RUNNER_TEMP, 'nx-stage');
const stage = existsSync(stageFile) ? readFileSync(stageFile, 'utf8').trim() : 'checkout';
// One `id=outcome` line per step.
for (const [id, outcome] of STEPS.trim().split('\n').map((line) => line.trim().split('='))) {
  if (outcome !== 'failure') continue;
  const name = id === 'nx' ? `nx (${stage})` : id;
  const kind = id === 'nx' ? STAGES[stage] ?? STEP : SETUP.has(id) ? INFRA : STEP;
  console.log(`NX failed step ${name}: ${kind}`);
  if (GITHUB_STEP_SUMMARY) appendFileSync(GITHUB_STEP_SUMMARY, `- failed step \`${name}\`: ${kind}\n`);
}
