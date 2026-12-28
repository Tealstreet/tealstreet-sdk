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
    restoreRestartState: (scope, bytes) => (seen.push(['restore', scope, [...bytes]]), scope === 'bingx:a' ? 0 : -1),
    restartLinkCount: () => 4,
    restartLinksDropped: () => 1,
  });
  assert.deepEqual([...host.exportRestartState('bingx:a')], [7, 8]);
  assert.equal(host.restoreRestartState('bingx:a', new Uint8Array([1, 2]).buffer), true);
  assert.equal(host.restoreRestartState('bingx:b', new Uint8Array([1])), false);
  assert.deepEqual(host.restartLinks(), { held: 4, droppedOpen: 1, refusal: 'account' });
  assert.equal(host.restoreRestartState('bingx:a', new Uint8Array([1, 2])), true);
  assert.deepEqual(host.restartLinks(), { held: 4, droppedOpen: 1 });
  assert.deepEqual(rig({ restartLinkCount: () => 4 }).restartLinks(), { held: 4 });
  assert.deepEqual(seen.slice(0, 3), [
    ['export', 'bingx:a'],
    ['restore', 'bingx:a', [1, 2]],
    ['restore', 'bingx:b', [1]],
  ]);
});

test('an engine without restart state, or a disposed one, keeps and restores nothing', () => {
  const older = rig({});
  assert.equal(older.exportRestartState('bingx:a'), undefined);
  assert.equal(older.restoreRestartState('bingx:a', new Uint8Array([1])), false);
  assert.equal(older.restartLinks(), undefined);
  // One built before refusals had reasons answers true or false.
  assert.equal(rig({ restoreRestartState: () => true }).restoreRestartState('bingx:a', new Uint8Array([1])), true);
  const disposed = rig({ exportRestartState: () => new Uint8Array([1]), restoreRestartState: () => 0 });
  disposed.dispose();
  assert.equal(disposed.exportRestartState('bingx:a'), undefined);
  assert.equal(disposed.restoreRestartState('bingx:a', new Uint8Array([1])), false);
});
