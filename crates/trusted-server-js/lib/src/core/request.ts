// Request orchestration for tsjs: unified auction endpoint with iframe-based creative rendering.
import { dispatchApsRendering, renderApsCreative } from '../integrations/aps/render';

import { buildAdRequest, sendAuction, type AuctionBid } from './auction';
import { notifyRenderedBid } from './auction_notices';
import { collectContext } from './context';
import { log } from './log';
import { getAllUnits, firstSize } from './registry';
import { createAdIframe, findSlot, loadAdIframe, sanitizeCreativeHtml } from './render';

export type RequestAdsCallback = () => void;
export interface RequestAdsOptions {
  bidsBackHandler?: RequestAdsCallback;
  timeout?: number;
}

// Entry point matching Prebid's requestBids signature; uses unified /auction endpoint.
export function requestAds(
  callbackOrOpts?: RequestAdsCallback | RequestAdsOptions,
  maybeOpts?: RequestAdsOptions
): void {
  let callback: RequestAdsCallback | undefined;
  let opts: RequestAdsOptions | undefined;
  if (typeof callbackOrOpts === 'function') {
    callback = callbackOrOpts as RequestAdsCallback;
    opts = maybeOpts;
  } else {
    opts = callbackOrOpts as RequestAdsOptions | undefined;
    callback = opts?.bidsBackHandler;
  }

  log.info('requestAds: called', { hasCallback: typeof callback === 'function' });
  try {
    const adUnits = getAllUnits();
    const config = collectContext();
    const payload = { ...buildAdRequest(adUnits), config };
    log.debug('requestAds: payload', { units: adUnits.length, contextKeys: Object.keys(config) });

    // Use unified auction endpoint
    void sendAuction('/auction', payload)
      .then((bids) => {
        log.info('requestAds: got bids', { count: bids.length });
        for (const bid of bids) {
          if (!bid.impid) continue;
          if (bid.renderer) {
            void Promise.resolve(
              dispatchApsRendering({
                slotId: bid.impid,
                renderer: bid.renderer,
                trustedServer: (renderer) => renderApsCreative({ slotId: bid.impid, renderer }),
              })
            );
            continue;
          }
          if (!bid.adm) {
            log.debug('requestAds: bid has no adm, skipping', { slotId: bid.impid });
            continue;
          }
          renderCreativeInline(bid);
        }
        log.info('requestAds: rendered creatives from response');
      })
      .catch((err) => {
        log.warn('requestAds: auction failed', err);
      });

    // Synchronously invoke callback to match test expectations
    try {
      if (callback) callback();
    } catch {
      /* ignore callback errors */
    }
  } catch {
    log.warn('requestAds: failed to initiate');
  }
}

// Render a creative by writing its HTML into a sandboxed iframe. The markup may
// be raw bidder output (server-side sanitization is opt-in); the sandbox's
// origin isolation is the security boundary.
function renderCreativeInline({
  impid: slotId,
  adm: creativeHtml,
  width: creativeWidth,
  height: creativeHeight,
  seat,
  creativeId,
  notices,
}: AuctionBid): void {
  const container = findSlot(slotId) as HTMLElement | null;
  if (!container) {
    log.warn('renderCreativeInline: slot not found; skipping render', { slotId, seat, creativeId });
    return;
  }

  try {
    const sanitization = sanitizeCreativeHtml(creativeHtml);
    if (sanitization.kind === 'rejected') {
      log.warn('renderCreativeInline: rejected creative', {
        slotId,
        seat,
        creativeId,
        originalLength: sanitization.originalLength,
        rejectionReason: sanitization.rejectionReason,
      });
      return;
    }

    // Clear the slot only after sanitization succeeds so rejected creatives never blank existing content.
    container.innerHTML = '';

    // Determine size with fallback chain: creative size → ad unit size → 300x250
    let width: number;
    let height: number;

    if (creativeWidth && creativeHeight && creativeWidth > 0 && creativeHeight > 0) {
      width = creativeWidth;
      height = creativeHeight;
      log.debug('renderCreativeInline: using creative dimensions', { width, height });
    } else {
      const unit = getAllUnits().find((u) => u.code === slotId);
      const size = (unit && firstSize(unit)) || [300, 250];
      width = size[0];
      height = size[1];
      log.debug('renderCreativeInline: using ad unit dimensions', { width, height });
    }

    const iframe = createAdIframe(container, {
      name: `tsjs_iframe_${slotId}`,
      title: 'Ad content',
      width,
      height,
    });

    loadAdIframe(
      iframe,
      sanitization.sanitizedHtml,
      notices ? () => notifyRenderedBid(notices) : undefined
    );

    log.info('renderCreativeInline: rendered', {
      slotId,
      seat,
      creativeId,
      width,
      height,
      originalLength: sanitization.originalLength,
    });
  } catch (err) {
    log.warn('renderCreativeInline: failed', { slotId, seat, creativeId, err });
  }
}
