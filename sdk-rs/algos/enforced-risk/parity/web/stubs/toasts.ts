import { world } from './world';

/** `warningToast` / `infoToast`, recorded (the maintainer tests mock both). */
export const warningToast = (message: unknown): void => {
  world.warnings.push({ at: Date.now(), message: String(message) });
};
export const infoToast = (message: unknown): void => {
  world.infos.push({ at: Date.now(), message: String(message) });
};
