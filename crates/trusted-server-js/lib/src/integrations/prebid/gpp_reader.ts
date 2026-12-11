import { GppConsentCapture, type GppConsent, type GppWindow } from '../../shared/gpp_capture';

/** The page's ready GPP readings, shared by every Prebid consumer. */
export interface GppReader {
  /**
   * Calls `listener` with each new reading, and at once with the current one.
   * Listeners added before `start` see every reading, including a CMP's
   * synchronous startup readings, inside the CMP callback.
   */
  onConsent(listener: (consent: GppConsent) => void): void;
  /** Starts the capture once; later calls do nothing. */
  start(): void;
  /** Rediscovers a replaced API; `retryInactive` also retries a failed one. */
  discover(retryInactive?: boolean): void;
}

/**
 * Creates the Prebid integration's single GPP capture, unstarted.
 *
 * One capture per page owns the `window.__gpp` accessor that announces a late
 * CMP at once; a second capture would find that accessor taken and fall back
 * to page load events. Sharing it also keeps the EC route report and the
 * auction's identifier decision on the same reading.
 */
export function createGppReader(target: GppWindow): GppReader {
  let latest: GppConsent | undefined;
  let started = false;
  const listeners: Array<(consent: GppConsent) => void> = [];
  const capture = new GppConsentCapture(
    target,
    (consent) => {
      latest = consent;
      for (const listener of listeners) listener(consent);
    },
    // Not-ready and failed reads are not decisions; keep the previous
    // reading rather than reporting a change. A ready [-1] reading is a
    // decision that no GPP section applies and arrives through onConsent.
    () => {}
  );
  return {
    onConsent(listener) {
      listeners.push(listener);
      if (latest) listener(latest);
    },
    start() {
      if (started) return;
      started = true;
      capture.start();
    },
    discover: (retryInactive = false) => capture.discover(retryInactive),
  };
}
