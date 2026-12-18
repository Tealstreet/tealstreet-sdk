let initialization;

async function initialize() {
  // The pin carries these files with Bybit, and the import loads only the policy.
  const module = await import('../pkg/web/bybit/planned_stop_policy.js');
  await module.default();
  return module.WasmPlannedStops;
}

export async function loadPlannedStopPolicy() {
  initialization ??= initialize().catch((error) => {
    initialization = undefined;
    throw error;
  });
  const WasmPlannedStops = await initialization;
  return new WasmPlannedStops();
}
