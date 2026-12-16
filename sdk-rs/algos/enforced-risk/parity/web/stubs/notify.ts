/** `notify`: shows the event's toast at once, as an inbox with nothing recorded yet does. */
export const NOTIFY_TOAST_DATA = { notify: true } as const;
export const notify = async (event: { readonly showToast?: () => void }): Promise<void> => {
  event.showToast?.();
};
