import type { Market, PlaceOrderOpts, Position } from '@tealstreet/safe-cex/src/types';
import type { BatchOrderResult, OrderPartResult, PlaceOrdersResult } from '../api/CoreApi.types';
import type {
  ClassifyExposure,
  HostAcknowledgedOpening,
  HostAdmittedOpening,
  HostOpeningAdmission,
  HostOpeningLeg,
  HostOpeningOrderPolicy,
} from './HostBindings';

import { serializeCommandError } from '@tealstreet/safe-cex/src/commandOutcome';
import {
  capturePlacementIntent,
  placementLegIntent,
  runWithPlacementIntent,
} from '../../../safe-cex/src/placementIntentContext';
import { OrderType } from '@tealstreet/safe-cex/src/types';

import { classifyExposure } from '../order/enforcedRisk';
import { isStopLikeOrderType } from '../order/orderPricing';

interface Part {
  readonly index: number;
  readonly kind: OrderPartResult['kind'];
  readonly order: PlaceOrderOpts;
  readonly sizing?: HostAcknowledgedOpening['sizing'];
}

interface DispatchInputs {
  readonly orders: readonly PlaceOrderOpts[];
  readonly policy: HostOpeningOrderPolicy;
  readonly market: (symbol: string) => Market;
  readonly positions: (symbol: string) => readonly Position[];
  /** `index` is the place in `orders` of the order this one comes from. */
  readonly prepare: (order: PlaceOrderOpts, index: number) => PlaceOrderOpts;
  readonly dispatch: (order: PlaceOrderOpts) => Promise<readonly string[]>;
  readonly assertCurrent: () => void;
  readonly batchAdmission?: HostOpeningAdmission;
  /** The host's split of a placement into closing and opening parts; the TypeScript policy's by default. */
  readonly classify?: ClassifyExposure;
}

interface AcknowledgedOrdersResult extends PlaceOrdersResult {
  readonly results: readonly BatchOrderResult[];
}

const messageOf = (error: unknown): string => {
  try {
    return error instanceof Error ? error.message : String(error);
  } catch {
    return 'Order outcome unavailable';
  }
};
const notSent = (message: string) => Object.assign(new Error(message), { outcome: 'notSent' as const });
const isClosing = (order: PlaceOrderOpts): boolean =>
  order?.reduceOnly === true || order?.close === true || (order?.amount === 0 && isStopLikeOrderType(order?.type));

const acknowledge = async (
  admission: HostAcknowledgedOpening,
  timeoutMs = 5_000,
): Promise<void | HostAdmittedOpening> => {
  if (!Number.isFinite(timeoutMs) || timeoutMs <= 0) throw notSent('Opening acknowledgement timeout is invalid');
  const controller = new AbortController();
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    return await Promise.race([
      admission.beforeSend(controller.signal),
      new Promise<never>((_resolve, reject) => {
        timer = setTimeout(() => {
          const error = notSent('Opening acknowledgement timed out; order not sent');
          reject(error);
          controller.abort(error);
        }, timeoutMs);
      }),
    ]);
  } finally {
    clearTimeout(timer);
  }
};

