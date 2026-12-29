// Per-bidder first-party data that Permutive's Prebid RTD provider writes.
//
// Mirrors `getModuleConfig`, `getSegments`, `setBidderRtb` and
// `updateOrtbConfig` in Prebid.js `modules/permutiveRtdProvider.js`. The drift
// test in `test/integrations/permutive/bidder_ortb2.test.ts` runs Prebid's own
// module against the same storage and settings, so a Prebid upgrade that
// changes the module fails it.
import { log } from '../../core/log';

const PERMUTIVE_DATA_NAME = 'permutive.com';
const STANDARD_KEYWORD = 'p_standard';
const STANDARD_AUDIENCE_KEYWORD = 'p_standard_aud';
const CUSTOM_COHORTS_KEYWORD = 'permutive';
const RTD_CONFIG_CACHE_KEY = 'permutive-prebid-rtd';
const UNKNOWN_IAB_SEGMENT_ID = '_unknown_';

/**
 * Largest serialized size, in UTF-8 bytes, of the per-bidder fragments sent to
 * `/auction`: half of the server's 256 KiB body limit, leaving the rest for ad
 * units, other context and EIDs. Each fragment repeats the bidder's cohorts in
 * several places, so many bidders with many cohorts could otherwise push the
 * body over the limit and lose the whole auction to a 413.
 */
export const MAX_PERMUTIVE_BIDDER_ORTB2_BYTES = 128 * 1024;

type JsonRecord = Record<string, unknown>;

/** One `user.data` entry. */
export interface PermutiveUserData {
  name: string;
  segment: Array<{ id: unknown }>;
  ext?: { segtax: unknown };
}

/** The `ortb2` fragment Permutive writes for one bidder. */
export interface PermutiveBidderOrtb2 {
  user: {
    data: PermutiveUserData[];
    keywords: string;
    ext?: { data: Record<string, string[]> };
  };
  site?: { ext: { permutive: Record<string, string[]> } };
}

/** Segment lists read from localStorage, shaped like Prebid's `getSegments`. */
export interface PermutiveSegmentData {
  ac: string[];
  ix: string[];
  rubicon: string[];
  appnexus: string[];
  gam: string[];
  ssp: { cohorts: string[]; ssps: string[] };
  topics: Record<string, string[]>;
}

/** Bidders whose custom cohorts Permutive stores under their own key. */
const CUSTOM_COHORT_BIDDERS = ['ix', 'rubicon', 'appnexus', 'gam'] as const;

type PermutiveWindow = Window & {
  pbjs?: { getConfig?: (path: string) => unknown };
  permutive: { addons: { prebid: { getPermutiveRtdConfig: () => unknown } } };
};

function isPlainObject(value: unknown): value is JsonRecord {
  return Object.prototype.toString.call(value) === '[object Object]';
}

function safe<T>(read: () => T): T | undefined {
  try {
    return read();
  } catch {
    return undefined;
  }
}

function deepEqual(left: unknown, right: unknown): boolean {
  if (left === right) return true;
  if (typeof left !== 'object' || left === null || typeof right !== 'object' || right === null) {
    return false;
  }
  if (Array.isArray(left) !== Array.isArray(right)) return false;
  const leftRecord = left as JsonRecord;
  const rightRecord = right as JsonRecord;
  const keys = Object.keys(leftRecord);
  return (
    keys.length === Object.keys(rightRecord).length &&
    keys.every(
      (key) =>
        Object.prototype.hasOwnProperty.call(rightRecord, key) &&
        deepEqual(leftRecord[key], rightRecord[key])
    )
  );
}

