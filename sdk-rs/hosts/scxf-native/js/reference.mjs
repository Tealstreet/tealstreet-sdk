// The native decoder's output format (revision-1 sections), written from a value the JS reader decoded,
// plus the host side that turns that output back into the value. The corpus test
// checks the Rust decoder against `toNativeText`, and `fromNativeText` against the
// JS reader, so the two halves together prove the native path equals wire.mjs.

export const PATCH = { UNDEFINED: 0, NAN: 1, INFINITY: 2, NEG_INFINITY: 3 };

const hex = (unit) => `\\u${unit.toString(16).padStart(4, '0')}`;

/** A JSON string escaping quotes, backslashes and control characters, as the Rust writer does. */
export function jsonString(text) {
  let out = '"';
  for (let i = 0; i < text.length; i++) {
    const unit = text.charCodeAt(i);
    if (unit === 0x22) out += '\\"';
    else if (unit === 0x5c) out += '\\\\';
    else if (unit < 0x20) out += hex(unit);
    else out += text[i];
  }
  return `${out}"`;
}

/** Rust's `{:e}`: shortest round-trip digits in exponent form (`1.5e21`, `3e0`). */
export const numberText = (n) => (Object.is(n, -0) ? '-0' : n === 0 ? '0' : n.toExponential().replace('e+', 'e'));

/** `{ json, patches }` for a decoded native-store value; patches is '' when none. */
export function toNativeText(value) {
  const patches = [];
  const path = [];
  const patch = (code) => patches.push(`[${[code, ...path].join(',')}]`);
  const write = (v) => {
    if (v === undefined) {
      patch(PATCH.UNDEFINED);
      return 'null';
    }
    if (v === null) return 'null';
    if (v === true) return 'true';
    if (v === false) return 'false';
    if (typeof v === 'number') {
      if (Number.isNaN(v)) {
        patch(PATCH.NAN);
        return 'null';
      }
      if (v === Infinity || v === -Infinity) {
        patch(v > 0 ? PATCH.INFINITY : PATCH.NEG_INFINITY);
        return 'null';
      }
      return numberText(v);
    }
    if (typeof v === 'string') return jsonString(v);
    if (Array.isArray(v)) {
      const items = [];
      for (let i = 0; i < v.length; i++) {
        path.push(String(i));
        items.push(write(v[i]));
        path.pop();
      }
      return `[${items.join(',')}]`;
    }
    const items = [];
    for (const key of Object.keys(v)) {
      path.push(jsonString(key));
      items.push(`${jsonString(key)}:${write(v[key])}`);
      path.pop();
    }
    return `{${items.join(',')}}`;
  };
  const json = write(value);
  return { json, patches: patches.length ? `[${patches.join(',')}]` : '' };
}

const SPECIAL = [undefined, NaN, Infinity, -Infinity];

/** Applies patch text to a parsed value; returns the (possibly replaced) root. */
export function applyPatches(root, patches) {
  for (const [code, ...path] of patches) {
    const special = SPECIAL[code];
    if (path.length === 0) {
      root = special;
      continue;
    }
    let target = root;
    for (let i = 0; i < path.length - 1; i++) target = target[path[i]];
    const key = path[path.length - 1];
    // A key such as `__proto__` is an own data property, as JSON.parse made it.
    Object.defineProperty(target, key, { value: special, writable: true, enumerable: true, configurable: true });
  }
  return root;
}

export const fromNativeText = (json, patches) =>
  patches ? applyPatches(JSON.parse(json), JSON.parse(patches)) : JSON.parse(json);

/** Strict structural equality: own enumerable keys in order, Object.is numbers, array holes. */
export function sameValue(a, b, path = '$') {
  if (typeof a !== typeof b) return `${path}: ${typeof a} != ${typeof b}`;
  if (a === null || b === null || typeof a !== 'object') {
    return Object.is(a, b) ? undefined : `${path}: ${String(a)} != ${String(b)}`;
  }
  if (Array.isArray(a) !== Array.isArray(b)) return `${path}: array mismatch`;
  if (Object.getPrototypeOf(a) !== Object.getPrototypeOf(b)) return `${path}: prototype mismatch`;
  const ka = Reflect.ownKeys(a);
  const kb = Reflect.ownKeys(b);
  if (ka.length !== kb.length) return `${path}: ${ka.length} keys != ${kb.length}`;
  for (let i = 0; i < ka.length; i++) {
    if (ka[i] !== kb[i]) return `${path}: key ${String(ka[i])} != ${String(kb[i])}`;
    const da = Object.getOwnPropertyDescriptor(a, ka[i]);
    const db = Object.getOwnPropertyDescriptor(b, kb[i]);
    if (da.enumerable !== db.enumerable || da.writable !== db.writable || da.configurable !== db.configurable)
      return `${path}.${String(ka[i])}: descriptor mismatch`;
    const diff = sameValue(da.value, db.value, `${path}.${String(ka[i])}`);
    if (diff) return diff;
  }
  return undefined;
}
