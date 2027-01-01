/**
 * Lets an app's visitor approve an API wallet and the builder fee with the wallet that holds the money.
 * The app asks that wallet for the signatures; this makes the key and the messages, and sends them.
 */
import type { HyperliquidApproval } from '@tealstreet/safe-cex/src/exchanges/hyperliquid/hyperliquid.approvals';

import { approvalTypedData, postApproval } from '@tealstreet/safe-cex/src/exchanges/hyperliquid/hyperliquid.approvals';
import {
  builderFeeRateFromTenthsBps,
  TEALSTREET_BUILDER_ADDRESS_MAINNET,
  TEALSTREET_BUILDER_FEE,
} from '@tealstreet/safe-cex/src/exchanges/hyperliquid/hyperliquid.constants';
import { BASE_URLS } from '@tealstreet/safe-cex/src/exchanges/hyperliquid/hyperliquid.types';
import { Signature } from 'ethers/crypto';
import { verifyTypedData } from 'ethers/hash';
import { computeAddress } from 'ethers/transaction';
import { hexlify } from 'ethers/utils';

const TIMEOUT_MS = 10_000;
/** How long an approval may take to show at Hyperliquid after it was accepted, or after its answer got lost. */
const SHOWN_WITHIN_MS = 10_000;
const ASK_AGAIN_MS = 1_000;
const LONGEST_MS = 180 * 86_400_000;
/**
 * Hyperliquid's refusal of one more API wallet with a name. How many it allows grows with what the account has traded,
 * so only its answer tells: "Too many extra agents for cumulative volume traded. Current limit is 3".
 */
const NO_MORE_API_WALLETS = /^too many extra agents\b/i;
/** So that a list in the wallet and at Hyperliquid shows all of it. */
const LONGEST_NAME = 16;

export interface HyperliquidApiWallet {
  name: string;
  address: string;
  /** In milliseconds. */
  validUntil: number;
  /** Its key has stopped working, but Hyperliquid still lists it, and counts it toward how many an account may have. */
  hasEnded: boolean;
}

export interface HyperliquidApprovals {
  /** False: Hyperliquid refuses both approvals until money arrives. */
  hasDeposit: boolean;
  /** Whether the account has approved the fee that this client's orders carry. */
  feeApproved: boolean;
  /** The API wallets with a name that Hyperliquid lists. Those that have ended come first. */
  apiWallets: HyperliquidApiWallet[];
}

/** For `eth_signTypedData_v4`, as JSON. */
export interface HyperliquidTypedData {
  domain: { name: string; version: string; chainId: number; verifyingContract: string };
  types: Record<string, { name: string; type: string }[]>;
  primaryType: string;
  message: Record<string, string | number>;
}

export interface HyperliquidApprovalRequest {
  kind: 'fee' | 'apiWallet';
  typedData: HyperliquidTypedData;
}

export interface PrepareHyperliquidApprovals {
  /** The address of the wallet that holds the money. It signs. */
  account: string;
  /** The chain that the wallet is on. Hyperliquid takes any, so nobody has to switch. */
  chainId: number;
  /** Leave it out to approve only the fee, for somebody who has an API wallet already. */
  apiWallet?: {
    /** What Hyperliquid's own list shows, at most 16 characters. */
    name: string;
    /** In milliseconds, at most 180 days ahead. After that its key stops working by itself. */
    validUntil: number;
    /** The API wallet that the visitor chose, as they saw it: its key may stop working. The new one takes over its name. */
    replaces?: Pick<HyperliquidApiWallet, 'name' | 'address'>;
  };
}

export interface ApprovedHyperliquid {
  /** For the `options` of `addAccount`. Keep `secret` in the page. Undefined if only the fee was asked for. */
  options?: { applicationId: string; key: string; secret: string };
  /** When that key stops working, in milliseconds. */
  validUntil?: number;
}

export interface PreparedHyperliquidApprovals {
  /** The fee first. Without what is approved already, so it can be empty. */
  readonly requests: readonly HyperliquidApprovalRequest[];
  /**
   * Sends the signatures, and resolves once Hyperliquid shows that all approvals work. While one is missing or from
   * another account, it sends nothing. After an `unclear` error, call it again with the same ones: it first
   * asks what is approved, and sends only the rest. After a refusal, prepare new messages.
   */
  submit(signatures: { fee?: string; apiWallet?: string }): Promise<ApprovedHyperliquid>;
}

