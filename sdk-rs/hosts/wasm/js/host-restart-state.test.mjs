import assert from 'node:assert/strict';
import test from 'node:test';
import { EngineHost } from './host.mjs';

const rig = (methods) => {
  const engine = { command: () => '[]', ...methods };
  const transport = { now: () => 5, setTimeout: () => 1, clearTimeout() {}, request() {} };
  return new EngineHost(engine, transport, {});
};

test('restart state passes the scope and exact bytes through to the engine', () => {
  const seen = [];
  const host = rig({
    exportRestartState: (scope) => (seen.push(['export', scope]), new Uint8Array([7, 8])),
    restoreRestartState: (scope, bytes) => (seen.push(['restore', scope, [...bytes]]), scope === 'bingx:a'),
  });
  assert.deepEqual([...host.exportRestartState('bingx:a')], [7, 8]);
  assert.equal(host.restoreRestartState('bingx:a', new Uint8Array([1, 2]).buffer), true);
  assert.equal(host.restoreRestartState('bingx:b', new Uint8Array([1])), false);
  assert.deepEqual(seen, [
    ['export', 'bingx:a'],
    ['restore', 'bingx:a', [1, 2]],
    ['restore', 'bingx:b', [1]],
  ]);
});

test('an engine without restart state, or a disposed one, keeps and restores nothing', () => {
  const older = rig({});
  assert.equal(older.exportRestartState('bingx:a'), undefined);
  assert.equal(older.restoreRestartState('bingx:a', new Uint8Array([1])), false);
  const disposed = rig({ exportRestartState: () => new Uint8Array([1]), restoreRestartState: () => true });
  disposed.dispose();
  assert.equal(disposed.exportRestartState('bingx:a'), undefined);
  assert.equal(disposed.restoreRestartState('bingx:a', new Uint8Array([1])), false);
});
