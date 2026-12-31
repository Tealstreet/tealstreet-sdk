import { existsSync, statSync } from 'node:fs';
import { createRequire, registerHooks } from 'node:module';
import { dirname, join, resolve as resolvePath } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

/**
 * Module resolution for the NX-tier oracle, for `require` and `import` alike (tsx loads these as CommonJS):
 * `@/` resolves into the NX checkout's `apps/web/src` (the web tsconfig's path); the shared core resolves to
 * this checkout's copy, the one the crate ports; and the modules the web tests mock resolve to `stubs/`.
 */

const nxRoot = process.env.ENFORCED_RISK_NX_ROOT ?? '';
const here = __dirname;
const mirrorRoot = resolvePath(here, '../../../../..');
const webSrc = join(nxRoot, 'apps/web/src');
const webRequire = createRequire(join(webSrc, 'index.ts'));

/** Web modules replaced as the web tests mock them (`vi.mock`), by their path under `apps/web/src`. */
const STUBS: Record<string, string> = {
  'components/toasts/warningToast': 'toasts.ts',
  'components/toasts/infoToast': 'toasts.ts',
  'utils/notifications/notify': 'notify.ts',
  'order/accountBinding': 'accountBinding.ts',
  'order/submitOrderAmend': 'sends.ts',
  'order/createStopLossOrder': 'sends.ts',
  'order/cancelOrders': 'sends.ts',
  'order/amendIntent': 'sends.ts',
  'order/enforcedRiskLiveBook': 'liveBook.ts',
  'order/enforcedRiskReservations': 'reservations.ts',
  'order/enforcedRiskGate': 'gate.ts',
};
/** Packages replaced the same way. */
const BARE_STUBS: Record<string, string> = {
  'react-toastify': 'reactToastify.ts',
  '@tealstreet/theme': 'inert.cjs',
};

const file = (path: string) => {
  for (const candidate of [`${path}.ts`, `${path}.tsx`, join(path, 'index.ts'), path])
    if (existsSync(candidate) && statSync(candidate).isFile()) return candidate;
  return path;
};

const stubbed = (target: string) => {
  const rest = target.slice(webSrc.length + 1).replace(/\.tsx?$/, '');
  const stub = STUBS[rest];
  return stub ? join(here, 'stubs', stub) : undefined;
};

const parentPath = (parentURL: string | undefined) =>
  parentURL === undefined ? undefined : parentURL.startsWith('file:') ? fileURLToPath(parentURL) : parentURL;

registerHooks({
  resolve(specifier, context, nextResolve) {
    const parent = parentPath(context.parentURL);
    let target: string | undefined;
    if (/\.(css|scss|svg|png|jpe?g|gif|webp|mp3|wav)$/.test(specifier)) {
      target = join(here, 'stubs', 'asset.ts');
    } else if (specifier.startsWith('@/')) {
      const path = file(join(webSrc, specifier.slice(2)));
      target = stubbed(path) ?? path;
    } else if (specifier.startsWith('@tealstreet/script-api-core/')) {
      target = file(
        join(mirrorRoot, 'packages/script-api-core', specifier.slice('@tealstreet/script-api-core/'.length)),
      );
    } else if (specifier.startsWith('.') && parent?.startsWith(webSrc)) {
      target = stubbed(file(resolvePath(dirname(parent), specifier)));
    } else if (BARE_STUBS[specifier] !== undefined) {
      target = join(here, 'stubs', BARE_STUBS[specifier]);
    } else if (parent?.startsWith(here) && !/^(\.|\/|node:|file:)/.test(specifier)) {
      // this harness shares the web app's packages (one jotai), so it resolves bare names from there
      target = webRequire.resolve(specifier);
    }
    return nextResolve(target === undefined ? specifier : pathToFileURL(target).href, context);
  },
});

export const NX_ROOT = nxRoot;
export const MIRROR_ROOT = mirrorRoot;
void dirname;
