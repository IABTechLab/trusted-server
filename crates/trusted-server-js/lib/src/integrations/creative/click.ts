// Click guard runtime: detects mutated click URLs and rebuilds signed first-party clicks.
import { log } from '../../core/log';
import { creativeGlobal } from '../../shared/globals';
import { delay, queueTask } from '../../shared/async';
import { hasOpaqueOrigin, TRUSTED_BASE_URL } from '../../shared/origin';
import { createMutationScheduler } from '../../shared/scheduler';

import { resolveFirstPartyPath } from './first_party';

type AnchorLike = HTMLAnchorElement | HTMLAreaElement;
type Canon = { base: string; params: Record<string, string> };
type Diff = { add: Record<string, string>; del: string[] };

// Rebuild URLs already written to an anchor's href by an earlier repair pass
// (the opaque-origin GET fallback). They are not `/first-party/click` URLs, so
// they cannot be canonicalized and deliberately never replace the canonical
// `data-tsclick`. Without remembering them, a later click would canonicalize
// the fallback against the original signed click, fail the base comparison, and
// navigate the pre-mutation URL — silently dropping the mutation the fallback
// exists to carry.
const pendingRebuilds = new WeakMap<AnchorLike, string>();

// Allow query/localStorage flag to crank logging when debugging creatives.
function enableDebugFromEnv(): void {
  try {
    const q = new URLSearchParams(location.search);
    const ls = creativeGlobal.localStorage;
    const flag = q.get('tsdebug') === '1' || (ls && ls.getItem && ls.getItem('tsdebug') === '1');
    if (flag) log.setLevel('debug');
  } catch (err) {
    log.debug('tsjs-creative:click: debug flag inspection failed', err);
  }
}

// Minimal querystring parser that tolerates malformed input.
function parseQuery(qs: string): Record<string, string> {
  const out: Record<string, string> = {};
  qs.replace(/^\?/, '')
    .split('&')
    .filter(Boolean)
    .forEach((kv) => {
      const [k, v = ''] = kv.split('=');
      if (k) out[decodeURIComponent(k)] = decodeURIComponent(v);
    });
  return out;
}

// Decode a signed /first-party/click URL back into its clear destination + params.
// URLs resolve against the pinned trusted base, not `location.href`: inside the
// sandboxed `srcdoc` creative iframe `location.href` is `about:srcdoc`, which
// `new URL` rejects as a base for the root-relative URLs the rewriter emits.
function canonFromFirstPartyClick(url: string): Canon | null {
  try {
    const u = new URL(url, TRUSTED_BASE_URL);
    if (u.pathname !== '/first-party/click') return null;
    const p = parseQuery(u.search);
    const tsurl = p['tsurl'];
    if (!tsurl) return null;
    delete p['tstoken'];
    delete p['tsurl'];
    return { base: tsurl, params: p };
  } catch {
    return null;
  }
}

// Normalise arbitrary hrefs so we can compare them against the original click canon.
function canonFromAnyHref(href: string): Canon | null {
  const fp = canonFromFirstPartyClick(href);
  if (fp) return fp;
  try {
    const u = new URL(href, TRUSTED_BASE_URL);
    const params = parseQuery(u.search);
    u.search = '';
    u.hash = '';
    return { base: u.toString(), params };
  } catch {
    return null;
  }
}

// Compare two URLs but ignore http↔https differences that creatives often introduce.
function sameBaseIgnoreScheme(aBase: string, bBase: string): boolean {
  try {
    const au = new URL(aBase, TRUSTED_BASE_URL);
    const bu = new URL(bBase, TRUSTED_BASE_URL);
    return au.hostname === bu.hostname && au.pathname === bu.pathname;
  } catch {
    return aBase === bBase;
  }
}

// Exact canonical equality check covering base path and sorted query params.
function equalCanon(a: Canon, b: Canon): boolean {
  if (!sameBaseIgnoreScheme(a.base, b.base)) return false;
  const ak = Object.keys(a.params).sort();
  const bk = Object.keys(b.params).sort();
  if (ak.length !== bk.length) return false;
  for (let i = 0; i < ak.length; i++) {
    const k = ak[i];
    if (k !== bk[i] || a.params[k] !== b.params[k]) return false;
  }
  return true;
}

