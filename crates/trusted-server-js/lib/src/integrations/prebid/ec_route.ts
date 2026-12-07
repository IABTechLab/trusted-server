import { log } from '../../core/log';
import { GppConsentCapture, type GppWindow } from '../../shared/gpp_capture';

import {
  ConsentQueue,
  isKnownWithdrawal,
  sendableSnapshot,
  type ConsentSnapshot,
  type QueueEntry,
} from './consent_queue';
import {
  expireMirrorCookie,
  liveMirrorEids,
  parseMirrorEnvelope,
  readMirror,
  readMirrorCookieValue,
  type MirrorEid,
} from './identity';
import { TcfReader } from './tcf_reader';

const MAX_RESPONSE_BYTES = 16 * 1024;
const MAX_REQUEST_BYTES = 16 * 1024;
const MAX_SIGNAL_BYTES = 8 * 1024;

type Fetch = (input: string, init: RequestInit) => Promise<Response>;

/** Returns the absolute URL for an injected path on this page's origin. */
export function validEcRoute(value: unknown, location: Location): string | undefined {
  if (typeof value !== 'string' || !value.startsWith('/') || value.startsWith('//')) {
    return undefined;
  }
  try {
    const url = new URL(value, location.origin);
    return url.origin === location.origin ? url.href : undefined;
  } catch {
    return undefined;
  }
}

// The route answers every accepted POST with `200` and JSON, an empty mirror
// included; any other status leaves delivery unconfirmed.
async function readResult(response: Response): Promise<MirrorEid[] | undefined> {
  if (response.status !== 200) return undefined;
  const declared = Number(response.headers.get('Content-Length'));
  if (declared > MAX_RESPONSE_BYTES) return undefined;
  const text = await response.text();
  if (new TextEncoder().encode(text).length > MAX_RESPONSE_BYTES) return undefined;
  const value = JSON.parse(text);
  const eids = parseMirrorEnvelope(value);
  if (eids && typeof value.sharedId === 'string' && value.sharedId.trim()) {
    eids.push({ source: 'pubcid.org', uids: [{ id: value.sharedId, atype: 1 }] });
  }
  return eids;
}

/**
 * Reports CMP consent to the EC route in order and decides which mirrored IDs
 * identity mode may merge into a publisher auction.
 */
export class EcRouteClient {
  private readonly queue = new ConsentQueue();
  private suppressed = false;
  // A known withdrawal the server cannot receive as a TCF signal (its TC
  // string is unsendable) is not sent at all: without its TC string the
  // server would answer from the stale `euconsent-v2` cookie. It fences
  // suppression instead: only an answer to a call queued after the fence
  // lifts it, and the last answered state no longer deduplicates, so an
  // unchanged later reading is sent.
  private fenceEpoch = 0;
  private readonly entryEpochs = new WeakMap<QueueEntry, number>();
  private applied?: { eids: MirrorEid[]; cookie: string | undefined };

  constructor(
    private readonly path: string,
    private readonly fetch: Fetch,
    private readonly beforeSend: () => void,
    private readonly afterConfirmation?: () => void
  ) {}

  /** Records a new CMP snapshot and sends it when its turn comes. */
  report(snapshot: ConsentSnapshot): void {
    if (isKnownWithdrawal(snapshot)) {
      // A grant in flight may still deliver the mirror before this is answered.
      this.suppress();
      expireMirrorCookie();
      if (!sendableSnapshot(snapshot).tcf) {
        // Every waiting reading predates this withdrawal. A waiting grant
        // would otherwise reach the server after it as current consent.
        this.queue.dropWaiting((entry) => isKnownWithdrawal(entry.snapshot));
        this.fenceEpoch++;
        this.queue.forgetSent();
        this.pump();
        return;
      }
    }
    const entry = this.queue.offer(snapshot);
    if (entry?.kind === 'barrier' || entry?.overtakes) this.suppress();
    if (entry) this.entryEpochs.set(entry, this.fenceEpoch);
    this.pump();
  }

  private suppress(): void {
    this.applied = undefined;
    this.suppressed = true;
  }