export type HyperliquidApprovalErrorCode =
  /** The account has no money at Hyperliquid yet, which refuses every approval until then. */
  | 'noDeposit'
  /** The account is a multisig at Hyperliquid, so one signature is not enough. */
  | 'multisig'
  /** The address is an API wallet, a sub-account or a vault, which cannot approve anything. */
  | 'notAWallet'
  /** Another API wallet has this name, maybe only since the messages were made. To go on, give it as `replaces`. */
  | 'nameTaken'
  /**
   * Hyperliquid allows this account no more API wallets, which it says only after the signature. To go on, prepare again
   * with one of `apiWallets` as `replaces`, and have that signed: the first signature is used up.
   */
  | 'noFreeApiWallet'
  /** Not every request was signed. Nothing was sent. */
  | 'signatureMissing'
  /** For example the signature of a smart wallet, which Hyperliquid cannot read. Nothing was sent. */
  | 'unreadableSignature'
  /** Another account signed. Nothing was sent. */
  | 'wrongSigner'
  /** Hyperliquid said no. Its words are in the message. */
  | 'refused'
  /** It is not known whether an approval arrived. */
  | 'unclear'
  /** Hyperliquid did not answer a question. Nothing was sent. */
  | 'unreachable';

export class HyperliquidApprovalError extends Error {
  override readonly name = 'HyperliquidApprovalError';

  constructor(
    readonly code: HyperliquidApprovalErrorCode,
    message: string,
    /** With `nameTaken` and `noFreeApiWallet`: those that `replaces` can be. */
    readonly apiWallets?: HyperliquidApiWallet[],
  ) {
    super(message);
  }
}

const same = (a: string, b: unknown) => typeof b === 'string' && a.toLowerCase() === b.toLowerCase();

async function info<T>(question: object): Promise<T> {
  try {
    const response = await fetch(`${BASE_URLS.PRODUCTION}/info`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(question),
      signal: AbortSignal.timeout(TIMEOUT_MS),
    });
    if (!response.ok) throw new Error(`HTTP ${response.status}`);
    return (await response.json()) as T;
  } catch (error) {
    const reason = error instanceof Error ? error.message : String(error);
    throw new HyperliquidApprovalError('unreachable', `Hyperliquid did not answer (${reason}). Try again.`);
  }
}

/**
 * All that Hyperliquid lists: one that has ended stays there for up to about an hour, and counts until it is gone.
 * Hyperliquid's own time says which have ended. By a wrong clock, a visitor might replace one that still works.
 */
async function namedApiWallets(user: string): Promise<HyperliquidApiWallet[]> {
  const [listed, { time }] = await Promise.all([
    info<Omit<HyperliquidApiWallet, 'hasEnded'>[]>({ type: 'extraAgents', user }),
    info<{ time: number }>({ type: 'exchangeStatus' }),
  ]);
  return listed
    .filter(({ name }) => name)
    .map(({ name, address, validUntil }) => ({ name, address, validUntil, hasEnded: validUntil <= time }))
    .sort((a, b) => Number(b.hasEnded) - Number(a.hasEnded));
}
const roleOf = (user: string) => info<{ role?: string; data?: { user?: string } }>({ type: 'userRole', user });
const isFeeApproved = async (user: string) =>
  Number(await info({ type: 'maxBuilderFee', user, builder: TEALSTREET_BUILDER_ADDRESS_MAINNET.toLowerCase() })) >=
  TEALSTREET_BUILDER_FEE;

async function read(account: string) {
  const user = account.toLowerCase();
  if (!/^0x[0-9a-f]{40}$/.test(user)) throw new TypeError(`${account} is not an address`);
  const [{ role }, feeApproved, apiWallets] = await Promise.all([
    roleOf(user),
    isFeeApproved(user),
    namedApiWallets(user),
  ]);
  return { role, state: { hasDeposit: role !== 'missing', feeApproved, apiWallets } };
}

/** What Hyperliquid has for this account now. Asks no wallet, and changes nothing. */
export async function readHyperliquidApprovals(account: string): Promise<HyperliquidApprovals> {
  return (await read(account)).state;
}

