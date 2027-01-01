// Installer for a rehosted publisher Prebid bundle, in auction or identity mode.
//
// Instead of using prebidServerBidAdapter (which sends OpenRTB directly to PBS),
// we register a client-side adapter that:
//   1. Converts Prebid bid requests → AdRequest format via core/auction
//   2. POSTs to /auction (the Trusted Server orchestrator)
//   3. Parses the OpenRTB seatbid response via core/auction
//   4. Maps parsed AuctionBids into Prebid bid response objects
//
// In auction mode, the requestBids shim folds TS-owned bids into trustedServer
// and leaves unowned demand native. While the auction is off it removes any
// trustedServer bid and sends no /auction request. Identity mode merges the
// server EID mirror and captures native IDs without changing bidders or GPT refresh.

import type _pbjsDefault from 'prebid.js';

import {
  consumePublisherFirstImpressionDelivery,
  FIRST_IMPRESSION_LEASE_MS,
  firstImpressionClaim,
  markPublisherFirstImpressionDeliveryPending,
  registerPublisherFirstImpressionAuctions,
  releasePublisherFirstImpressionAuction,
  resolveFirstImpressionElement,
} from '../../core/first_impression';
import { log } from '../../core/log';
import { buildAdRequest, parseAuctionResponse } from '../../core/auction';
import { collectContext } from '../../core/context';
import { registerApsPrebidRenderer, validateApsRenderer } from '../aps/render';
import type { AuctionBid, AuctionEid } from '../../core/auction';
import type { AuctionSlot, TsjsApi } from '../../core/types';
import { getActiveTraceCollector, prepareTraceAuctionRequest } from '../../trace/runtime';
import { createTracePending, type TracePendingHandle } from '../../trace/pending';

import { installEcRouteClient, validEcRoute } from './ec_route';
import { usGppRefusal } from './gpp_opt_out';
import { createGppReader } from './gpp_reader';
import { installSharedIdHashReporter } from './sharedid_hash';
import { mergeIdentityMirror, readMirror, type MirrorEid } from './identity';
import { deduplicateBidderEids, deduplicatePbsEids } from './identity_dedup';
import { installNativeIdCapture } from './native_capture';
import { MAX_OPENRTB_ATYPE } from './openrtb';
import { isPubcidOptedOut, syncPubcidOptOut } from './pubcid_optout';
import { TcfListener } from './tcf_listener';
import {
  PREBID_USER_ID_MODULE_REGISTRY,
  userIdConfigNameAliases,
  userIdSubmoduleKey,
} from './user_id_modules';
import { createRelayConsentGuard } from './relay_consent';

/**
 * Prebid.js public API surface (type-only; erased at build time).
 *
 * `getUserIdsAsEids` is added by the userId module at runtime, which the base
 * package typing does not model.
 */
type PbjsGlobal = typeof _pbjsDefault & {
  getUserIdsAsEids?: () => unknown[];
};

// The packager runs this IIFE from the publisher's queue, after the publisher
// build has initialized window.pbjs. Never create or drain the publisher queue here.
const pbjs = ((typeof window === 'undefined'
  ? undefined
  : (window as { pbjs?: PbjsGlobal }).pbjs) ?? { que: [], cmd: [] }) as PbjsGlobal;

function missingPrebidApis(identityOnly: boolean): string[] {
  const required = ['requestBids', 'setConfig', 'getConfig'] as const;
  const missing: string[] = required.filter((name) => typeof pbjs[name] !== 'function');
  if (identityOnly) {
    if (typeof pbjs.onEvent !== 'function') missing.push('onEvent');
    if (typeof (pbjs.requestBids as { before?: unknown } | undefined)?.before !== 'function') {
      missing.push('requestBids.before');
    }
  } else if (typeof pbjs.registerBidAdapter !== 'function') {
    missing.push('registerBidAdapter');
  }
  return missing;
}

function hasApsRendererApi(): boolean {
  return typeof pbjs.markWinningBidAsUsed === 'function' && typeof pbjs.onEvent === 'function';
}

const ADAPTER_CODE = 'trustedServer';
const APS_BIDDER_CODE = 'aps';
// Carrier field for the APS bid-by-reference renderer descriptor: set by
// `auctionBidsToPrebidBids` (interpretResponse), consumed and scrubbed by the
// registry listener installed in `installApsBidResponseRegistry`.
//
// The descriptor is deliberately carried twice on each built bid — as this
// custom top-level field and as `meta[APS_RENDERER_FIELD]`:
// - `meta` is a first-class Prebid bid field (bidderFactory assigns
//   `bid.meta = bidResponse.meta` onto the normalized bid, the same guarantee
//   `requestId` has), so it survives builds whose normalization drops unknown
//   top-level fields (observed in production: the top-level field was absent
//   as early as `bidAccepted`).
// - The top-level copy is kept as belt-and-braces for builds that preserve it
//   (the vendored prebid.js does) against a future build filtering `meta`
//   sub-keys instead.
// The listener registers whichever copy it finds and unconditionally scrubs
// both after the registration attempt.
const APS_RENDERER_FIELD = 'trustedServerRenderer';
const APS_BID_RESPONSE_LISTENER_SENTINEL = '__tsApsBidResponseListenerInstalled';
const BIDDER_PARAMS_KEY = 'bidderParams';
const STORED_REQUEST_KEY = 'storedRequest';
const ZONE_KEY = 'zone';
const TS_REFRESH_TARGETING_KEYS = [
  'ts_initial',
  'hb_pb',
  'hb_bidder',
  'hb_adid',
  'hb_cache_host',
  'hb_cache_path',
] as const;
const MAX_PUBLISHER_AD_UNIT_SNAPSHOTS = 256;
const MAX_PENDING_PUBLISHER_BIDS = 2048;
const PENDING_PUBLISHER_DELIVERY_TTL_MS = FIRST_IMPRESSION_LEASE_MS;
const MANAGED_USER_IDS_SET_CONFIG_SENTINEL = '__tsManagedUserIdsSetConfigInstalled';

/** Configuration options for the Prebid integration. */
export interface PrebidNpmConfig {
  /** Auction endpoint path. Defaults to '/auction'. */
  endpoint?: string;
  /** Server-side bid timeout in milliseconds. Defaults to 1000. */
  timeout?: number;
  /** Enable Prebid.js debug logging. Defaults to false. */
  debug?: boolean;
}

/**
 * Shape of the server-injected config at `window.__tsjs_prebid`.
 * Set by the Rust IntegrationHeadInjector from trusted-server.toml values.
 */
interface InjectedPrebidConfig {
  /**
   * Integration behavior. Defaults to auction. Server-owned: the self-install
   * and the GPT refresh handler both read it here, so it is not a JS override.
   */
  mode?: 'auction' | 'identity';
  accountId?: string;
  timeout?: number;
  debug?: boolean;
  /** Opt-in relay basic-ads soft vendor exception for testing. Defaults to false. */
  relaySoftVendorException?: boolean;
  /** Validated browser bidder route codes owned by the server auction plan. */
  serverSideBidders?: string[];
  /** Bidders that run client-side via native Prebid.js adapters. */
  clientSideBidders?: string[];
  /** GAM ad-unit-path suffixes excluded from refresh auctions. */
  excludedGamAdUnitPathSuffixes?: string[];
  /** Operator-owned Prebid User ID module entries, forwarded verbatim. */
  managedUserIds?: InjectedManagedUserId[];
  /** Same-origin EC route path; consent reporting stays off without it. */
  ecRoute?: string;
  sharedIdHashRoute?: string;
  /** False when `[auction].enabled` is off. Absent means on. */
  auctionEnabled?: boolean;
}

/** SharedID's canonical EID source (SID-3). */
const SHARED_ID_SOURCE = 'pubcid.org';

/** Drops SharedID from mirrored IDs while the reader has opted out of it (SID-2). */
function withoutOptedOutSharedId(eids: MirrorEid[]): MirrorEid[] {
  return eids.length && isPubcidOptedOut()
    ? eids.filter((eid) => ![SHARED_ID_SOURCE, 'sharedid.org'].includes(eid.source.toLowerCase()))
    : eids;
}

/**
 * One operator-owned Prebid `userSync.userIds` entry.
 *
 * The server does not interpret these: `name`, `params`, and `storage` are
 * whatever the operator configured, passed straight to Prebid.js. Which
 * identity vendor an entry selects is a configuration choice.
 */
interface InjectedManagedUserId {
  name: string;
  params?: Record<string, unknown>;
  storage?: InjectedManagedUserIdStorage;
}

interface InjectedManagedUserIdStorage {
  type: 'cookie' | 'html5' | 'cookie&html5';
  name: string;
  expires?: number;
  refreshInSeconds?: number;
}

type PrebidUserIdConfigEntry = Record<string, unknown> & { name: string };

interface PrebidUserIdDiagnostics {
  includedModules: string[];
  configuredUserIdNames: string[];
  missingConfiguredUserIdNames: string[];
}

/** Read server-injected config from window.__tsjs_prebid, if present. */
export function getInjectedConfig(): InjectedPrebidConfig | undefined {
  if (typeof window !== 'undefined') {
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    return (window as any).__tsjs_prebid as InjectedPrebidConfig | undefined;
  }
  return undefined;
}

function injectedServerSideBidderCodes(config = getInjectedConfig()): string[] {
  return config?.serverSideBidders ?? [];
}

/**
 * Whether the server auction is on. While it is off, the server answers
 * `POST /auction` with a 404, so the shim sends no `trustedServer` demand.
 */
function injectedAuctionEnabled(config = getInjectedConfig()): boolean {
  return config?.auctionEnabled !== false;
}