// Prebid's `mergeDeep`: objects merge recursively, arrays append the items the
// target lacks, and everything else overwrites.
function mergeDeep(target: unknown, source: unknown): void {
  if (!isPlainObject(target) || !isPlainObject(source)) return;
  for (const key of Object.keys(source)) {
    if (key === '__proto__' || key === 'constructor') continue;
    const value = source[key];
    if (isPlainObject(value)) {
      if (!target[key]) target[key] = {};
      mergeDeep(target[key], value);
    } else if (Array.isArray(value)) {
      const current = target[key];
      if (Array.isArray(current)) {
        for (const item of value) {
          if (!current.some((existing) => deepEqual(existing, item))) current.push(item);
        }
      } else {
        target[key] = [...value];
      }
    } else {
      target[key] = value;
    }
  }
}

function readStorage(key: string): string | null {
  return safe(() => localStorage.getItem(key)) ?? null;
}

function readSegments(key: string, fallback: unknown): unknown {
  try {
    return JSON.parse(readStorage(key) ?? 'null') || fallback;
  } catch {
    return fallback;
  }
}

function liftIntoParams(params: unknown): JsonRecord {
  return isPlainObject(params) ? { params } : {};
}

/** Permutive params set in the Permutive platform, from the SDK or its cache. */
function permutivePlatformConfig(win: PermutiveWindow): JsonRecord {
  try {
    // Throws when the SDK or its Prebid addon is absent, like Prebid's lookup.
    return liftIntoParams(win.permutive.addons.prebid.getPermutiveRtdConfig());
  } catch {
    return liftIntoParams(safe(() => JSON.parse(readStorage(RTD_CONFIG_CACHE_KEY) ?? '')));
  }
}

/** The publisher's `realTimeData.dataProviders` entry named `permutive`. */
function publisherProviderConfig(win: PermutiveWindow): unknown {
  const realTimeData = safe(() => win.pbjs?.getConfig?.('realTimeData'));
  const providers = isPlainObject(realTimeData) ? realTimeData.dataProviders : undefined;
  return Array.isArray(providers)
    ? providers.find((provider) => isPlainObject(provider) && provider.name === 'permutive')
    : undefined;
}

/**
 * Permutive's RTD module config: defaults, then the Permutive platform params,
 * then the publisher's `realTimeData` entry, merged like Prebid's
 * `getModuleConfig`.
 */
export function getPermutiveModuleConfig(win: Window = window): JsonRecord {
  const permutiveWindow = win as PermutiveWindow;
  const config: JsonRecord = {
    waitForIt: false,
    params: { maxSegs: 500, acBidders: [], overwrites: {}, enforceVendorConsent: false },
  };
  mergeDeep(config, permutivePlatformConfig(permutiveWindow));
  mergeDeep(config, publisherProviderConfig(permutiveWindow));
  return config;
}

function stringList(key: string): string[] {
  return safe(() => (readSegments(key, []) as unknown[]).map(String)) || [];
}

/** Read Permutive's segment lists from localStorage, like Prebid's `getSegments`. */
export function getPermutiveSegmentData(maxSegs: unknown): PermutiveSegmentData {
  const limit = maxSegs as number;
  const cap = (list: string[]) => list.slice(0, limit);

  const ac =
    safe(() => {
      const legacy =
        safe(() =>
          (readSegments('_psegs', []) as unknown[])
            .map(Number)
            .filter((segment) => segment >= 1000000)
            .map(String)
        ) || [];
      return [...stringList('_pcrprs'), ...stringList('_ppam'), ...legacy];
    }) || [];

  const ssps = readSegments('_pssps', { cohorts: [], ssps: [] }) as {
    cohorts: unknown[];
    ssps: unknown[];
  };
  const topics: Record<string, string[]> = {};
  safe(() => {
    for (const [taxonomy, ids] of Object.entries(readSegments('_ppsts', {}) as JsonRecord)) {
      topics[taxonomy] = cap(safe(() => (ids as unknown[]).map(String)) || []);
    }
  });

  return {
    ac: cap(ac),
    ix: cap(stringList('_pindexs')),
    rubicon: cap(stringList('_prubicons')),
    appnexus: cap(stringList('_papns')),
    gam: cap(stringList('_pdfps')),
    ssp: {
      cohorts: cap(safe(() => ssps.cohorts.map(String)) || []),
      ssps: safe(() => ssps.ssps.map(String)) || [],
    },
    topics,
  };
}