// Detect which query params were added/removed/changed while keeping base intact.
function diffParams(orig: Canon, mutated: Canon): Diff | null {
  if (!sameBaseIgnoreScheme(orig.base, mutated.base)) {
    return null;
  }

  const add: Record<string, string> = {};
  const del = new Set<string>();

  for (const key of Object.keys(orig.params)) {
    if (!(key in mutated.params)) {
      del.add(key);
    }
  }

  for (const [key, value] of Object.entries(mutated.params)) {
    if (!(key in orig.params)) {
      add[key] = value;
      continue;
    }
    if (orig.params[key] !== value) {
      del.add(key);
      add[key] = value;
    }
  }

  return { add, del: Array.from(del) };
}

// Traverse up from an event target to find the owning anchor or area element.
function closestAnchor(el: EventTarget | null): AnchorLike | null {
  let node = el as Node | null;
  while (node) {
    if (node.nodeType === 1) {
      const e = node as Element;
      if (e.tagName === 'A' || e.tagName === 'AREA') return e as AnchorLike;
    }
    node = (node as Element).parentElement;
  }
  return null;
}

// Construct fallback GET URL that asks the edge to rebuild the click on-demand.
function buildProxyRebuildUrl(tsClickStr: string, diff: Diff): string {
  const params = new URLSearchParams();
  params.set('tsclick', tsClickStr);
  if (Object.keys(diff.add).length > 0) {
    params.set('add', JSON.stringify(diff.add));
  }
  if (diff.del.length > 0) {
    params.set('del', JSON.stringify(diff.del));
  }
  return resolveFirstPartyPath(`/first-party/proxy-rebuild?${params.toString()}`);
}

// Call the proxy-rebuild endpoint so the edge can re-sign mutated click params.
// In an opaque origin (sandboxed srcdoc without `allow-same-origin`) the JSON
// POST is cross-origin (`Origin: null`), triggers a CORS preflight the edge
// does not answer, and always fails — so the guard skips it and recovers via
// the GET navigation fallback, which the edge answers with a 302 chain (no
// CORS applies to navigations).
async function rebuildClick(a: AnchorLike, tsClickStr: string, diff: Diff): Promise<string> {
  const addKeys = Object.keys(diff.add);
  const delKeys = diff.del;
  if (addKeys.length === 0 && delKeys.length === 0) {
    return tsClickStr;
  }

  const fallback = buildProxyRebuildUrl(tsClickStr, diff);

  if (typeof fetch !== 'function' || hasOpaqueOrigin()) {
    try {
      const el = a as Element;
      el.setAttribute('href', fallback);
    } catch (err) {
      log.debug('tsjs-creative:click: unable to set fallback href (no-fetch)', err);
    }
    return fallback;
  }

  const payload: Record<string, unknown> = { tsclick: tsClickStr };
  if (addKeys.length > 0) payload.add = diff.add;
  if (delKeys.length > 0) payload.del = delKeys;

  try {
    const resp = await fetch(resolveFirstPartyPath('/first-party/proxy-rebuild'), {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(payload),
      credentials: 'same-origin',
    });
    if (!resp.ok) {
      log.warn('tsjs-creative:click: proxy-rebuild HTTP error', resp.status);
      try {
        const el = a as Element;
        el.setAttribute('href', fallback);
      } catch (err) {
        log.debug('tsjs-creative:click: unable to set fallback href (http error)', err);
      }
      return fallback;
    }
    const data = (await resp.json()) as { href?: string; base?: string } | null;
    const href = data && typeof data.href === 'string' ? data.href : null;
    if (href) {
      persistRebuiltClick(a, href);
      log.info('tsjs-creative:click: rebuilt click', {
        added: addKeys,
        removed: delKeys,
      });
      return href;
    }
  } catch (err) {
    log.warn('tsjs-creative:click: proxy-rebuild request failed', err);
  }

  try {
    const el = a as Element;
    el.setAttribute('href', fallback);
  } catch (err) {
    log.debug('tsjs-creative:click: unable to apply fallback href', err);
  }
  return fallback;
}

