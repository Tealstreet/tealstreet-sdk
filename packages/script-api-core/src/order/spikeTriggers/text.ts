/** Where the trader's words come from: the web passes its translator, a host without translations `englishText`. */
export type SpikeText = (key: string, defaultValue: string, values?: Record<string, unknown>) => string;

/** The English default with its values filled in. */
export const englishText: SpikeText = (_key, defaultValue, values = {}) =>
  defaultValue.replace(/{{(\w+)}}/g, (_, name: string) => String(values[name]));
