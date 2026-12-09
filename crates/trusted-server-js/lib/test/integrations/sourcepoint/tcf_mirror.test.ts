import { CookieJar, JSDOM } from 'jsdom';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { installSourcepointTcfMirror } from '../../../src/integrations/sourcepoint/tcf_mirror';

type Target = Parameters<typeof installSourcepointTcfMirror>[0];
type Api = NonNullable<Target['__tcfapi']>;
type Callback = Parameters<Api>[2];
type Decision = NonNullable<Parameters<Callback>[0]>;

const COOKIE = '__Host-ts-tcf';
const WRITTEN_AT = '__Host-ts-tcf-at';
const ATTRIBUTES = 'Path=/; Secure; SameSite=Lax';
// Since the Dec 2021 TCF revision, Created and LastUpdated hold the UTC day.
const DAY = Math.round(Date.UTC(2026, 0, 15) / 100);

function consentString(storage: boolean, personalized = false, timestamp = DAY): string {
  // Construct a fictional TCF v2 core segment with LastUpdated and purpose bits.
  const bytes = Buffer.alloc(32);
  bytes[0] = 2 << 2;
  for (let i = 0; i < 36; i++) {
    const bit = 42 + i;
    bytes[bit >> 3] |= (Math.floor(timestamp / 2 ** (35 - i)) % 2) << (7 - (bit % 8));
  }
  if (storage) bytes[19] = 0x80;
  if (personalized) bytes[19] |= 0x10;
  return bytes.toString('base64url');
}

function decision(value: string, data: Partial<Decision> = {}): Decision {
  return {
    cmpStatus: 'loaded',
    eventStatus: 'tcloaded',
    gdprApplies: true,
    listenerId: 7,
    tcString: value,
    ...data,
  };
}

/** A CMP that hands every event to the most recently registered listener. */
function cmp() {
  let listener: Callback | undefined;
  const api = vi.fn<Api>((command, version, callback) => {
    if (command === 'addEventListener' && version === 2) listener = callback;
  });
  const emit = (value: string, data: Partial<Decision> = {}, success = true) =>
    listener?.(decision(value, data), success);
  return { api, emit };
}

/** The IAB stub: answers ping synchronously and queues everything else. */
function iabStub() {
  const queue: Parameters<Api>[] = [];
  const api = vi.fn<Api>((...args) => {
    if (args[0] === 'ping') {
      args[2]({ cmpStatus: 'stub' }, true);
    } else {
      queue.push(args);
    }
  });
  return { api, queue };
}

/** A live CMP that owns listener IDs and replays its state on registration. */
function liveCmp(initial: Decision) {
  const listeners = new Map<number, Callback>();
  let current = initial;
  let nextId = 1;
  const api = vi.fn<Api>((command, _version, callback, listenerId) => {
    if (command === 'ping') {
      callback({ cmpStatus: 'loaded' }, true);
    } else if (command === 'addEventListener') {
      const id = nextId++;
      listeners.set(id, callback);
      callback({ ...current, listenerId: id }, true);
    } else if (command === 'removeEventListener') {
      callback(null, listenerId !== undefined && listeners.delete(listenerId));
    }
  });
  const update = (next: Decision) => {
    current = next;
    for (const [id, callback] of listeners) callback({ ...next, listenerId: id }, true);
  };
  const drain = (queue: Parameters<Api>[]) => {
    for (const args of queue.splice(0)) api(...args);
  };
  return { api, listeners, update, drain };
}

const pages: JSDOM[] = [];
const disposers: Array<() => void> = [];

function page(url = 'https://publisher.example/', cookieJar = new CookieJar()) {
  const dom = new JSDOM('', { url, cookieJar });
  pages.push(dom);
  const target = dom.window as unknown as Target;
  let dispose: (() => void) | undefined;
  return {
    target,
    cookieJar,
    install: () => {
      dispose = installSourcepointTcfMirror(target);
      disposers.push(dispose);
    },
    dispose: () => dispose?.(),
    cookie: () => target.document.cookie,
    mirror: () =>
      target.document.cookie
        .split('; ')
        .find((pair) => pair.startsWith(`${COOKIE}=`))
        ?.slice(COOKIE.length + 1),
  };
}

