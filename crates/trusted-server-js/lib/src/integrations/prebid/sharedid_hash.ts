import { SOURCEPOINT_CONSENT_CONFIRMED } from '../sourcepoint/consent_sync';

import { TcfReader, type TcfReading } from './tcf_reader';

interface PagePrebid {
  installedModules?: unknown;
  onEvent(name: 'auctionInit', callback: () => void): void;
  onEvent(name: 'bidRequested', callback: (request: { gdprConsent?: unknown }) => void): void;
  getConsentMetadata?(): { gdpr?: { gdprApplies?: boolean; consentStringSize?: number } };
  getConfig?(key: string, callback: () => void): unknown;
}

/** Completes a deferred SharedID companion through the read-only EC route. */
export function installSharedIdHashReporter(
  path: string,
  prebid: PagePrebid,
  getTcfConfig: () => Record<string, unknown> | undefined
) {
  let latest: string | undefined;
  let confirmed: string | undefined;
  let sending = false;
  let generation = 0;

  async function send(): Promise<void> {
    const observation = latest;
    if (!observation || sending || observation === confirmed) return;
    const started = generation;
    sending = true;
    confirmed = undefined;
    try {
      const response = await window.fetch(path, {
        method: 'GET',
        credentials: 'same-origin',
        cache: 'no-store',
        redirect: 'error',
        headers: { 'X-TS-Prebid-TCF': observation },
      });
      if (
        response.ok &&
        response.headers.get('X-TS-Prebid-Hash') === 'confirmed' &&
        started === generation
      )
        confirmed = observation;
    } catch {
      // Retry on rediscovery or after a successful EC consent report.
    } finally {
      sending = false;
      if (observation !== latest || started !== generation) void send();
    }
  }

  function observe(applies: boolean, tc: unknown): void {
    if (tc === undefined || tc === '') {
      latest = applies ? undefined : tc === undefined ? '0' : '0:';
    } else {
      latest =
        typeof tc === 'string' && tc.length <= 8192 && /^[A-Za-z0-9._-]+$/.test(tc)
          ? `${applies ? '1' : '0'}:${tc}`
          : undefined;
    }
    void send();
  }

  const modules = prebid.installedModules;
  const withoutTcf =
    Array.isArray(modules) &&
    modules.length > 0 &&
    !modules.includes('consentManagementTcf') &&
    !modules.includes('consentManagement');
  let reading: TcfReading | undefined;
  let auctionReading: { applies: boolean; tc: unknown } | undefined;
  const reader = new TcfReader(
    window,
    (next) => {
      reading = next;
      auctionReading = undefined;
      discover();
      // Prebid may process the same CMP callback after our listener.
      queueMicrotask(rediscover);
    },
    () => {
      generation++;
      reading = undefined;
      auctionReading = undefined;
      latest = undefined;
      confirmed = undefined;
    }
  );
  function discover(settledAuction = false): void {
    if (auctionReading) {
      observe(auctionReading.applies, auctionReading.tc);
      return;
    }
    if (withoutTcf) {
      latest = 'none';
      void send();
      return;
    }
    let config;
    try {
      config = getTcfConfig();
    } catch {
      latest = undefined;
      return;
    }
    if (config?.enabled === false || (!config && Array.isArray(modules) && modules.length > 0)) {
      if (settledAuction) latest = 'none';
      else if (latest !== 'none') latest = undefined;
      void send();
      return;
    }
    if (config?.cmpApi === 'static') {
      const data = config.consentData;
      const raw = data && typeof data === 'object' && 'getTCData' in data ? data.getTCData : data;
      if (raw && typeof raw === 'object') {
        const scope = 'gdprApplies' in raw ? raw.gdprApplies : undefined;
        const applies = typeof scope === 'boolean' ? scope : config.defaultGdprScope === true;
        const tc = 'tcString' in raw ? raw.tcString : undefined;
        if (reading && (reading.gdprApplies !== applies || reading.tcString !== tc)) {
          // Some bundles retain a publisher-owned IAB listener after a switch to static.
          // Distinguish both inputs with Prebid's metadata, or wait for its bidder request.
          const meta = prebid.getConsentMetadata?.()?.gdpr;
          if (meta) {
            const matches = (scope: boolean, text: unknown) =>
              scope === meta.gdprApplies &&
              (typeof text === 'string' ? text.length : 0) === meta.consentStringSize;
            const live = matches(reading.gdprApplies, reading.tcString);
            if (live === matches(applies, tc)) {
              latest = undefined;
              return;
            }
            if (live) return observe(reading.gdprApplies, reading.tcString);
          }
        }
        observe(applies, tc);
      } else latest = undefined;
      return;
    }
    reader.refresh();
    if (reading) observe(reading.gdprApplies, reading.tcString);
  }
  prebid.onEvent('bidRequested', ({ gdprConsent }) => {
    if (
      gdprConsent &&
      typeof gdprConsent === 'object' &&
      'gdprApplies' in gdprConsent &&
      typeof gdprConsent.gdprApplies === 'boolean'
    ) {
      auctionReading = {
        applies: gdprConsent.gdprApplies,
        tc: 'consentString' in gdprConsent ? gdprConsent.consentString : undefined,
      };
      discover();
    }
  });
  prebid.onEvent('auctionInit', () => discover(true));
  const rediscover = () => discover();
  prebid.getConfig?.('consentManagement', () => {
    auctionReading = undefined;
    discover();
  });
  function refresh(): void {
    // An EC POST may have just created the record needed for write-back.
    generation++;
    confirmed = undefined;
    discover();
  }
  document.addEventListener(SOURCEPOINT_CONSENT_CONFIRMED, refresh);
  document.addEventListener('DOMContentLoaded', rediscover);
  document.addEventListener('load', rediscover, true);
  document.addEventListener('visibilitychange', rediscover);
  window.addEventListener('pageshow', refresh);
  discover();
  return { discover, refresh };
}
