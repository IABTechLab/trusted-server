import { log } from '../../core/log';

// Keep in sync with `COOKIE_SOURCEPOINT_TCF` in
// crates/trusted-server-core/src/constants.rs, which reads this cookie.
const COOKIE = '__Host-ts-tcf';
// Prebid identity mode's EID mirror, set by Trusted Server on navigations.
const IDENTITY_MIRROR_COOKIE = '__Host-ts-eids-mirror';
// Browser-only write-order marker; Trusted Server never reads it.
const WRITTEN_AT = '__Host-ts-tcf-at';
const CMP_COOKIE = 'euconsent-v2';
const ATTRIBUTES = 'Path=/; Secure; SameSite=Lax';

interface TcfData {
  cmpStatus?: string;
  eventStatus?: string;
  gdprApplies?: boolean;
  listenerId?: number;
  tcString?: string;
  purpose?: { consents?: Record<number, boolean> };
}

type TcfApi = (
  command: 'addEventListener' | 'removeEventListener' | 'ping',
  version: 2,
  callback: (data: TcfData | null, success: boolean) => void,
  listenerId?: number
) => void;

type TcfWindow = Window & { __tcfapi?: TcfApi };

interface TcfSubscription {
  /** The API that owns `listenerId`. */
  api: TcfApi;
  listenerId?: number;
  /** Registered on an IAB stub, which hands queued listeners to the live CMP. */
  viaStub: boolean;
  /** Whether the registration-time callback has been delivered. */
  primed: boolean;
}

interface MirrorState {
  /** When this document installed the mirror. */
  installedAt: number;
  /** When this document last wrote the mirror. */
  lastWrite?: number;
}

function readCookie(doc: Document, name: string): string | undefined {
  const prefix = `${name}=`;
  return doc.cookie
    .split(';')
    .map((pair) => pair.trim())
    .find((pair) => pair.startsWith(prefix))
    ?.slice(prefix.length);
}

function expireCookie(doc: Document, name: string): void {
  if (readCookie(doc, name) !== undefined) doc.cookie = `${name}=; ${ATTRIBUTES}; Max-Age=0`;
}

// Sourcepoint is the page's only consent reporter, so Prebid identity mode has
// no EC route client to suppress the mirror on a same-page refusal. A Purpose 1
// or 4 refusal deletes the mirror at once, so no later auction merges its IDs.
function expireIdentityMirrorOnRefusal(doc: Document, data: TcfData): void {
  const consents = data.purpose?.consents;
  if (data.gdprApplies !== true || (consents?.[1] === true && consents?.[4] === true)) return;
  if (readCookie(doc, IDENTITY_MIRROR_COOKIE) === undefined) return;
  doc.cookie = `${IDENTITY_MIRROR_COOKIE}=; Path=/; Secure; Max-Age=0`;
}

function clearMirror(doc: Document): void {
  expireCookie(doc, COOKIE);
  expireCookie(doc, WRITTEN_AT);
}

function isTcString(value: unknown): value is string {
  return (
    typeof value === 'string' &&
    value.length <= 3600 &&
    /^C[A-Za-z0-9_-]{38,}(?:\.[A-Za-z0-9_-]+)*$/.test(value)
  );
}

/**
 * A snapshot reports what the CMP held when it loaded or when this listener
 * registered. It is stale once another document has written the mirror since
 * this one installed. TC string timestamps cannot order decisions: they only
 * carry the UTC day.
 */
function isStaleSnapshot(doc: Document, state: MirrorState): boolean {
  const writtenAt = Number(readCookie(doc, WRITTEN_AT));
  return writtenAt > state.installedAt && writtenAt !== state.lastWrite;
}

function mirrorDecision(doc: Document, data: TcfData, state: MirrorState, snapshot: boolean): void {
  const cmpCookie = readCookie(doc, CMP_COOKIE);
  if (cmpCookie !== undefined) {
    if (typeof data.tcString === 'string' && cmpCookie !== data.tcString) {
      log.debug(
        'sourcepoint: euconsent-v2 differs from the live TCF decision and takes precedence'
      );
    }
    clearMirror(doc);
    return;
  }
  if (typeof data.gdprApplies !== 'boolean') return;
  if (snapshot && isStaleSnapshot(doc, state)) return;

  const value = data.tcString;
  if (data.gdprApplies === false || !isTcString(value)) {
    clearMirror(doc);
    return;
  }
  if (readCookie(doc, COOKIE) === value) return;

  // Keep the full CMP string, including denials, for server-side decoding.
  doc.cookie = `${COOKIE}=${value}; ${ATTRIBUTES}`;
  state.lastWrite = Date.now();
  doc.cookie = `${WRITTEN_AT}=${state.lastWrite}; ${ATTRIBUTES}`;
}

