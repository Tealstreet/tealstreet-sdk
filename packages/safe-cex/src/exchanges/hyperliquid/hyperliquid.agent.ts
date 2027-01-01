/**
 * Hyperliquid Agent Wallet Utilities
 *
 * This module provides functions for creating and managing agent (API) wallets
 * on Hyperliquid. Agent wallets are limited-permission wallets that can only
 * trade on behalf of the main wallet - they cannot withdraw or transfer funds.
 *
 * @see https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api
 */

import { ethers } from 'ethers';

import { approvalTypedData, postApproval } from './hyperliquid.approvals';
import { Signature } from './hyperliquid.types';

export { APPROVE_AGENT_TYPES } from './hyperliquid.approvals';

// Window.ethereum is declared globally in src/env.d.ts (EthereumProvider)

export interface AgentWalletCreationResult {
  success: boolean;
  message: string;
  agentAddress?: string;
  agentPrivateKey?: string;
}

/**
 * Generate a unique agent wallet name with random suffix
 * Format: "Tealstreet XXXX" (15 chars, within 16 char limit)
 */
export function generateAgentWalletName(): string {
  const chars = 'abcdefghijklmnopqrstuvwxyz0123456789';
  let suffix = '';
  for (let i = 0; i < 4; i++) {
    suffix += chars.charAt(Math.floor(Math.random() * chars.length));
  }
  return `Tealstreet ${suffix}`;
}

/** What a wallet answers without asking its owner. One that stays silent here is stuck, and nobody should wait for it. */
const ANSWERED_AT_ONCE = ['eth_chainId', 'eth_accounts'];
const WALLET_TIMEOUT_MS = 10_000;
export const WALLET_SILENT =
  'The wallet did not answer within 10 seconds, so nothing was sent. Unlock it or reload the page, then try again.';

/**
 * The same wallet, with a time limit on those questions. A connection or a signature may take its owner as long as they need.
 * It is asked for its chain once before `ethers` gets it: `ethers` does that first too, and repeats it without end.
 */
export async function answeringWallet(wallet: EthereumProvider): Promise<EthereumProvider> {
  const limited: EthereumProvider = {
    request: async (args) => {
      if (!ANSWERED_AT_ONCE.includes(args.method)) return wallet.request(args);
      let timer: ReturnType<typeof setTimeout> | undefined;
      const silence = new Promise<never>((_, reject) => {
        timer = setTimeout(() => reject(new Error(WALLET_SILENT)), WALLET_TIMEOUT_MS);
      });
      return Promise.race([wallet.request(args), silence]).finally(() => clearTimeout(timer));
    },
  };
  await limited.request({ method: 'eth_chainId' });
  return limited;
}

/** `ethers` wraps what a wallet says into an error of its own. */
export const isWalletSilent = (error: unknown) => error instanceof Error && error.message.includes(WALLET_SILENT);

/**
 * Sign the agent approval message using an ethers Signer
 */
export async function signAgentApproval(
  signer: ethers.Signer,
  agentAddress: string,
  agentName: string,
  testnet: boolean = false,
  nonce?: number,
  chainId?: number,
): Promise<{ signature: Signature; nonce: number }> {
  const actualNonce = nonce ?? Date.now();
  const { domain, types, message } = approvalTypedData(
    { type: 'approveAgent', agentAddress, agentName },
    { nonce: actualNonce, testnet, chainId },
  );

  const rawSignature = await (signer as ethers.JsonRpcSigner).signTypedData(domain, types, message);
  const { r, s, v } = ethers.Signature.from(rawSignature);

  return {
    signature: { r, s, v },
    nonce: actualNonce,
  };
}

/**
 * Submit the agent approval to Hyperliquid
 */
export async function submitAgentApproval(
  agentAddress: string,
  agentName: string,
  nonce: number,
  signature: Signature,
  testnet: boolean = false,
  chainId?: number,
): Promise<AgentWalletCreationResult> {
  try {
    const result = await postApproval({ type: 'approveAgent', agentAddress, agentName }, signature, {
      nonce,
      testnet,
      chainId,
    });

    if (result.status === 'err') {
      return {
        success: false,
        message: (result.response as string) || 'Failed to approve agent wallet',
      };
    }

    return {
      success: true,
      message: 'Agent wallet approved successfully',
      agentAddress,
    };
  } catch (error) {
    return {
      success: false,
      message: error instanceof Error ? error.message : 'Failed to submit agent approval',
    };
  }
}

/**
 * Create a new agent (API) wallet for Hyperliquid trading
 *
 * This function:
 * 1. Generates a new random wallet locally
 * 2. Connects to the user's browser wallet
 * 3. Signs the agent approval with the main wallet
 * 4. Submits the approval to Hyperliquid
 * 5. Returns the new agent wallet's address and private key
 *
 * The agent wallet can only trade - it cannot withdraw or transfer funds.
 *
 * @param expectedMainAddress - The expected main wallet address (for verification)
 * @param testnet - Whether to use testnet
 * @param agentName - Name for the agent wallet (auto-generated if not provided) - max 16 characters
 * @param assertOwnerCurrent - Optional initiating-operation assertion; throw when its owner or lifetime changes
 * @returns The result including agent address and private key if successful
 */
