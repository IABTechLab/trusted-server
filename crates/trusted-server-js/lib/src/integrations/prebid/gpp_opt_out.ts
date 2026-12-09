import type { GppConsent } from '../../shared/gpp_capture';

/**
 * GPP API prefixes of the US National and state sections, keyed by section ID.
 * The CMP API uses these prefixes as `parsedSections` keys.
 */
const US_SECTION_PREFIXES: ReadonlyMap<number, string> = new Map([
  [7, 'usnat'],
  [8, 'usca'],
  [9, 'usva'],
  [10, 'usco'],
  [11, 'usut'],
  [12, 'usct'],
  [13, 'usfl'],
  [14, 'usmt'],
  [15, 'usor'],
  [16, 'ustx'],
  [17, 'usde'],
  [18, 'usia'],
  [19, 'usne'],
  [20, 'usnh'],
  [21, 'usnj'],
  [22, 'ustn'],
  [23, 'usmn'],
]);

/** GPP opt-out value for "opted out". */
const OPTED_OUT = 1;
/** GPP consent value for "no consent". */
const NO_CONSENT = 1;
const OPT_OUT_FIELDS = ['SaleOptOut', 'SharingOptOut', 'TargetedAdvertisingOptOut'] as const;
// Tennessee's specification names its single known-child field in the
// singular; every other US section uses the plural.
const KNOWN_CHILD_FIELDS = [
  'KnownChildSensitiveDataConsents',
  'KnownChildSensitiveDataConsent',
] as const;

function record(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

/**
 * Section IDs whose parsed data governs this reading. Positive applicable IDs
 * win over stray sentinels; `[-1]` alone names no section; an empty list or
 * `[0]` alone falls back to every US section the CMP parsed, as the server
 * falls back to the GPP header.
 */
function governingSectionIds(applicableSections: number[]): number[] {
  const positive = applicableSections.filter((id) => id > 0);
  if (positive.length > 0) return positive;
  if (applicableSections.length > 0 && applicableSections.every((id) => id === -1)) return [];
  return [...US_SECTION_PREFIXES.keys()];
}

/**
 * A parsed section is one object or a list of subsections, such as a core
 * subsection followed by a GPC subsection.
 */
function subsections(value: unknown): Record<string, unknown>[] {
  if (record(value)) return [value];
  return Array.isArray(value) ? value.filter(record) : [];
}

function refuses(section: Record<string, unknown>): boolean {
  if (OPT_OUT_FIELDS.some((field) => section[field] === OPTED_OUT)) return true;
  const childRefused = KNOWN_CHILD_FIELDS.some((field) => {
    const children = section[field];
    return Array.isArray(children) ? children.includes(NO_CONSENT) : children === NO_CONSENT;
  });
  return childRefused || section.Gpc === true || section.Gpc === 1;
}

/**
 * Whether a ready GPP reading holds an explicit US refusal in a governing
 * section: a sale, sharing or targeted-advertising opt-out, a known-child
 * refusal, or an asserted GPC subsection. This mirrors the server's
 * `decode_us_opt_out`, reading the CMP's own decoded `parsedSections` because
 * the browser does not decode GPP strings. A refusal in any governing section
 * wins, even when another governing section is missing or malformed.
 *
 * `false` covers both an allowed reading and one without usable parsed data,
 * including CMP data whose getters throw; the browser then sends what it sends
 * today and the server decides.
 */
export function usGppRefusal(reading: GppConsent | undefined): boolean {
  if (!reading || !record(reading.parsedSections)) return false;
  const parsed = reading.parsedSections;
  return governingSectionIds(reading.applicableSections).some((id) => {
    const prefix = US_SECTION_PREFIXES.get(id);
    if (prefix === undefined) return false;
    let list: Record<string, unknown>[];
    try {
      list = subsections(parsed[prefix]);
    } catch {
      return false;
    }
    // An unreadable subsection, such as a core subsection whose getter throws,
    // must not hide a readable sibling such as an asserted GPC subsection.
    return list.some((subsection) => {
      try {
        return refuses(subsection);
      } catch {
        return false;
      }
    });
  });
}
