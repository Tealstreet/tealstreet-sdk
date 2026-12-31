import { G } from './console-glyphs';

export type WatchMessageType = 'error' | 'warning' | 'info' | 'fill';

/** The watch message type for a listener/webhook print kind. */
export const watchMessageTypeFor = (kind: 'print' | 'success' | 'warn' | 'error' | 'info'): WatchMessageType =>
  kind === 'error' ? 'error' : kind === 'warn' ? 'warning' : 'info';

export class WatchMessages {
  private messages: Array<{ type: WatchMessageType; message: string }> = [];

  add(type: WatchMessageType, message: string): void {
    this.messages.push({ type, message });
  }

  format(): string {
    if (this.messages.length === 0) return '';
    const styles = {
      error: ['\x1b[31m', G.error],
      warning: ['\x1b[33m', G.warn],
      info: ['\x1b[36m', G.info],
      fill: ['\x1b[32m', G.ok],
    };
    return '\n\x1b[2m--- Watch messages ---\x1b[0m\n' + this.messages.map(({ type, message }) => {
      const [color, prefix] = styles[type];
      return `${color}${prefix}\x1b[0m ${message}\n`;
    }).join('');
  }

  drain(): string {
    const transcript = this.format();
    this.clear();
    return transcript;
  }

  clear(): void {
    this.messages = [];
  }
}