function customCohorts(bidder: string, segmentData: PermutiveSegmentData): string[] {
  return (CUSTOM_COHORT_BIDDERS as readonly string[]).includes(bidder)
    ? segmentData[bidder as (typeof CUSTOM_COHORT_BIDDERS)[number]]
    : [];
}

function iabTransformation(userData: PermutiveUserData, config: JsonRecord): PermutiveUserData {
  const iabIds = config.iabIds as JsonRecord;
  return {
    name: userData.name,
    ext: { segtax: config.segtax },
    segment: userData.segment
      .map((segment) => ({ id: iabIds[segment.id as string] || UNKNOWN_IAB_SEGMENT_ID }))
      .filter((segment) => segment.id !== UNKNOWN_IAB_SEGMENT_ID),
  };
}

function bidderFragment(
  bidder: string,
  segmentIds: string[],
  sspSegmentIds: string[],
  topics: Record<string, string[]>,
  transformations: Array<{ id: unknown; config: JsonRecord }>,
  segmentData: PermutiveSegmentData
): PermutiveBidderOrtb2 {
  const custom = customCohorts(bidder, segmentData);
  const permutiveData: PermutiveUserData = {
    name: PERMUTIVE_DATA_NAME,
    segment: segmentIds.map((id) => ({ id })),
  };
  const transformed = transformations
    .filter(({ id }) => id === 'iab')
    .map(({ config }) => iabTransformation(permutiveData, config));
  const topicData = Object.entries(topics).map(([taxonomy, ids]) => ({
    name: PERMUTIVE_DATA_NAME,
    ext: { segtax: Number(taxonomy) },
    segment: ids.map((id) => ({ id: id.toString() })),
  }));

  const keywordGroups: Array<[string, string[]]> = [
    [STANDARD_KEYWORD, segmentIds],
    [STANDARD_AUDIENCE_KEYWORD, sspSegmentIds],
    [CUSTOM_COHORTS_KEYWORD, custom],
  ];
  const keywords = [
    ...new Set(keywordGroups.flatMap(([keyword, ids]) => ids.map((id) => `${keyword}=${id}`))),
  ].join(',');

  const fragment: PermutiveBidderOrtb2 = {
    user: {
      data: [
        permutiveData,
        ...transformed,
        { name: CUSTOM_COHORTS_KEYWORD, segment: custom.map((id) => ({ id })) },
        ...topicData,
      ],
      keywords,
    },
  };
  const extData: Record<string, string[]> = {};
  if (segmentIds.length > 0) {
    extData[STANDARD_KEYWORD] = segmentIds;
    fragment.site = { ext: { permutive: { [STANDARD_KEYWORD]: segmentIds } } };
  }
  if (custom.length > 0) extData[CUSTOM_COHORTS_KEYWORD] = custom.map(String);
  if (Object.keys(extData).length > 0) fragment.user.ext = { data: extData };
  return fragment;
}

/**
 * Compute each bidder's `ortb2` fragment from a module config and segment
 * data, like Prebid's `setBidderRtb` writing into an empty
 * `ortb2Fragments.bidder`.
 *
 * Bidders are those in `acBidders` and Permutive's own SSP list (`_pssps.ssps`).
 * A failure part way through keeps the bidders already written, as Prebid does.
 */
