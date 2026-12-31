// Loads one server account record through the SDK reader of an older commit, the way an app does.
import { execFileSync } from 'node:child_process';
import { existsSync, mkdirSync, renameSync, rmSync, symlinkSync } from 'node:fs';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { isDeepStrictEqual } from 'node:util';

const ROOT = fileURLToPath(new URL('../../', import.meta.url));
const OUT = fileURLToPath(new URL('./out/released-reader/', import.meta.url));
const SOURCES = [
  'packages/safe-cex/src', 'packages/safe-cex/package.json',
  'sdk-rs/hosts/wasm/js', 'sdk-rs/hosts/wasm/package.json',
];
const git = (cwd, ...args) => execFileSync('git', args, { cwd, stdio: ['ignore', 'pipe', 'inherit'], maxBuffer: 1 << 28 });

// Capability enums, four bits each, in the record's second word (`Capabilities::write`).
const ENUM_FIELDS = [
  'account', 'cancelAll', 'leverageQuery', 'maxLeverage',
  'quantityUnits', 'positionHistory', 'closedPositionFormat', 'fillHistoryTime',
];
const OPTION_FIELDS = { accountGreeks: 12, rfq: 16 };
const CAPABILITIES = 19;

function hasCommit(commit) {
  try {
    execFileSync('git', ['cat-file', '-e', `${commit}^{commit}`], { cwd: ROOT, stdio: 'ignore' });
    return true;
  } catch {
    return false;
  }
}

/** Unpacks the reader's sources under `out/`, where only the reader itself resolves to that commit. */
function sources(commit) {
  if (!/^[0-9a-f]{40}$/.test(commit)) throw new Error(`Not a full SDK commit: ${commit}`);
  const directory = `${OUT}${commit}`;
  if (existsSync(directory)) return directory;
  const partial = `${directory}.${process.pid}`;
  mkdirSync(partial, { recursive: true });
  try {
    if (hasCommit(commit)) {
      execFileSync('tar', ['-x', '-C', partial], { input: git(ROOT, 'archive', commit, ...SOURCES) });
    } else {
      // CI's shallow checkout: download these files only, without touching the checkout itself.
      const origin = git(ROOT, 'remote', 'get-url', 'origin').toString().trim();
      git(partial, 'init', '--quiet');
      git(partial, 'remote', 'add', 'origin', origin);
      git(partial, 'sparse-checkout', 'set', '--no-cone', ...SOURCES.map((path) => `/${path}`));
      git(partial, 'fetch', '--quiet', '--no-tags', '--depth=1', '--filter=blob:none', 'origin', commit);
      git(partial, 'checkout', '--quiet', 'FETCH_HEAD');
    }
    mkdirSync(`${partial}/node_modules/@tealstreet`, { recursive: true });
    symlinkSync('../../sdk-rs/hosts/wasm', `${partial}/node_modules/@tealstreet/safe-cex-wasm`);
    // The package's own dependency versions, where they differ from the shared ones.
    if (existsSync(`${ROOT}packages/safe-cex/node_modules`))
      symlinkSync(`${ROOT}packages/safe-cex/node_modules`, `${partial}/packages/safe-cex/node_modules`);
    renameSync(partial, directory);
  } catch (error) {
    // Another process unpacked the same commit first.
    if (!existsSync(directory)) throw error;
  } finally {
    rmSync(partial, { recursive: true, force: true });
  }
  return directory;
}

/** Where a field a reader named in `unknown capability <field>` is: its word and its first bit there. */
function locate(view, field) {
  let offset = 16;
  for (let left = view.getUint16(6, true); left > 0; left--) {
    if (view.getUint16(offset, true) === CAPABILITIES) {
      const index = ENUM_FIELDS.indexOf(field);
      if (index >= 0) return { at: offset + 12, shift: index * 4 };
      const shift = OPTION_FIELDS[field.replace('optionCapabilities.', '')];
      return shift === undefined ? undefined : { at: offset + 16, shift };
    }
    offset += 8 + view.getUint32(offset + 4, true);
  }
  return undefined;
}
const viewOf = (record) => new DataView(record.buffer, record.byteOffset, record.byteLength);

/** The raw value of that field. */
export function rawCapability(record, field) {
  const view = viewOf(record);
  const found = locate(view, field);
  return found && (view.getUint32(found.at, true) >>> found.shift) & 0xf;
}

/** Puts `value` in that field, to show what a reader does with it. */
export function setRawCapability(record, field, value) {
  const view = viewOf(record);
  const { at, shift } = locate(view, field);
  view.setUint32(at, (view.getUint32(at, true) & ~(0xf << shift)) | (value << shift), true);
}

