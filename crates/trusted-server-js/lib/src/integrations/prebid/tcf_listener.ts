import { log } from '../../core/log';

type TcfApi = (
  command: string,
  version: number,
  callback: (data: unknown, success: boolean) => void,
  parameter?: unknown
) => unknown;

/** Owns one API-local listener ID, including cleanup after a late first callback. */
export class TcfListener {
  private listenerId?: unknown;
  private retired = false;
  private removed = false;

  constructor(
    private readonly target: Window,
    private readonly api: TcfApi
  ) {}

  /** Captures the ID before policy checks; retired subscriptions never deliver readings. */
  capture(data: unknown): boolean {
    if (!this.removed && data !== null && typeof data === 'object' && !Array.isArray(data)) {
      const id = (data as Record<string, unknown>).listenerId;
      if (id !== undefined && id !== null) this.listenerId = id;
    }
    if (this.retired) this.remove();
    return !this.retired;
  }

  /** Retires now, or removes through the accepting API when its ID arrives later. */
  retire(): void {
    this.retired = true;
    this.remove();
  }

  private remove(): void {
    if (this.removed || this.listenerId === undefined) return;
    this.removed = true;
    try {
      this.api.call(this.target, 'removeEventListener', 2, () => {}, this.listenerId);
    } catch (error) {
      log.warn('[tsjs-prebid] TCF listener cleanup failed', error);
    }
  }
}
