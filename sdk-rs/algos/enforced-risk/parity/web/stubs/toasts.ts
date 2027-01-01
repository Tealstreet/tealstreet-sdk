import { world } from './world';

/** `warningToast` / `infoToast`, recorded (the maintainer tests mock both). */
export const warningToast = (
  message: unknown,
  _exchange?: unknown,
  _account?: unknown,
  options?: { readonly toastId?: string },
): void => {
  world.warnings.push({ at: Date.now(), message: String(message) });
  if (options?.toastId !== undefined) world.toasts.set(options.toastId, String(message));
};
export const infoToast = (message: unknown): void => {
  world.infos.push({ at: Date.now(), message: String(message) });
};
