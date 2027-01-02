/** `fn_claim_spike_firing`'s answers, the engine's `RecordResult`. Only `landed` may send an order. */
export const SPIKE_CLAIM_ANSWERS = ['landed', 'claimedElsewhere', 'ruleChanged', 'settingsMoved', 'failed'] as const;
export type SpikeClaimAnswer = (typeof SPIKE_CLAIM_ANSWERS)[number];