export async function createAgentWalletWithBrowserWallet(
  expectedMainAddress: string,
  testnet: boolean = false,
  agentName?: string,
  assertOwnerCurrent?: () => void,
): Promise<AgentWalletCreationResult> {
  const cancelled = 'Agent wallet creation stopped because the account connection changed';
  const assertCurrent = () => {
    try {
      assertOwnerCurrent?.();
    } catch {
      throw new Error(cancelled);
    }
  };
  let provider: ethers.BrowserProvider | undefined;
  if (typeof window === 'undefined' || !window.ethereum) {
    return {
      success: false,
      message: 'No Ethereum wallet detected. Please install MetaMask or another wallet.',
    };
  }

  const walletName = agentName || generateAgentWalletName();

  try {
    assertCurrent();
    // 1. Generate a new random wallet for the agent
    const agentWallet = ethers.Wallet.createRandom();
    const agentAddress = agentWallet.address;
    const agentPrivateKey = agentWallet.privateKey;

    // 2. Connect to browser wallet and get signer
    const wallet = await answeringWallet(window!.ethereum!);
    assertCurrent();
    // Ethers may defer another account request inside getSigner/signTypedData.
    const guardedWallet: EthereumProvider = {
      request: async (args) => {
        assertCurrent();
        try {
          return await wallet.request(args);
        } finally {
          assertCurrent();
        }
      },
    };
    provider = new ethers.BrowserProvider(assertOwnerCurrent ? guardedWallet : wallet);
    assertCurrent();
    await provider.send('eth_requestAccounts', []);
    assertCurrent();
    const signer = await provider.getSigner();
    assertCurrent();
    const mainAddress = await signer.getAddress();
    assertCurrent();

    // 3. Verify address matches
    if (mainAddress.toLowerCase() !== expectedMainAddress.toLowerCase()) {
      return {
        success: false,
        message: `Wrong wallet connected. Expected ${expectedMainAddress.slice(0, 8)}...${expectedMainAddress.slice(-6)}, got ${mainAddress.slice(0, 8)}...${mainAddress.slice(-6)}. Please connect the correct wallet.`,
      };
    }

    // Hyperliquid takes any chain, so the wallet stays on the one it is on.
    const { chainId } = await provider.getNetwork();
    assertCurrent();

    // 4. Sign the agent approval
    const { signature, nonce } = await signAgentApproval(
      signer,
      agentAddress,
      walletName,
      testnet,
      undefined,
      Number(chainId),
    );

    // Signing can outlive the initiating login or mounted setup operation.
    assertCurrent();
    const result = await submitAgentApproval(agentAddress, walletName, nonce, signature, testnet, Number(chainId));
    assertCurrent();

    if (result.success) {
      return {
        success: true,
        message: 'Agent wallet created successfully',
        agentAddress,
        agentPrivateKey,
      };
    }

    return result;
  } catch (error) {
    try {
      assertCurrent();
    } catch {
      return { success: false, message: cancelled };
    }
    // Handle user rejection
    if (error instanceof Error && error.message.includes('user rejected')) {
      return {
        success: false,
        message: 'Agent wallet creation was rejected by user',
      };
    }
    if (isWalletSilent(error)) return { success: false, message: WALLET_SILENT };

    return {
      success: false,
      message: error instanceof Error ? error.message : 'Failed to create agent wallet',
    };
  } finally {
    if (assertOwnerCurrent) provider?.destroy();
  }
}

/**
 * Check if the browser has an Ethereum wallet available
 */
export function hasEthereumWallet(): boolean {
  return typeof window !== 'undefined' && !!window.ethereum;
}

/**
 * Request wallet connection and return the connected address
 */
export async function connectBrowserWallet(): Promise<{ success: boolean; address?: string; error?: string }> {
  if (!hasEthereumWallet()) {
    return {
      success: false,
      error: 'No Ethereum wallet detected. Please install MetaMask or another wallet.',
    };
  }

  try {
    const provider = new ethers.BrowserProvider(await answeringWallet(window!.ethereum!));
    await provider.send('eth_requestAccounts', []);
    const signer = await provider.getSigner();
    const address = await signer.getAddress();

    return {
      success: true,
      address,
    };
  } catch (error) {
    if (error instanceof Error && error.message.includes('user rejected')) {
      return {
        success: false,
        error: 'Wallet connection was rejected',
      };
    }
    if (isWalletSilent(error)) return { success: false, error: WALLET_SILENT };

    return {
      success: false,
      error: error instanceof Error ? error.message : 'Failed to connect wallet',
    };
  }
}
