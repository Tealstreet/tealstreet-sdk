import {
  delegatedKeys as keys,
  delegatedNumber as number,
  delegatedRecord as record,
  delegatedTarget as target,
} from './delegatedWriteParams';

/** What a grid trades. The server's planner says which numbers make a grid, and why others don't. */
export type GridRange = {
  side: 'long' | 'short';
  lower: number;
  upper: number;
  levels: number;
  spacing: 'arithmetic' | 'geometric';
  /** Total opening size, in base units. */
  size: number;
  /** In the quote currency. Reaching it closes the position. */
  maxLoss: number;
};

/** The server's answer to `grid:plan`, sent back unchanged with the start it confirms. */
export type GridPlan = {
  levels: { open: number; close: number }[];
  levelSize: number;
  notional: number;
  stopPrice: number;
  /** An estimate. Null when no price liquidates the grid. */
  liquidationPrice: number | null;
};

/** The `grid:plan` event. `requestId` is the one that was asked with. */
export type GridPlanAnswer = { requestId: string } & (
  | { plan: GridPlan; error?: undefined }
  | { error: string; plan?: undefined }
);

/**
 * What `grid:state` needs to restore a grid. A device keeps the copy with the higher `revision`
 * of each grid ID, and never lets one with a lower revision overwrite it.
 */
export type SavedGrid = { revision: number; packed: string };

export type GridSettings = {
  reanchor?: boolean;
  /** What happens to the position when the duration ends. `keep` by default. */
  onDuration?: 'keep' | 'close';
  durationMs?: number;
};

/** A new range needs the plan the trader confirmed for it. */
export type GridUpdate = { id: string } & Omit<GridSettings, 'durationMs'> & {
    /** Null removes it. */
    durationMs?: number | null;
  } & ({ range: GridRange; plan: GridPlan } | { range?: undefined; plan?: undefined });

export type RestoredGrid = {
  id: string;
  symbol: string;
  status: 'running' | 'paused' | 'stopping' | 'stopped';
  saved: SavedGrid;
};

export type DelegatedGridAction =
  /** Places nothing. The answer is a `grid:plan` event. */
  | { kind: 'algo'; op: 'grid:plan'; data: { requestId: string; symbol: string } & GridRange }
  | { kind: 'algo'; op: 'grid:start'; data: { id: string; symbol: string; plan: GridPlan } & GridRange & GridSettings }
  | { kind: 'algo'; op: 'grid:update'; data: GridUpdate }
  | { kind: 'algo'; op: 'grid:pause' | 'grid:resume'; data: { id: string } }
  /** `close` also closes the position. Otherwise it stays, and so do its stops. */
  | { kind: 'algo'; op: 'grid:stop'; data: { id: string; close: boolean } }
  /** Restored grids arrive paused. Send one grid per action: a message holds 64 KB at most. */
  | { kind: 'algo'; op: 'grid:state'; data: RestoredGrid[] };

const rangeFields = ['side', 'lower', 'upper', 'levels', 'spacing', 'size', 'maxLoss'];
const planFields = ['levels', 'levelSize', 'notional', 'stopPrice', 'liquidationPrice'];
const MAX_LEVELS = 50;
const MAX_RESTORED = 32;

const uint = (v: unknown) => number(v) && Number.isInteger(v) && v <= 0xffff_ffff;

const range = (v: Record<string, unknown>) =>
  (v.side === 'long' || v.side === 'short') &&
  (v.spacing === 'arithmetic' || v.spacing === 'geometric') &&
  uint(v.levels) &&
  [v.lower, v.upper, v.size, v.maxLoss].every(number);

const settings = (v: Record<string, unknown>) =>
  (!('reanchor' in v) || typeof v.reanchor === 'boolean') &&
  (!('onDuration' in v) || v.onDuration === 'keep' || v.onDuration === 'close');

const plan = (v: unknown) =>
  record(v) &&
  keys(v, planFields) &&
  Array.isArray(v.levels) &&
  v.levels.length > 0 &&
  v.levels.length <= MAX_LEVELS &&
  v.levels.every(
    (level) => record(level) && keys(level, ['open', 'close']) && number(level.open) && number(level.close),
  ) &&
  [v.levelSize, v.notional, v.stopPrice].every(number) &&
  (v.liquidationPrice === null || number(v.liquidationPrice));

const restored = (v: unknown) =>
  record(v) &&
  keys(v, ['id', 'symbol', 'status', 'saved']) &&
  target(v.id) &&
  target(v.symbol) &&
  ['running', 'paused', 'stopping', 'stopped'].some((status) => v.status === status) &&
  record(v.saved) &&
  keys(v.saved, ['revision', 'packed']) &&
  uint(v.saved.revision) &&
  typeof v.saved.packed === 'string' &&
  v.saved.packed.length > 0;

/** The same closed payloads as the server's `full_writes::grid`, checked against shared cases. */
export function isDelegatedGridData(op: unknown, d: unknown): boolean {
  if (op === 'grid:state') return Array.isArray(d) && d.length > 0 && d.length <= MAX_RESTORED && d.every(restored);
  if (!record(d)) return false;
  switch (op) {
    case 'grid:plan':
      return keys(d, ['requestId', 'symbol', ...rangeFields]) && target(d.requestId) && target(d.symbol) && range(d);
    case 'grid:start':
      return (
        keys(d, ['id', 'symbol', 'reanchor', 'onDuration', 'durationMs', 'plan', ...rangeFields]) &&
        target(d.id) &&
        target(d.symbol) &&
        range(d) &&
        settings(d) &&
        (!('durationMs' in d) || number(d.durationMs)) &&
        plan(d.plan)
      );
    case 'grid:update':
      return (
        keys(d, ['id', 'reanchor', 'onDuration', 'durationMs', 'range', 'plan']) &&
        target(d.id) &&
        ['reanchor', 'onDuration', 'durationMs', 'range'].some((field) => field in d) &&
        settings(d) &&
        (!('durationMs' in d) || d.durationMs === null || number(d.durationMs)) &&
        'range' in d === 'plan' in d &&
        (!('range' in d) || (record(d.range) && keys(d.range, rangeFields) && range(d.range) && plan(d.plan)))
      );
    case 'grid:pause':
    case 'grid:resume':
      return keys(d, ['id']) && target(d.id);
    case 'grid:stop':
      return keys(d, ['id', 'close']) && target(d.id) && typeof d.close === 'boolean';
    default:
      return false;
  }
}
