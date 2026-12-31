import type { Frame, NativeSectionState } from '@tealstreet/safe-cex-wasm/wire';
import type { StoreData } from '../generated/StoreData';

/**
 * Decode each section independently so one rejected section cannot hide a peer.
 * `state` applies revision-2 patches (TEAL-406); a patch it cannot apply rejects.
 */
export function readNativeDerivedSections(
  frame: Frame,
  state: NativeSectionState,
  accept: <K extends keyof StoreData>(key: K, value: StoreData[K]) => void,
  reject: (error: unknown) => void,
): void {
  const read = <K extends keyof StoreData>(key: K, decode: () => StoreData[K] | undefined) => {
    try {
      const value = decode();
      if (value !== undefined) accept(key, value);
    } catch (error) {
      reject(error);
    }
  };
  read('requestStats', () => frame.requestStats?.());
  read('socketHealth', () => frame.socketHealth?.(state));
  read('activeChasers', () => frame.activeChasers?.(state));
  read('activeTWAPs', () => frame.activeTWAPs?.(state));
  read('activeGrids', () => frame.activeGrids?.(state));
  read('ordersRisk', () => frame.ordersRisk?.(state));
  read('displayedPositions', () => frame.displayedPositions?.(state));
  read('displayedMargin', () => frame.displayedMargin?.(state));
}
