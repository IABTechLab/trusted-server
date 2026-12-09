import { log } from '../../core/log';

import { TcfListener } from './tcf_listener';

type GrantCategory = 'p' | 'pl' | 'v' | 'vl';
/** A consent or legitimate-interest grant in a checked TCF namespace. */
export type TcfGrantKey = `${GrantCategory}${number}`;

/** One settled TCF decision, reduced to what the EC route client needs. */
export interface TcfReading {
  gdprApplies: boolean;
  tcString?: string;
  /** Sorted true-valued grants: `p<id>`/`pl<id>` purposes, `v<id>`/`vl<id>` vendors. */
  granted: TcfGrantKey[];
}

type TcfCallback = (data: unknown, success: boolean) => void;
type TcfApi = (
  command: string,
  version: number,
  callback: TcfCallback,
  parameter?: unknown
) => void;
type TcfWindow = Window & { __tcfapi?: unknown };

const TERMINAL_EVENT_STATUSES = ['tcloaded', 'useractioncomplete'];

function fields(value: unknown): Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
}

function trueKeys(map: unknown, prefix: GrantCategory): TcfGrantKey[] {
  return Object.entries(fields(map))
    .filter(
      ([key, value]) =>
        value === true && /^[1-9][0-9]*$/.test(key) && Number.isSafeInteger(Number(key))
    )
    .map(([key]): TcfGrantKey => `${prefix}${Number(key)}`);
}

function toReading(data: unknown): TcfReading | undefined {
  const tcData = fields(data);
  if (typeof tcData.gdprApplies !== 'boolean') return undefined;
  if (
    tcData.gdprApplies &&
    !(
      typeof tcData.eventStatus === 'string' && TERMINAL_EVENT_STATUSES.includes(tcData.eventStatus)
    )
  ) {
    return undefined;
  }
  const purpose = fields(tcData.purpose);
  const vendor = fields(tcData.vendor);
  return {
    gdprApplies: tcData.gdprApplies,
    tcString: typeof tcData.tcString === 'string' ? tcData.tcString : undefined,
    granted: [
      ...trueKeys(purpose.consents, 'p'),
      ...trueKeys(purpose.legitimateInterests, 'pl'),
      ...trueKeys(vendor.consents, 'v'),
      ...trueKeys(vendor.legitimateInterests, 'vl'),
    ].sort(),
  };
}

/** Tests a purpose-consent grant using the same key representation as the reader. */
export function hasPurposeConsent(reading: TcfReading, purposeId: number): boolean {
  return reading.granted.includes(`p${purposeId}`);
}

/**
 * Observes the publisher's existing TCF v2 CMP. It never installs a CMP, stub
 * or accessor; callers re-run {@link TcfReader.refresh} to discover a late or
 * replaced `__tcfapi`.
 */
export class TcfReader {
  private api?: TcfApi;
  private listener?: TcfListener;
  private readonly warnedApis = new WeakSet<TcfApi>();

  constructor(
    private readonly target: TcfWindow,
    private readonly onReading: (reading: TcfReading) => void,
    private readonly onReset?: () => void
  ) {}

  /** Discovers only a new/replaced API; inactive APIs wait for lifecycle recovery. */
  discover(): void {
    const next = this.target.__tcfapi;
    if ((typeof next === 'function' ? next : undefined) !== this.api) this.refresh();
  }

  /** Subscribes to a new/replaced CMP or retries an inactive subscription. */
  refresh(): void {
    const candidate = this.target.__tcfapi;
    const next = typeof candidate === 'function' ? (candidate as TcfApi) : undefined;
    if (next === this.api && this.listener) return;
    this.unsubscribe();
    this.onReset?.();
    this.api = next;
    if (!this.api) return;
    const api = this.api;
    const listener = new TcfListener(this.target, api);
    this.listener = listener;
    const onEvent: TcfCallback = (data, success) => {
      if (!listener.capture(data)) return;
      if (success !== true) {
        this.abandon(listener);
        this.warn(api);
        return;
      }
      const reading = toReading(data);
      if (reading) this.onReading(reading);
    };
    try {
      api.call(this.target, 'addEventListener', 2, onEvent);
    } catch (error) {
      this.abandon(listener);
      this.warn(api, error);
    }
  }

  private abandon(listener: TcfListener): void {
    listener.retire();
    if (this.listener === listener) {
      this.listener = undefined;
      this.onReset?.();
    }
  }

  private warn(api: TcfApi, error?: unknown): void {
    if (this.warnedApis.has(api)) return;
    this.warnedApis.add(api);
    log.warn('[tsjs-prebid] TCF consent subscription failed', error);
  }

  private unsubscribe(): void {
    this.listener?.retire();
    this.listener = undefined;
  }
}
