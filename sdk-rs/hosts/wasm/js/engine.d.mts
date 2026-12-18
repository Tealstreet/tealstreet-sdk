/** The wasm-bindgen engine module (`pkg/web` or `pkg/node`, built by `yarn rust:build-wasm`). */
import type { EntropyProvider, WasmEngineLike } from './host.mjs';

export class WasmEngine implements WasmEngineLike {
  failed(): boolean;
  capabilities(): string;
  construction(): string;
  /** Native construction failures throw Error with JSON-encoded venueError detail. */
  constructor(venue: string, optionsJson: string, signerSetupJson?:string);
  /** Configure identity/ID and jitter entropy before startup; signing stays independent. */
  setEntropy(source: EntropyProvider): void;
  /** Explicit independent override for signing nonces and salts, before startup only. */
  setSigningEntropy(source: EntropyProvider): void;
  /** JSON-encoded health counters. */
  health(): string;
  backgroundReadAdmission(token: number, expiresAt: number, now: number): string;
  start(now: number): string;
  command(json: string, now: number): string;
  takeFrame(now: number, marketOnly: boolean): Uint8Array | undefined;
  snapshotFrame(now: number): Uint8Array;
  accountSnapshotFrame(now: number): Uint8Array;
  wsOpen(socket: number, now: number): string;
  wsMessage(socket: number, text: string, now: number): string;
  /** Optional text fast paths; Paradex-only builds use wsMessage for controls. */
  wsMessageActions?(socket: number, text: string, now: number): string | undefined;
  wsMessageBytes?(socket: number, bytes: Uint8Array, now: number): string | undefined;
  wsBinary(socket: number, data: Uint8Array, now: number): string;
  wsClose(socket: number, code: number, now: number): string;
  wsRouteExhausted(socket: number, now: number): string;
  httpStart(request: number, status: number, headers: string, now: number): string;
  httpChunk(request: number, data: Uint8Array, now: number): string;
  httpEnd(request: number, now: number): string;
  httpFailed(request: number, error: string, now: number): string;
  reconnectRoutes(now: number): string;
  signingPending(attempt: number): boolean;
  /** Trusted pre-start negotiation; absent on builds without address-nonce. */
  setAddressSetupSupport?(protocol: 'publicAddressOwned'): void;
  initializeAddressSetup?(now: number, reinitialize: boolean): string;
  addressSetupReady?(): boolean;
  hostedWalletSigning?(toSign: string, outputFormat: string, now: number): string;
  addressSetupRetired?(token: string, now: number): string;
  /** Present only in builds with the sign-meta feature. */
  signMeta?(attempt: number): string | undefined;
  httpReadClass?(request: number): 0 | 1 | 2 | 3;
  /** Actual native command owning a managed request; independent of host timing attribution. */
  httpCommandOwner?(request: number): number | undefined;
  httpPreparationPending(preparation: string): boolean;
  httpPrepared(preparation: string, resource: string, expiresAt: number | undefined, now: number): string;
  /** `detail`: the host's redacted error class and message; older engines ignore it. */
  httpPreparationFailed(preparation: string, code: string, now: number, detail?: string): string;
  httpClaim(permit: string, now: number): string;
  httpGroupPending?(permit: string): boolean;
  httpClaimGroup?(permit: string, now: number, bounds: Float64Array): 0 | 1 | 2;
  /** Headers are name:value lines, with no added whitespace. */
  requiresExternalSigner(): boolean;
  /** JSON array of SignAlgorithm the JS provider can sign; omitted means unknown. */
  useExternalSigner(algorithmsJson?: string): void;
  coinbaseSigningMetadata?(): string;
  hostedSigningClock(now: number): string;
  prepareJoinProof(requestJson: string, now: number): string;
  prepareHostedSigning(inputJson: string, now: number): string;
  localHostedSigning(id: number, now: number): string;
  finishHostedSigning(id: number, resultJson: string, now: number): string;
  cancelHostedSigning(id: number): void;
  signed(attempt: number, resultJson: string, now: number): string;
  signFailed(attempt: number, code: 'refused' | 'timedOut' | 'invalidResult' | 'unavailable', now: number): string;
  prepareDispatch(now: number): string;
  timer(timer: number, now: number): string;
  /** `algos` builds (every family): JSON of `EnforcedRiskOpeningRequest` → `EnforcedRiskOpeningAnswer` (`host.d.mts`). */
  enforcedRiskOpening(requestJson: string): string;
  /** `algos` builds (every family): JSON of `EnforcedRiskAutoStopRequest` → `EnforcedRiskAutoStopAnswer` (`host.d.mts`). */
  enforcedRiskAutoStop(requestJson: string): string;
  free(): void;
}

/** Bytes of wasm linear memory currently reserved. */
export function wasmMemoryBytes(): number;

/** Web build only: fetch and instantiate the module. */
export default function init(module?: unknown): Promise<unknown>;

/** Resolved account choices without construction or I/O. */
export function resolveConstruction(venue: string, optionsJson: string): string;
