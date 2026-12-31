import { describe, expect, it } from 'vitest';

import { OrderSide, PositionSide } from '@tealstreet/safe-cex/src/types';
import { decideStopEdit, enforceOpeningRisk } from './enforcedRisk';
import { enforcedRiskBook, limitEntry, LINEAR_BTCUSDT, openPosition, stopOrder } from './enforcedRisk.fixtures';

/** Independent, zero-cost venue: optional entries, each bracket absent, per-lot, or replacing the whole stop. */
const worstLoss = (
  held: number,
  entries: readonly { price: number; size: number; stop?: number; unread?: boolean }[],
  venueStop: boolean,
) => {
  let worst = 0;
  const visit = (i: number, chosen: { price: number; size: number; stop?: number; whole: boolean }[]) => {
    if (i < entries.length) {
      const entry = entries[i];
      if (i > 0) visit(i + 1, chosen);
      const stops = entry.unread ? [undefined, 80] : [entry.stop];
      for (const stop of stops)
        for (const whole of stop === undefined ? [false] : [false, true]) {
          visit(i + 1, [...chosen, { ...entry, stop, whole }]);
        }
      return;
    }
    const prices = [
      ...new Set([90, ...chosen.flatMap((entry) => [entry.price, ...(entry.stop === undefined ? [] : [entry.stop])])]),
    ].sort((a, b) => b - a);
    const walk = (
      index: number,
      heldLots: readonly { size: number; price: number }[],
      activeStops: readonly { price: number; lot: number; installed: boolean }[],
      lossBefore: number,
    ) => {
      if (index === prices.length) {
        worst = Math.max(worst, heldLots.some((lot) => lot.size > 0) ? Infinity : lossBefore);
        return;
      }
      const price = prices[index];
      const tied = activeStops.some((stop) => stop.price === price) && chosen.some((entry) => entry.price === price);
      for (const entryFirst of tied ? [false, true] : [false]) {
        const lots = heldLots.map((lot) => ({ ...lot }));
        let stops = [...activeStops];
        let loss = lossBefore;
        const fire = () => {
          const fired = stops.filter((stop) => stop.price === price);
          stops = stops.filter((stop) => stop.price !== price);
          for (const stop of fired) {
            for (let k = 0; k < lots.length; k++)
              if (stop.lot < 0 || stop.lot === k) {
                loss += lots[k].size * (lots[k].price - price);
                lots[k].size = 0;
              }
            if (lots.every((item) => item.size === 0)) stops = stops.filter((stop) => !stop.installed);
          }
        };
        const fill = () => {
          for (let k = 0; k < chosen.length; k++) {
            const entry = chosen[k];
            if (entry.price !== price) continue;
            lots[k + 1].size = entry.size;
            if (entry.stop !== undefined) {
              if (entry.whole) stops = [];
              stops.push({ price: entry.stop, lot: entry.whole ? -1 : k + 1, installed: true });
            }
          }
        };
        if (entryFirst) {
          fill();
          fire();
        } else {
          fire();
          fill();
        }
        walk(index + 1, lots, stops, loss);
      }
    };
    walk(
      0,
      [{ size: held, price: 100 }, ...chosen.map((entry) => ({ size: 0, price: entry.price }))],
      venueStop ? [{ price: 90, lot: -1, installed: false }] : [],
      0,
    );
  };
  visit(0, []);
  return worst;
};

