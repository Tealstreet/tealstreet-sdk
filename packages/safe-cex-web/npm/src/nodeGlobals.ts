/** What bundled Node-style helpers expect to find. Injected per module: the page gets no globals. */
export { Buffer } from 'buffer/';

export const process = {
  env: {},
  version: '',
  versions: {},
  nextTick: (run: (...args: unknown[]) => void, ...args: unknown[]) => queueMicrotask(() => run(...args)),
};