/** Throws if an API wallet with this name would replace one that the visitor did not choose. `done` says what is approved already. */
function checkName(
  name: string,
  chosen: { name: string; address: string } | undefined,
  apiWallets: HyperliquidApiWallet[],
  done = '',
): void {
  const holder = apiWallets.find((other) => other.name === name);
  if (!holder || (holder.name === chosen?.name && same(holder.address, chosen.address))) return;
  throw new HyperliquidApprovalError(
    'nameTaken',
    holder.hasEnded
      ? `This account has an API wallet called "${name}" that has ended, and Hyperliquid still lists it. A new one with that name replaces it.${done}`
      : `This account has another API wallet called "${name}". A new one with that name makes its key stop working.${done}`,
    apiWallets,
  );
}

function checkApiWallet({ name, validUntil }: { name: string; validUntil: number }): void {
  // Hyperliquid reads the end from the name itself.
  if (!/^[ -~]+$/.test(name) || name !== name.trim() || name.length > LONGEST_NAME || name.includes('valid_until'))
    throw new TypeError(`The name of an API wallet has 1 to ${LONGEST_NAME} plain characters`);
  const left = validUntil - Date.now();
  if (!Number.isSafeInteger(validUntil) || left <= 0 || left > LONGEST_MS)
    throw new TypeError('validUntil must be a time in milliseconds, at most 180 days ahead');
}