// Work out the href we should navigate to after accounting for creative rewrites.
async function computeFinalUrl(a: AnchorLike, tsClickStr: string): Promise<string> {
  const orig = canonFromFirstPartyClick(tsClickStr);
  if (!orig) return tsClickStr;

  const rawHref = a.getAttribute && a.getAttribute('href');
  const currentHref = rawHref || a.href || '';
  if (!currentHref) return tsClickStr;

  // The href is a rebuild URL this guard wrote during an earlier repair pass and
  // the creative has not touched it since. It already carries that pass's
  // mutation; canonicalizing it against the original signed click would compare
  // two different bases, fail the diff, and navigate the pre-mutation URL.
  if (pendingRebuilds.get(a) === currentHref) return currentHref;

  const mutated = canonFromAnyHref(currentHref);
  if (!mutated) return tsClickStr;

  if (equalCanon(orig, mutated)) return tsClickStr;

  const diff = diffParams(orig, mutated);
  if (!diff) {
    log.warn('tsjs-creative:click: click base changed; keeping original', {
      original: orig.base,
      mutated: mutated.base,
    });
    return tsClickStr;
  }

  if (Object.keys(diff.add).length === 0 && diff.del.length === 0) {
    return tsClickStr;
  }

  log.debug('tsjs-creative:click: detected click rewrite', {
    add: Object.keys(diff.add),
    del: diff.del,
  });

  return rebuildClick(a, tsClickStr, diff);
}

// Resolve a click URL against the pinned trusted base and require an http(s)
// scheme. The inputs (anchor href / data-tsclick attributes) are
// creative-controlled DOM text, so anything else — javascript:, data:, vbscript:
// — must never reach a navigation sink or an href write. Returns null for
// unparseable or non-http(s) URLs so callers fail closed.
function resolveSafeNavigationUrl(url: string): string | null {
  try {
    const resolved = new URL(url, TRUSTED_BASE_URL);
    if (resolved.protocol === 'http:' || resolved.protocol === 'https:') {
      return resolved.toString();
    }
    log.warn('tsjs-creative:click: refusing non-http(s) navigation', resolved.protocol);
  } catch (err) {
    log.debug('tsjs-creative:click: could not resolve navigation URL', err);
  }
  return null;
}

// Longest rebuild URL we will navigate to. Fastly Compute rejects request URLs
// over 8192 bytes before the handler runs, and a signed click with many
// tracking parameters can exceed that once nested inside another query string.
// The margin covers percent-encoding growth and the request line's own overhead.
const MAX_REBUILD_URL_LENGTH = 7000;

const REBUILD_PATH = '/first-party/proxy-rebuild';

// Navigate the rebuild as a form POST rather than a GET URL.
//
// The click is too long to nest in a query string, but a request body has no
// such bound, and a form submission is a navigation — so it is not subject to
// the CORS rules that rule out `fetch` from an opaque origin. The sandbox grants
// `allow-forms`, and the endpoint answers a form-encoded POST with the same 302
// it gives a GET. Only ever called from a click handler: submitting outside a
// user gesture would navigate the frame on its own.
function submitRebuildNavigation(
  rebuildUrl: string,
  target: string,
  severOpener: boolean
): boolean {
  try {
    if (typeof document === 'undefined' || typeof document.createElement !== 'function') {
      return false;
    }
    const parsed = new URL(rebuildUrl, TRUSTED_BASE_URL);
    const form = document.createElement('form');
    form.method = 'POST';
    form.action = parsed.origin + parsed.pathname;
    form.target = target || '_self';
    if (severOpener && opensAuxiliaryContext(target))
      form.setAttribute('rel', 'noopener noreferrer');
    form.style.display = 'none';
    for (const field of ['tsclick', 'add', 'del']) {
      const value = parsed.searchParams.get(field);
      if (value === null) continue;
      const input = document.createElement('input');
      input.type = 'hidden';
      input.name = field;
      input.value = value;
      form.appendChild(input);
    }
    if (!form.querySelector('input[name="tsclick"]')) return false;
    (document.body ?? document.documentElement).appendChild(form);
    form.submit();
    return true;
  } catch (err) {
    log.warn('tsjs-creative:click: rebuild form navigation failed', err);
    return false;
  }
}

// Browsing-context keywords. Browsers match them ASCII case-insensitively;
// every other name is a case-sensitive browsing context name.
const RESERVED_TARGETS = new Set(['_blank', '_self', '_parent', '_top']);

// Lowercase the reserved keywords and keep named targets exactly as written.
function normalizeTarget(target: string): string {
  const lower = target.replace(/[A-Z]/g, (c) => c.toLowerCase());
  return RESERVED_TARGETS.has(lower) ? lower : target;
}

