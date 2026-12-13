const test = require('node:test');

// Throwaway TEAL-544 proof: a synchronous 200 s test must fail the run. Reverted by the next commit.
test('synchronous 200 s probe', () => {
  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 200_000);
});