/** Installs the mirror at `time` in a new document sharing `cookieJar`. */
function tab(time: number, cookieJar: CookieJar) {
  vi.setSystemTime(time);
  const view = page(undefined, cookieJar);
  const cmpApi = cmp();
  view.target.__tcfapi = cmpApi.api;
  view.install();
  return { ...view, ...cmpApi };
}

beforeEach(() => {
  vi.useFakeTimers({ toFake: ['Date'] });
  vi.setSystemTime(1_000);
});

afterEach(() => {
  for (const dispose of disposers.splice(0)) dispose();
  for (const dom of pages.splice(0)) dom.window.close();
  vi.useRealTimers();
});

describe('Sourcepoint TCF mirror', () => {
  const grant = consentString(true);
  const deny = consentString(false);

  it('deletes the identity mirror on a same-page Purpose 1 or 4 refusal', () => {
    const { target, install, cookie } = page();
    const { api, emit } = cmp();
    target.__tcfapi = api;
    install();
    const mirror = '__Host-ts-eids-mirror';
    const setMirror = () => {
      target.document.cookie = `${mirror}=eyJ2IjoxLCJlaWRzIjpbXX0; Path=/; Secure`;
    };

    setMirror();
    emit(grant, { purpose: { consents: { 1: true, 4: true } } });
    expect(cookie(), 'a grant keeps the mirror').toContain(`${mirror}=`);

    emit(grant, {
      eventStatus: 'useractioncomplete',
      purpose: { consents: { 1: true, 4: false } },
    });
    expect(cookie(), 'a Purpose 4 refusal deletes the mirror').not.toContain(`${mirror}=`);

    setMirror();
    emit(deny, { eventStatus: 'useractioncomplete', purpose: { consents: { 1: false } } });
    expect(cookie(), 'a Purpose 1 refusal deletes the mirror').not.toContain(`${mirror}=`);

    setMirror();
    emit(grant, { gdprApplies: false, purpose: { consents: {} } });
    expect(cookie(), 'GDPR not applying is no refusal').toContain(`${mirror}=`);
  });

  it('mirrors a settled grant and then carries withdrawal as the original denial string', () => {
    const { target, install, mirror } = page();
    const { api, emit } = cmp();
    target.__tcfapi = api;
    install();

    emit(grant);
    expect(mirror()).toBe(grant);

    emit(deny, { eventStatus: 'useractioncomplete' });
    expect(mirror()).toBe(deny);
  });

  it('writes host-only cookies with the attributes a __Host- prefix requires', () => {
    const { target, install } = page();
    const { api, emit } = cmp();
    target.__tcfapi = api;
    const setter = vi.spyOn(Object.getPrototypeOf(target.document), 'cookie', 'set');
    install();

    vi.setSystemTime(1_234);
    emit(grant);

    expect(setter.mock.calls).toEqual([
      [`${COOKIE}=${grant}; ${ATTRIBUTES}`],
      [`${WRITTEN_AT}=1234; ${ATTRIBUTES}`],
    ]);
  });

  it('carries a same-day storage denial over a mirrored grant', () => {
    const { target, install, mirror } = page();
    const { api, emit } = cmp();
    target.__tcfapi = api;
    install();
    vi.setSystemTime(2_000);
    emit(grant);

    // This document's own earlier write does not make its snapshot stale.
    vi.setSystemTime(3_000);
    emit(deny);

    expect(mirror()).toBe(deny);
  });

  it('carries a user action even when the mirror holds a later-dated string', () => {
    // The day stamp comes from whichever clock built the string.
    const { target, install, mirror } = page();
    const { api, emit } = cmp();
    target.__tcfapi = api;
    install();
    emit(consentString(true, false, DAY + 864_000));

    emit(deny, { eventStatus: 'cmpuishown' });
    emit(deny, { eventStatus: 'useractioncomplete' });

    expect(mirror()).toBe(deny);
  });

  it('preserves the publisher cookie and discards a stale fallback when it appears', () => {
    const { target, install, cookie } = page();
    const { api, emit } = cmp();
    target.__tcfapi = api;
    install();
    emit(grant);

    target.document.cookie = `euconsent-v2=${deny}; ${ATTRIBUTES}`;
    emit(grant);

    expect(cookie()).toBe(`euconsent-v2=${deny}`);
  });

  it.each([
    { name: 'a narrower grant', before: consentString(true, true), after: grant },
    { name: 'a grant after denial', before: deny, after: grant },
    { name: 'a denial after grant', before: grant, after: deny },
  ])('takes the same-day CMP decision on the next navigation: $name', ({ before, after }) => {
    const jar = new CookieJar();
    const first = tab(1_000, jar);
    first.emit(before);
    first.dispose();

    const next = tab(2_000, jar);
    next.emit(after);

    expect(next.mirror()).toBe(after);
  });

  it.each([
    { name: 'stale grant against a newer withdrawal', stale: grant, newer: deny },
    { name: 'stale denial against a newer grant', stale: deny, newer: grant },
    {
      name: 'stale purpose grant against a narrower choice',
      stale: consentString(true, true),
      newer: grant,
    },
  ])('ignores a snapshot from a tab loaded before another tab wrote: $name', ({ stale, newer }) => {
    const jar = new CookieJar();
    const older = tab(1_000, jar);
    const other = tab(1_500, jar);

    vi.setSystemTime(2_000);
    other.emit(newer, { eventStatus: 'cmpuishown' });
    other.emit(newer, { eventStatus: 'useractioncomplete' });
    vi.setSystemTime(3_000);
    older.emit(stale);

    expect(older.mirror()).toBe(newer);
  });

  it("carries a stale tab's own later user action", () => {
    const jar = new CookieJar();
    const older = tab(1_000, jar);
    const other = tab(1_500, jar);
    vi.setSystemTime(2_000);
    other.emit(deny, { eventStatus: 'cmpuishown' });
    other.emit(deny, { eventStatus: 'useractioncomplete' });
    vi.setSystemTime(3_000);
    older.emit(grant);

    vi.setSystemTime(4_000);
    older.emit(grant, { eventStatus: 'cmpuishown' });
    older.emit(grant, { eventStatus: 'useractioncomplete' });

    expect(older.mirror()).toBe(grant);
  });

  it('treats a re-registration replaying an earlier user action as a snapshot', () => {
    const jar = new CookieJar();
    vi.setSystemTime(1_000);
    const older = page(undefined, jar);
    const first = liveCmp(decision(grant, { eventStatus: 'cmpuishown' }));
    older.target.__tcfapi = first.api;
    older.install();
    vi.setSystemTime(1_500);
    first.update(decision(grant, { eventStatus: 'useractioncomplete' }));
    expect(older.mirror()).toBe(grant);

    const other = tab(2_000, jar);
    other.emit(deny, { eventStatus: 'cmpuishown' });
    other.emit(deny, { eventStatus: 'useractioncomplete' });

    // The older tab's CMP is replaced and replays its earlier user action.
    vi.setSystemTime(3_000);
    const replacement = liveCmp(decision(grant, { eventStatus: 'useractioncomplete' }));
    older.target.__tcfapi = replacement.api;
    older.target.dispatchEvent(new Event('focus'));

    expect(replacement.listeners.size).toBe(1);
    expect(older.mirror()).toBe(deny);
  });

  it('ignores pending and failed callbacks without inferring a choice', () => {
    const { target, install, cookie } = page();
    const { api, emit } = cmp();
    target.__tcfapi = api;
    install();

    emit(grant, { eventStatus: 'cmpuishown' });
    emit(grant, { cmpStatus: 'stub' });
    emit(grant, {}, false);
    emit(grant, { gdprApplies: undefined });

    expect(cookie()).toBe('');
  });

  it.each([
    { gdprApplies: false },
    { tcString: undefined },
    { tcString: 'C'.repeat(3601) },
    { tcString: `${grant}; Domain=example.com` },
  ])('clears only its own stale signal on an unusable settled decision: %j', (data) => {
    const { target, install, cookie } = page();
    const { api, emit } = cmp();
    target.__tcfapi = api;
    install();
    emit(grant);
    target.document.cookie = `__gpp=example-gpp; ${ATTRIBUTES}`;

    emit(grant, data);

    expect(cookie()).toBe('__gpp=example-gpp');
  });

  it('attaches when a CMP loads late and ignores callbacks from a replaced API', () => {
    const { target, install, mirror } = page();
    const first = cmp();
    const second = cmp();
    install();

    target.__tcfapi = first.api;
    target.document.dispatchEvent(new Event('DOMContentLoaded'));
    first.emit(grant);
    expect(mirror()).toBe(grant);

    target.__tcfapi = second.api;
    // A queued callback can reveal an asynchronously replaced API even
    // without another script-load or focus event.
    first.emit(consentString(true, true));
    second.emit(deny);
    first.emit(consentString(true, true));

    // An independently replaced CMP keeps ownership of its listener IDs.
    expect(first.api).toHaveBeenCalledWith('removeEventListener', 2, expect.any(Function), 7);
    expect(second.api).not.toHaveBeenCalledWith('removeEventListener', 2, expect.any(Function), 7);
    expect(mirror()).toBe(deny);
  });

  it('adopts a listener the IAB stub hands to the live CMP', () => {
    const { target, install, dispose, mirror } = page();
    const stub = iabStub();
    const live = liveCmp(decision(grant));
    target.__tcfapi = stub.api;
    install();

    target.__tcfapi = live.api;
    live.drain(stub.queue);
    target.dispatchEvent(new Event('pageshow'));
    target.dispatchEvent(new Event('focus'));

    expect(live.listeners.size).toBe(1);
    expect(mirror()).toBe(grant);
    live.update(decision(deny, { eventStatus: 'useractioncomplete' }));
    expect(mirror()).toBe(deny);

    dispose();
    expect(live.listeners.size).toBe(0);
    expect(stub.queue).toEqual([]);
  });

  it('removes a handed-off stub listener through the live CMP after re-subscribing', () => {
    const { target, install, dispose, mirror } = page();
    const stub = iabStub();
    const live = liveCmp(decision(grant));
    target.__tcfapi = stub.api;
    install();

    // The live CMP replaces the stub but drains its queue only later.
    target.__tcfapi = live.api;
    target.document.dispatchEvent(new Event('load'));
    live.drain(stub.queue);

    expect(live.listeners.size).toBe(1);
    expect(mirror()).toBe(grant);
    dispose();
    expect(live.listeners.size).toBe(0);
    expect(stub.queue).toEqual([]);
  });

  it('does not subscribe in an insecure page', () => {
    const { target, install } = page('http://publisher.example/');
    const { api } = cmp();
    target.__tcfapi = api;

    install();

    expect(api).not.toHaveBeenCalled();
  });

  it('does not subscribe in a framed page', () => {
    const { target } = page();
    const { api } = cmp();
    const framed = {
      location: target.location,
      top: target,
      document: target.document,
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
      __tcfapi: api,
    } as unknown as Target;

    disposers.push(installSourcepointTcfMirror(framed));

    expect(api).not.toHaveBeenCalled();
    expect(framed.addEventListener).not.toHaveBeenCalled();
  });
});