// Whether a target can name a new or auxiliary browsing context, rather than
// the current one or an ancestor.
function opensAuxiliaryContext(target: string): boolean {
  return target !== '' && target !== '_self' && target !== '_top' && target !== '_parent';
}

// Whether the anchor's `rel` asks the browser to sever the opener, as
// `noopener` and `noreferrer` both do for a native navigation.
function relSeversOpener(anchor: AnchorLike): boolean {
  const rel = anchor.getAttribute('rel');
  if (!rel) return false;
  return rel
    .split(/\s+/)
    .map((token) => token.replace(/[A-Z]/g, (c) => c.toLowerCase()))
    .some((token) => token === 'noopener' || token === 'noreferrer');
}

// The target a primary click on `anchor` would navigate, as the browser picks
// it: the anchor's own `target` attribute, else the first `<base target>`,
// else the anchor's own browsing context. The guard cancels the default
// navigation, so it must honor `_top` and `<base target>` itself; otherwise a
// creative's "open in the page" link would only navigate the creative frame.
function effectiveTarget(anchor: AnchorLike): string {
  if (anchor.hasAttribute('target')) {
    return normalizeTarget(anchor.getAttribute('target') ?? '');
  }
  if (typeof document !== 'undefined' && typeof document.querySelector === 'function') {
    const base = document.querySelector('base[target]');
    if (base) return normalizeTarget(base.getAttribute('target') ?? '');
  }
  return '_self';
}

// Send the user to the resolved URL while respecting middle clicks and targets.
// Root-relative URLs are absolutized against the pinned trusted base first: in
// the sandboxed srcdoc iframe there is no usable document URL for the
// navigation APIs to resolve them against.
//
// A middle click always opens a new tab, whatever the anchor or `<base>`
// target says: `window.open(url, '_top', 'noopener')` resolves the `_top`
// keyword before `noopener` and would replace the publisher's page.
//
// `_top`, `_parent` and named targets use `window.open(url, target)` without
// `noopener`. A sandbox that forbids the navigation makes it return `null`; the
// `window.top.location` and `window.parent.location` setters would throw
// instead. A failure is logged and never rethrown, so the caller's fallback
// cannot navigate a second time.
//
// A named target honors the anchor's `rel="noopener"` or `rel="noreferrer"`
// as a native navigation would, so the opened page gets no `window.opener`.
// `window.open` then always returns `null`, which is not a failure.
function navigate(a: AnchorLike, url: string, isMiddle: boolean): void {
  const resolved = resolveSafeNavigationUrl(url);
  if (!resolved) return;
  const target = isMiddle ? '_blank' : effectiveTarget(a);
  try {
    // An over-long recovery URL would be rejected by the platform before the
    // handler runs, losing the click entirely. Carry it in a form body instead.
    if (
      !isMiddle &&
      resolved.length > MAX_REBUILD_URL_LENGTH &&
      resolved.includes(REBUILD_PATH) &&
      submitRebuildNavigation(resolved, target, relSeversOpener(a))
    ) {
      return;
    }
    if (target === '' || target === '_self') {
      location.href = resolved;
    } else if (target === '_blank') {
      window.open(resolved, '_blank', 'noopener,noreferrer');
    } else if (opensAuxiliaryContext(target) && relSeversOpener(a)) {
      window.open(resolved, target, 'noopener,noreferrer');
    } else if (!window.open(resolved, target)) {
      log.warn('tsjs-creative:click: navigation to target was blocked', target);
    }
  } catch (err) {
    log.warn('tsjs-creative:click: navigation failed', err);
  }
}

// Persist a rebuilt click onto the anchor. `href` always takes the new value,
// but `data-tsclick` — the canonical signed click that future mutation diffs
// compare against — is only updated when the value is itself a signed
// /first-party/click URL. Writing the GET proxy-rebuild fallback there would
// make every later canonicalization fail and lose subsequent mutations.
function persistRebuiltClick(anchor: AnchorLike, finalUrl: string): void {
  // Persist the validated, absolutized URL — never the raw input. Beyond
  // enforcing the http(s) allowlist, an absolute URL keeps the anchor's
  // default navigation working inside the srcdoc iframe, where a relative
  // href would resolve against about:srcdoc.
  const resolved = resolveSafeNavigationUrl(finalUrl);
  if (!resolved) return;
  if (canonFromFirstPartyClick(resolved)) {
    pendingRebuilds.delete(anchor);
  } else {
    // Not a signed click (the GET rebuild fallback): remember it so a later
    // click navigates this repaired URL rather than the canonical original.
    pendingRebuilds.set(anchor, resolved);
  }
  // Writing an unchanged value still emits a mutation record, which would wake
  // the observer, recompute the same URL, and write again forever.
  if (anchor.getAttribute('href') === resolved) return;
  try {
    const el = anchor as Element;
    if (canonFromFirstPartyClick(resolved)) {
      // The server accepts absolute and legacy relative clicks. Keep the
      // rebuilt authority so later navigation cannot switch to the document
      // or stamped origin when it differs from the public endpoint.
      el.setAttribute('data-tsclick', resolved);
    }
    el.setAttribute('href', resolved);
  } catch (err) {
    log.debug('tsjs-creative:click: failed to persist rebuilt href', err);
  }
}