  private nextReport(): QueueEntry | undefined {
    for (let entry = this.queue.next(); entry; entry = this.queue.next()) {
      const { tcf, gpp } = entry.snapshot;
      // Serialized signals and section IDs are ASCII. Reject the whole report:
      // omitting a field would let stale consent cookies supply that decision.
      // A keepalive quota rejection never reaches the server's validation.
      if (
        entry.body.length <= MAX_REQUEST_BYTES &&
        (!tcf?.gdprApplies || (tcf.tcString?.length ?? 0) <= MAX_SIGNAL_BYTES) &&
        (gpp?.gppString.length ?? 0) <= MAX_SIGNAL_BYTES
      )
        return entry;
      log.warn('[tsjs-prebid] EC route consent report exceeds size limits');
      this.suppress();
      this.queue.rejected();
    }
    return undefined;
  }

  /** Sends the head of the queue unless a call is in flight. */
  pump(): void {
    const entry = this.nextReport();
    if (!entry) return;
    // Claim through the queue before synchronizing storage; no second call
    // can start while the synchronization callback runs.
    this.beforeSend();
    let request: Promise<Response>;
    try {
      request = this.fetch(this.path, {
        method: 'POST',
        credentials: 'same-origin',
        cache: 'no-store',
        redirect: 'error',
        keepalive: true,
        headers: { 'Content-Type': 'application/json' },
        body: entry.body,
      });
    } catch (error) {
      request = Promise.reject(error);
    }
    let rejected = false;
    void request
      .then((response) => {
        // These statuses reject the request before consent reconciliation.
        // Retrying the same invalid barrier would strand every later choice.
        rejected = [400, 413].includes(response.status);
        return readResult(response);
      })
      .catch(() => undefined)
      .then((eids) => {
        if (eids === undefined) {
          log.warn('[tsjs-prebid] EC route consent report was not confirmed');
          // A failed barrier waits for a trigger rather than retrying in a
          // loop; a dropped grant must not hold back what queued behind it.
          if (rejected) {
            this.suppress();
            this.queue.rejected();
            this.pump();
          } else if (this.queue.failed() === 'grant') this.pump();
          return;
        }
        const currentEpoch = this.entryEpochs.get(entry) === this.fenceEpoch;
        const nothingWaiting = this.queue.succeeded();
        // A pre-fence success cannot become confirmed deduplication state,
        // even when a newer waiting grant later fails.
        if (!currentEpoch) this.queue.forgetSent();
        if (nothingWaiting) {
          if (currentEpoch) {
            this.applied = { eids, cookie: readMirrorCookieValue() };
            this.suppressed = false;
          }
        } else {
          // Overtaken by a waiting change: never fall back to an older result.
          this.suppress();
        }
        this.pump();
        this.afterConfirmation?.();
      });
  }

  /** The IDs an identity-mode auction may merge right now. */
  mirrorSource(): MirrorEid[] {
    if (this.suppressed) return [];
    if (this.applied && readMirrorCookieValue() === this.applied.cookie) {
      return liveMirrorEids(this.applied.eids);
    }
    return readMirror();
  }
}

/**
 * Starts consent capture for the EC route. Readings from the publisher's TCF
 * and GPP CMPs feed the client; page lifecycle events rediscover a late or
 * replaced CMP and resend a failed withdrawal.
 */
export function installEcRouteClient(
  path: string,
  beforeSend: () => void,
  afterConfirmation?: () => void
): {
  client: EcRouteClient;
  discover: () => void;
} {
  const target = window as GppWindow & { __tcfapi?: unknown };
  const client = new EcRouteClient(path, window.fetch.bind(window), beforeSend, afterConfirmation);
  let latest: ConsentSnapshot = {};
  const tcf = new TcfReader(target, (reading) => {
    latest = { ...latest, tcf: reading };
    client.report(latest);
  });
  const gpp = new GppConsentCapture(
    target,
    (consent) => {
      latest = { ...latest, gpp: consent };
      client.report(latest);
    },
    // Not-ready and failed reads are not decisions; keep the previous
    // reading rather than reporting a change. A ready [-1] reading is a
    // decision that no GPP section applies and arrives through onConsent.
    () => {}
  );
  const discover = (): void => {
    tcf.discover();
    gpp.discover();
  };
  const recover = (): void => {
    tcf.refresh();
    gpp.discover(true);
  };
  const onLifecycle = (): void => {
    recover();
    client.pump();
  };
  gpp.start();
  tcf.refresh();
  document.addEventListener('DOMContentLoaded', onLifecycle);
  document.addEventListener('load', recover, true);
  document.addEventListener('visibilitychange', onLifecycle);
  window.addEventListener('pageshow', (event) => {
    if (event.persisted) onLifecycle();
  });
  window.addEventListener('focus', () => client.pump());
  return { client, discover };
}
