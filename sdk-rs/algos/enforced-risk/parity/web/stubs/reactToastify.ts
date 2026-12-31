import { world } from './world';

/** react-toastify: only `toast.dismiss` is reached. */
export const toast = Object.assign(() => '', {
  dismiss: (id?: string): void => {
    if (id !== undefined) world.toasts.delete(id);
  },
  isActive: () => false,
});