// Give the creative one microtask to finish mutations before we lock in the href.
async function rebuildIfNeeded(anchor: AnchorLike, tsClickStr: string): Promise<string> {
  let finalUrl = await computeFinalUrl(anchor, tsClickStr);
  if (finalUrl === tsClickStr) {
    await delay();
    finalUrl = await computeFinalUrl(anchor, tsClickStr);
  }
  return finalUrl;
}

// Gate navigation until the click has been re-signed (or confirmed unchanged).
async function guardNavigation(
  anchor: AnchorLike,
  tsClickStr: string,
  isMiddle: boolean
): Promise<void> {
  const finalUrl = await rebuildIfNeeded(anchor, tsClickStr);
  if (finalUrl && finalUrl !== tsClickStr) {
    persistRebuiltClick(anchor, finalUrl);
  }
  navigate(anchor, finalUrl || tsClickStr, isMiddle);
}

// Entry point for click/auxclick handlers: prevent default and queue guarded nav.
function handleGuardedClick(ev: Event, isMiddle: boolean): void {
  const anchor = closestAnchor(ev.target);
  if (!anchor) return;

  const tsClickStr = anchor.getAttribute('data-tsclick') || '';
  if (!tsClickStr) return;

  ev.preventDefault();

  const runNavigation = () => {
    void guardNavigation(anchor, tsClickStr, isMiddle).catch((err) => {
      log.warn('tsjs-creative:click: failed to compute final URL', err);
      navigate(anchor, tsClickStr, isMiddle);
    });
  };

  queueTask(runNavigation);
}

// Observe href/data-tsclick mutations and repair anchors that third parties touch.
function monitorAnchorMutations(): void {
  if (typeof document === 'undefined' || typeof MutationObserver === 'undefined') return;

  const schedule = createMutationScheduler<AnchorLike>((anchor) => {
    const tsClickStr = anchor.getAttribute('data-tsclick') || '';
    if (!tsClickStr) return;
    void rebuildIfNeeded(anchor, tsClickStr)
      .then((finalUrl) => {
        if (finalUrl && finalUrl !== tsClickStr) {
          persistRebuiltClick(anchor, finalUrl);
        }
      })
      .catch((err) => {
        log.warn('tsjs-creative:click: failed to repair anchor', err);
      });
  });

  const scan = () => {
    const anchors = document.querySelectorAll<AnchorLike>('a[data-tsclick], area[data-tsclick]');
    anchors.forEach((anchor) => schedule(anchor));
  };

  scan();

  const observer = new MutationObserver((records) => {
    for (const record of records) {
      if (record.type !== 'attributes') continue;
      const target = record.target;
      if (!(target instanceof Element)) continue;
      if (!target.matches('a[data-tsclick], area[data-tsclick]')) continue;
      schedule(target as AnchorLike);
    }
  });

  observer.observe(document, {
    subtree: true,
    attributes: true,
    attributeFilter: ['href', 'data-tsclick'],
  });
}

// Wire up capture-phase click handlers + mutation observers to protect clicks.
export function installClickGuard(): void {
  enableDebugFromEnv();
  log.info('tsjs-creative:click: installing click guard');

  const onClick = (ev: Event) => {
    handleGuardedClick(ev, false);
  };

  const onAuxClick = (ev: MouseEvent) => {
    if (ev.button !== 1) return;
    handleGuardedClick(ev, true);
  };

  document.addEventListener('click', onClick, true);
  document.addEventListener('auxclick', onAuxClick as EventListener, true);

  monitorAnchorMutations();
}
