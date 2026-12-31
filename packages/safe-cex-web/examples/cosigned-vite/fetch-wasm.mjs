// Puts one release's wasm where the loader imports it: node fetch-wasm.mjs <release-tag>
import { mkdir, writeFile } from 'node:fs/promises';

import { betaVenueFamilies } from '@tealstreet/safe-cex-wasm/beta-venues';

const tag = process.argv[2];
if (!tag) throw new Error('Usage: node fetch-wasm.mjs <release-tag>');
const pkg = new URL('../../../../sdk-rs/hosts/wasm/pkg/web/', import.meta.url);

for (const family of betaVenueFamilies) {
  await mkdir(new URL(`${family}/`, pkg), { recursive: true });
  for (const file of ['safe_cex_wasm.js', 'safe_cex_wasm_bg.wasm']) {
    const url = `https://github.com/Tealstreet/tealstreet-sdk/releases/download/${tag}/beta-wasm-${family}-${file}`;
    const response = await fetch(url);
    if (!response.ok) throw new Error(`${url}: ${response.status}`);
    await writeFile(new URL(`${family}/${file}`, pkg), new Uint8Array(await response.arrayBuffer()));
  }
}