/** Collect all unique bidder codes from the provided ad units. */
export function collectBidders(adUnits: Array<{ bids?: Array<{ bidder?: string }> }>): string[] {
  const bidders = new Set<string>();
  for (const unit of adUnits) {
    if (unit.bids) {
      for (const bid of unit.bids) {
        if (bid.bidder) {
          bidders.add(bid.bidder);
        }
      }
    }
  }
  return [...bidders];
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function configuredUserIdEntries(config: unknown): PrebidUserIdConfigEntry[] {
  let userIds: unknown;
  if (Array.isArray(config)) {
    userIds = config;
  } else if (isRecord(config)) {
    userIds = isRecord(config.userSync) ? config.userSync.userIds : undefined;
    if (!Array.isArray(userIds)) {
      userIds = config.userIds;
    }
  }

  if (!Array.isArray(userIds)) return [];

  return userIds.filter(
    (entry): entry is PrebidUserIdConfigEntry =>
      isRecord(entry) && typeof entry.name === 'string' && entry.name.length > 0
  );
}

function hasUserIdsPath(config: unknown): config is Record<string, unknown> & {
  userSync: Record<string, unknown> & { userIds: unknown };
} {
  return (
    isRecord(config) &&
    isRecord(config.userSync) &&
    Object.prototype.hasOwnProperty.call(config.userSync, 'userIds')
  );
}

function configuredUserIdNamesFromConfig(config: unknown): string[] {
  const userIds = configuredUserIdEntries(config);

  return [...new Set(userIds.map((entry) => entry.name))].sort();
}

/**
 * Deep-copies a value the server injected as JSON.
 *
 * A spread would copy only the top level, leaving nested objects shared with
 * `window.__tsjs_prebid` and with every entry built from it. `params` accepts
 * arbitrary operator-authored tables, so nesting is expected. The injected
 * config is serialized JSON by construction, which makes a round-trip total
 * here and avoids depending on `structuredClone` availability.
 */
function cloneInjectedJson<T>(value: T): T {
  return JSON.parse(JSON.stringify(value)) as T;
}

function managedUserIdEntry(managed: InjectedManagedUserId): PrebidUserIdConfigEntry {
  // Rebuild the entry per call rather than sharing one object. Prebid retains
  // whatever it receives as `submodule.config` for the life of the page, so a
  // shared instance would let any mutation there leak into later builds.
  const entry: PrebidUserIdConfigEntry = { name: managed.name };
  if (managed.params) {
    entry.params = cloneInjectedJson(managed.params);
  }
  if (managed.storage) {
    entry.storage = cloneInjectedJson(managed.storage);
  }
  return entry;
}

/**
 * Drops managed User ID entries that address a submodule an earlier entry
 * already claimed.
 *
 * Core's duplicate check compares names rather than the submodules they
 * resolve to. Prebid registers one submodule
 * for a module's name and each of its aliases and reads only the first matching
 * entry, so appending both would silently discard one operator configuration.
 * Dropping the later entry keeps the configuration Prebid sees equal to the one
 * that takes effect, and names the loss in the log.
 */
function dedupeManagedUserIdsBySubmodule(
  managedUserIds: InjectedManagedUserId[]
): InjectedManagedUserId[] {
  const claimedBy = new Map<string, string>();
  const kept: InjectedManagedUserId[] = [];
  for (const managed of managedUserIds) {
    const submodule = userIdSubmoduleKey(managed.name);
    const owner = claimedBy.get(submodule);
    if (owner !== undefined) {
      log.error(
        `[tsjs-prebid] managed User ID "${managed.name}" addresses the same Prebid submodule as ` +
          `"${owner}"; dropping it because Prebid would read only the first entry`
      );
      continue;
    }
    claimedBy.set(submodule, managed.name);
    kept.push(managed);
  }
  return kept;
}

function withManagedUserIds(
  config: PbjsConfig,
  managedUserIds: InjectedManagedUserId[]
): PbjsConfig {
  if (!hasUserIdsPath(config)) return config;

  // Prebid resolves a `userSync.userIds` entry to a submodule on either its
  // name or its alias, case-insensitively, and takes the first matching entry.
  // A retained publisher entry sits ahead of the managed one, so it must be
  // filtered on any spelling Prebid would resolve to the same submodule —
  // otherwise the publisher's configuration silently wins.
  const managedNames = new Set(
    managedUserIds.flatMap((managed) => userIdConfigNameAliases(managed.name))
  );
  const retained = configuredUserIdEntries(config.userSync.userIds).filter(
    (entry) => !managedNames.has(entry.name.toLowerCase())
  );
  return {
    ...config,
    userSync: {
      ...config.userSync,
      userIds: [...retained, ...managedUserIds.map(managedUserIdEntry)],
    },
  } as PbjsConfig;
}

function readConfiguredUserIdNames(): string[] {
  const getConfig = (pbjs as unknown as { getConfig?: (key?: string) => unknown }).getConfig;
  try {
    return configuredUserIdNamesFromConfig(getConfig?.call(pbjs, 'userSync.userIds')).concat(
      configuredUserIdNamesFromConfig(getConfig?.call(pbjs))
    );
  } catch (error) {
    log.error('[tsjs-prebid] effective User ID configuration could not be read', error);
    return [];
  }
}

const USER_ID_MODULE_BY_CONFIG_NAME = new Map(
  PREBID_USER_ID_MODULE_REGISTRY.flatMap(({ configNames, moduleName }) =>
    configNames.map((name) => [name.toLowerCase(), moduleName] as const)
  )
);
const USER_ID_MODULES = new Set(['userId', ...USER_ID_MODULE_BY_CONFIG_NAME.values()]);
const MANAGED_USER_ID_REQUIRED_MODULES = ['userId', 'consentManagementTcf', 'tcfControl'];

function readInstalledModules(): Set<string> | undefined {
  const modules: unknown = pbjs.installedModules;
  if (Array.isArray(modules) && modules.every((module) => typeof module === 'string')) {
    return new Set(modules);
  }
  return undefined;
}

function verifiedManagedUserIds(configured: InjectedManagedUserId[] = []): InjectedManagedUserId[] {
  if (configured.length === 0) return [];

  const installed = readInstalledModules();
  if (!installed) {
    log.warn(
      '[tsjs-prebid] pbjs.installedModules is unavailable or invalid; skipping managed User IDs'
    );
    return [];
  }
  const missingRequiredModules = MANAGED_USER_ID_REQUIRED_MODULES.filter(
    (name) => !installed.has(name)
  );
  if (missingRequiredModules.length > 0) {
    log.warn(
      `[tsjs-prebid] skipping managed User IDs; missing required Prebid modules: ${missingRequiredModules.join(', ')}`
    );
    return [];
  }

  return dedupeManagedUserIdsBySubmodule(
    configured.filter(({ name }) => {
      const module = USER_ID_MODULE_BY_CONFIG_NAME.get(name.toLowerCase());
      if (module === undefined) {
        log.warn(`[tsjs-prebid] skipping managed User ID "${name}"; no known Prebid module`);
      } else if (!installed.has(module)) {
        log.warn(
          `[tsjs-prebid] skipping managed User ID "${name}"; missing Prebid module "${module}"`
        );
      } else {
        return true;
      }
      return false;
    })
  );
}

/** Warn once about unverifiable configured providers per installation. */
let warnedUnverifiableUserIdModules = false;

function recordUserIdModuleDiagnostics(): PrebidUserIdDiagnostics {
  const installed = readInstalledModules();
  const configuredUserIdNames = [...new Set(readConfiguredUserIdNames())].sort();
  const missingConfiguredUserIdNames = installed
    ? configuredUserIdNames.filter((name) => {
        const module = USER_ID_MODULE_BY_CONFIG_NAME.get(name.toLowerCase());
        return module !== undefined && !installed.has(module);
      })
    : [];
  if (
    !installed &&
    !warnedUnverifiableUserIdModules &&
    configuredUserIdNames.some((name) => USER_ID_MODULE_BY_CONFIG_NAME.has(name.toLowerCase()))
  ) {
    warnedUnverifiableUserIdModules = true;
    log.warn(
      '[tsjs-prebid] pbjs.installedModules is unavailable or invalid; cannot verify configured User ID modules'
    );
  }

  const diagnostics: PrebidUserIdDiagnostics = {
    includedModules: installed ? [...installed].filter((name) => USER_ID_MODULES.has(name)) : [],
    configuredUserIdNames,
    missingConfiguredUserIdNames,
  };

  const previouslyMissingConfiguredUserIdNames = new Set<string>();
  if (typeof window !== 'undefined') {
    const tsjsWindow = window as typeof window & {
      __tsjs_prebid_diagnostics?: { userIdModules?: PrebidUserIdDiagnostics };
    };
    for (const name of tsjsWindow.__tsjs_prebid_diagnostics?.userIdModules
      ?.missingConfiguredUserIdNames ?? []) {
      previouslyMissingConfiguredUserIdNames.add(name);
    }
    tsjsWindow.__tsjs_prebid_diagnostics = {
      ...(tsjsWindow.__tsjs_prebid_diagnostics ?? {}),
      userIdModules: diagnostics,
    };
  }

  for (const name of missingConfiguredUserIdNames) {
    if (!previouslyMissingConfiguredUserIdNames.has(name)) {
      log.warn(
        `[tsjs-prebid] configured User ID module "${name}" is not installed in the publisher bundle`
      );
    }
  }

  return diagnostics;
}

// ---------------------------------------------------------------------------
// trustedServer bid adapter helpers
// ---------------------------------------------------------------------------

/** Resolved endpoint — set by installPrebidNpm, read by the adapter. */
let auctionEndpoint = '/auction';

/**
 * Convert parsed {@link AuctionBid}s into Prebid bid response objects,
 * linking each bid back to the original BidRequest via `requestId`.
 */
export function auctionBidsToPrebidBids(
  auctionBids: AuctionBid[],
  bidRequests: Array<{ adUnitCode?: string; code?: string; bidId?: string }>,
  apsRendererSupported: boolean
) {
  // Build a lookup from impid (adUnitCode) → original bidRequest
  const requestsByCode = new Map<string, (typeof bidRequests)[number]>();
  for (const br of bidRequests) {
    const code = br.adUnitCode ?? br.code ?? '';
    if (!requestsByCode.has(code)) {
      requestsByCode.set(code, br);
    }
  }

  return auctionBids.flatMap((bid) => {
    // A renderer bid cannot be delivered safely without Prebid's public
    // lifecycle API. Ordinary Trusted Server bids remain eligible.
    if (bid.renderer && !apsRendererSupported) {
      return [];
    }

    // Prebid admission is the last point before the descriptor becomes a bid
    // capability. Drop malformed APS bids rather than letting them participate
    // in the auction without a render path.
    const renderer = bid.renderer ? validateApsRenderer(bid.renderer) : undefined;
    if (bid.renderer && !renderer) {
      log.warn(`[tsjs-prebid] dropped invalid APS renderer bid for '${bid.impid}'`);
      return [];
    }

    const origReq = requestsByCode.get(bid.impid);
    return [
      {
        requestId: origReq?.bidId ?? bid.impid,
        cpm: bid.price,
        width: bid.width,
        height: bid.height,
        ad: renderer ? '' : bid.adm,
        ...(renderer ? { [APS_RENDERER_FIELD]: renderer } : {}),
        ttl: 300,
        creativeId: bid.creativeId,
        netRevenue: true,
        currency: 'USD',
        bidderCode: bid.seat,
        meta: {
          advertiserDomains: bid.adomain,
          // Second descriptor carrier. See APS_RENDERER_FIELD for the rationale.
          ...(renderer ? { [APS_RENDERER_FIELD]: renderer } : {}),
        },
      },
    ];
  });
}

// ---------------------------------------------------------------------------
// Installation / shim
// ---------------------------------------------------------------------------

type PbjsConfig = Parameters<typeof pbjs.setConfig>[0];
type PrebidGetConfig = (key?: string) => unknown;
type ManagedTcfConsentActivation = {
  acceptCmpEvents: boolean;
  applyConfig: typeof pbjs.setConfig;
};
type TcfApi = (
  command: string,
  version: number,
  callback: ((result: unknown, success: boolean) => void) | undefined,
  parameter?: unknown
) => unknown;

/**
 * Consent namespaces that select Prebid's namespaced `consentManagement` shape.
 *
 * `modules/consentManagementTcf.ts` reads the TCF configuration as
 * `config.gdpr || config.usp || config.gpp ? config.gdpr : config`, so a
 * truthy value under any of these keys switches Prebid from the legacy
 * top-level shape to the namespaced one.
 */
const CONSENT_MANAGEMENT_NAMESPACES = ['gdpr', 'usp', 'gpp'] as const;

/**
 * Reports whether Prebid would read `consentManagement` as a legacy top-level
 * TCF configuration, such as `{ cmpApi: 'static', consentData: ... }`.
 *
 * Appending a `gdpr` namespace to such an object flips Prebid to the
 * namespaced shape and silently discards every legacy key the publisher set.
 */
function isLegacyTcfConsentManagement(consentManagement: unknown): boolean {
  return (
    isRecord(consentManagement) &&
    !hasNamespacedConsentManagement(consentManagement) &&
    Object.keys(consentManagement).length > 0
  );
}

/**
 * Reports whether `consentManagement` carries a truthy own consent namespace.
 *
 * Own-property probing is deliberate: a configuration object whose descriptors
 * cannot be read is one this shim must not rewrite, and letting the throw
 * propagate keeps the caller's fail-safe path in charge.
 */
function hasNamespacedConsentManagement(consentManagement: Record<string, unknown>): boolean {
  return CONSENT_MANAGEMENT_NAMESPACES.some(
    (namespace) =>
      Object.prototype.hasOwnProperty.call(consentManagement, namespace) &&
      Boolean(consentManagement[namespace])
  );
}

/**
 * Reports whether a `consentManagement` value is a publisher-owned TCF
 * configuration that the automatic managed-ID activation must not touch.
 *
 * Recognizing only an own `gdpr` property would miss the legacy shape, so this
 * mirrors Prebid's own selection rule instead.
 */
function publisherOwnsTcfConsentManagement(consentManagement: unknown): boolean {
  if (!isRecord(consentManagement)) {
    // An unreadable value is still a publisher decision; `undefined` alone
    // means nothing is configured.
    return consentManagement !== undefined;
  }
  if (hasNamespacedConsentManagement(consentManagement)) {
    return Boolean(consentManagement.gdpr);
  }
  return Object.keys(consentManagement).length > 0;
}

/**
 * Watches `window.__tcfapi` for a CMP that installs itself after this shim runs.
 *
 * TCF activation is a one-time read, so an asynchronous CMP that appears later
 * would leave managed User ID modules seeded with Prebid's GDPR handler
 * disabled — the module fires its vendor request with no TCF parameters and no
 * later reconfiguration can recall it. Watching the property lets managed-ID
 * seeding wait until CMP discovery resolves.
 *
 * Returns a settle function that restores the plain property and reports
 * discovery, or `undefined` when the property cannot be watched.
 */
function watchForLateTcfApi(onDiscovered: () => void): (() => void) | undefined {
  if (typeof window === 'undefined') return undefined;

  const tcfWindow = window as Window & { __tcfapi?: unknown };
  // The accessor pair below starts with no stored value, so installing it over
  // a CMP that is already present would hide that CMP from every later reader.
  // Discovery has already resolved in that case; there is nothing to watch for.
  if (typeof tcfWindow.__tcfapi === 'function') return undefined;
  let stored: unknown;
  let settled = false;
  const read = () => stored;

  const settle = () => {
    if (settled) return;
    settled = true;
    try {
      // A CMP that redefined the property outright owns it now; leave it be.
      if (Object.getOwnPropertyDescriptor(tcfWindow, '__tcfapi')?.get === read) {
        if (stored === undefined) {
          delete tcfWindow.__tcfapi;
        } else {
          Object.defineProperty(tcfWindow, '__tcfapi', {
            configurable: true,
            enumerable: true,
            writable: true,
            value: stored,
          });
        }
      }
    } catch (error) {
      log.error('[tsjs-prebid] watched window.__tcfapi could not be restored', error);
    }
    onDiscovered();
  };

  try {
    Object.defineProperty(tcfWindow, '__tcfapi', {
      configurable: true,
      enumerable: true,
      get: read,
      set: (value: unknown) => {
        stored = value;
        if (typeof value === 'function') settle();
      },
    });
  } catch (error) {
    log.error('[tsjs-prebid] window.__tcfapi could not be watched for a late CMP', error);
    return undefined;
  }

  return settle;
}

/** TCF v2 event statuses that report a settled consent decision. */
const TERMINAL_TCF_EVENT_STATUSES = ['tcloaded', 'useractioncomplete'];

/**
 * Reports whether a TCF event payload settles GDPR applicability for this page.
 *
 * `cmpuishown` and a missing status both mean the CMP is still deciding. Only
 * an out-of-scope result or a loaded/completed consent string is terminal.
 */
function isTerminalTcfResult(result: unknown): boolean {
  if (!isRecord(result)) return false;
  if (result.gdprApplies === false) return true;
  return (
    typeof result.eventStatus === 'string' &&
    TERMINAL_TCF_EVENT_STATUSES.includes(result.eventStatus)
  );
}

/** Handle over one outstanding terminal-consent subscription. */
interface TerminalTcfConsentWatch {
  /** The `__tcfapi` function this subscription was actually made against. */
  tcfApi: unknown;
  /** Whether the CMP has answered this subscription at least once. */
  hasAnswered: () => boolean;
  /** Removes the subscription. */
  retire: () => void;
}

/**
 * Waits for the CMP to settle GDPR applicability and consent, then reports once.
 *
 * A callable `__tcfapi` is not a consent decision. Prebid's GDPR handler times
 * out after its default ten seconds and then proceeds with null consent and
 * `gdprApplies: false`, which is indistinguishable from a user outside GDPR
 * scope — an operator-managed User ID module seeded on that result would call
 * its vendor and write storage with no jurisdiction or consent behind it.
 * Automatic TCF activation is Trusted Server's own configuration, so it fails
 * closed here and managed seeding waits for a terminal result. A publisher's
 * own GDPR configuration keeps Prebid's timeout semantics untouched.
 *
 * Returns a handle over the subscription, or `undefined` when no subscription
 * could be made. Retiring before the CMP has answered cannot send the removal
 * yet — the listener id arrives only with a callback — so the subscription is
 * removed on the CMP's first event instead.
 */
function awaitTerminalTcfConsent(
  onSettled: () => void,
  onRefused: () => void
): TerminalTcfConsentWatch | undefined {
  if (typeof window === 'undefined') return undefined;
  const tcfApi = (window as { __tcfapi?: unknown }).__tcfapi;
  if (typeof tcfApi !== 'function') return undefined;

  let settled = false;
  let answered = false;
  const listener = new TcfListener(window, tcfApi as TcfApi);

  const onCmpEvent = (result: unknown, success: boolean) => {
    // Any callback at all, terminal or not, proves this CMP is reachable and
    // still answering on this subscription.
    answered = true;
    if (!listener.capture(result)) return;
    if (settled) return;
    if (success === false) {
      // A refusal is not an absence of GDPR, so managed IDs stay deferred. It
      // is not final either: report it so a later call can subscribe again.
      log.warn('[tsjs-prebid] CMP rejected the TCF consent subscription; managed IDs deferred');
      onRefused();
      return;
    }
    if (!isTerminalTcfResult(result)) return;
    settled = true;
    listener.retire();
    onSettled();
  };

  try {
    (tcfApi as TcfApi).call(window, 'addEventListener', 2, onCmpEvent);
  } catch (error) {
    listener.retire();
    log.error('[tsjs-prebid] CMP consent result could not be awaited', error);
    return undefined;
  }

  return {
    tcfApi,
    hasAnswered: () => answered,
    retire: () => {
      settled = true;
      listener.retire();
    },
  };
}

function activateManagedUserIdTcfConsent(
  managedUserIds: InjectedManagedUserId[] | undefined,
  setConfig: typeof pbjs.setConfig,
  getConfig: PrebidGetConfig | undefined
): ManagedTcfConsentActivation | undefined {
  const tcfApi =
    typeof window === 'undefined' ? undefined : (window as { __tcfapi?: unknown }).__tcfapi;
  if (
    !managedUserIds?.length ||
    typeof window === 'undefined' ||
    typeof tcfApi !== 'function' ||
    typeof getConfig !== 'function'
  ) {
    return undefined;
  }

  let effectiveConsentManagement: unknown;
  try {
    effectiveConsentManagement = getConfig.call(pbjs, 'consentManagement');
  } catch (error) {
    log.error('[tsjs-prebid] effective consentManagement configuration could not be read', error);
    return undefined;
  }

  if (effectiveConsentManagement !== undefined && !isRecord(effectiveConsentManagement)) {
    log.error('[tsjs-prebid] effective consentManagement configuration is not mergeable');
    return undefined;
  }

  const activation: ManagedTcfConsentActivation = {
    acceptCmpEvents: true,
    applyConfig: setConfig,
  };
  try {
    const effectiveConsent = effectiveConsentManagement ?? {};
    if (publisherOwnsTcfConsentManagement(effectiveConsentManagement)) {
      return undefined;
    }

    // Prebid owns the callback once it subscribes. Guard every subscription
    // created under this automatic owner, including internal relay rule
    // updates, so a delayed CMP response cannot overwrite consent after
    // publisher ownership transfers.
    const guardTcfApi = (targetTcfApi: TcfApi): TcfApi =>
      function (command, version, callback, parameter) {
        if (command !== 'addEventListener' || typeof callback !== 'function') {
          return targetTcfApi.call(window, command, version, callback, parameter);
        }

        const guardedCallback = (result: unknown, success: boolean) => {
          if (activation.acceptCmpEvents) {
            callback(result, success);
            return;
          }

          try {
            const listenerId = isRecord(result) ? result.listenerId : undefined;
            if (listenerId !== undefined && listenerId !== null) {
              // Cleanup belongs to the API that accepted this subscription,
              // even if another CMP now occupies the global with its own ids.
              targetTcfApi.call(window, 'removeEventListener', version, () => {}, listenerId);
            }
          } catch (error) {
            log.error(
              '[tsjs-prebid] stale automatic IAB consent listener could not be removed',
              error
            );
          }
        };

        return targetTcfApi.call(window, command, version, guardedCallback, parameter);
      };

    const tcfWindow = window as typeof window & { __tcfapi: TcfApi };
    activation.applyConfig = (value) => {
      const previousTcfApi = tcfWindow.__tcfapi;
      // Each write makes Prebid subscribe again. Send it to the CMP that holds
      // the global now: a bootstrap stub replaced after activation may queue
      // the subscription where nothing will ever answer it.
      const guardedTcfApi = guardTcfApi(
        typeof previousTcfApi === 'function' ? previousTcfApi : (tcfApi as TcfApi)
      );
      tcfWindow.__tcfapi = guardedTcfApi;
      try {
        return setConfig(value);
      } finally {
        if (tcfWindow.__tcfapi === guardedTcfApi) tcfWindow.__tcfapi = previousTcfApi;
      }
    };
    activation.applyConfig({
      consentManagement: {
        ...effectiveConsent,
        gdpr: { cmpApi: 'iab' },
      },
    } as PbjsConfig);
  } catch (error) {
    activation.acceptCmpEvents = false;
    log.error(
      '[tsjs-prebid] effective consentManagement configuration could not be inspected',
      error
    );
    return undefined;
  }

  return activation;
}

function publisherClaimsGdprOwnership(publisherConfig: PbjsConfig): boolean {
  if (
    !isRecord(publisherConfig) ||
    !Object.prototype.hasOwnProperty.call(publisherConfig, 'consentManagement')
  ) {
    return false;
  }

  const consentManagement = publisherConfig.consentManagement;
  if (consentManagement === undefined) {
    // Clearing `consentManagement` outright is a publisher decision too.
    return true;
  }
  return publisherOwnsTcfConsentManagement(consentManagement);
}

/**
 * Removes the automatic `consentManagement.gdpr` namespace from Prebid's
 * effective configuration.
 *
 * `mergeConfig` deep-merges onto the current configuration, so retiring the
 * automatic activation with `gdpr: { enabled: false }` would survive a
 * publisher merge that uses the legacy top-level TCF shape and leave Prebid's
 * TCF module disabled. `setConfig` replaces a topic outright, which is the only
 * way to drop the key again.
 */
function removeAutomaticGdprNamespace(
  setConfig: typeof pbjs.setConfig,
  getConfig: PrebidGetConfig | undefined
): void {
  if (typeof getConfig !== 'function') return;

  let effectiveConsentManagement: unknown;
  try {
    effectiveConsentManagement = getConfig.call(pbjs, 'consentManagement');
  } catch (error) {
    log.error('[tsjs-prebid] effective consentManagement configuration could not be read', error);
    return;
  }

  if (
    !isRecord(effectiveConsentManagement) ||
    !Object.prototype.hasOwnProperty.call(effectiveConsentManagement, 'gdpr')
  ) {
    return;
  }

  const withoutGdpr: Record<string, unknown> = {};
  for (const [key, entry] of Object.entries(effectiveConsentManagement)) {
    if (key !== 'gdpr') withoutGdpr[key] = entry;
  }

  try {
    setConfig({ consentManagement: withoutGdpr } as PbjsConfig);
  } catch (error) {
    log.error('[tsjs-prebid] automatic IAB consent namespace could not be removed', error);
  }
}

function enableMergedPublisherGdpr(publisherConfig: PbjsConfig): PbjsConfig {
  if (!isRecord(publisherConfig)) return publisherConfig;

  const consentManagement = publisherConfig.consentManagement;
  if (!isRecord(consentManagement)) return publisherConfig;

  const gdpr = consentManagement.gdpr;
  if (!isRecord(gdpr) || gdpr.enabled !== undefined) {
    return publisherConfig;
  }

  return {
    ...publisherConfig,
    consentManagement: {
      ...consentManagement,
      gdpr: { ...gdpr, enabled: true },
    },
  } as PbjsConfig;
}

type TrustedServerBid = { bidder?: string; params?: Record<string, unknown> };
type BannerSize = [number, number];
type TrustedServerBanner = { sizes: BannerSize[]; name?: string };
type TrustedServerAdUnit = {
  code?: string;
  mediaTypes?: { banner?: TrustedServerBanner };
  bids?: TrustedServerBid[];
};
type ClientSideBidSnapshot = { bidder: string; params: Record<string, unknown> };
type PublisherAdUnitSnapshot = {
  storedRequest?: unknown;
  bidderParams: Record<string, Record<string, unknown>>;
  clientSideBids: ClientSideBidSnapshot[];
  zone?: string;
};
type PendingPublisherBid = {
  adUnitCode: string;
  expiresAt: number;
  registrationId: number;
  generation: number;
  element: HTMLElement;
  retainUntilContextChange: boolean;
  firstImpressionToken?: string;
};
type PendingPublisherCode = {
  adUnitCode: string;
  expiresAt: number;
  registrationId: number;
  generation: number;
  element: HTMLElement;
  retainUntilContextChange: boolean;
  firstImpressionToken?: string;
  pendingDeliveryCount?: number;
};
type RemoveAdUnit = (adUnitCode?: string | string[]) => unknown;
type PrebidWithRemoveAdUnit = {
  removeAdUnit?: RemoveAdUnit;
  __tsRemoveAdUnitWrapped?: boolean;
};

let publisherAdUnitSnapshots = new Map<string, PublisherAdUnitSnapshot>();
let pendingPublisherBids = new Map<string, PendingPublisherBid>();
let pendingPublisherCodes = new Map<string, Map<number, PendingPublisherCode>>();
let pendingPublisherRegistrationId = 0;
let activePublisherRegistrationId: number | undefined;
let activePublisherFirstImpressionTokens: Map<string, string> | undefined;
let publisherFirstImpressionTokens = new Map<string, Set<string>>();
let syntheticRefreshAdUnits = new WeakSet<TrustedServerAdUnit>();
type TrustedServerBidRequest = {
  adUnitCode?: string;
  code?: string;
  bidId?: string;
  bidderRequestId?: string;
  mediaTypes?: { banner?: { sizes?: unknown } };
  sizes?: unknown;
  // Added by the publisher's priceFloors module.
  getFloor?: (params: { currency: 'USD'; mediaType: 'banner'; size: '*' | BannerSize }) => unknown;
  ortb2Imp?: { bidfloor?: unknown; bidfloorcur?: unknown };
};
function traceHookBindings(bids: TrustedServerBidRequest[]) {
  return bids.map((bid) => ({ bidId: bid.bidId ?? '', bidderRequestId: bid.bidderRequestId }));
}
type TrustedServerRequest = {
  method: 'POST';
  url: string;
  data: string;
  options: { contentType: 'application/json' };
  bidRequests: TrustedServerBidRequest[];
  tsjsBidRequests: TrustedServerBidRequest[];
  tracePending?: TracePendingHandle;
};

type PrebidUserIdEid = {
  source?: unknown;
  uids?: Array<{ id?: unknown; atype?: unknown; ext?: unknown }>;
};

type RefreshGptSlot = {
  getSlotElementId?: () => string;
  getAdUnitPath?: () => string;
  getTargeting?: (key: string) => string[];
  setTargeting?: (key: string, value: string | string[]) => RefreshGptSlot;
  clearTargeting?: (key?: string) => RefreshGptSlot;
  getSizes?: () => unknown[];
};

function recordPrebidRefreshForDiagnostics(slots: RefreshGptSlot[]): void {
  try {
    window.tsjs?.gptDiagnosticsRecorder?.recordPrebidRefresh(slots);
  } catch {
    // Diagnostics must not suppress the GAM request.
  }
}

function dispatchPrebidRefresh<T>(
  refresh: (slots?: unknown[], opts?: unknown) => T,
  slots: unknown[] | undefined,
  opts: unknown
): T {
  let tsjs: TsjsApi | undefined;
  let hadOwnContext = false;
  let previousContext: boolean | undefined;
  let shouldRestoreContext = false;
  try {
    tsjs = window.tsjs;
    if (tsjs) {
      hadOwnContext = Object.prototype.hasOwnProperty.call(tsjs, 'prebidRefreshDispatchInProgress');
      previousContext = tsjs.prebidRefreshDispatchInProgress;
      shouldRestoreContext = true;
      tsjs.prebidRefreshDispatchInProgress = true;
    }
  } catch {
    // Diagnostics context must not affect refresh delegation.
  }
  try {
    return refresh(slots, opts);
  } finally {
    if (shouldRestoreContext && tsjs) {
      try {
        if (hadOwnContext) {
          tsjs.prebidRefreshDispatchInProgress = previousContext;
        } else {
          delete tsjs.prebidRefreshDispatchInProgress;
        }
      } catch {
        // Diagnostics context restoration must not mask a refresh result or throw.
      }
    }
  }
}

const DEFAULT_REFRESH_SIZES: BannerSize[] = [
  [728, 90],
  [300, 250],
];

function sanitizeAuctionUid(uid: {
  id?: unknown;
  atype?: unknown;
  ext?: unknown;
}): AuctionEid['uids'][number] | undefined {
  if (typeof uid?.id !== 'string' || uid.id.length === 0) {
    return undefined;
  }

  const sanitizedUid: AuctionEid['uids'][number] = { id: uid.id };

  if (
    typeof uid.atype === 'number' &&
    Number.isInteger(uid.atype) &&
    uid.atype >= 0 &&
    uid.atype <= MAX_OPENRTB_ATYPE
  ) {
    sanitizedUid.atype = uid.atype;
  }

  if (uid.ext && typeof uid.ext === 'object' && !Array.isArray(uid.ext)) {
    sanitizedUid.ext = uid.ext as Record<string, unknown>;
  }

  return sanitizedUid;
}

function isDefined<T>(value: T | undefined): value is T {
  return value !== undefined;
}

function isPositiveFiniteNumber(value: unknown): value is number {
  return typeof value === 'number' && Number.isFinite(value) && value > 0;
}

function parseBannerSize(size: unknown): BannerSize | undefined {
  if (Array.isArray(size) && isPositiveFiniteNumber(size[0]) && isPositiveFiniteNumber(size[1])) {
    return [size[0], size[1]];
  }

  const gptSize = size as { getWidth?: () => unknown; getHeight?: () => unknown };
  const width = gptSize?.getWidth?.();
  const height = gptSize?.getHeight?.();
  if (isPositiveFiniteNumber(width) && isPositiveFiniteNumber(height)) {
    return [width, height];
  }

  return undefined;
}

function usdFloor(result: unknown): number | undefined {
  if (!isRecord(result)) return undefined;
  const { floor, currency } = result;
  return currency === 'USD' && typeof floor === 'number' && Number.isFinite(floor) && floor >= 0
    ? floor
    : undefined;
}

/**
 * Reads the USD banner floor Prebid.js computed for one `trustedServer` bid.
 *
 * With priceFloors and parseable banner sizes, it sends the lowest per-size
 * floor, but only when every size has one, so no size is held to a floor it
 * doesn't have. A per-size query already falls back to the catch-all rule or
 * `default` for a size without its own rule. The wildcard-size query is used
 * only without parseable sizes: priceFloors stores `default` as the all-`*`
 * rule, so a wildcard query can return a `default` above the floor every size
 * gets. Without priceFloors, falls back to a USD `ortb2Imp.bidfloor`.
 */
function auctionFloorFor(bid: TrustedServerBidRequest): number | undefined {
  if (typeof bid.getFloor !== 'function') {
    const imp = bid.ortb2Imp;
    return usdFloor({ floor: imp?.bidfloor, currency: imp?.bidfloorcur ?? 'USD' });
  }
  try {
    const query = (size: '*' | BannerSize) =>
      usdFloor(bid.getFloor!({ currency: 'USD', mediaType: 'banner', size }));
    const sizes = bid.mediaTypes?.banner?.sizes ?? bid.sizes;
    const bannerSizes = (Array.isArray(sizes) ? sizes : []).map(parseBannerSize).filter(isDefined);
    if (bannerSizes.length === 0) return query('*');
    const floors = bannerSizes.map(query);
    return floors.every(isDefined) ? Math.min(...floors) : undefined;
  } catch (error) {
    log.debug('[tsjs-prebid] getFloor failed; sending no floor', error);
    return undefined;
  }
}

/** Maps each ad unit code to the floor of its first `trustedServer` bid. */
function auctionFloors(bids: TrustedServerBidRequest[]): Map<string, number> {
  const floors = new Map<string, number>();
  const seen = new Set<string>();
  for (const bid of bids) {
    const code = bid.adUnitCode ?? bid.code ?? '';
    if (seen.has(code)) continue;
    seen.add(code);
    const floor = auctionFloorFor(bid);
    if (floor !== undefined) floors.set(code, floor);
  }
  return floors;
}

function bannerSizesFromGptSlot(slot: RefreshGptSlot): BannerSize[] | undefined {
  const sizes = slot.getSizes?.();
  if (!Array.isArray(sizes)) {
    return undefined;
  }

  const parsedSizes = sizes.map(parseBannerSize).filter(isDefined);
  return parsedSizes.length > 0 ? parsedSizes : undefined;
}

function bannerSizesFromInjectedSlot(slot: AuctionSlot | undefined): BannerSize[] | undefined {
  const parsedSizes = slot?.formats?.map(parseBannerSize).filter(isDefined) ?? [];
  return parsedSizes.length > 0 ? parsedSizes : undefined;
}

function refreshSlotElementId(slot: RefreshGptSlot): string | undefined {
  const elementId = slot.getSlotElementId?.();
  return elementId && elementId.length > 0 ? elementId : undefined;
}

function refreshSlotAdUnitPath(slot: RefreshGptSlot): string | undefined {
  try {
    const adUnitPath = slot.getAdUnitPath?.();
    return typeof adUnitPath === 'string' && adUnitPath.length > 0 ? adUnitPath : undefined;
  } catch {
    return undefined;
  }
}

function findInjectedSlotForRefresh(slot: RefreshGptSlot): AuctionSlot | undefined {
  const elementId = refreshSlotElementId(slot);
  if (!elementId) {
    return undefined;
  }

  const slots = window.tsjs?.adSlots;
  if (!slots) {
    return undefined;
  }

  // Prefer an exact (or container) match across all slots before the prefix
  // fallback, so prefix-overlapping div_ids (e.g. "ad" and "ad-header") resolve
  // to the correct slot instead of the first slot whose div_id is a prefix.
  return (
    slots.find(
      (adSlot) => elementId === adSlot.div_id || elementId === `${adSlot.div_id}-container`
    ) ?? slots.find((adSlot) => adSlot.div_id.length > 0 && elementId.startsWith(adSlot.div_id))
  );
}

function firstTargetingValue(values: string[] | undefined): string | undefined {
  return values?.find((value) => value.length > 0);
}

/** Store a snapshot and evict the least-recently used entry when capacity is exceeded. */
function storePublisherAdUnitSnapshot(code: string, snapshot: PublisherAdUnitSnapshot): void {
  publisherAdUnitSnapshots.delete(code);
  publisherAdUnitSnapshots.set(code, snapshot);

  if (publisherAdUnitSnapshots.size > MAX_PUBLISHER_AD_UNIT_SNAPSHOTS) {
    const oldestCode = publisherAdUnitSnapshots.keys().next().value;
    if (oldestCode !== undefined) publisherAdUnitSnapshots.delete(oldestCode);
  }
}

/** Find and touch a request-scoped publisher snapshot by candidate code. */
function findRefreshSnapshot(
  candidateCodes: Array<string | undefined>
): PublisherAdUnitSnapshot | undefined {
  for (const code of candidateCodes) {
    if (!code) continue;
    const snapshot = publisherAdUnitSnapshots.get(code);
    if (!snapshot) continue;
    publisherAdUnitSnapshots.delete(code);
    publisherAdUnitSnapshots.set(code, snapshot);
    return snapshot;
  }
  return undefined;
}

/**
 * Find the publisher's live `pbjs.adUnits` entry for a refreshing slot.
 *
 * A TS-owned GPT slot may be defined on `${div_id}-container`, so the GPT
 * element id used as the synthetic refresh ad unit code can differ from the
 * inner `div_id` the publisher keyed their Prebid ad unit by. Try each candidate
 * code in order and return the first matching ad unit, so container-backed slots
 * still recover the publisher's configured params and bidders.
 */
function findRefreshAdUnit(
  candidateCodes: Array<string | undefined>
): TrustedServerAdUnit | undefined {
  const adUnits = (pbjs.adUnits ?? []) as TrustedServerAdUnit[];
  for (const code of candidateCodes) {
    if (!code) continue;
    const match = adUnits.find((unit) => unit.code === code);
    if (match) return match;
  }
  return undefined;
}

/** Deep-copy plain publisher params while preserving cycles and non-plain values. */
function copyParamValue(value: unknown, seen = new WeakMap<object, unknown>()): unknown {
  if (Array.isArray(value)) {
    const existing = seen.get(value);
    if (existing) return existing;
    const copy: unknown[] = [];
    seen.set(value, copy);
    value.forEach((entry) => copy.push(copyParamValue(entry, seen)));
    return copy;
  }

  if (value && typeof value === 'object') {
    const prototype = Object.getPrototypeOf(value);
    if (prototype !== Object.prototype && prototype !== null) return value;

    const existing = seen.get(value);
    if (existing) return existing;
    const copy = Object.create(prototype) as Record<string, unknown>;
    seen.set(value, copy);
    for (const [key, entry] of Object.entries(value)) {
      Object.defineProperty(copy, key, {
        value: copyParamValue(entry, seen),
        enumerable: true,
        configurable: true,
        writable: true,
      });
    }
    return copy;
  }

  return value;
}

function copyParams(params: Record<string, unknown> | undefined): Record<string, unknown> {
  return copyParamValue(params ?? {}) as Record<string, unknown>;
}

/** Copy only plan-owned bidder params previously folded into a `trustedServer` bid. */
function foldedBidderParams(
  bid: TrustedServerBid | undefined,
  serverSideBidders: Set<string>
): Record<string, Record<string, unknown>> {
  const folded = (bid?.params?.[BIDDER_PARAMS_KEY] ?? {}) as Record<
    string,
    Record<string, unknown>
  >;
  return Object.fromEntries(
    Object.entries(folded)
      .filter(([bidder]) => serverSideBidders.has(bidder))
      .map(([bidder, params]) => [bidder, copyParams(params)])
  );
}

/** Preserve authored presence and values, including invalid values for server validation. */
function storedRequestParams(bid: TrustedServerBid | undefined): { storedRequest?: unknown } {
  if (!bid) return { storedRequest: false };
  return Object.prototype.hasOwnProperty.call(bid.params ?? {}, STORED_REQUEST_KEY)
    ? { storedRequest: copyParamValue(bid.params?.[STORED_REQUEST_KEY]) }
    : {};
}

/** Capture immutable request-scoped demand and zone data before the shim mutates an ad unit. */
function capturePublisherAdUnitSnapshot(
  unit: TrustedServerAdUnit,
  serverSideBidders: Set<string>
): PublisherAdUnitSnapshot | undefined {
  if (typeof unit.code !== 'string' || unit.code.length === 0) return undefined;

  const rawBidderParams = Object.create(null) as Record<string, Record<string, unknown>>;
  const clientSideBids: ClientSideBidSnapshot[] = [];
  let existingTsBid: TrustedServerBid | undefined;

  const bids = Array.isArray(unit.bids) ? unit.bids : [];
  for (const bid of bids) {
    if (!bid?.bidder) continue;
    if (bid.bidder === ADAPTER_CODE) {
      existingTsBid ??= bid;
      continue;
    }
    if (!serverSideBidders.has(bid.bidder)) {
      clientSideBids.push({ bidder: bid.bidder, params: copyParams(bid.params) });
      continue;
    }
    rawBidderParams[bid.bidder] = copyParams(bid.params);
  }

  const bidderParams =
    Object.keys(rawBidderParams).length > 0
      ? rawBidderParams
      : foldedBidderParams(existingTsBid, serverSideBidders);
  const zone = unit.mediaTypes?.banner?.name;

  return {
    ...storedRequestParams(existingTsBid),
    bidderParams,
    clientSideBids,
    ...(zone ? { zone } : {}),
  };
}

/**
 * Collect browser-owned bidder entries for a refreshing slot.
 *
 * Synthetic refresh ad units carry only the `trustedServer` bid. The
 * `requestBids` shim preserves every bidder not owned by the server plan when
 * its bid entry is already present on the ad unit, so re-attach those bidders
 * here. A live exact `pbjs.adUnits` match is authoritative; request-scoped
 * snapshots are used only when no live unit exists.
 */
function clientSideBidsForRefresh(
  candidateCodes: Array<string | undefined>
): Array<{ bidder: string; params: Record<string, unknown> }> {
  const serverSideBidders = new Set(injectedServerSideBidderCodes());
  const match = findRefreshAdUnit(candidateCodes);
  if (match) {
    if (!Array.isArray(match.bids)) return [];

    const bids: Array<{ bidder: string; params: Record<string, unknown> }> = [];
    for (const bid of match.bids) {
      if (bid?.bidder && bid.bidder !== ADAPTER_CODE && !serverSideBidders.has(bid.bidder)) {
        bids.push({ bidder: bid.bidder, params: copyParams(bid.params) });
      }
    }
    return bids;
  }

  const snapshot = findRefreshSnapshot(candidateCodes);
  return (
    snapshot?.clientSideBids.map((bid) => ({
      bidder: bid.bidder,
      params: copyParams(bid.params),
    })) ?? []
  );
}

/**
 * Recover the publisher's inline server-side (PBS) bidder params for a slot.
 *
 * The synthetic refresh ad unit carries only the `trustedServer` bid, so the
 * `requestBids` shim has no original server-side bidder entries to collect into
 * `bidderParams` — without this, refresh/scroll `/auction` requests send `{}`
 * and lose demand the publisher configured only on the initial ad unit. A live
 * exact `pbjs.adUnits` match is authoritative and covers both raw bidder entries
 * and params already folded into a `trustedServer` bid. A request-scoped
 * snapshot is used only when no live unit exists.
 */
function serverSideBidderParamsForRefresh(
  candidateCodes: Array<string | undefined>
): Record<string, Record<string, unknown>> {
  const match = findRefreshAdUnit(candidateCodes);
  if (match) {
    if (!Array.isArray(match.bids)) return {};

    const serverSideBidders = new Set(injectedServerSideBidderCodes());
    const params = Object.create(null) as Record<string, Record<string, unknown>>;

    for (const bid of match.bids) {
      if (!bid?.bidder) continue;
      if (bid.bidder === ADAPTER_CODE) {
        Object.assign(params, foldedBidderParams(bid, serverSideBidders));
        continue;
      }
      if (!serverSideBidders.has(bid.bidder)) continue;
      params[bid.bidder] = copyParams(bid.params);
    }

    return params;
  }

  const snapshot = findRefreshSnapshot(candidateCodes);
  return snapshot
    ? Object.fromEntries(
        Object.entries(snapshot.bidderParams).map(([bidder, params]) => [
          bidder,
          copyParams(params),
        ])
      )
    : {};
}

/** Use the same live-unit authority and snapshot fallback as refresh bidder params. */
function storedRequestParamsForRefresh(candidateCodes: Array<string | undefined>): {
  storedRequest?: unknown;
} {
  const match = findRefreshAdUnit(candidateCodes);
  if (match) {
    const bid = Array.isArray(match.bids)
      ? match.bids.find((bid) => bid?.bidder === ADAPTER_CODE)
      : undefined;
    return storedRequestParams(bid);
  }
  const snapshot = findRefreshSnapshot(candidateCodes);
  if (!snapshot) return { storedRequest: false };
  return Object.prototype.hasOwnProperty.call(snapshot, STORED_REQUEST_KEY)
    ? { storedRequest: copyParamValue(snapshot[STORED_REQUEST_KEY]) }
    : {};
}

/** Return a live publisher zone, falling back to a request-scoped snapshot. */
function publisherZoneForRefresh(candidateCodes: Array<string | undefined>): string | undefined {
  const match = findRefreshAdUnit(candidateCodes);
  return match ? match.mediaTypes?.banner?.name : findRefreshSnapshot(candidateCodes)?.zone;
}

function isUsableRefreshAuctionExclusionSuffix(suffix: unknown): suffix is string {
  return typeof suffix === 'string' && suffix.startsWith('/') && suffix.length > 1;
}

function refreshAuctionExclusionSuffixes(value: unknown): string[] {
  return Array.isArray(value) ? value.filter(isUsableRefreshAuctionExclusionSuffix) : [];
}

function isExcludedFromRefreshAuction(
  slot: RefreshGptSlot,
  excludedGamAdUnitPathSuffixes: readonly string[]
): boolean {
  if (excludedGamAdUnitPathSuffixes.length === 0) return false;

  try {
    const adUnitPath = slot.getAdUnitPath?.();
    return (
      typeof adUnitPath === 'string' &&
      excludedGamAdUnitPathSuffixes.some((suffix) => adUnitPath.endsWith(suffix))
    );
  } catch {
    // GPT path metadata is optional for this optimization. If it is unavailable,
    // preserve normal refresh-auction behavior rather than suppressing demand.
    return false;
  }
}

function clearRefreshTargeting(slot: RefreshGptSlot): void {
  if (typeof slot.clearTargeting !== 'function') return;

  for (const key of TS_REFRESH_TARGETING_KEYS) {
    slot.clearTargeting(key);
  }
}

function restoreTrustedServerFirstImpressionTargeting(slot: RefreshGptSlot): void {
  const ts = window.tsjs;
  const injectedSlot = findInjectedSlotForRefresh(slot);
  const element = [refreshSlotElementId(slot), injectedSlot?.div_id]
    .filter((elementId): elementId is string => Boolean(elementId))
    .map((elementId) => document.getElementById(elementId))
    .find((candidate): candidate is HTMLElement =>
      Boolean(candidate && ts && firstImpressionClaim(ts, candidate)?.owner === 'trusted_server')
    );
  const claim = ts && element ? firstImpressionClaim(ts, element) : undefined;
  // After settlement, a legitimate refresh may already have newer targeting.
  // Deny the losing request without restoring the initial snapshot over it.
  // Clearing is unsafe for the same reason: this wrapper cannot distinguish
  // losing targeting writes from targeting belonging to a newer delivery.
  if (
    claim?.owner !== 'trusted_server' ||
    claim.phase === 'rendered' ||
    !claim.targeting ||
    !slot.setTargeting
  )
    return;
  clearRefreshTargeting(slot);
  for (const [key, value] of Object.entries(claim.targeting)) slot.setTargeting(key, value);
}

/** Track a first-impression token until its exact auction is consumed or abandoned. */
function trackPublisherFirstImpressionToken(adUnitCode: string, token: string): void {
  const tokens = publisherFirstImpressionTokens.get(adUnitCode) ?? new Set<string>();
  tokens.add(token);
  publisherFirstImpressionTokens.set(adUnitCode, tokens);
}

function forgetPublisherFirstImpressionToken(adUnitCode: string, token?: string): void {
  const tokens = publisherFirstImpressionTokens.get(adUnitCode);
  if (!tokens) return;
  if (token === undefined) {
    if (window.tsjs) {
      for (const current of tokens) releasePublisherFirstImpressionAuction(window.tsjs, current);
    }
    publisherFirstImpressionTokens.delete(adUnitCode);
    return;
  }
  tokens.delete(token);
  if (tokens.size === 0) publisherFirstImpressionTokens.delete(adUnitCode);
}

/** Remove pending delivery state for an ad unit, optionally from one registration only. */
function removePendingPublisherBidsForCode(adUnitCode: string, registrationId?: number): void {
  const registrations = pendingPublisherCodes.get(adUnitCode);
  if (registrations) {
    if (registrationId === undefined) {
      pendingPublisherCodes.delete(adUnitCode);
    } else {
      const pending = registrations.get(registrationId);
      if (!pending?.retainUntilContextChange) registrations.delete(registrationId);
      if (registrations.size === 0) pendingPublisherCodes.delete(adUnitCode);
    }
  }

  for (const [adId, pendingBid] of pendingPublisherBids) {
    if (
      pendingBid.adUnitCode === adUnitCode &&
      (registrationId === undefined || pendingBid.registrationId === registrationId) &&
      (registrationId === undefined || !pendingBid.retainUntilContextChange)
    ) {
      pendingPublisherBids.delete(adId);
      if (pendingBid.firstImpressionToken) {
        forgetPublisherFirstImpressionToken(adUnitCode, pendingBid.firstImpressionToken);
      }
    }
  }
}

function removeConsumedPublisherRegistration(
  adUnitCode: string,
  registrationId: number,
  pendingBid?: PendingPublisherBid
): void {
  const registrations = pendingPublisherCodes.get(adUnitCode);
  const pendingCode = pendingBid?.firstImpressionToken
    ? [...(registrations?.values() ?? [])].find(
        (pending) =>
          pending.firstImpressionToken === pendingBid.firstImpressionToken &&
          pending.element === pendingBid.element &&
          pending.generation === pendingBid.generation
      )
    : registrations?.get(registrationId);
  if (pendingCode?.pendingDeliveryCount !== undefined) {
    // Only an exact bid correlation accounts for one entire registration.
    // Unknown or repeated deliveries must not drain a shared denial.
    if (pendingBid) pendingCode.pendingDeliveryCount -= 1;
    if (pendingCode.pendingDeliveryCount === 0) registrations?.delete(pendingCode.registrationId);
  } else {
    registrations?.delete(registrationId);
  }
  if (registrations?.size === 0) pendingPublisherCodes.delete(adUnitCode);

  const tokens = new Set<string>();
  if (pendingCode?.firstImpressionToken) tokens.add(pendingCode.firstImpressionToken);
  for (const [adId, pendingBid] of pendingPublisherBids) {
    if (pendingBid.adUnitCode !== adUnitCode || pendingBid.registrationId !== registrationId) {
      continue;
    }
    pendingPublisherBids.delete(adId);
    if (pendingBid.firstImpressionToken) tokens.add(pendingBid.firstImpressionToken);
  }
  for (const token of tokens) forgetPublisherFirstImpressionToken(adUnitCode, token);
}

function pendingPublisherContextIsCurrent(
  pending: PendingPublisherBid | PendingPublisherCode
): boolean {
  return (
    pending.generation === (window.tsjs?.navGeneration ?? 0) &&
    pending.element.isConnected &&
    document.getElementById(pending.element.id) === pending.element
  );
}

function resolvePublisherDeliveryElement(adUnitCode: string): HTMLElement | undefined {
  const matches = new Set<HTMLElement>();
  const direct = resolveFirstImpressionElement(adUnitCode);
  if (direct) matches.add(direct);

  const gpt = (
    window as unknown as {
      googletag?: { pubads?(): { getSlots?(): RefreshGptSlot[] } };
    }
  ).googletag;
  for (const slot of gpt?.pubads?.().getSlots?.() ?? []) {
    try {
      const injectedSlot = findInjectedSlotForRefresh(slot);
      if (
        refreshSlotElementId(slot) !== adUnitCode &&
        slot.getAdUnitPath?.() !== adUnitCode &&
        injectedSlot?.div_id !== adUnitCode
      ) {
        continue;
      }
      const elementId = refreshSlotElementId(slot);
      const element = elementId ? document.getElementById(elementId) : null;
      if (element?.isConnected) matches.add(element);
    } catch {
      // Optional GPT metadata must not make an ambiguous publisher code look exact.
    }
  }
  return matches.size === 1 ? matches.values().next().value : undefined;
}

function pendingPublisherContextMatchesSlot(
  pending: PendingPublisherBid | PendingPublisherCode,
  slot: RefreshGptSlot
): boolean {
  if (!pendingPublisherContextIsCurrent(pending)) return false;
  const injectedSlot = findInjectedSlotForRefresh(slot);
  return [refreshSlotElementId(slot), injectedSlot?.div_id]
    .filter((code): code is string => typeof code === 'string' && code.length > 0)
    .some((code) => {
      const exact = document.getElementById(code);
      return (
        exact === pending.element ||
        Boolean(exact && (pending.element.contains(exact) || exact.contains(pending.element))) ||
        resolvePublisherDeliveryElement(code) === pending.element
      );
    });
}

/** Discard delivery state that outlived the publisher auction which created it. */
function prunePendingPublisherBids(now = Date.now()): void {
  for (const [adUnitCode, registrations] of pendingPublisherCodes) {
    for (const [registrationId, pendingCode] of registrations) {
      if (
        !pendingPublisherContextIsCurrent(pendingCode) ||
        (pendingCode.expiresAt <= now && !pendingCode.retainUntilContextChange)
      ) {
        registrations.delete(registrationId);
      }
    }
    if (registrations.size === 0) pendingPublisherCodes.delete(adUnitCode);
  }

  for (const [adId, pendingBid] of pendingPublisherBids) {
    if (
      !pendingPublisherContextIsCurrent(pendingBid) ||
      (pendingBid.expiresAt <= now && !pendingBid.retainUntilContextChange)
    ) {
      pendingPublisherBids.delete(adId);
    }
  }
}

/** Store a short-lived pending publisher ad-unit code without erasing overlaps. */
function storePendingPublisherCode(pendingCode: PendingPublisherCode): void {
  const registrations = pendingPublisherCodes.get(pendingCode.adUnitCode) ?? new Map();
  if (pendingCode.retainUntilContextChange && pendingCode.firstImpressionToken) {
    for (const [registrationId, existing] of registrations) {
      if (
        existing.retainUntilContextChange &&
        existing.firstImpressionToken === pendingCode.firstImpressionToken &&
        existing.element === pendingCode.element &&
        existing.generation === pendingCode.generation
      ) {
        // Overflow auctions share one denial token. Keep one summary rather
        // than allocating a retained record for every completed auction.
        pendingCode.pendingDeliveryCount = (existing.pendingDeliveryCount ?? 1) + 1;
        registrations.delete(registrationId);
      }
    }
  }
  registrations.set(pendingCode.registrationId, pendingCode);
  pendingPublisherCodes.set(pendingCode.adUnitCode, registrations);

  let registrationCount = 0;
  for (const pending of pendingPublisherCodes.values()) registrationCount += pending.size;
  if (registrationCount > MAX_PENDING_PUBLISHER_BIDS) {
    for (const [adUnitCode, pendingRegistrations] of pendingPublisherCodes) {
      const evictable = [...pendingRegistrations.values()].find(
        (pending) => !pending.retainUntilContextChange
      );
      if (!evictable) continue;
      removePendingPublisherBidsForCode(adUnitCode, evictable.registrationId);
      break;
    }
  }
}

/** Store an auction-local bid ID for precise one-shot GPT delivery correlation. */
function storePendingPublisherBid(adId: string, pendingBid: PendingPublisherBid): void {
  pendingPublisherBids.delete(adId);
  pendingPublisherBids.set(adId, pendingBid);

  if (pendingPublisherBids.size > MAX_PENDING_PUBLISHER_BIDS) {
    const oldestAdId = pendingPublisherBids.keys().next().value;
    if (oldestAdId !== undefined) pendingPublisherBids.delete(oldestAdId);
  }
}

function publisherResponseAdIds(
  publisherAdUnitCodes: Set<string>,
  bidResponses: unknown
): Map<string, string[]> {
  const adIds = new Map<string, string[]>();
  if (!bidResponses || typeof bidResponses !== 'object' || Array.isArray(bidResponses))
    return adIds;

  for (const [responseCode, responseGroup] of Object.entries(bidResponses)) {
    if (!responseGroup || typeof responseGroup !== 'object') continue;
    const bids = (responseGroup as { bids?: unknown }).bids;
    if (!Array.isArray(bids)) continue;
    for (const bid of bids) {
      if (!bid || typeof bid !== 'object') continue;
      const response = bid as { adId?: unknown; adUnitCode?: unknown };
      const adId = typeof response.adId === 'string' ? response.adId : undefined;
      const adUnitCode =
        typeof response.adUnitCode === 'string' ? response.adUnitCode : responseCode;
      if (!adId || !adUnitCode || !publisherAdUnitCodes.has(adUnitCode)) continue;
      adIds.set(adUnitCode, [...(adIds.get(adUnitCode) ?? []), adId]);
    }
  }
  return adIds;
}

/** Register every requested publisher code and any bid IDs returned for that auction. */
function registerPendingPublisherBids(
  publisherAdUnitCodes: Set<string>,
  bidResponses: unknown,
  firstImpressionTokens: Map<string, string>
): number {
  prunePendingPublisherBids();
  const registrationId = ++pendingPublisherRegistrationId;
  const expiresAt = Date.now() + PENDING_PUBLISHER_DELIVERY_TTL_MS;
  const responseAdIds = publisherResponseAdIds(publisherAdUnitCodes, bidResponses);

  for (const adUnitCode of publisherAdUnitCodes) {
    const element = resolvePublisherDeliveryElement(adUnitCode);
    if (!element) continue;
    const firstImpressionToken = firstImpressionTokens.get(adUnitCode);
    const retainUntilContextChange = Boolean(
      firstImpressionToken &&
      window.tsjs &&
      firstImpressionClaim(window.tsjs, element)?.owner === 'trusted_server'
    );
    storePendingPublisherCode({
      adUnitCode,
      expiresAt,
      registrationId,
      generation: window.tsjs?.navGeneration ?? 0,
      element,
      retainUntilContextChange,
      firstImpressionToken,
    });
    if (firstImpressionToken && window.tsjs) {
      markPublisherFirstImpressionDeliveryPending(
        window.tsjs,
        firstImpressionToken,
        responseAdIds.get(adUnitCode) ?? []
      );
    }
  }

  for (const [adUnitCode, adIds] of responseAdIds) {
    const element = resolvePublisherDeliveryElement(adUnitCode);
    if (!element) continue;
    const firstImpressionToken = firstImpressionTokens.get(adUnitCode);
    const retainUntilContextChange = Boolean(
      firstImpressionToken &&
      window.tsjs &&
      firstImpressionClaim(window.tsjs, element)?.owner === 'trusted_server'
    );
    for (const adId of adIds) {
      storePendingPublisherBid(adId, {
        adUnitCode,
        expiresAt,
        registrationId,
        generation: window.tsjs?.navGeneration ?? 0,
        element,
        retainUntilContextChange,
        firstImpressionToken,
      });
    }
  }

  return registrationId;
}

interface PublisherDeliveryPartition {
  deliverySlots: Set<RefreshGptSlot>;
  suppressedSlots: Set<RefreshGptSlot>;
}

/** Consume the equivalent one-shot suppression owned by the inner GPT wrapper. */
function consumeGptPublisherRefreshSuppression(slot: RefreshGptSlot): void {
  const elementId = refreshSlotElementId(slot);
  const handoff = elementId ? window.tsjs?.gptSlotHandoffs?.[elementId] : undefined;
  if (handoff?.suppressPublisherRefresh) handoff.suppressPublisherRefresh = false;
}

/** Restore TS targeting and consume any equivalent GPT-wrapper handoff. */
function prepareSuppressedPublisherSlot(slot: RefreshGptSlot): void {
  restoreTrustedServerFirstImpressionTargeting(slot);
  consumeGptPublisherRefreshSuppression(slot);
}

/** Partition correlated publisher deliveries from one losing first-impression delivery. */
function publisherDeliverySlots(targetSlots: RefreshGptSlot[]): PublisherDeliveryPartition {
  prunePendingPublisherBids();
  const deliverySlots = new Set<RefreshGptSlot>();
  const suppressedSlots = new Set<RefreshGptSlot>();

  for (const slot of targetSlots) {
    const adIds = slot.getTargeting?.('hb_adid');
    const pendingBid = Array.isArray(adIds)
      ? adIds
          .filter((adId): adId is string => typeof adId === 'string' && adId.length > 0)
          .map((adId) => pendingPublisherBids.get(adId))
          .find(
            (bid): bid is PendingPublisherBid =>
              bid !== undefined && pendingPublisherContextMatchesSlot(bid, slot)
          )
      : undefined;
    const hasAdId =
      Array.isArray(adIds) && adIds.some((adId) => typeof adId === 'string' && adId.length > 0);
    const injectedSlot = findInjectedSlotForRefresh(slot);
    const pendingCodeCandidates = [
      ...new Map(
        [refreshSlotElementId(slot), refreshSlotAdUnitPath(slot), injectedSlot?.div_id]
          .filter((code): code is string => typeof code === 'string' && code.length > 0)
          .flatMap((code) => [...(pendingPublisherCodes.get(code)?.values() ?? [])])
          .filter(
            (pending) =>
              pendingPublisherContextMatchesSlot(pending, slot) &&
              (activePublisherRegistrationId === undefined ||
                pending.registrationId === activePublisherRegistrationId ||
                (pending.firstImpressionToken !== undefined &&
                  pending.firstImpressionToken ===
                    activePublisherFirstImpressionTokens?.get(pending.adUnitCode))) &&
              (!hasAdId || pending.retainUntilContextChange)
          )
          .map((pending) => [pending.registrationId, pending] as const)
      ).values(),
    ].sort((left, right) => left.registrationId - right.registrationId);
    const pendingCode = pendingCodeCandidates.length === 1 ? pendingCodeCandidates[0] : undefined;
    const pending = pendingBid ?? pendingCode;
    if (!pending) {
      if (pendingCodeCandidates.some((candidate) => candidate.retainUntilContextChange)) {
        suppressedSlots.add(slot);
      }
      continue;
    }

    const suppress =
      pending.firstImpressionToken && window.tsjs
        ? consumePublisherFirstImpressionDelivery(window.tsjs, pending.firstImpressionToken)
        : false;
    removeConsumedPublisherRegistration(
      pending.adUnitCode,
      pendingBid?.registrationId ?? activePublisherRegistrationId ?? pending.registrationId,
      pendingBid
    );
    (suppress ? suppressedSlots : deliverySlots).add(slot);
  }

  return { deliverySlots, suppressedSlots };
}

/** Evict publisher state after Prebid removes one or more ad units. */
function removePublisherState(adUnitCode?: string | string[]): void {
  if (!adUnitCode) {
    publisherAdUnitSnapshots.clear();
    pendingPublisherBids.clear();
    pendingPublisherCodes.clear();
    for (const code of publisherFirstImpressionTokens.keys()) {
      forgetPublisherFirstImpressionToken(code);
    }
    return;
  }

  const adUnitCodes = Array.isArray(adUnitCode) ? adUnitCode : [adUnitCode];
  for (const code of adUnitCodes) {
    publisherAdUnitSnapshots.delete(code);
    removePendingPublisherBidsForCode(code);
    forgetPublisherFirstImpressionToken(code);
  }
}

/**
 * Reads the EIDs a publisher or identity SDK set through
 * `pbjs.setConfig({ ortb2: { user: { ext: { eids } } } })`.
 *
 * Prebid's client-side bid adapters receive these EIDs, but the User ID Module
 * does not own them, so `getUserIdsAsEids()` never returns them.
 */
function readConfiguredOrtb2Eids(): unknown {
  try {
    const getConfig = (pbjs as unknown as { getConfig?: PrebidGetConfig }).getConfig;
    const ortb2 = getConfig?.call(pbjs, 'ortb2') as
      | { user?: { ext?: { eids?: unknown } } }
      | null
      | undefined;
    return ortb2?.user?.ext?.eids;
  } catch {
    // A failed config read must not drop the User ID Module EIDs.
    return undefined;
  }
}

/** Checks Prebid's first-party opt-out marker, including an empty value. */
function prebidIdsOptedOut(): boolean {
  try {
    if (
      document.cookie.split(';').some((part) => part.trimStart().startsWith('_pbjs_id_optout='))
    ) {
      return true;
    }
  } catch {
    // Cookie access can be blocked in an embedded document.
  }
  try {
    return window.localStorage.getItem('_pbjs_id_optout') !== null;
  } catch {
    // Local storage may be unavailable even when cookies work.
    return false;
  }
}

/**
 * Whether the latest ready GPP reading holds a governing US refusal, decided
 * when that reading arrived. Set when the integration installs.
 */
let gppRefused = false;

/**
 * Whether the browser withholds Prebid EIDs from `/auction` and `ts-eids`:
 * Prebid's ID opt-out marker, or a governing GPP US refusal in the latest ready
 * reading. Unresolved GPP consent withholds nothing; the server decides.
 */
function prebidIdsWithheld(): boolean {
  return prebidIdsOptedOut() || gppRefused;
}

/**
 * Collects the EIDs to forward to `/auction` and the `ts-eids` cookie.
 *
 * User ID Module EIDs come first, and sources found only in
 * `ortb2.user.ext.eids` follow, so the cookie's tail trim drops those
 * config-only sources first. A source present in both is emitted once at its
 * User ID Module position with the configured uids appended, and a uid id
 * already seen for that source is skipped. Identity capture selects only the
 * native getter, leaving publisher-configured EIDs out of server ingestion.
 */
function collectAuctionEids(nativeOnly = false): AuctionEid[] | undefined {
  const userIdModuleEids =
    typeof pbjs.getUserIdsAsEids === 'function' ? pbjs.getUserIdsAsEids() : undefined;
  return mergeRawEids([userIdModuleEids, nativeOnly ? undefined : readConfiguredOrtb2Eids()]);
}

/**
 * Collects the auction's first-party EIDs that `eids` does not already carry,
 * such as those an RTD provider merges into `ortb2Fragments.global`.
 *
 * Prebid hands them to adapters as `bidderRequest.ortb2.user.ext.eids` (or
 * `user.eids`), never through `getConfig('ortb2')`. The server forwards them on
 * this auction only and never stores them. A missing or malformed
 * `bidderRequest` yields none.
 */
function collectForwardOnlyEids(
  bidderRequest: unknown,
  auctionEids: AuctionEid[] | undefined
): AuctionEid[] | undefined {
  try {
    const user = (
      bidderRequest as { ortb2?: { user?: { eids?: unknown; ext?: { eids?: unknown } } } }
    )?.ortb2?.user;
    return mergeRawEids([user?.ext?.eids, user?.eids], auctionEids);
  } catch {
    // An unreadable auction FPD must not drop the rest of the request.
    return undefined;
  }
}

/**
 * Merges raw Prebid EID lists into one entry per source, in first-seen order.
 *
 * Uids are sanitized, and a uid whose source and id were already seen, in an
 * earlier list or in `known`, is skipped. `known` entries are not returned.
 */
function mergeRawEids(rawLists: unknown[], known: AuctionEid[] = []): AuctionEid[] | undefined {
  const eids: AuctionEid[] = [];
  const eidsBySource = new Map<string, AuctionEid>();
  const seenIds = new Map<string, Set<string>>();
  const firstSeen = (source: string, id: string): boolean => {
    let ids = seenIds.get(source);
    if (!ids) seenIds.set(source, (ids = new Set()));
    if (ids.has(id)) return false;
    ids.add(id);
    return true;
  };
  for (const eid of known) for (const uid of eid.uids) firstSeen(eid.source, uid.id);

  for (const rawEids of rawLists) {
    if (!Array.isArray(rawEids)) {
      continue;
    }

    for (const eid of rawEids as PrebidUserIdEid[]) {
      if (typeof eid?.source !== 'string' || eid.source.length === 0) {
        continue;
      }

      const uids = Array.isArray(eid.uids)
        ? eid.uids.map(sanitizeAuctionUid).filter(isDefined)
        : [];

      for (const uid of uids) {
        if (!firstSeen(eid.source, uid.id)) {
          continue;
        }

        let merged = eidsBySource.get(eid.source);
        if (!merged) {
          merged = { source: eid.source, uids: [] };
          eidsBySource.set(eid.source, merged);
          eids.push(merged);
        }

        merged.uids.push(uid);
      }
    }
  }

  return eids.length > 0 ? eids : undefined;
}

function apsRendererCarrier(bid: Record<string, unknown>): unknown {
  const renderer = bid[APS_RENDERER_FIELD];
  if (renderer != null) return renderer;
  const meta = bid['meta'];
  if (meta !== null && typeof meta === 'object') {
    return (meta as Record<string, unknown>)[APS_RENDERER_FIELD];
  }
  return undefined;
}

function scrubApsRendererCarrier(bid: Record<string, unknown>): void {
  delete bid[APS_RENDERER_FIELD];
  const meta = bid['meta'];
  if (meta !== null && typeof meta === 'object') {
    delete (meta as Record<string, unknown>)[APS_RENDERER_FIELD];
  }
}

function installApsBidResponseRegistry(): void {
  const prebid = pbjs as typeof pbjs & Record<string, unknown>;
  if (prebid[APS_BID_RESPONSE_LISTENER_SENTINEL] === true) return;

  const registerRenderer = (rawBid: unknown): void => {
    const bid = rawBid as Record<string, unknown>;
    if (bid['adapterCode'] !== ADAPTER_CODE || bid['bidderCode'] !== APS_BIDDER_CODE) {
      return;
    }
    const renderer = apsRendererCarrier(bid);
    const adId = bid['adId'];
    if (renderer === undefined || typeof adId !== 'string') {
      return;
    }

    const registered = registerApsPrebidRenderer(adId, bid['adUnitCode'], renderer, bid['ttl'], {
      // Prebid exposes only a public combined winner/rendered API. Keep it
      // at the existing rendered lifecycle point so the bid is not reported
      // rendered before Universal Creative receives its response.
      markUsed: () => pbjs.markWinningBidAsUsed({ adId, events: true }),
    });
    // Keep the executable capability only in the bounded, one-time registry. Prebid
    // still owns the generated ad ID and ordinary GAM targeting on this bid object.
    scrubApsRendererCarrier(bid);
    if (!registered) {
      // Prebid can admit zero-CPM bids when `allowZeroCpmBids` is enabled.
      // Its targeting selection rejects every negative CPM, so this bid cannot
      // displace a renderable GAM candidate after registration fails.
      bid['cpm'] = -1;
      log.warn('[tsjs-prebid] rejected APS renderer capability that failed registration');
    }
  };

  // Register on `bidAccepted`, the first event after Prebid assigns `adId`, so
  // later event consumers cannot observe the executable descriptor. The
  // `bidResponse` pass is a compatibility fallback.
  pbjs.onEvent('bidAccepted', registerRenderer);
  pbjs.onEvent('bidResponse', registerRenderer);
  prebid[APS_BID_RESPONSE_LISTENER_SENTINEL] = true;
}

interface ManagedUserIdInstallation {
  /** Consent retry for managed User IDs, shared by both modes. */
  trySeedManagedUserIds?: () => void;
  /** Writes relay consent rules through the active automatic TCF owner, if any. */
  applyRelayConsentConfig: (value: PbjsConfig) => void;
}

// Configure only TS-managed User ID entries in the publisher's installed modules.
// Keep the publisher's sync policy and return the consent retry used by both modes.
function installUserIdModules(configured?: InjectedManagedUserId[]): ManagedUserIdInstallation {
  const managedPbjs = pbjs as typeof pbjs & Record<string, unknown>;
  const managedUserIds = verifiedManagedUserIds(configured);
  let trySeedManagedUserIds: (() => void) | undefined;
  let applyRelayConsentConfig = (value: PbjsConfig) => pbjs.setConfig(value);
  if (managedUserIds.length > 0 && managedPbjs[MANAGED_USER_IDS_SET_CONFIG_SENTINEL] !== true) {
    const originalSetConfig = pbjs.setConfig.bind(pbjs);
    const prebidConfigApi = pbjs as typeof pbjs & {
      mergeConfig?: typeof pbjs.setConfig;
    };
    const originalMergeConfig =
      typeof prebidConfigApi.mergeConfig === 'function'
        ? prebidConfigApi.mergeConfig.bind(pbjs)
        : undefined;
    const getConfig = pbjs.getConfig as PrebidGetConfig;

    let automaticTcfConsentActivation: ManagedTcfConsentActivation | undefined;
    // Relay rule updates are internal writes, not a publisher ownership claim.
    // While the automatic owner is active, keep its CMP subscription guard.
    applyRelayConsentConfig = (value) => {
      const activeConsent = automaticTcfConsentActivation;
      return activeConsent?.acceptCmpEvents
        ? activeConsent.applyConfig(value)
        : originalSetConfig(value);
    };
    // Until CMP discovery resolves, managed entries stay out of every
    // configuration Prebid sees: a module seeded before the CMP is discoverable
    // would call its vendor with the GDPR handler disabled.
    let managedUserIdsDeferred = true;
    let awaitingLateConsent = false;
    let retireLateTcfWatch: (() => void) | undefined;
    let awaitingTerminalTcfConsent = false;
    let terminalTcfConsentSettled = false;
    let terminalTcfWatch: TerminalTcfConsentWatch | undefined;

    const retireAutomaticTcfConsent = (
      publisherConfig: PbjsConfig,
      cleanupAllowed = true
    ): boolean => {
      if (!automaticTcfConsentActivation) return false;

      let claimsOwnership: boolean;
      try {
        claimsOwnership = publisherClaimsGdprOwnership(publisherConfig);
      } catch (error) {
        log.error(
          '[tsjs-prebid] publisher consentManagement configuration could not be inspected',
          error
        );
        return false;
      }
      if (!claimsOwnership) return false;

      automaticTcfConsentActivation.acceptCmpEvents = false;
      if (!cleanupAllowed) {
        automaticTcfConsentActivation = undefined;
        return false;
      }

      let effectiveConsentManagement: unknown;
      try {
        effectiveConsentManagement = getConfig.call(pbjs, 'consentManagement');
      } catch (error) {
        log.error(
          '[tsjs-prebid] effective consentManagement configuration could not be read',
          error
        );
        automaticTcfConsentActivation = undefined;
        return false;
      }

      if (effectiveConsentManagement !== undefined && !isRecord(effectiveConsentManagement)) {
        log.error('[tsjs-prebid] effective consentManagement configuration is not mergeable');
        automaticTcfConsentActivation = undefined;
        return false;
      }

      let disabledConsentManagement: Record<string, unknown>;
      try {
        disabledConsentManagement = {
          ...(effectiveConsentManagement ?? {}),
          gdpr: { enabled: false },
        };
      } catch (error) {
        log.error(
          '[tsjs-prebid] effective consentManagement configuration could not be inspected',
          error
        );
        automaticTcfConsentActivation = undefined;
        return false;
      }

      try {
        originalSetConfig({
          consentManagement: disabledConsentManagement,
        } as PbjsConfig);
        automaticTcfConsentActivation = undefined;
        return true;
      } catch (error) {
        // Prebid writes topical config before synchronously notifying
        // subscribers, so a throw here may still mean cleanup took effect.
        // Complete the one-way ownership transfer and use the publisher merge
        // that was prepared before this cleanup attempt.
        automaticTcfConsentActivation = undefined;
        log.error('[tsjs-prebid] automatic IAB consent listener could not be retired', error);
        return true;
      }
    };

    const normalizePublisherConfig = (publisherConfig: PbjsConfig): PbjsConfig => {
      if (managedUserIdsDeferred) return publisherConfig;
      try {
        return withManagedUserIds(publisherConfig, managedUserIds);
      } catch (error) {
        // Publisher configuration is arbitrary page data: a throwing accessor
        // must not break the publisher's own setConfig call.
        log.error('[tsjs-prebid] managed User ID entries could not be normalized', error);
        return publisherConfig;
      }
    };

    pbjs.setConfig = ((publisherConfig: PbjsConfig) => {
      retireAutomaticTcfConsent(publisherConfig);
      const result = originalSetConfig(normalizePublisherConfig(publisherConfig));
      trySeedManagedUserIds?.();
      return result;
    }) as typeof pbjs.setConfig;
    if (originalMergeConfig) {
      prebidConfigApi.mergeConfig = ((publisherConfig: PbjsConfig) => {
        const normalizedConfig = normalizePublisherConfig(publisherConfig);
        let mergedConfig = normalizedConfig;
        let cleanupAllowed = true;
        let publisherUsesLegacyTcfShape = false;
        if (automaticTcfConsentActivation) {
          try {
            if (publisherClaimsGdprOwnership(normalizedConfig)) {
              mergedConfig = enableMergedPublisherGdpr(normalizedConfig);
              publisherUsesLegacyTcfShape =
                isRecord(normalizedConfig) &&
                isLegacyTcfConsentManagement(normalizedConfig.consentManagement);
            }
          } catch (error) {
            cleanupAllowed = false;
            log.error(
              '[tsjs-prebid] publisher consentManagement merge could not be normalized',
              error
            );
          }
        }
        const retiredAutomaticConsent = retireAutomaticTcfConsent(publisherConfig, cleanupAllowed);
        const result = originalMergeConfig(
          retiredAutomaticConsent ? mergedConfig : normalizedConfig
        );
        if (retiredAutomaticConsent && publisherUsesLegacyTcfShape) {
          // The deep merge carried the retired `gdpr` namespace forward, which
          // would demote the publisher's legacy TCF configuration.
          removeAutomaticGdprNamespace(originalSetConfig, getConfig);
        }
        trySeedManagedUserIds?.();
        return result;
      }) as typeof pbjs.setConfig;
    }
    managedPbjs[MANAGED_USER_IDS_SET_CONFIG_SENTINEL] = true;

    const activateAndSeedManagedUserIds = () => {
      if (!managedUserIdsDeferred) return;
      managedUserIdsDeferred = false;
      // Seeding can also resolve through publisher consent configuration with
      // no CMP ever appearing. Restore the plain `window.__tcfapi` property
      // rather than leaving an accessor pair installed for the page lifetime.
      // The restorer is idempotent, and the callback it fires re-enters a
      // `trySeedManagedUserIds` that now returns on the flag above.
      retireLateTcfWatch?.();
      retireLateTcfWatch = undefined;
      terminalTcfWatch?.retire();
      terminalTcfWatch = undefined;
      automaticTcfConsentActivation = activateManagedUserIdTcfConsent(
        managedUserIds,
        originalSetConfig,
        getConfig
      );

      let effectiveUserIds: PrebidUserIdConfigEntry[] | undefined;
      try {
        effectiveUserIds = configuredUserIdEntries(getConfig.call(pbjs, 'userSync.userIds'));
      } catch (error) {
        log.error(
          '[tsjs-prebid] effective User ID entries could not be read; managed User ID entries not seeded',
          error
        );
      }
      if (effectiveUserIds) {
        const configuredUserSync = getConfig.call(pbjs, 'userSync');
        const effectiveUserSync = isRecord(configuredUserSync) ? configuredUserSync : {};
        const seed = withManagedUserIds(
          {
            userSync: {
              ...effectiveUserSync,
              userIds: effectiveUserIds,
            },
          } as PbjsConfig,
          managedUserIds
        );
        if (awaitingLateConsent && effectiveUserSync.autoRefresh !== true) {
          // Let Prebid initialize newly added modules even if its initial pass
          // already finished. Preserve the publisher's policy after this seed.
          originalSetConfig({
            ...seed,
            userSync: { ...seed.userSync, autoRefresh: true },
          } as PbjsConfig);
        }
        originalSetConfig(seed);
      }
    };

    trySeedManagedUserIds = () => {
      if (!managedUserIdsDeferred) return;
      let publisherConsentConfigured = false;
      try {
        const consent = getConfig.call(pbjs, 'consentManagement');
        publisherConsentConfigured =
          isRecord(consent) && publisherOwnsTcfConsentManagement(consent);
      } catch (error) {
        log.error('[tsjs-prebid] publisher consent configuration could not be read', error);
      }
      // A publisher-owned GDPR configuration carries the publisher's own
      // timeout posture, so seeding under it leaves Prebid's semantics alone.
      if (publisherConsentConfigured || terminalTcfConsentSettled) {
        activateAndSeedManagedUserIds();
        return;
      }
      // Automatic TCF activation is ours, so it fails closed: subscribe once
      // and wait for a settled CMP result rather than for a callable API.
      if (awaitingTerminalTcfConsent) {
        const outstanding = terminalTcfWatch;
        // A CMP that has answered may still have its dialog open. Keep its
        // subscription when the global changes so its eventual decision is
        // not swallowed. A discarded CMP that answered once stays fail-closed.
        if (!outstanding || outstanding.hasAnswered()) return;
        const currentTcfApi =
          typeof window === 'undefined' ? undefined : (window as { __tcfapi?: unknown }).__tcfapi;
        // A silent, replaced API may be a stub that never replays its queue.
        // Ask the replacement rather than defer IDs for the page lifetime.
        // An unchanged API is the same wait, so do not pile up listeners.
        if (currentTcfApi === outstanding.tcfApi) return;
        awaitingTerminalTcfConsent = false;
      }
      // A previous attempt the CMP refused, or one stranded on a stub since
      // replaced, leaves its subscription behind. Retire it before subscribing
      // again so only one can settle the wait. The retired callback may still
      // arrive later; it ignores consent and cleans up through its own API.
      terminalTcfWatch?.retire();
      terminalTcfWatch = undefined;
      awaitingTerminalTcfConsent = true;
      const watch = awaitTerminalTcfConsent(
        () => {
          terminalTcfConsentSettled = true;
          trySeedManagedUserIds?.();
        },
        () => {
          // Reopen the wait. A CMP that refuses one subscription may accept a
          // later one — a TCF stub commonly gives way to the real CMP — and
          // leaving the flag set would defer managed IDs for the page lifetime
          // with no path back.
          awaitingTerminalTcfConsent = false;
        }
      );
      if (!watch) {
        // No CMP to subscribe to yet; a later call retries once one appears.
        awaitingTerminalTcfConsent = false;
        return;
      }
      if (managedUserIdsDeferred) {
        terminalTcfWatch = watch;
      } else {
        // A synchronous terminal result already seeded; retire the subscription
        // the seeding path could not yet see.
        watch.retire();
      }
    };
    trySeedManagedUserIds();
    if (managedUserIdsDeferred) {
      awaitingLateConsent = true;
      // Auctions may run before an asynchronous CMP arrives. Watching the
      // property catches one that installs itself later; it is a no-op when a
      // CMP is already present and the wait is for its result instead. When a
      // present CMP rejects the subscription outright neither watch arms, and
      // recovery is by recheck alone. Either way managed IDs stay deferred, and
      // later configuration and auction calls recheck without treating absence
      // as consent.
      retireLateTcfWatch = watchForLateTcfApi(trySeedManagedUserIds);
      const retryAtLoad = trySeedManagedUserIds;
      if (document.readyState === 'complete') retryAtLoad();
      else window.addEventListener('load', retryAtLoad, { once: true });
    }
  }
  return { trySeedManagedUserIds, applyRelayConsentConfig };
}

function forwardRequestBidsHooks(
  originalRequestBids: typeof pbjs.requestBids,
  wrappedRequestBids: typeof pbjs.requestBids
): void {
  // Prebid's hook methods live on the original callable, not on a bound
  // requestBids. Keep them attached to the same hook chain for publisher code.
  const hookMethods = ['before', 'after', 'getHooks', 'removeAll'] as const;
  const hookable = originalRequestBids as typeof originalRequestBids &
    Partial<Record<(typeof hookMethods)[number], (...args: never[]) => unknown>>;
  for (const name of hookMethods) {
    const method = hookable[name];
    if (typeof method === 'function') {
      Object.defineProperty(wrappedRequestBids, name, { value: method.bind(originalRequestBids) });
    }
  }
}

/**
 * Install auction or identity behavior once per page.
 *
 * The server selects the mode. Explicit configuration overrides auction settings.
 */
export function installPrebidNpm(config?: Partial<PrebidNpmConfig>): typeof pbjs {
  const sentinelWindow =
    typeof window === 'undefined' ? undefined : (window as { __tsjsPrebidShimInstalled?: boolean });
  if (sentinelWindow?.__tsjsPrebidShimInstalled) return pbjs;

  const injected = getInjectedConfig();
  const identityOnly = injected?.mode === 'identity';
  const missingApis = missingPrebidApis(identityOnly);
  if (missingApis.length > 0) {
    log.error(
      `[tsjs-prebid] window.pbjs is missing required Prebid APIs: ${missingApis.join(', ')}`
    );
    return pbjs;
  }

  warnedUnverifiableUserIdModules = false;
  const merged: PrebidNpmConfig = {
    endpoint: config?.endpoint,
    timeout: config?.timeout ?? injected?.timeout,
    debug: config?.debug ?? injected?.debug,
  };

  const { trySeedManagedUserIds, applyRelayConsentConfig } = installUserIdModules(
    injected?.managedUserIds
  );

  // Prebid also honors a localStorage SharedID opt-out the server cannot see;
  // copy it into the cookie in both modes (SID-2).
  syncPubcidOptOut();
  document.addEventListener('visibilitychange', syncPubcidOptOut);
  gppRefused = false;
  const reader = createGppReader(window);
  reader.onConsent((consent) => {
    // Decide inside the CMP callback: the CMP may keep editing the
    // parsedSections object it handed over while it reports not ready.
    gppRefused = usGppRefusal(consent);
    // ts-eids rides on every same-origin request, so a refusal withdraws it
    // now rather than at the next auction.
    if (gppRefused) clearPrebidEidsCookie();
  });
  const hashPath = validEcRoute(injected?.sharedIdHashRoute, window.location);
  const hashReporter =
    hashPath && typeof window.fetch === 'function'
      ? installSharedIdHashReporter(hashPath, pbjs, () => {
          const consent = pbjs.getConfig('consentManagement');
          if (!isRecord(consent)) return undefined;
          const tcf = hasNamespacedConsentManagement(consent) ? consent.gdpr : consent;
          return isRecord(tcf) ? tcf : undefined;
        })
      : undefined;
  const ecRoutePath = validEcRoute(injected?.ecRoute, window.location);
  const ecRoute =
    ecRoutePath && typeof window.fetch === 'function'
      ? installEcRouteClient(ecRoutePath, reader, syncPubcidOptOut, hashReporter?.refresh)
      : undefined;
  // The EC route starts the reader where it started its own capture before,
  // after subscribing, so it still sees every startup reading in order.
  // Without one, start it here.
  reader.start();

  if (identityOnly) {
    // Native User ID modules enrich after the request hook. Normalize the
    // actual consumers, including PBS's separately serialized FPD fragments.
    pbjs.onEvent('bidRequested', deduplicateBidderEids);
    pbjs.onEvent('beforePBSHttp', deduplicatePbsEids);
    type RequestOptions = NonNullable<Parameters<typeof pbjs.requestBids>[0]>;
    const originalRequestBids = pbjs.requestBids as typeof pbjs.requestBids & {
      before: (
        hook: (next: (options: RequestOptions) => void, options: RequestOptions) => void,
        priority: number
      ) => void;
    };
    // Native request hooks run after prerender admission and before Prebid
    // constructs first-party data. Read the mirror then, rather than retaining
    // a snapshot from a request made while the page was still prerendering.
    originalRequestBids.before((next, opts) => {
      const mirror = withoutOptedOutSharedId(
        ecRoute ? ecRoute.client.mirrorSource() : readMirror()
      );
      const ortb2 = mergeIdentityMirror(opts.ortb2, () => pbjs.getConfig('ortb2'), mirror);
      if (ortb2 !== opts.ortb2) opts.ortb2 = ortb2 as typeof opts.ortb2;
      next(opts);
    }, 5);
    const wrappedRequestBids = function (
      this: typeof pbjs,
      requestObj?: Parameters<typeof originalRequestBids>[0]
    ) {
      syncPubcidOptOut();
      trySeedManagedUserIds?.();
      recordUserIdModuleDiagnostics();
      const opts = { ...(requestObj ?? {}) };
      const originalBidsBack = opts.bidsBackHandler;
      opts.bidsBackHandler = function (...args: unknown[]) {
        syncPrebidEidsCookie(true);
        if (typeof originalBidsBack === 'function') {
          return originalBidsBack.apply(this, args as Parameters<typeof originalBidsBack>);
        }
      };
      return originalRequestBids.call(this, opts);
    };
    forwardRequestBidsHooks(originalRequestBids, wrappedRequestBids);
    let sampledTcfApi = (window as { __tcfapi?: unknown }).__tcfapi;
    installNativeIdCapture(() => {
      const currentTcfApi = (window as { __tcfapi?: unknown }).__tcfapi;
      // A refused, unchanged CMP must not receive a new subscription per tick.
      // Publisher configuration and load retain their own explicit retries.
      if (currentTcfApi !== sampledTcfApi) {
        sampledTcfApi = currentTcfApi;
        trySeedManagedUserIds?.();
      }
      syncPrebidEidsCookie(true);
      syncPubcidOptOut();
      ecRoute?.discover();
      hashReporter?.discover();
    });
    recordUserIdModuleDiagnostics();
    pbjs.requestBids = wrappedRequestBids;
    if (sentinelWindow) sentinelWindow.__tsjsPrebidShimInstalled = true;
    return pbjs;
  }

  publisherAdUnitSnapshots = new Map();
  pendingPublisherBids = new Map();
  pendingPublisherCodes = new Map();
  pendingPublisherRegistrationId = 0;
  activePublisherRegistrationId = undefined;
  activePublisherFirstImpressionTokens = undefined;
  publisherFirstImpressionTokens = new Map();
  syntheticRefreshAdUnits = new WeakSet();

  const prebidWithRemoveAdUnit = pbjs as unknown as PrebidWithRemoveAdUnit;
  if (!prebidWithRemoveAdUnit.__tsRemoveAdUnitWrapped) {
    const originalRemoveAdUnit = prebidWithRemoveAdUnit.removeAdUnit;
    if (typeof originalRemoveAdUnit === 'function') {
      prebidWithRemoveAdUnit.removeAdUnit = function (adUnitCode?: string | string[]) {
        const result = originalRemoveAdUnit.call(this, adUnitCode);
        removePublisherState(adUnitCode);
        return result;
      };
      prebidWithRemoveAdUnit.__tsRemoveAdUnitWrapped = true;
    }
  }

  auctionEndpoint = merged.endpoint ?? '/auction';
  const apsRendererSupported = hasApsRendererApi();
  if (apsRendererSupported) {
    installApsBidResponseRegistry();
  } else {
    log.warn('[tsjs-prebid] Prebid bundle lacks APS lifecycle APIs; APS renderer bids disabled');
  }

  const traceCollector = getActiveTraceCollector();
  let tracePending = traceCollector
    ? createTracePending({
        timeout: () => pbjs.getConfig('bidderTimeout'),
      })
    : undefined;
  if (tracePending) {
    const pending = tracePending;
    const retireTracePending = (event: PageTransitionEvent): void => {
      if (event.persisted) pending.clear();
      else {
        pending.destroy();
        try {
          window.removeEventListener('pagehide', retireTracePending);
        } catch {
          /* Already retired diagnostic state cannot affect page cleanup. */
        }
      }
    };
    try {
      window.addEventListener('pagehide', retireTracePending);
    } catch {
      pending.destroy();
      tracePending = undefined;
    }
  }

  const activeTracePending = tracePending;

  // Register the trustedServer adapter using pbjs.registerBidAdapter(null, code, spec)
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  (pbjs as any).registerBidAdapter(undefined, ADAPTER_CODE, {
    code: ADAPTER_CODE,
    supportedMediaTypes: ['banner'],
    ...(activeTracePending
      ? {
          onTimeout(timedOutBids: TrustedServerBidRequest[]) {
            try {
              if (timedOutBids.length <= 2048)
                activeTracePending.failure(traceHookBindings(timedOutBids));
            } catch {
              /* Diagnostic hook input cannot interrupt Prebid callbacks. */
            }
          },
          onBidderError(value: { bidderRequest?: { bids?: TrustedServerBidRequest[] } }) {
            try {
              const bids = value.bidderRequest?.bids ?? [];
              if (bids.length <= 2048) activeTracePending.failure(traceHookBindings(bids));
            } catch {
              /* Error objects and response bodies are never inspected. */
            }
          },
        }
      : {}),

    isBidRequestValid(): boolean {
      return true; // All requests are valid — orchestrator handles filtering
    },

    buildRequests(
      validBidRequests: TrustedServerBidRequest[],
      bidderRequest?: unknown
    ): TrustedServerRequest | [] {
      // Prebid copies this spec for a publisher alias of trustedServer, and
      // refresh keeps alias bids as browser demand, so removing trustedServer
      // bids alone cannot stop /auction calls while the auction is off.
      if (!injectedAuctionEnabled()) return [];
      log.debug('[tsjs-prebid] buildRequests', { count: validBidRequests.length });
      const requestScopedBidRequests = [...validBidRequests];
      const hasUserIdApi = typeof pbjs.getUserIdsAsEids === 'function';
      const optedOut = prebidIdsWithheld();
      const auctionEids = optedOut ? undefined : collectAuctionEids();
      if (optedOut || (hasUserIdApi && !auctionEids)) {
        clearPrebidEidsCookie();
      }
      const payload = buildAdRequest(validBidRequests, {
        eids: auctionEids,
        floors: auctionFloors(validBidRequests),
        forwardOnlyEids: optedOut ? undefined : collectForwardOnlyEids(bidderRequest, auctionEids),
      });
      // Same registry as core `requestAds`: providers in other bundles (such as
      // Permutive) register on a shared global map. The server keeps only
      // `auction.allowed_context_keys` and forwards to bidders only the
      // per-bidder `permutive_bidder_ortb2` value.
      const config = collectContext();
      if (Object.keys(config).length > 0) payload.config = config;
      const traceCarry = activeTracePending ? prepareTraceAuctionRequest(payload) : undefined;
      let traceHandle: TracePendingHandle | undefined;
      if (activeTracePending && traceCarry) {
        try {
          const refsByCode = new Map(
            traceCarry.request.adUnits
              .slice(0, 64)
              .map((unit, index) => [unit.code, traceCarry.slotRefs[index]])
          );
          // Oversized ID collections keep exact readable-response capture, while
          // declining unsupported hook association rather than guessing a prefix.
          const bindings =
            validBidRequests.length <= 2048
              ? validBidRequests.map((bid) => ({
                  bidId: bid.bidId ?? '',
                  bidderRequestId: bid.bidderRequestId,
                  slotRef: refsByCode.get(bid.adUnitCode ?? bid.code ?? ''),
                }))
              : undefined;
          traceHandle = activeTracePending.add(bindings, {
            collector: traceCarry.collector,
            slotRefs: traceCarry.slotRefs,
          });
        } catch {
          /* Retaining diagnostic state cannot change the ordinary request. */
        }
      }
      return {
        method: 'POST',
        url: auctionEndpoint,
        data: JSON.stringify(traceCarry?.request ?? payload),
        options: { contentType: 'application/json' },
        // Keep bid requests on the request object so interpretResponse can
        // map bids without relying on shared mutable adapter state.
        bidRequests: requestScopedBidRequests,
        tsjsBidRequests: requestScopedBidRequests,
        ...(traceHandle ? { tracePending: traceHandle } : {}),
      };
    },

    interpretResponse(
      // eslint-disable-next-line @typescript-eslint/no-explicit-any
      serverResponse: any,
      request?: Partial<TrustedServerRequest>
    ) {
      const body = serverResponse?.body;
      try {
        activeTracePending?.response(request?.tracePending, body);
      } catch {
        /* Optional diagnostic handles cannot interrupt ordinary bid parsing. */
      }
      log.debug('[tsjs-prebid] interpretResponse', { hasSeatbid: !!body?.seatbid });
      const auctionBids = parseAuctionResponse(body);
      const bidRequests = request?.tsjsBidRequests ?? request?.bidRequests ?? [];
      return auctionBidsToPrebidBids(auctionBids, bidRequests, apsRendererSupported);
    },
  });

  const originalRequestBids = pbjs.requestBids;
  const prepareRelayConsent = createRelayConsentGuard(
    ADAPTER_CODE,
    (key) => (pbjs as unknown as { getConfig?: PrebidGetConfig }).getConfig?.(key),
    (value) => applyRelayConsentConfig(value as PbjsConfig)
  );

  // Browser demand ownership is explicit. Only validated auction-plan route
  // codes are folded; every other publisher bidder entry remains in Prebid.js.
  const clientSideBidders = new Set(injected?.clientSideBidders ?? []);
  const serverSideBidders = new Set(injectedServerSideBidderCodes(injected));
  if (clientSideBidders.size > 0) {
    log.info('[tsjs-prebid] client-side bidders:', [...clientSideBidders]);
  }
  if (serverSideBidders.size > 0) {
    log.info('[tsjs-prebid] server-side bidders:', [...serverSideBidders]);
  }

  // Shim requestBids to inject the trustedServer bidder into every ad unit
  // so plan-owned server-side bids flow through the /auction orchestrator while
  // every unowned bidder is left untouched. While the auction is off it injects
  // none and removes any present.
  const wrappedRequestBids = function (requestObj?: Parameters<typeof originalRequestBids>[0]) {
    log.debug('[tsjs-prebid] requestBids called');
    syncPubcidOptOut();
    trySeedManagedUserIds?.();
    recordUserIdModuleDiagnostics();

    const opts = { ...(requestObj ?? {}) };
    // Select ad units the way Prebid's requestBids and filterAdUnits do: the
    // explicit adUnits, else the global units, narrowed by adUnitCodes (one code
    // or a list) unless it is absent or empty.
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    const candidateAdUnits: TrustedServerAdUnit[] = (opts as any).adUnits || pbjs.adUnits || [];
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    const rawAdUnitCodes = (opts as any).adUnitCodes as unknown;
    const requestedAdUnitCodes: unknown[] =
      rawAdUnitCodes == null
        ? []
        : Array.isArray(rawAdUnitCodes)
          ? rawAdUnitCodes
          : [rawAdUnitCodes];
    const adUnits =
      requestedAdUnitCodes.length === 0
        ? candidateAdUnits
        : candidateAdUnits.filter((unit) => requestedAdUnitCodes.includes(unit.code));
    const isSyntheticRefresh =
      adUnits.length > 0 && adUnits.every((unit) => syntheticRefreshAdUnits.has(unit));
    const publisherAdUnitCodes = new Set(
      adUnits
        .filter((unit) => !syntheticRefreshAdUnits.has(unit))
        .map((unit) => unit.code)
        .filter((code): code is string => typeof code === 'string' && code.length > 0)
    );
    const firstImpressionTokens =
      !isSyntheticRefresh && !window.tsjs?.adInitRefreshInProgress
        ? registerPublisherFirstImpressionAuctions(
            (window.tsjs ??= {} as TsjsApi),
            publisherAdUnitCodes,
            Date.now(),
            resolvePublisherDeliveryElement
          )
        : new Map<string, string>();
    for (const [adUnitCode, token] of firstImpressionTokens) {
      trackPublisherFirstImpressionToken(adUnitCode, token);
      window.setTimeout(
        () => forgetPublisherFirstImpressionToken(adUnitCode, token),
        PENDING_PUBLISHER_DELIVERY_TTL_MS
      );
    }

    const auctionEnabled = injectedAuctionEnabled();

    // Ensure every ad unit has a trustedServer bid entry, or none while the
    // auction is off
    for (const unit of adUnits) {
      if (!syntheticRefreshAdUnits.has(unit)) {
        const snapshot = capturePublisherAdUnitSnapshot(unit, serverSideBidders);
        if (snapshot && unit.code) {
          storePublisherAdUnitSnapshot(unit.code, snapshot);
        }
      }

      if (!Array.isArray(unit.bids)) {
        unit.bids = [];
      }

      // While the auction is off, /auction answers 404, so the unit keeps only
      // its browser demand: no trustedServer bid is added and any present one,
      // including a refresh unit's, is dropped.
      if (!auctionEnabled) {
        unit.bids = unit.bids.filter((bid) => bid?.bidder !== ADAPTER_CODE);
        continue;
      }

      // Preserve params only for bidder codes owned by the validated auction
      // plan. Provider IDs, returned seat aliases, APS renderer identity, and
      // ordinary browser demand cannot enter the trustedServer envelope.
      const bidderParams = Object.create(null) as Record<string, Record<string, unknown>>;
      for (const bid of unit.bids) {
        if (!bid?.bidder || !serverSideBidders.has(bid.bidder)) {
          continue;
        }
        bidderParams[bid.bidder] = bid.params ?? {};
      }

      // Keep every unowned bid in browser demand, including configured native
      // adapters and standard entries not claimed by the plan.
      unit.bids = unit.bids.filter(
        (bid) => bid?.bidder === ADAPTER_CODE || !serverSideBidders.has(bid?.bidder ?? '')
      );

      // WORKAROUND: Read the zone from mediaTypes.banner.name. This is NOT a
      // standard Prebid.js field — publishers must add it as a custom property
      // in their ad unit config. The server uses it to apply zone-specific
      // bid-param overrides (e.g. mapping zones to s2s placement IDs).
      // TODO: Replace with a proper zone signal once available.
      // eslint-disable-next-line @typescript-eslint/no-explicit-any
      const zone = (unit as any).mediaTypes?.banner?.name as string | undefined;

      const existingTsBid = unit.bids.find((b) => b.bidder === ADAPTER_CODE);
      if (existingTsBid) {
        const prevParams = { ...(existingTsBid.params ?? {}) };
        delete prevParams[ZONE_KEY];

        // On a second requestBids() with the same ad unit object, the
        // server-side bidder entries were already filtered out of unit.bids
        // by the prior call, so `bidderParams` is now empty. Retain the
        // params captured on the first call instead of overwriting them with
        // `{}`, which would drop the publisher's inline PBS params on refresh.
        const prevBidderParams = foldedBidderParams(existingTsBid, serverSideBidders);
        const effectiveBidderParams =
          Object.keys(bidderParams).length > 0 ? bidderParams : prevBidderParams;

        existingTsBid.params = {
          ...prevParams,
          [BIDDER_PARAMS_KEY]: effectiveBidderParams,
          ...(zone ? { [ZONE_KEY]: zone } : {}),
        };
      } else {
        unit.bids.push({
          bidder: ADAPTER_CODE,
          params: {
            [BIDDER_PARAMS_KEY]: bidderParams,
            [STORED_REQUEST_KEY]: false,
            ...(zone ? { [ZONE_KEY]: zone } : {}),
          },
        });
      }
    }

    // Ensure the trustedServer adapter is allowed to return bids under any
    // bidder code (e.g. "mocktioneer", "appnexus") from the server-side seat.
    // Re-applied on every requestBids call so that publisher code that
    // overwrites pbjs.bidderSettings doesn't drop our setting.
    pbjs.bidderSettings = {
      ...(pbjs.bidderSettings || {}),
      [ADAPTER_CODE]: {
        ...(pbjs.bidderSettings?.[ADAPTER_CODE] || {}),
        allowAlternateBidderCodes: true,
        allowedAlternateBidderCodes: ['*'],
      },
    };

    // Chain a bidsBackHandler to collect Prebid User ID Module EIDs
    // and persist them as a cookie for backend sync.
    const originalBidsBack = opts.bidsBackHandler;
    opts.bidsBackHandler = function (...args: unknown[]) {
      syncPrebidEidsCookie();
      const registrationId = isSyntheticRefresh
        ? undefined
        : registerPendingPublisherBids(publisherAdUnitCodes, args[0], firstImpressionTokens);
      if (typeof originalBidsBack !== 'function') return;

      const previousRegistrationId = activePublisherRegistrationId;
      const previousFirstImpressionTokens = activePublisherFirstImpressionTokens;
      activePublisherRegistrationId = registrationId;
      activePublisherFirstImpressionTokens = firstImpressionTokens;
      try {
        originalBidsBack.apply(this, args as Parameters<typeof originalBidsBack>);
      } catch (error) {
        if (registrationId !== undefined) {
          publisherAdUnitCodes.forEach((code) =>
            removePendingPublisherBidsForCode(code, registrationId)
          );
        }
        for (const [adUnitCode, token] of firstImpressionTokens) {
          releasePublisherFirstImpressionAuction(window.tsjs!, token);
          forgetPublisherFirstImpressionToken(adUnitCode, token);
        }
        throw error;
      } finally {
        activePublisherRegistrationId = previousRegistrationId;
        activePublisherFirstImpressionTokens = previousFirstImpressionTokens;
      }
    };

    try {
      if (auctionEnabled && adUnits.length > 0 && injected?.relaySoftVendorException === true) {
        prepareRelayConsent();
      }
      return originalRequestBids.call(pbjs, opts);
    } catch (error) {
      for (const [adUnitCode, token] of firstImpressionTokens) {
        releasePublisherFirstImpressionAuction(window.tsjs!, token);
        forgetPublisherFirstImpressionToken(adUnitCode, token);
      }
      throw error;
    }
  };

  forwardRequestBidsHooks(originalRequestBids, wrappedRequestBids);

  // Apply initial configuration before publishing the wrapper.
  const pbjsConfig: PbjsConfig & { bidderTimeout?: number } = {
    debug: merged.debug ?? false,
  };
  if (typeof merged.timeout === 'number') {
    pbjsConfig.bidderTimeout = merged.timeout;
  }
  pbjs.setConfig(pbjsConfig as PbjsConfig);

  recordUserIdModuleDiagnostics();
  pbjs.requestBids = wrappedRequestBids;
  if (sentinelWindow) sentinelWindow.__tsjsPrebidShimInstalled = true;

  log.info('[tsjs-prebid] prebid initialized with trustedServer adapter');

  return pbjs;
}

// ─── Phase B: GPT scroll/refresh auction handler ──────────────────────────

/**
 * Install the scroll/refresh auction handler.
 *
 * Wraps `googletag.pubads().refresh()` so that when the publisher's GPT
 * refresh policy fires (sticky anchor, viewability dwell, infinite scroll),
 * Prebid runs a fresh client-side auction for the refreshing slots before
 * the GAM call. TS-owned first-impression slots (`ts_initial=1`) are included
 * on later publisher refreshes, but stale TS server-side targeting is cleared
 * before fresh Prebid targeting is applied.
 *
 * Must be called after `installPrebidNpm()`. GPT need not be loaded yet: the
 * installer runs as the first `pbjs.que` entry, which can precede the
 * publisher's GPT bootstrap, so this creates GPT's standard command-queue stub
 * (`googletag.cmd = googletag.cmd || []`). The publisher's bootstrap keeps that
 * queue and GPT drains it whenever it loads.
 * Idempotent: safe to call multiple times — wraps only once via a sentinel.
 */
export function installRefreshHandler(timeoutMs = 1500): void {
  if (typeof window === 'undefined') return;
  const gptWindow = window as unknown as {
    googletag?: {
      cmd?: { push(fn: () => void): void };
      pubads?(): {
        refresh(slots?: unknown[], opts?: unknown): void;
        getTargeting?(key: string): string[];
      };
    };
  };
  const g = (gptWindow.googletag ??= {});
  g.cmd ??= [];

  g.cmd.push(() => {
    const pubads = g.pubads?.();
    if (!pubads || (pubads as { __tsRefreshWrapped?: boolean }).__tsRefreshWrapped) return;
    (pubads as { __tsRefreshWrapped?: boolean }).__tsRefreshWrapped = true;

    const originalRefresh = pubads.refresh.bind(pubads);
    pubads.refresh = function (slots?: unknown[], opts?: unknown) {
      // For bare refresh() calls (no slots arg), get all registered slots from GPT
      // so we can auction the same concrete slot list and avoid stale targeting.
      const targetSlots = (
        slots ??
        (pubads as { getSlots?: () => unknown[] }).getSlots?.() ??
        []
      ).filter((slot): slot is RefreshGptSlot => typeof slot === 'object' && slot !== null);

      // One-shot bypass for adInit()'s internal refresh: that refresh delivers
      // freshly applied server-side targeting to GAM and must not be turned
      // into a client-side auction (which would clear the TS targeting).
      // Publisher-initiated refreshes of the same slots are not flagged and
      // still run a fresh client-side auction below.
      if (window.tsjs?.adInitRefreshInProgress) {
        return originalRefresh(slots, opts);
      }

      if (!targetSlots.length || (slots !== undefined && targetSlots.length !== slots.length)) {
        return originalRefresh(slots, opts);
      }

      const { deliverySlots, suppressedSlots } = publisherDeliverySlots(targetSlots);
      suppressedSlots.forEach(prepareSuppressedPublisherSlot);
      const remainingSlots = targetSlots.filter((slot) => !suppressedSlots.has(slot));
      if (remainingSlots.length === 0) return;
      const forwardedSlots = suppressedSlots.size > 0 ? remainingSlots : slots;
      const independentSlots = remainingSlots.filter((slot) => !deliverySlots.has(slot));
      if (independentSlots.length === 0) {
        remainingSlots.forEach(consumeGptPublisherRefreshSuppression);
        recordPrebidRefreshForDiagnostics(remainingSlots);
        return dispatchPrebidRefresh(originalRefresh, forwardedSlots, opts);
      }

      // Clear stale Trusted Server/Prebid targeting from independent slots before
      // filtering so excluded slots still receive a clean GAM refresh.
      independentSlots.forEach(clearRefreshTargeting);

      const excludedGamAdUnitPathSuffixes = refreshAuctionExclusionSuffixes(
        getInjectedConfig()?.excludedGamAdUnitPathSuffixes
      );
      const auctionSlots = independentSlots.filter(
        (slot) => !isExcludedFromRefreshAuction(slot, excludedGamAdUnitPathSuffixes)
      );
      if (!auctionSlots.length) {
        const immediateSlotCodes = new Map<RefreshGptSlot, string>();
        remainingSlots.forEach((slot) => {
          const elementId = refreshSlotElementId(slot);
          if (elementId) immediateSlotCodes.set(slot, elementId);
        });
        const immediateTokens = registerPublisherFirstImpressionAuctions(
          (window.tsjs ??= {} as TsjsApi),
          immediateSlotCodes.values()
        );
        const immediateSuppressedSlots = new Set<RefreshGptSlot>();
        for (const [slot, elementId] of immediateSlotCodes) {
          const token = immediateTokens.get(elementId);
          if (token && window.tsjs && consumePublisherFirstImpressionDelivery(window.tsjs, token)) {
            immediateSuppressedSlots.add(slot);
          }
        }
        immediateSuppressedSlots.forEach(prepareSuppressedPublisherSlot);
        const immediateSlots = remainingSlots.filter((slot) => !immediateSuppressedSlots.has(slot));
        if (immediateSlots.length === 0) return;
        immediateSlots.forEach(consumeGptPublisherRefreshSuppression);
        const immediateForwardedSlots =
          immediateSuppressedSlots.size > 0 ? immediateSlots : forwardedSlots;
        return originalRefresh(immediateForwardedSlots, opts);
      }

      const adUnits = auctionSlots.map((slot) => {
        const injectedSlot = findInjectedSlotForRefresh(slot);
        const code = refreshSlotElementId(slot) ?? 'refresh-slot';
        // A TS-owned slot may be defined on `${div_id}-container`, so the GPT
        // element id used as the synthetic refresh code can differ from the
        // inner `div_id` the publisher keyed their ad unit by. Recover from both.
        const candidateCodes = [code, injectedSlot?.div_id];
        const zone =
          injectedSlot?.targeting?.[ZONE_KEY] ??
          firstTargetingValue(slot.getTargeting?.(ZONE_KEY)) ??
          publisherZoneForRefresh(candidateCodes);
        const banner: TrustedServerBanner = {
          sizes:
            bannerSizesFromInjectedSlot(injectedSlot) ??
            bannerSizesFromGptSlot(slot) ??
            DEFAULT_REFRESH_SIZES,
          ...(zone ? { name: zone } : {}),
        };
        const tsParams: Record<string, unknown> = {
          ...storedRequestParamsForRefresh(candidateCodes),
          ...(zone ? { [ZONE_KEY]: zone } : {}),
        };
        // Carry the publisher's inline server-side (PBS) bidder params captured
        // on the initial ad unit so refresh/scroll auctions don't drop them.
        const serverSideParams = serverSideBidderParamsForRefresh(candidateCodes);
        if (Object.keys(serverSideParams).length > 0) {
          tsParams[BIDDER_PARAMS_KEY] = serverSideParams;
        }
        return {
          code,
          mediaTypes: { banner },
          bids: [
            { bidder: ADAPTER_CODE, params: tsParams },
            ...clientSideBidsForRefresh(candidateCodes),
          ],
        };
      });

      // Scope GPT targeting to just the synthetic refresh ad units. An unscoped
      // call would set hb_* targeting on every ad unit with known bids, mutating
      // unrelated GPT slots whose targeting this wrapper only cleared for
      // `targetSlots` — leaving their next request dependent on stale state.
      const refreshAdUnitCodes = adUnits.map((unit) => unit.code);
      const refreshTs = (window.tsjs ??= {} as TsjsApi);
      const refreshGeneration = refreshTs.navGeneration ?? 0;
      const delayedRefreshCodes = new Map<RefreshGptSlot, string>();
      const delayedRefreshElements = new Map<RefreshGptSlot, HTMLElement>();
      remainingSlots.forEach((slot) => {
        const elementId = refreshSlotElementId(slot);
        if (elementId) delayedRefreshCodes.set(slot, elementId);
        const element = elementId ? resolveFirstImpressionElement(elementId) : undefined;
        if (element) delayedRefreshElements.set(slot, element);
      });
      const refreshFirstImpressionTokens = registerPublisherFirstImpressionAuctions(
        refreshTs,
        delayedRefreshCodes.values()
      );
      adUnits.forEach((unit) => syntheticRefreshAdUnits.add(unit));

      // Preserve GPT Single Request Architecture: when a publisher refresh
      // includes both already-targeted delivery slots and independent slots,
      // delay the whole original list until the independent auction completes.
      // A one-shot fallback prevents a failed Prebid callback from dropping any
      // slots, and a late callback cannot issue a second GAM request.
      let completed = false;
      let fallbackTimer: ReturnType<typeof setTimeout> | undefined;
      function completeRefresh(applyTargeting: boolean): void {
        if (completed) return;
        completed = true;
        if (fallbackTimer !== undefined) clearTimeout(fallbackTimer);

        // The publisher refresh itself started before this asynchronous auction.
        // Reconcile its per-slot token only when the callback is ready to issue
        // GPT: TS may have won an already-overlapping first impression while the
        // auction was pending, while a publisher-first token prevents TS from
        // claiming the slot midway through the same refresh.
        const callbackFilteredSlots = new Set<RefreshGptSlot>();
        const callbackSuppressedSlots = new Set<RefreshGptSlot>();
        for (const slot of remainingSlots) {
          const elementId = delayedRefreshCodes.get(slot);
          const token = elementId ? refreshFirstImpressionTokens.get(elementId) : undefined;
          const element = delayedRefreshElements.get(slot);
          const contextIsStale = Boolean(
            element &&
            ((window.tsjs?.navGeneration ?? 0) !== refreshGeneration ||
              !element.isConnected ||
              document.getElementById(element.id) !== element)
          );
          const suppress = Boolean(
            token && window.tsjs && consumePublisherFirstImpressionDelivery(window.tsjs, token)
          );
          if (contextIsStale) {
            callbackFilteredSlots.add(slot);
          } else if (suppress) {
            callbackFilteredSlots.add(slot);
            callbackSuppressedSlots.add(slot);
          }
        }
        callbackSuppressedSlots.forEach(prepareSuppressedPublisherSlot);

        const completedSlots = remainingSlots.filter((slot) => !callbackFilteredSlots.has(slot));
        if (completedSlots.length === 0) return;
        const completedAdUnitCodes = refreshAdUnitCodes.filter(
          (_code, index) => !callbackFilteredSlots.has(auctionSlots[index])
        );
        if (applyTargeting) {
          try {
            pbjs.setTargetingForGPTAsync?.(completedAdUnitCodes);
          } catch (error) {
            log.error('[tsjs-prebid] refresh targeting failed', error);
          }
        }
        completedSlots.forEach(consumeGptPublisherRefreshSuppression);
        recordPrebidRefreshForDiagnostics(completedSlots);
        // Preserve the publisher's original refresh form unless one losing
        // first-impression slot was filtered. A delayed bare call must also
        // become explicit so slots added after the auction snapshot cannot join.
        const completedForwardedSlots =
          slots === undefined || callbackFilteredSlots.size > 0 ? completedSlots : forwardedSlots;
        dispatchPrebidRefresh(originalRefresh, completedForwardedSlots, opts);
      }

      try {
        pbjs.requestBids({
          adUnits,
          bidsBackHandler: () => completeRefresh(true),
          timeout: timeoutMs,
        });
        // A one-shot watchdog completes the GAM request even if Prebid never
        // invokes its callback. Apply any bids available at that point before
        // refreshing because Prebid's own timeout completion may run later.
        if (!completed) {
          fallbackTimer = setTimeout(() => completeRefresh(true), timeoutMs);
        }
      } catch (error) {
        log.error('[tsjs-prebid] refresh auction failed', error);
        completeRefresh(false);
      }
    };

    log.info('[tsjs-prebid] GPT refresh handler installed');
  });
}

// ---------------------------------------------------------------------------
// Prebid EID cookie sync
// ---------------------------------------------------------------------------

/** Maximum cookie payload size in bytes (leave room for other cookies). */
const MAX_EID_COOKIE_BYTES = 3072;

/** Cookie name for persisted Prebid EIDs. */
const EID_COOKIE_NAME = 'ts-eids';

/** Cookie max-age in seconds (1 day). */
const EID_COOKIE_MAX_AGE = 86400;

/** Clears any previously persisted Prebid EIDs cookie. */
function clearPrebidEidsCookie(): void {
  try {
    document.cookie = `${EID_COOKIE_NAME}=; Path=/; Secure; SameSite=Lax; Max-Age=0`;
  } catch {
    // A browser that blocks cookie writes can still send an ID-free auction.
  }
}

/**
 * Trims an EID payload so its base64-encoded cookie fits `MAX_EID_COOKIE_BYTES`,
 * dropping UIDs then whole sources from the tail. `/auction` requests still
 * forward the untrimmed set in the request body (see `buildAdRequest`); this
 * cap only bounds what the `ts-eids` cookie carries for routes without a body
 * (e.g. `GET /_ts/page-bids`) and for backend ingestion at response finalize.
 */
function fitAuctionEidsToCookie(eids: AuctionEid[]): AuctionEid[] | undefined {
  const payload = eids.map((eid) => ({ source: eid.source, uids: [...eid.uids] }));
  const droppedSources = new Set<string>();
  const trimmedSources = new Set<string>();

  while (payload.length > 0) {
    const encoded = btoa(JSON.stringify(payload));
    if (encoded.length <= MAX_EID_COOKIE_BYTES) {
      logTrimmedEidSources(droppedSources, trimmedSources);
      return payload;
    }

    const last = payload[payload.length - 1];
    if (last && last.uids.length > 1) {
      last.uids = last.uids.slice(0, last.uids.length - 1);
      trimmedSources.add(last.source);
      continue;
    }

    const dropped = payload.pop();
    if (dropped) {
      droppedSources.add(dropped.source);
      // A source trimmed and then dropped is reported once, as dropped.
      trimmedSources.delete(dropped.source);
    }
  }

  logTrimmedEidSources(droppedSources, trimmedSources);
  return undefined;
}

/**
 * Logs which EID sources `fitAuctionEidsToCookie` had to drop or trim UIDs
 * from, if any. Debug level: `/auction` sends the untrimmed set in the request
 * body, so a trimmed cookie is expected steady state rather than a warning.
 */
function logTrimmedEidSources(droppedSources: Set<string>, trimmedSources: Set<string>): void {
  if (droppedSources.size === 0 && trimmedSources.size === 0) {
    return;
  }
  const parts: string[] = [];
  if (droppedSources.size > 0) {
    parts.push(`dropped sources: ${[...droppedSources].join(', ')}`);
  }
  if (trimmedSources.size > 0) {
    parts.push(`trimmed uids from sources: ${[...trimmedSources].join(', ')}`);
  }
  log.debug(
    `[tsjs-prebid] ts-eids cookie exceeded ${MAX_EID_COOKIE_BYTES} bytes; ${parts.join('; ')}`
  );
}

let nativeCaptureFailureWarned = false;

/**
 * Collects EIDs from Prebid's User ID Module and `ortb2.user.ext.eids` config
 * and writes them as a base64-encoded OpenRTB-style JSON cookie (`ts-eids`) for
 * backend ingestion and auction fallback on later requests. Identity capture
 * excludes configured EIDs and writes only changed native values.
 */
function syncPrebidEidsCookie(identityCapture = false): void {
  const currentValue = (): string | undefined =>
    document.cookie
      .split('; ')
      .find((part) => part.startsWith(`${EID_COOKIE_NAME}=`))
      ?.slice(EID_COOKIE_NAME.length + 1);
  const clearStale = (): void => {
    if (!identityCapture || currentValue() !== undefined) clearPrebidEidsCookie();
  };
  try {
    const eids = prebidIdsWithheld() ? undefined : collectAuctionEids(identityCapture);
    const payload = eids ? fitAuctionEidsToCookie(eids) : undefined;
    if (!payload) {
      clearStale();
      nativeCaptureFailureWarned = false;
      return;
    }
    const encoded = btoa(JSON.stringify(payload));
    if (!identityCapture || encoded !== currentValue()) {
      document.cookie = `${EID_COOKIE_NAME}=${encoded}; Path=/; Secure; SameSite=Lax; Max-Age=${EID_COOKIE_MAX_AGE}`;
      log.debug(`[tsjs-prebid] synced ${payload.length} EID sources to cookie`);
    }
    nativeCaptureFailureWarned = false;
  } catch (err) {
    if (!identityCapture || !nativeCaptureFailureWarned) {
      log.warn('[tsjs-prebid] failed to sync EIDs cookie', err);
    }
    if (identityCapture) {
      nativeCaptureFailureWarned = true;
      try {
        clearStale();
      } catch {
        // Browsers that block cookie access may also reject stale-cookie cleanup.
      }
    }
  }
}

// The packager has already checked the rehost protocol in this queue callback.
if (typeof window !== 'undefined') {
  const installerWindow = window as typeof window & { __tsjsPrebidShimInstalled?: boolean };
  if (typeof window.tsjs?.version !== 'string') {
    log.error('[tsjs-prebid] window.tsjs core API is unavailable; skipping Prebid installation');
  } else {
    try {
      installPrebidNpm();
      if (installerWindow.__tsjsPrebidShimInstalled && getInjectedConfig()?.mode !== 'identity') {
        installRefreshHandler();
      }
    } catch (error) {
      log.error('[tsjs-prebid] Prebid installation failed', error);
    }
  }
}

export { pbjs };
export default installPrebidNpm;