function refusal(record, error, app) {
  const message = error instanceof Error ? error.message : String(error);
  const field = /unknown capability (\S+)/.exec(message)?.[1];
  const value = field && rawCapability(record, field);
  if (value !== undefined) return `${field} = ${value} is not readable by ${app}`;
  const units = /unknown market quantity units (\d+)/.exec(message)?.[1];
  if (units) return `market quantityUnits = ${units} is not readable by ${app}`;
  return `${app} refuses the record: ${message}`;
}

// What an account screen shows. A field only a newer reader knows is not listed, so it cannot fail.
const ROWS = {
  markets: ['id', 'symbol', 'base', 'quote', 'active', 'precision', 'limits', 'contractSize', 'isInverse', 'isSpot'],
  tickers: ['id', 'symbol', 'bid', 'ask', 'last', 'mark', 'index', 'percentage', 'fundingRate', 'volume'],
  orders: [
    'id', 'symbol', 'status', 'type', 'side', 'price', 'amount', 'filled', 'remaining',
    'reduceOnly', 'clientOrderId', 'timeInForce', 'triggerType', 'takeProfit', 'stopLoss',
  ],
  positions: [
    'id', 'symbol', 'side', 'entryPrice', 'notional', 'leverage', 'marginType', 'positionMode',
    'unrealizedPnl', 'contracts', 'liquidationPrice',
  ],
};

function differences(store, expected, app) {
  const problems = [];
  const compare = (label, fields, row, wanted) => {
    for (const field of fields) {
      const got = row?.[field];
      const want = wanted[field];
      if (!isDeepStrictEqual(got, want))
        problems.push(`${label}.${field} = ${JSON.stringify(want)} is read as ${JSON.stringify(got)} by ${app}`);
    }
  };
  compare('balance', ['used', 'free', 'total', 'upnl'], store.balance, expected.balance);
  for (const [section, fields] of Object.entries(ROWS)) {
    const rows = store[section];
    if (rows.length !== expected[section].length)
      problems.push(`${section}: ${expected[section].length} rows are read as ${rows.length} by ${app}`);
    for (const wanted of expected[section]) {
      compare(`${section}[${wanted.id}]`, fields, rows.find((row) => row.id === wanted.id), wanted);
    }
  }
  for (const section of ['balance', 'markets', 'tickers', 'orders', 'positions']) {
    if (!store.loaded[section]) problems.push(`${section} is not loaded in ${app}`);
  }
  if (store.displayedPositions.length !== expected.positions.length)
    problems.push(`the positions table is not filled in ${app}`);
  return problems;
}

/** The app at `commit`, called `app` in what it cannot read: its key sealing, and an account that takes frames the way it does. */
export async function appAt(commit, app = 'the released app') {
  const load = (path) => import(pathToFileURL(`${sources(commit)}/${path}`));
  const { BaseExchange } = await load('packages/safe-cex/src/exchanges/base.ts');
  const { FrameStore } = await load('packages/safe-cex/src/store/frameStore.ts');
  const { sealDelegatedHandover } = await load('packages/safe-cex/src/delegatedHandover.ts');
  const { Frame } = await load('sdk-rs/hosts/wasm/js/wire.mjs');
  const account = (name) => {
    const store = new FrameStore();
    const exchange = new BaseExchange(name, {}, store);
    /** Loads one frame and returns its candles; a refusal says what the app cannot read. */
    const ingest = (record, snapshot) => {
      try {
        // BaseExchange.applyWorkerFrameBuffer runs these steps and only logs what they throw.
        const frame = new Frame(record.buffer.slice(record.byteOffset, record.byteOffset + record.byteLength));
        if (exchange.validateSourceFrameMetadata) {
          const capabilities = exchange.validateSourceFrameMetadata(frame);
          if (capabilities) exchange.adoptEngineCapabilities(capabilities);
        } else {
          // An app without that step (53.1) only logs a capability it cannot read, and still loads the account.
          try {
            const capabilities = frame.capabilities();
            if (capabilities) exchange.adoptEngineCapabilities(capabilities);
          } catch (error) {
            console.warn(`Not fatal there: ${refusal(record, error, app)}`);
          }
        }
        store.ingest(frame, { snapshot });
        return store.candles(frame);
      } catch (error) {
        throw new Error(refusal(record, error, app));
      }
    };
    return { store, ingest };
  };
  return { account, sealDelegatedHandover };
}

/** The reader of `commit`: gives every problem an app on it has with a record, or an empty list. */
export async function readerAt(commit, app) {
  const { account } = await appAt(commit, app);
  return (name, record, expected) => {
    const { store, ingest } = account(name);
    try {
      ingest(record, true);
    } catch (error) {
      return [error.message];
    }
    return differences(store, expected, app);
  };
}