/** Every close starts synchronously; only opening parts cross the acknowledgement boundary. */
export const dispatchAcknowledgedOrders = async ({
  orders,
  policy,
  market,
  positions,
  prepare,
  dispatch,
  assertCurrent,
  batchAdmission,
  classify = classifyExposure,
}: DispatchInputs): Promise<{
  readonly result: AcknowledgedOrdersResult;
  /** `settlingError` is there when a part failed and settling a reservation failed as well. */
  readonly failure?: { readonly error: unknown; readonly settlingError?: string };
}> => {
  const intent = capturePlacementIntent();
  const results: OrderPartResult[][] = orders.map(() => []);
  const openings: Part[] = [];
  const pending: Promise<void>[] = [];
  const closingCredit = new Map<string, number>();
  let firstFailure: { error: unknown } | undefined;
  /** Kept apart: it never stands in for the error of a part that failed. */
  let settlingFailure: { error: unknown } | undefined;
  let settleBatch: ReturnType<HostOpeningAdmission['reserve']> | undefined;
  let sharedAcknowledgement: Promise<void | readonly (HostAdmittedOpening | undefined)[]> | undefined;

  /**
   * An admitted opening keeps its identity, never grows past its part or what the host admitted, and is already
   * rounded. Float noise is measured against the original order (`scale`): a split part (`0.1 - 0.07`, or a large
   * close subtracted from its order) and a host's lot arithmetic (`3 * 0.1`) miss the lot only in the last bits of
   * that size, and refusing over that would withhold an opening whose close already went; a fraction of a lot is not
   * noise, and is never rounded up.
   */
  const checkAdmitted = (admitted: PlaceOrderOpts, part: Part): PlaceOrderOpts => {
    const scale = Math.abs(orders[part.index]?.amount ?? 0);
    // a subtraction's error is a few ulps of its operands: far below any lot a venue lists
    const noise = (a: number, b: number) => Math.abs(a - b) <= 1e-14 * Math.max(Math.abs(a), Math.abs(b), scale);
    if (
      admitted.symbol !== part.order.symbol ||
      admitted.side !== part.order.side ||
      admitted.type !== part.order.type ||
      admitted.reduceOnly ||
      admitted.close ||
      (admitted.amount > part.order.amount && !noise(admitted.amount, part.order.amount))
    ) {
      throw notSent('Opening admission changed the order identity or increased its size');
    }
    // An opening size rounds down, so noise below a lot would cost the whole lot: it is added back first.
    const lots = (amount: number) => prepare({ ...admitted, amount: amount + 1e-14 * scale }, part.index);
    const order = lots(admitted.amount);
    // and never more whole lots than its part
    const partLots = lots(part.order.amount).amount;
    if ((order.amount > admitted.amount && !noise(order.amount, admitted.amount)) || order.amount > partLots)
      throw notSent('Opening admission increased the order size');
    if (
      !noise(order.amount, admitted.amount) ||
      ['price', 'triggerPrice', 'stopLoss', 'takeProfit'].some(
        (field) => order[field as keyof PlaceOrderOpts] !== admitted[field as keyof PlaceOrderOpts],
      )
    ) {
      throw notSent('Opening admission returned an unrounded order');
    }
    return order;
  };

  const fail = (part: Part, error: unknown, sent: boolean): void => {
    firstFailure ??= { error };
    let details: ReturnType<typeof serializeCommandError>;
    try {
      details = serializeCommandError(error);
    } catch {
      details = { message: messageOf(error) };
    }
    const outcome = details.outcome ?? 'unknown';
    results[part.index].push(
      Object.freeze({
        kind: part.kind,
        amount: part.order?.amount ?? 0,
        outcome: sent ? (outcome === 'notSent' && details.partialOrderIds?.length ? 'unknown' : outcome) : 'notSent',
        orderIds: Object.freeze(sent ? [...(details.partialOrderIds ?? [])] : []),
        error: details.message,
        ...(part.sizing ? { sizing: part.sizing } : {}),
      }),
    );
  };

  const send = async (part: Part, admission?: HostAcknowledgedOpening): Promise<void> => {
    let settle: ReturnType<HostAcknowledgedOpening['reserve']> | undefined;
    let sent = false;
    let settled = false;
    let effective = part;
    try {
      let order = Object.freeze({ ...(admission?.order ?? part.order) });
      effective = { ...part, order, ...(admission?.sizing ? { sizing: admission.sizing } : {}) };
      if (admission) {
        settle = admission.reserve();
        // terms admitted only at the send (a size cut, the stop it was admitted with) are the ones that go
        const admitted = await acknowledge(admission, policy.timeoutMs);
        if (admitted) {
          order = Object.freeze({ ...checkAdmitted(admitted.order, part) });
          effective = { ...part, order, ...(admitted.sizing ? { sizing: admitted.sizing } : {}) };
        }
      }
      assertCurrent();
      const child = intent ? placementLegIntent(intent, `order:${part.index}:${part.kind}`) : undefined;
      sent = true;
      const ids = await runWithPlacementIntent(child?.id, () => dispatch(order));
      if (ids.length === 0) {
        throw Object.assign(new Error('No order receipt returned; order may still be open'), { outcome: 'unknown' });
      }
      results[part.index].push(
        Object.freeze({
          kind: part.kind,
          amount: order.amount,
          outcome: 'accepted',
          orderIds: Object.freeze([...ids]),
          ...(effective.sizing ? { sizing: effective.sizing } : {}),
        }),
      );
      settled = true;
      settle?.({ ids });
    } catch (error) {
      if (settled) {
        // Ledger publication cannot turn an accepted venue receipt into a second failed part.
        settlingFailure ??= { error };
        const parts = results[part.index];
        parts[parts.length - 1] = Object.freeze({
          ...parts[parts.length - 1],
          error: `Order accepted; reservation settlement failed: ${messageOf(error)}`,
        });
        return;
      }
      try {
        settle?.({ error: sent ? error : notSent(messageOf(error)) });
      } catch (settlementError) {
        settlingFailure ??= { error: settlementError };
      }
      fail(effective, error, sent);
    }
  };

  for (const [index, source] of orders.entries()) {
    const original: Part = {
      index,
      kind: isClosing(source) ? 'closing' : 'opening',
      order: source,
    };
    try {
      const order = prepare(source, index);
      const closeOnly = isClosing(order);
      const key = JSON.stringify([order.symbol, order.side]);
      const exposure = closeOnly
        ? { reducingSize: order.amount, openingSize: 0 }
        : classify(
            {
              side: order.side,
              legs: [
                {
                  price: order.price ?? 1,
                  nativeSize: order.amount,
                  marketFilled: order.type === OrderType.Market,
                  ...(order.triggerPrice !== undefined ? { trigger: order.triggerPrice } : {}),
                },
              ],
            },
            positions(order.symbol),
            market(order.symbol),
            {
              pendingCloses: closingCredit.get(key) ?? 0,
              reduceOnlyMarket: policy.reduceOnlyMarket(order.symbol),
            },
          );
      if (closeOnly || exposure.reducingSize > 0) {
        let closing = order;
        if (!closeOnly) {
          const {
            stopLoss: _stop,
            takeProfit: _take,
            slTriggerType: _sl,
            tpTriggerType: _tp,
            clientOrderId: _id,
            ...rest
          } = order;
          closing = prepare({ ...rest, amount: exposure.reducingSize, reduceOnly: true }, index);
        }
        closingCredit.set(key, (closingCredit.get(key) ?? 0) + (closing.amount || Infinity));
        pending.push(send({ index, kind: 'closing', order: closing }));
      }
      if (!closeOnly && exposure.openingSize > 0) {
        openings.push({ index, kind: 'opening', order: Object.freeze({ ...order, amount: exposure.openingSize }) });
      }
    } catch (error) {
      fail(original, error, false);
    }
  }

  // the opening legs a batch admission acknowledges at once, as they are sent
  const legs: HostOpeningLeg[] = [];
  const admittedLeg = (index: number) => {
    sharedAcknowledgement ??= Promise.resolve().then(() => batchAdmission!.beforeSend!(legs));
    return sharedAcknowledgement.then((admitted) => admitted?.[legs.findIndex((leg) => leg.index === index)]);
  };
  let reservationFailure: { error: unknown } | undefined;
  if (batchAdmission) {
    try {
      settleBatch = batchAdmission.reserve();
    } catch (error) {
      firstFailure ??= { error };
      reservationFailure = { error };
    }
  }
  if (openings.length > 0) {
    try {
      if (reservationFailure) throw reservationFailure.error;
      const admissions = batchAdmission
        ? openings.map((part) => {
            const admitted = batchAdmission.orders[part.index];
            // an order the host left at its size opens exactly its part: subtracting a large close loses the lot
            const amount =
              admitted.amount === orders[part.index].amount
                ? part.order.amount
                : admitted.amount - (orders[part.index].amount - part.order.amount);
            return {
              order: { ...admitted, amount },
              reserve: () => () => {},
              beforeSend: () => admittedLeg(part.index),
            };
          })
        : policy.admit(Object.freeze(openings.map((part) => part.order)));
      if (admissions.length !== openings.length) throw notSent('Opening admission did not answer every order');
      for (const [i, part] of openings.entries()) {
        try {
          const admission = admissions[i];
          if (typeof admission.beforeSend !== 'function') {
            throw notSent('Opening admission changed the order identity or increased its size');
          }
          const order = checkAdmitted(admission.order, part);
          if (batchAdmission) legs.push({ index: part.index, order });
          pending.push(send(part, { ...admission, order }));
        } catch (error) {
          fail(part, error, false);
        }
      }
    } catch (error) {
      for (const part of openings) fail(part, error, false);
    }
  }

  await Promise.all(pending);
  const rows = results.map((parts, index) =>
    Object.freeze({
      index,
      parts: Object.freeze(parts.sort((a, b) => (a.kind === b.kind ? 0 : a.kind === 'closing' ? -1 : 1))),
    }),
  );
  const orderIds = Object.freeze(rows.flatMap((row) => row.parts.flatMap((part) => part.orderIds)));
  const sizing = rows.flatMap((row) => row.parts.flatMap((part) => (part.sizing ? [part.sizing] : [])));
  if (settleBatch) {
    const openingParts = rows.flatMap((row) => row.parts.filter((part) => part.kind === 'opening'));
    const onlyOpenings = rows.every((row) => row.parts.length === 1 && row.parts[0].kind === 'opening');
    const allAccepted = openingParts.every((part) => part.outcome === 'accepted');
    const noEffects = rows
      .flatMap((row) => row.parts)
      .every((part) => (part.outcome === 'notSent' || part.outcome === 'rejected') && part.orderIds.length === 0);
    try {
      if (allAccepted && onlyOpenings && openingParts.every((part) => part.orderIds.length === 1)) {
        settleBatch({ ids: orderIds, results: rows });
      } else {
        // A shared reservation cannot map split receipts to original legs; retain it until venue evidence.
        settleBatch({
          results: rows,
          error: Object.assign(
            new Error(
              noEffects ? 'Opening orders were not accepted' : 'Batch parts dispatched; inspect per-order results',
            ),
            {
              outcome: noEffects
                ? openingParts.every((part) => part.outcome === 'notSent')
                  ? 'notSent'
                  : 'rejected'
                : 'unknown',
            },
          ),
        });
      }
    } catch (error) {
      settlingFailure ??= { error };
    }
  }
  const failure =
    firstFailure && settlingFailure
      ? { ...firstFailure, settlingError: messageOf(settlingFailure.error) }
      : (firstFailure ?? settlingFailure);
  return {
    result: Object.freeze({
      orderIds,
      results: Object.freeze(rows),
      ...(batchAdmission?.sizing?.length || sizing.length
        ? { sizing: Object.freeze([...(batchAdmission?.sizing ?? sizing)]) }
        : {}),
    }),
    ...(failure ? { failure } : {}),
  };
};
