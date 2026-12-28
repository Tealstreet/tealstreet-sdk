import { readFileSync } from 'node:fs';

import * as engine from '@tealstreet/safe-cex-wasm/web';
import engineAsset from '../../../sdk-rs/hosts/wasm/pkg/web/safe_cex_wasm_bg.wasm' with { type: 'file' };
import { setWasmEngineLoader } from '@tealstreet/safe-cex/src/exchanges/rust/rust.exchange';
import { setEnforcedRiskPolicy } from '@tealstreet/cli-core/src/order/enforcedRisk/policy';
import { setAutoStopMaintainerClass, type WasmAutoStopMaintainerClass } from './auto-stop/core';
import type { SpikeEngineHostClass } from '@tealstreet/script-api-core/src/order/spikeTriggers/wasmEngine';
import { setSpikeEngineHostClass } from './spike-triggers/core';

/** The enforced-risk exports of the combined engine (feature `enforced-risk`, TEAL-751). */
interface EnforcedRiskExports {
  readonly enforcedRiskCall?: (op: string, input: string) => string;
  readonly AutoStopMaintainer?: WasmAutoStopMaintainerClass;
  /** The spike rule engine (TEAL-1316). */
  readonly SpikeEngineHost?: SpikeEngineHostClass;
}

const enforcedRiskExports = engine as unknown as EnforcedRiskExports;

// Bun embeds this asset into standalone releases. Its fs API also reads the
// virtual embedded path, so no package install or writable extraction is needed.
let initialization: Promise<typeof engine> | undefined;
export const loadBundledRustEngine = () =>
  (initialization ??= (async () => {
    // wasm-bindgen types describe raw WASM exports; Bun's file import returns a path.
    await engine.default({ module_or_path: readFileSync(engineAsset as unknown as string) });
    // every enforced-risk decision the CLI makes is the crate's, through this one call
    const call = enforcedRiskExports.enforcedRiskCall;
    if (typeof call === 'function') setEnforcedRiskPolicy((op, input) => call(op, input));
    const Maintainer = enforcedRiskExports.AutoStopMaintainer;
    if (typeof Maintainer === 'function') setAutoStopMaintainerClass(Maintainer);
    const SpikeHost = enforcedRiskExports.SpikeEngineHost;
    if (typeof SpikeHost === 'function') setSpikeEngineHostClass(SpikeHost);
    return engine;
  })().catch((error) => {
    initialization = undefined;
    throw error;
  }));

setWasmEngineLoader(loadBundledRustEngine);
