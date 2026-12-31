// Whether the reader refused through a GPP US section, read from the page's CMP
// when an auction asks. The Prebid shim owns the page's one `GppConsentCapture`
// but isn't on every page with Permutive, so this pings the CMP itself instead
// of adding a second capture.
import {
  isApplicableGppSection,
  isCookieSafeGppString,
  type GppWindow,
} from '../../shared/gpp_capture';
import { usGppRefusal } from '../prebid/gpp_opt_out';

/** Decision of the latest ready reading; readings that aren't ready keep it. */
let refused = false;

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function decide(data: Record<string, unknown>): void {
  const { gppString, applicableSections: sections } = data;
  if (!isCookieSafeGppString(gppString)) return;
  // As in `GppConsentCapture`, unusable sections count as none, and decoded
  // data that can't be read leaves a reading without a refusal.
  const applicableSections =
    Array.isArray(sections) && sections.every(isApplicableGppSection) ? sections : [];
  let parsedSections: Record<string, unknown> | undefined;
  try {
    parsedSections = isRecord(data.parsedSections) ? data.parsedSections : undefined;
  } catch {
    parsedSections = undefined;
  }
  refused = usGppRefusal({ gppString, applicableSections, parsedSections });
}

/**
 * Whether the CMP's latest ready GPP reading holds a governing US refusal, by
 * the same rule the Prebid shim uses to withhold EIDs.
 *
 * Without a ready reading, for example with no CMP or one still loading, this
 * returns the previous decision, or `false` before the first: the server then
 * decides from the request's own consent signals. A CMP that answers `ping`
 * asynchronously updates the decision for the next call.
 */
export function gppRefusesBidderData(target: GppWindow = window): boolean {
  try {
    const api = target.__gpp;
    if (typeof api !== 'function') return refused;
    let answered = false;
    const onPing = (data: unknown, success?: boolean): void => {
      answered = true;
      if (!success || !isRecord(data)) return;
      try {
        if (data.gppVersion === '1.1' && data.signalStatus === 'ready') {
          decide(data);
        } else if (data.gppVersion === '1.0' && data.cmpStatus === 'loaded') {
          // API 1.0 returns consent from getGPPData, not from ping.
          const consent = api.call(target, 'getGPPData', () => {});
          if (isRecord(consent)) decide(consent);
        }
      } catch {
        // An unreadable reading is not a decision.
      }
    };
    const returned = api.call(target, 'ping', onPing);
    // API 1.0 can return the ping data instead of calling back.
    if (!answered && isRecord(returned) && returned.gppVersion === '1.0') onPing(returned, true);
  } catch {
    // A CMP that throws is not a decision.
  }
  return refused;
}
