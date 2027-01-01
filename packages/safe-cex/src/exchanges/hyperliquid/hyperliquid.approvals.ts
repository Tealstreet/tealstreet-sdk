/**
 * The two approvals that only an account's main wallet can sign: an API wallet, and the builder fee.
 * Messages and sending only: no wallet and no `ethers`, so the browser client can use it too.
 */
import type { Signature } from './hyperliquid.types';

import { BASE_URLS } from './hyperliquid.types';

/** The domain that is signed (EIP-712), by default on Arbitrum One. */
export const HYPERLIQUID_BUILDER_DOMAIN = {
  name: 'HyperliquidSignTransaction',
  version: '1',
  chainId: 42161,
  verifyingContract: '0x0000000000000000000000000000000000000000' as const,
};

/** For the test network, by default on Arbitrum Sepolia. */
export const HYPERLIQUID_BUILDER_DOMAIN_TESTNET = { ...HYPERLIQUID_BUILDER_DOMAIN, chainId: 421614 };

/** Hyperliquid hashes the fields in this order. The web app's multisig page builds its own message from the second one. */
export const APPROVE_AGENT_TYPES = {
  'HyperliquidTransaction:ApproveAgent': [
    { name: 'hyperliquidChain', type: 'string' },
    { name: 'agentAddress', type: 'address' },
    { name: 'agentName', type: 'string' },
    { name: 'nonce', type: 'uint64' },
  ],
};
export const APPROVE_BUILDER_FEE_TYPES = {
  'HyperliquidTransaction:ApproveBuilderFee': [
    { name: 'hyperliquidChain', type: 'string' },
    { name: 'maxFeeRate', type: 'string' },
    { name: 'builder', type: 'address' },
    { name: 'nonce', type: 'uint64' },
  ],
};

export type HyperliquidApproval =
  | { type: 'approveAgent'; agentAddress: string; agentName: string }
  | { type: 'approveBuilderFee'; maxFeeRate: string; builder: string };

export interface ApprovalContext {
  /** In milliseconds. Every approval of an account needs its own. */
  nonce: number;
  testnet?: boolean;
  /** The chain in the signed domain, Arbitrum by default. Hyperliquid takes any that `signatureChainId` names too. */
  chainId?: number;
}

function domainOf({ testnet, chainId }: ApprovalContext) {
  const domain = testnet ? HYPERLIQUID_BUILDER_DOMAIN_TESTNET : HYPERLIQUID_BUILDER_DOMAIN;
  return chainId === undefined ? domain : { ...domain, chainId };
}

/** What the main wallet signs for this approval (EIP-712). */
export function approvalTypedData(approval: HyperliquidApproval, context: ApprovalContext) {
  const { type, ...values } = approval;
  const types: Record<string, { name: string; type: string }[]> =
    type === 'approveAgent' ? APPROVE_AGENT_TYPES : APPROVE_BUILDER_FEE_TYPES;
  return {
    domain: domainOf(context),
    types,
    primaryType: Object.keys(types)[0]!,
    message: { hyperliquidChain: context.testnet ? 'Testnet' : 'Mainnet', ...values, nonce: context.nonce },
  };
}

/** Sends a signed approval. Resolves with Hyperliquid's answer, and rejects if there is none that can be read. */
export async function postApproval(
  approval: HyperliquidApproval,
  signature: Signature,
  context: ApprovalContext,
  signal?: AbortSignal,
): Promise<{ status?: string; response?: unknown }> {
  const { type, ...fields } = approval;
  const { nonce, testnet } = context;
  const response = await fetch(`${testnet ? BASE_URLS.TESTNET : BASE_URLS.PRODUCTION}/exchange`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({
      action: {
        type,
        hyperliquidChain: testnet ? 'Testnet' : 'Mainnet',
        signatureChainId: `0x${domainOf(context).chainId.toString(16)}`,
        ...fields,
        nonce,
      },
      signature,
      nonce,
    }),
    ...(signal && { signal }),
  });
  return (await response.json()) as { status?: string; response?: unknown };
}
