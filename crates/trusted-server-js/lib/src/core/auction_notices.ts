import { log } from './log';

/** One pair per returned bid, never shared across refreshes. */
export interface AuctionNotices {
  nurl?: string;
  burl?: string;
}

// Never resolve a bidder-supplied relative POST target against the publisher.
function noticeUrl(value: unknown): string | undefined {
  // URL alone accepts e.g. "https:/win", which fetch resolves on the page.
  if (typeof value !== 'string' || !/^https?:\/\//i.test(value)) return;
  try {
    if (new URL(value).hostname) return value;
  } catch {
    // An invalid notice must not discard the creative or the other notice.
  }
}

/** Parse optional OpenRTB notices without modifying signed URL bytes. */
export function parseAuctionNotices(nurl: unknown, burl: unknown): AuctionNotices | undefined {
  const win = noticeUrl(nurl);
  const bill = noticeUrl(burl);
  return win || bill ? { nurl: win, burl: bill } : undefined;
}

// Prebid can report success repeatedly for the same ad. Keep state only for
// the lifetime of its notice pair, not for the lifetime of the page or slot.
const queued = { nurl: new WeakSet<AuctionNotices>(), burl: new WeakSet<AuctionNotices>() };

/** Queue each notice once for a successfully rendered, billable banner. */
export function notifyRenderedBid(notices?: AuctionNotices): void {
  if (!notices) return;
  for (const kind of ['nurl', 'burl'] as const) {
    const url = notices[kind];
    if (!url || queued[kind].has(notices)) continue;
    queued[kind].add(notices);
    if (!queueWinBillingBeacon(url)) queued[kind].delete(notices);
  }
}

/** Shared with the GPT bridge, which owns its page-bid deduplication. */
export function queueWinBillingBeacon(url: string): boolean {
  if (typeof navigator !== 'undefined' && typeof navigator.sendBeacon === 'function') {
    try {
      if (navigator.sendBeacon(url)) {
        return true;
      }
    } catch (err) {
      log.warn('win/billing sendBeacon failed', err);
    }
  }

  if (typeof fetch === 'function') {
    try {
      void Promise.resolve(fetch(url, { method: 'POST', keepalive: true, mode: 'no-cors' })).catch(
        () => {
          log.warn('win/billing fetch failed');
        }
      );
      return true;
    } catch (err) {
      log.warn('win/billing fetch fallback failed', err);
    }
  }

  return false;
}