export function computePermutiveBidderOrtb2(
  moduleConfig: JsonRecord,
  segmentData: PermutiveSegmentData
): Record<string, PermutiveBidderOrtb2> {
  const result: Record<string, PermutiveBidderOrtb2> = {};
  const params = isPlainObject(moduleConfig.params) ? moduleConfig.params : {};
  const acBidders = Array.isArray(params.acBidders) ? (params.acBidders as string[]) : [];
  const maxSegs = params.maxSegs as number;
  const transformations = (params.transformations || []) as Array<{
    id: unknown;
    config: JsonRecord;
  }>;
  const { ssps, cohorts: sspCohorts } = segmentData.ssp;

  try {
    for (const bidder of new Set([...acBidders, ...ssps])) {
      let cohorts: string[] = acBidders.includes(bidder) ? segmentData.ac : [];
      if (ssps.includes(bidder)) {
        cohorts = [...new Set([...cohorts, ...sspCohorts])].slice(0, maxSegs);
      }
      result[bidder] = bidderFragment(
        bidder,
        cohorts,
        sspCohorts,
        segmentData.topics,
        transformations,
        segmentData
      );
    }
  } catch (err) {
    log.debug('permutive: failed to compute bidder ortb2', err);
  }
  return result;
}

function hasCohorts(fragments: Record<string, PermutiveBidderOrtb2>): boolean {
  return Object.values(fragments).some((fragment) =>
    fragment.user.data.some((data) => data.segment.length > 0)
  );
}

function jsonBytes(value: unknown): number {
  return new TextEncoder().encode(JSON.stringify(value)).length;
}

function longestCohortList(segmentData: PermutiveSegmentData): number {
  return Math.max(
    segmentData.ac.length,
    ...CUSTOM_COHORT_BIDDERS.map((bidder) => segmentData[bidder].length),
    segmentData.ssp.cohorts.length,
    ...Object.values(segmentData.topics).map((ids) => ids.length)
  );
}

/** Fragments for `moduleConfig` with every cohort list capped at `maxSegs`. */
function fragmentsAtMaxSegs(
  moduleConfig: JsonRecord,
  maxSegs: unknown
): Record<string, PermutiveBidderOrtb2> {
  const params = isPlainObject(moduleConfig.params) ? moduleConfig.params : {};
  return computePermutiveBidderOrtb2(
    { ...moduleConfig, params: { ...params, maxSegs } },
    getPermutiveSegmentData(maxSegs)
  );
}

/**
 * Per-bidder `ortb2` fragments for the current page, keyed by Prebid.js bidder
 * code, or `undefined` when no bidder has any Permutive cohort.
 *
 * Fragments that serialize to more than `maxBytes` are recomputed with
 * `maxSegs` halved until they fit, so each still equals what Permutive's
 * module writes at that `maxSegs`. When even one cohort per list doesn't fit,
 * no fragments are sent.
 */
export function getPermutiveBidderOrtb2(
  win: Window = window,
  maxBytes: number = MAX_PERMUTIVE_BIDDER_ORTB2_BYTES
): Record<string, PermutiveBidderOrtb2> | undefined {
  const moduleConfig = getPermutiveModuleConfig(win);
  const configuredMaxSegs = isPlainObject(moduleConfig.params)
    ? moduleConfig.params.maxSegs
    : undefined;
  let fragments = fragmentsAtMaxSegs(moduleConfig, configuredMaxSegs);
  if (!hasCohorts(fragments)) return undefined;
  let bytes = jsonBytes(fragments);
  if (bytes <= maxBytes) return fragments;

  // Start from the longest list actually sent, so each halving shrinks it.
  const sent = longestCohortList(getPermutiveSegmentData(configuredMaxSegs));
  let maxSegs =
    typeof configuredMaxSegs === 'number' && Number.isFinite(configuredMaxSegs)
      ? Math.min(Math.floor(configuredMaxSegs), sent)
      : sent;
  const originalBytes = bytes;
  while (maxSegs > 1) {
    maxSegs = Math.floor(maxSegs / 2);
    fragments = fragmentsAtMaxSegs(moduleConfig, maxSegs);
    bytes = jsonBytes(fragments);
    if (bytes <= maxBytes) {
      log.debug('permutive: trimmed bidder ortb2 to fit the auction body', {
        originalBytes,
        bytes,
        maxSegs,
      });
      return hasCohorts(fragments) ? fragments : undefined;
    }
  }
  log.debug('permutive: bidder ortb2 too large for the auction body, omitting it', {
    originalBytes,
    maxBytes,
  });
  return undefined;
}