/** Mirrors settled Sourcepoint TCF decisions for subsequent first-party requests. */
export function installSourcepointTcfMirror(target: TcfWindow): () => void {
  if (target.location.protocol !== 'https:' || target.top !== target) return () => {};

  const doc = target.document;
  const state: MirrorState = { installedAt: Date.now() };
  let active: TcfSubscription | undefined;
  let subscribing = false;

  function getApi(): TcfApi | undefined {
    try {
      return target.__tcfapi;
    } catch {
      return undefined;
    }
  }

  function isStub(api: TcfApi): boolean {
    // The IAB stub answers ping synchronously and queues every other command.
    let stub = false;
    try {
      api.call(target, 'ping', 2, (ping) => {
        stub = ping?.cmpStatus === 'stub';
      });
    } catch {
      return false;
    }
    return stub;
  }

  function removeListener(subscription: TcfSubscription): void {
    const id = subscription.listenerId;
    if (id === undefined) return;
    subscription.listenerId = undefined;
    try {
      subscription.api.call(target, 'removeEventListener', 2, () => {}, id);
    } catch {
      log.debug('sourcepoint: TCF listener cleanup was unavailable');
    }
  }

  function unsubscribe(): void {
    const current = active;
    active = undefined;
    if (current) removeListener(current);
  }

  function subscribe(): void {
    if (subscribing) return;
    const api = getApi();
    if (active?.api === api) return;
    unsubscribe();
    if (typeof api !== 'function') return;

    const subscription: TcfSubscription = { api, viaStub: isStub(api), primed: false };
    active = subscription;
    subscribing = true;
    try {
      api.call(target, 'addEventListener', 2, (data, success) => {
        if (subscription.viaStub) {
          // The live CMP drained the stub's queue and now owns this listener.
          const current = getApi();
          if (typeof current === 'function' && current !== subscription.api) {
            subscription.api = current;
            subscription.viaStub = false;
          }
        }
        // A queued stub may report its listener ID only after it was retired.
        if (typeof data?.listenerId === 'number') subscription.listenerId = data.listenerId;
        if (active !== subscription) {
          removeListener(subscription);
          return;
        }
        if (getApi() !== subscription.api) {
          // The CMP was replaced independently; its listener IDs stay with it.
          subscribe();
          return;
        }
        // The registration-time callback replays the CMP's current state, even
        // when that reports an earlier user action.
        const snapshot = !subscription.primed || data?.eventStatus !== 'useractioncomplete';
        subscription.primed = true;
        if (!success) {
          unsubscribe();
          return;
        }
        if (!data) return;
        if (
          data.cmpStatus !== 'loaded' ||
          (data.eventStatus !== 'tcloaded' && data.eventStatus !== 'useractioncomplete')
        ) {
          return;
        }
        try {
          expireIdentityMirrorOnRefusal(doc, data);
          mirrorDecision(doc, data, state, snapshot);
        } catch {
          log.debug('sourcepoint: TCF cookie storage is unavailable');
        }
      });
    } catch {
      unsubscribe();
      log.debug('sourcepoint: TCF listener registration was unavailable');
    } finally {
      subscribing = false;
    }
  }

  subscribe();
  // The Sourcepoint stub or SDK may load after the Trusted Server bundle.
  doc.addEventListener('DOMContentLoaded', subscribe);
  doc.addEventListener('load', subscribe, true);
  target.addEventListener('pageshow', subscribe);
  target.addEventListener('focus', subscribe);
  return () => {
    doc.removeEventListener('DOMContentLoaded', subscribe);
    doc.removeEventListener('load', subscribe, true);
    target.removeEventListener('pageshow', subscribe);
    target.removeEventListener('focus', subscribe);
    unsubscribe();
  };
}
