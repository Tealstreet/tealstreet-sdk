/**
 * The two approvals that only an account's main wallet can sign: an API wallet, and the builder fee.
 * Messages and sending only: no wallet and no `ethers`, so the browser client can use it too.
 */
import type { Signature } from './hyperliquid.types';

import { BASE_URLS } from './hyperliquid.types';

const ARBITRUM_ONE = 42161;
const ARBITRUM_SEPOLIA = 421614;

/** The signed fields between `hyperliquidChain` and `nonce`, in the order that Hyperliquid hashes them. */
const FIELDS = {
  approveAgent: { name: 'ApproveAgent', agentAddress: 'address', agentName: 'string' },
  approveBuilderFee: { name: 'ApproveBuilderFee', maxFeeRate: 'string', builder: 'address' },
} as const;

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

const chainOf = ({ testnet, chainId = testnet ? ARBITRUM_SEPOLIA : ARBITRUM_ONE }: ApprovalContext) => chainId;

/** What the main wallet signs for this approval (EIP-712). */
export function approvalTypedData(approval: HyperliquidApproval, context: ApprovalContext) {
  const { type, ...values } = approval;
  const { name, ...fields } = FIELDS[type];
  const primaryType = `HyperliquidTransaction:${name}`;
  const types = {
    [primaryType]: Object.entries({ hyperliquidChain: 'string', ...fields, nonce: 'uint64' }).map(([field, kind]) => ({
      name: field,
      type: kind as string,
    })),
  };
  return {
    domain: {
      name: 'HyperliquidSignTransaction',
      version: '1',
      chainId: chainOf(context),
      verifyingContract: '0x0000000000000000000000000000000000000000',
    },
    types,
    primaryType,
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
        signatureChainId: `0x${chainOf(context).toString(16)}`,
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