describe('opening advice and stop searches against venue outcomes', () => {
  // Full sweeps use ADVICE_RUNS=40000 over both seeds. The smaller default keeps shared CI bounded.
  const RUNS = Number(process.env.ADVICE_RUNS ?? 2_000);
  for (const seed of [483_001, 20_483_001])
    it(`property: checked advice and nearest ticks, seed ${seed}`, () => {
      let state = seed;
      const random = () => {
        state = (Math.imul(state, 1664525) + 1013904223) >>> 0;
        return state / 2 ** 32;
      };
      const pick = <T>(values: readonly T[]): T => values[Math.floor(random() * values.length)];
      let admitted = 0;
      let cancels = 0;
      let snaps = 0;
      for (let run = 0; run < RUNS; run++) {
        const isLong = random() < 0.5;
        const side = isLong ? PositionSide.Long : PositionSide.Short;
        const price = (p: number) => (isLong ? p : 200 - p);
        const market = { ...LINEAR_BTCUSDT, takerFee: 0, precision: { amount: 1, price: 1 } };
        const held = pick([0, 1, 2]);
        const limit = pick([10, 20, 30, 50, 100]);
        const rows = Array.from({ length: pick([0, 1, 2]) }, (_, k) =>
          limitEntry(side, price(pick([85, 95, 98])), 1, {
            id: `e${k}`,
            ...(random() < 0.5 ? { stopLoss: price(80) } : {}),
          }),
        ).map((row) => (held === 0 && run % 2 === 1 ? { ...row, stopLoss: price(80) } : row));
        const book = enforcedRiskBook({
          market,
          referencePrice: 100,
          bufferBps: 0,
          maxLoss: { kind: 'amount', value: limit },
          positions: held > 0 ? [openPosition(side, held, 100, market)] : [],
          orders: [...(held > 0 || run % 2 === 0 ? [stopOrder(side, price(90), 0, { id: 'stop' })] : []), ...rows],
          plannedStops: isLong ? { long: 90 } : { short: 110 },
          farthestBrackets: isLong ? { long: 80 } : { short: 120 },
        });
        const resting = random() < 0.25;
        const at = resting ? pick([90, 95, 98]) : 100;
        const candidate = {
          side: isLong ? OrderSide.Buy : OrderSide.Sell,
          legs: [{ price: price(at), nativeSize: pick([1, 2, 40, 100]), marketFilled: !resting }],
          ...(random() < 0.5 ? { attachedStop: price(80) } : {}),
        };
        const outcome = enforceOpeningRisk(book, candidate, 'cap');
        if (outcome.send) {
          admitted++;
          const send = outcome.sends[0];
          if (resting && candidate.attachedStop === undefined) {
            expect(isLong ? (send.bracketStop as number) < price(at) : (send.bracketStop as number) > price(at)).toBe(
              true,
            );
          }
          const openingStop = typeof send.bracketStop === 'number' ? price(send.bracketStop) : undefined;
          const truth = worstLoss(
            held,
            [
              { price: at, size: send.nativeSize, stop: openingStop },
              ...rows.map((row) => ({
                price: price(row.price),
                size: 1,
                ...(row.stopLoss ? { stop: 80 } : { unread: true }),
              })),
            ],
            book.orders.some((order) => order.id === 'stop'),
          );
          if (truth > limit) throw new Error(`seed ${seed}, run ${run}: admitted loss ${truth} > ${limit}`);
          if (
            resting &&
            at === 90 &&
            rows.length === 0 &&
            candidate.attachedStop === undefined &&
            openingStop === 89 &&
            outcome.capped
          ) {
            const next = worstLoss(
              held,
              [
                { price: at, size: send.nativeSize + 1, stop: openingStop },
                ...rows.map((row) => ({
                  price: price(row.price),
                  size: 1,
                  ...(row.stopLoss ? { stop: 80 } : { unread: true }),
                })),
              ],
              book.orders.some((order) => order.id === 'stop'),
            );
            if (next <= limit) throw new Error(`seed ${seed}, run ${run}: rider cap is below the maximum size`);
          }
        } else if (
          /Cancel|cancel the resting/.test(
            outcome.message.replace(
              outcome.decision.kind === 'refuse' ? (outcome.decision.warning?.message ?? '') : '',
              '',
            ),
          )
        ) {
          cancels++;
          const ids = new Set(
            outcome.decision.kind === 'refuse'
              ? outcome.decision.unknownBracketEntries?.map((entry) => entry.orderId)
              : [],
          );
          if (
            ids.size === 0 ||
            !enforceOpeningRisk({ ...book, orders: book.orders.filter((row) => !ids.has(row.id)) }, candidate, 'cap')
              .send
          ) {
            throw new Error(`seed ${seed}, run ${run}: cancel advice does not clear ${outcome.message}`);
          }
        }
        if (run % 4 === 0) {
          const edit = { orderId: 'stop', fromPrice: price(90), toPrice: price(99) };
          const result = decideStopEdit(book, side, edit, 'snap');
          if (result.kind === 'snap') {
            snaps++;
            expect(decideStopEdit(book, side, { ...edit, toPrice: result.price }, 'refuse').kind).toBe('allow');
            for (let nearer = price(result.price) + 1; nearer < 99; nearer++) {
              if (decideStopEdit(book, side, { ...edit, toPrice: price(nearer) }, 'refuse').kind === 'allow') {
                throw new Error(`seed ${seed}, run ${run}: missed nearer tick ${price(nearer)}`);
              }
            }
          }
        }
      }
      expect(admitted).toBeGreaterThan(RUNS / 4);
      expect(cancels).toBeGreaterThan(RUNS / 400);
      expect(snaps).toBeGreaterThan(RUNS / 400);
    }, 300_000);
});
