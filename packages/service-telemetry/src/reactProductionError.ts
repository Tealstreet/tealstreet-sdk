const voidTags = [
  'area',
  'base',
  'br',
  'col',
  'embed',
  'hr',
  'img',
  'input',
  'keygen',
  'link',
  'meta',
  'param',
  'source',
  'track',
  'wbr',
  'menuitem',
];
const typeofNames = ['undefined', 'null', 'object', 'string', 'number', 'boolean', 'symbol', 'bigint', 'function'];
const fiberTag = (arg: string): boolean => /^\d{1,2}$/.test(arg);
const oneOf =
  (values: readonly string[]) =>
  (arg: string): boolean =>
    values.some((value) => encodeURIComponent(value) === arg);
const empty = (arg: string): boolean => arg === '';

// React's own codes whose arguments are drawn from closed sets, by arity.
// Codes with free-form arguments (31's object keys, 65, 443, 444, 438, 490…) are absent.
const reactErrorArgs: ReadonlyMap<string, ReadonlyArray<(arg: string) => boolean>> = new Map([
  ['130', [oneOf(typeofNames), empty]],
  ['137', [oneOf(voidTags)]],
  ['156', [fiberTag]],
  ['399', [oneOf(voidTags)]],
  ['418', [oneOf(['HTML', 'text']), empty]],
  ['435', [fiberTag]],
  ['545', [oneOf(['`<html>`', '`<head>`', '`<body>`'])]],
]);

const reactProductionError =
  /^Minified React error #(\d{1,4}); visit https:\/\/react\.dev\/errors\/(\d{1,4})\?args\[\]=([^\s&]*)((?:&args\[\]=[^\s&]*)*) for the full message or use the non-minified dev environment for full errors and additional helpful warnings\.$/;

/**
 * Sentry's React decoder needs these query args, which query stripping removed
 * (TEAL-557). Only the whole template with every encoded arg in its code's closed set qualifies.
 */
export const isReactProductionErrorMessage = (value: string): boolean => {
  const match = reactProductionError.exec(value);
  if (!match || match[1] !== match[2]) return false;
  const expected = reactErrorArgs.get(match[1]);
  const args = [match[3], ...match[4].split('&args[]=').slice(1)];
  return expected !== undefined && args.length === expected.length && args.every((arg, index) => expected[index](arg));
};