/** Makes a key and the messages for what is not approved yet. Sends nothing. */
export async function prepareHyperliquidApprovals({
  account,
  chainId,
  apiWallet,
}: PrepareHyperliquidApprovals): Promise<PreparedHyperliquidApprovals> {
  if (!Number.isSafeInteger(chainId) || chainId <= 0) throw new TypeError('chainId must be the number of a chain');
  if (apiWallet) checkApiWallet(apiWallet);
  const user = account.toLowerCase();
  const [{ role, state }, signers] = await Promise.all([
    read(user),
    info<object | null>({ type: 'userToMultiSigSigners', user }),
  ]);
  if (!state.hasDeposit)
    throw new HyperliquidApprovalError('noDeposit', 'This account has no money at Hyperliquid yet. Deposit first.');
  if (role !== 'user')
    throw new HyperliquidApprovalError(
      'notAWallet',
      `At Hyperliquid, ${account} is not a wallet of its own (${role}), so it cannot approve anything.`,
    );
  if (signers)
    throw new HyperliquidApprovalError(
      'multisig',
      'This account is a multisig at Hyperliquid, so one signature is not enough.',
    );

  // One that is gone by now leaves its name to nobody, so the new one keeps its own.
  const { replaces } = apiWallet ?? {};
  const name =
    replaces && state.apiWallets.some((other) => other.name === replaces.name) ? replaces.name : apiWallet?.name;
  if (name !== undefined) checkName(name, replaces, state.apiWallets);

  const secret = hexlify(crypto.getRandomValues(new Uint8Array(32)));
  const key = computeAddress(secret).toLowerCase();
  const wanted: { kind: HyperliquidApprovalRequest['kind']; approval: HyperliquidApproval }[] = [];
  if (!state.feeApproved)
    wanted.push({
      kind: 'fee',
      approval: {
        type: 'approveBuilderFee',
        maxFeeRate: builderFeeRateFromTenthsBps(TEALSTREET_BUILDER_FEE),
        builder: TEALSTREET_BUILDER_ADDRESS_MAINNET.toLowerCase(),
      },
    });
  if (apiWallet)
    wanted.push({
      kind: 'apiWallet',
      approval: {
        type: 'approveAgent',
        agentAddress: key,
        agentName: `${name} valid_until ${apiWallet.validUntil}`,
      },
    });
  // Hyperliquid takes each nonce of an account only once.
  const now = Date.now();
  const steps = wanted.map(({ kind, approval }, i) => {
    const context = { nonce: now + i, chainId };
    return { kind, approval, context, data: approvalTypedData(approval, context), wasSent: false };
  });

  /** Hyperliquid may count the nonce of a refused approval as used, so these signatures are worth nothing after one. */
  let refusal: HyperliquidApprovalError | undefined;

  const isApproved = async (kind: HyperliquidApprovalRequest['kind']) => {
    if (kind === 'fee') return isFeeApproved(user);
    const { role: found, data } = await roleOf(key);
    return found === 'agent' && same(user, data?.user);
  };
  /** Whether it shows at Hyperliquid within some seconds. A question without an answer counts as not yet. */
  const shows = async (kind: HyperliquidApprovalRequest['kind']) => {
    for (const end = performance.now() + SHOWN_WITHIN_MS; ;) {
      if (await isApproved(kind).catch(() => false)) return true;
      if (performance.now() >= end) return false;
      await new Promise((done) => setTimeout(done, ASK_AGAIN_MS));
    }
  };

  function readSignature({ kind, data }: (typeof steps)[number], raw: string | undefined): Signature {
    if (!raw)
      throw new HyperliquidApprovalError(
        'signatureMissing',
        `The signature for the ${kind === 'fee' ? 'fee' : 'API wallet'} is missing. Nothing was sent.`,
      );
    let signature: Signature;
    let signer: string;
    try {
      signature = Signature.from(raw);
      signer = verifyTypedData(data.domain, data.types, data.message, signature);
    } catch {
      throw new HyperliquidApprovalError(
        'unreadableSignature',
        'Hyperliquid cannot read signatures of this wallet, for example of a smart wallet. Nothing was sent.',
      );
    }
    if (!same(user, signer))
      throw new HyperliquidApprovalError(
        'wrongSigner',
        `The wallet signed with ${signer} instead of ${account}. Nothing was sent.`,
      );
    return signature;
  }

  function refusalOf(words: string, done: string, apiWallets: HyperliquidApiWallet[]): HyperliquidApprovalError {
    if (words.startsWith('Must deposit'))
      return new HyperliquidApprovalError('noDeposit', 'This account has no money at Hyperliquid yet. Deposit first.');
    if (apiWallets.length && NO_MORE_API_WALLETS.test(words))
      return new HyperliquidApprovalError(
        'noFreeApiWallet',
        'Hyperliquid allows this account no more API wallets, so a new one has to replace one of them. ' +
          `That needs a second signature: the first one is used up and is not sent again.${done}`,
        apiWallets,
      );
    return new HyperliquidApprovalError('refused', `Hyperliquid refused: ${words}${done}`);
  }

  /** Without an answer, the same signatures can go on where this stopped. */
  const inBetween = <T>(question: Promise<T>) =>
    question.catch(() => {
      throw new HyperliquidApprovalError(
        'unclear',
        'Hyperliquid did not answer in between, so not all approvals were sent. Try again with the same signatures.',
      );
    });

  async function send(step: (typeof steps)[number], signature: Signature): Promise<void> {
    const wasSent = step.wasSent;
    if (wasSent && (await inBetween(isApproved(step.kind)))) return;
    const done = step !== steps[0] ? ' The fee is approved already, but no API wallet.' : '';
    // Another device may have connected since the visitor saw the names, and this would end its key without a word.
    let others: HyperliquidApiWallet[] = [];
    if (step.kind === 'apiWallet') {
      others = (await inBetween(namedApiWallets(user))).filter(({ address }) => !same(key, address));
      checkName(name!, replaces, others, done);
    }
    step.wasSent = true;
    const { r, s, v } = signature;
    // Without an answer it may have arrived, and then it shows soon.
    const answer = await postApproval(step.approval, { r, s, v }, step.context, AbortSignal.timeout(TIMEOUT_MS)).catch(
      () => undefined,
    );
    const isRefused = answer?.status === 'err';
    // Sent before, it may have been taken then, and only this copy of it refused.
    if ((!isRefused || wasSent) && (await shows(step.kind))) return;
    if (isRefused) {
      refusal = refusalOf(String(answer.response), done, others);
      throw refusal;
    }
    throw new HyperliquidApprovalError(
      'unclear',
      'Hyperliquid does not show the approval yet, and it may still arrive. Try again with the same signatures.',
    );
  }

  return {
    requests: steps.map(({ kind, data: { types, ...data } }) => ({
      kind,
      typedData: {
        ...data,
        types: {
          EIP712Domain: [
            { name: 'name', type: 'string' },
            { name: 'version', type: 'string' },
            { name: 'chainId', type: 'uint256' },
            { name: 'verifyingContract', type: 'address' },
          ],
          ...types,
        },
      },
    })),
    async submit(signatures) {
      if (refusal) throw refusal;
      // All of them first: one approval alone is of no use to anybody.
      const read = steps.map((step) => [step, readSignature(step, signatures[step.kind])] as const);
      for (const [step, signature] of read) await send(step, signature);
      return apiWallet ? { options: { applicationId: user, key, secret }, validUntil: apiWallet.validUntil } : {};
    },
  };
}
