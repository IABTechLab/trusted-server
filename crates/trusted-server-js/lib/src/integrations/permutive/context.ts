// Permutive's auction context provider. Core calls `collectContext()` before
// every `/auction` POST; keeping the provider here keeps all Permutive storage
// knowledge inside this integration.
import { getPermutiveBidderOrtb2 } from './bidder_ortb2';
import { gppRefusesBidderData } from './gpp_refusal';
import { getPermutiveSegments } from './segments';

/** Page config the server injects; see `head_inserts` in `permutive.rs`. */
type PermutiveConfigWindow = Window & {
  __tsjs_permutive?: { sendBidderOrtb2?: unknown };
};

/**
 * Whether `/auction` may carry `permutive_bidder_ortb2`: only when the server
 * keeps the key, and never while the reader refuses through GPP.
 */
function sendsBidderOrtb2(): boolean {
  return (
    (window as PermutiveConfigWindow).__tsjs_permutive?.sendBidderOrtb2 === true &&
    !gppRefusesBidderData()
  );
}

/**
 * Auction context read from Permutive's localStorage, or `undefined` when
 * there is none.
 *
 * - `permutive_segments`: every cohort the reader belongs to
 *   (`core.cohorts.all`). The server never sends it to bidders.
 * - `permutive_bidder_ortb2`: each bidder's `ortb2` fragment, as Permutive's
 *   Prebid RTD provider would write it, keyed by Prebid.js bidder code. Left
 *   out unless the server's `auction.allowed_context_keys` lists the key, and
 *   after a GPP US refusal.
 */
export function getPermutiveContext(): Record<string, unknown> | undefined {
  const context: Record<string, unknown> = {};
  const segments = getPermutiveSegments();
  if (segments.length > 0) context.permutive_segments = segments;
  const bidderOrtb2 = sendsBidderOrtb2() ? getPermutiveBidderOrtb2() : undefined;
  if (bidderOrtb2) context.permutive_bidder_ortb2 = bidderOrtb2;
  return Object.keys(context).length > 0 ? context : undefined;
}
