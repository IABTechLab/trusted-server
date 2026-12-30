import { html as parse5Html, parseFragment } from 'parse5';

import { log } from '../../core/log';
import {
  DEFAULT_DOM_INSERTION_HANDLER_PRIORITY,
  type DomInsertionCandidate,
  registerDomInsertionHandler,
} from '../../shared/dom_insertion_dispatcher';

/**
 * GPT Script Interception Guard
 *
 * Intercepts script elements whose URLs point at Google's ad-serving domains
 * and synchronously rewrites them to the first-party proxy, preserving the
 * original path. This guard performs a *host swap*:
 *
 *   securepubads.g.doubleclick.net/pagead/managed/js/gpt/…/pubads_impl.js
 *   → publisher.com/integrations/gpt/pagead/managed/js/gpt/…/pubads_impl.js
 *
 * The server-side proxy serves script bodies verbatim, so this guard is
 * the sole mechanism that routes GPT's cascaded script loads (pubads_impl,
 * sub-modules, viewability, etc.) back through the first-party proxy.
 *
 * ## Interception layers
 *
 * 1. **`document.write` / `document.writeln`** — GPT's primary loading
 *    mechanism. When gpt.js loads synchronously it uses `document.write`
 *    to inject `<script src="...pubads_impl.js">` directly into the
 *    HTML parser stream. We intercept these calls and rewrite GPT domain
 *    URLs inside the HTML string before passing it to the native method.
 * 2. **Property descriptor** on `HTMLScriptElement.prototype.src` — catches
 *    `script.src = url` (the async fallback path GPT uses when
 *    `document.write` is unavailable).
 * 3. **`setAttribute` patch** on `HTMLScriptElement.prototype` — catches
 *    `script.setAttribute('src', url)`.
 * 4. **`document.createElement` patch** — tags every newly created
 *    `<script>` element with a per-instance `src` descriptor as a
 *    fallback when the prototype descriptor cannot be installed.
 * 5. **Shared DOM insertion dispatcher** — catches scripts and
 *    `<link rel="preload">` elements at insertion time without stacking
 *    multiple prototype wrappers across integrations.
 * 6. **`MutationObserver`** — catches elements added to the DOM via
 *    `innerHTML`, `.append()`, etc., or attribute mutations on existing
 *    elements.
 */

const LOG_PREFIX = 'GPT guard';

/** The Google ad-serving domain whose scripts should be proxied. */
const GPT_DOMAIN = 'securepubads.g.doubleclick.net';

/** Integration route prefix on the first-party domain. */
const PROXY_PREFIX = '/integrations/gpt';

// ---------------------------------------------------------------------------
// URL helpers
// ---------------------------------------------------------------------------

/**
 * Parse a URL string into a URL object, supporting protocol-relative URLs.
 */
function parseUrl(url: string, base?: string): URL | undefined {
  if (!url) return undefined;

  try {
    if (typeof window !== 'undefined') {
      return new URL(url, base ?? window.location.href);
    }
    return new URL(url);
  } catch {
    if (!url.startsWith('//')) {
      return undefined;
    }

    try {
      return new URL(`https:${url}`);
    } catch {
      return undefined;
    }
  }
}

/**
 * Rewrite a GPT URL to the first-party proxy, preserving the path.
 *
 * ```
 * https://securepubads.g.doubleclick.net/pagead/managed/…
 * → https://publisher.com/integrations/gpt/pagead/managed/…
 * ```
 */
function rewriteUrl(parsed: URL): string {
  const protocol = window.location.protocol === 'https:' ? 'https' : 'http';
  const host = window.location.host;
  return `${protocol}://${host}${PROXY_PREFIX}${parsed.pathname}${parsed.search}${parsed.hash}`;
}

// ---------------------------------------------------------------------------
// Native references (captured once at install time)
// ---------------------------------------------------------------------------

let nativeDocWrite: ((this: Document, ...args: string[]) => void) | undefined;
let nativeDocWriteln: ((this: Document, ...args: string[]) => void) | undefined;
let nativeSrcSet: ((this: HTMLScriptElement, value: string) => void) | undefined;
let nativeSrcGet: ((this: HTMLScriptElement) => string) | undefined;
let nativeSrcDescriptor: PropertyDescriptor | undefined;
let nativeSetAttribute: typeof HTMLScriptElement.prototype.setAttribute | undefined;
let nativeCreateElement: typeof document.createElement | undefined;
let mutationObserver: MutationObserver | undefined;
let unregisterDomInsertionHandler: (() => void) | undefined;

// ---------------------------------------------------------------------------
// Tracking — prevent double-rewriting
// ---------------------------------------------------------------------------

/** Elements whose src we've already rewritten. Value is the rewritten URL. */
let rewritten = new WeakMap<HTMLScriptElement | HTMLLinkElement, string>();

function alreadyRewritten(element: HTMLScriptElement | HTMLLinkElement, url: string): boolean {
  return rewritten.get(element) === url;
}

// ---------------------------------------------------------------------------
// Core rewrite logic
// ---------------------------------------------------------------------------

/**
 * Apply a rewritten URL to a script element using the native setter,
 * bypassing our property descriptor.
 */
function applySrc(element: HTMLScriptElement, url: string): void {
  if (nativeSrcSet) {
    nativeSrcSet.call(element, url);
  } else if (nativeSetAttribute) {
    nativeSetAttribute.call(element, 'src', url);
  } else {
    element.setAttribute('src', url);
  }
}

/**
 * If the URL is a GPT domain URL, rewrite it. Returns the (possibly
 * rewritten) URL and whether a rewrite was performed.
 */
function maybeRewrite(url: string, base?: string): { url: string; didRewrite: boolean } {
  const parsed = parseUrl(url, base);
  if (!parsed || parsed.hostname.toLowerCase() !== GPT_DOMAIN || typeof window === 'undefined') {
    return { url, didRewrite: false };
  }
  return { url: rewriteUrl(parsed), didRewrite: true };
}

/**
 * Attempt to rewrite a script element's src if it points at a GPT domain.
 */
function rewriteScriptSrc(element: HTMLScriptElement, rawUrl: string): boolean {
  const { url: finalUrl, didRewrite } = maybeRewrite(rawUrl);
  if (!didRewrite || alreadyRewritten(element, finalUrl)) {
    return false;
  }

  log.info(`${LOG_PREFIX}: rewriting script src`, { original: rawUrl, rewritten: finalUrl });
  rewritten.set(element, finalUrl);
  applySrc(element, finalUrl);
  return true;
}

/**
 * Attempt to rewrite a link element's href if it's a preload/prefetch for
 * a GPT-domain script.
 */
function rewriteLinkHref(
  element: HTMLLinkElement,
  href = element.href || element.getAttribute('href') || '',
  rel = element.getAttribute('rel')
): boolean {
  if (rel !== 'preload' && rel !== 'prefetch') return false;
  if (element.getAttribute('as') !== 'script') return false;

  const { url: finalUrl, didRewrite } = maybeRewrite(href);
  if (!didRewrite || alreadyRewritten(element, finalUrl)) return false;

  log.info(`${LOG_PREFIX}: rewriting ${rel} link`, { original: href, rewritten: finalUrl });
  rewritten.set(element, finalUrl);
  element.href = finalUrl;
  return true;
}

// ---------------------------------------------------------------------------
// Layer 1: document.write / document.writeln interception
// ---------------------------------------------------------------------------

/**
 * Inspect complete script tags within one write argument. Parsing a fragment
 * in JS avoids a second Trusted Types sink. Keep the publisher's original
 * bytes outside the matched values, since only the live parser knows the
 * surrounding context (for example, an open table row).
 */
function writeTargets(html: string) {
  const { childNodes } = parseFragment(html, { sourceCodeLocationInfo: true });
  const pending = [...childNodes];
  const targets: (
    | { tag: 'base' | 'script'; start: number; value: string }
    | { tag: 'inline'; start: number }
    | { tag: 'policy'; start: number }
  )[] = [];
  while (pending.length) {
    const node = pending.pop();
    if (!node || !('tagName' in node)) continue;
    for (const child of node.childNodes) pending.push(child);
    const tag = node.tagName;
    const start = node.sourceCodeLocation?.startOffset;
    if (start === undefined) continue;
    if (tag === 'meta' && node.namespaceURI === parse5Html.NS.HTML) {
      const directive = node.attrs.find((attr) => attr.name === 'http-equiv');
      const content = node.attrs.find((attr) => attr.name === 'content');
      if (
        directive?.value.toLowerCase() === 'content-security-policy' &&
        /(?:^|[;,])\s*base-uri(?:\s|[;,]|$)/i.test(content?.value ?? '')
      ) {
        targets.push({ tag: 'policy', start });
      }
      continue;
    }
    if (tag !== 'script' && tag !== 'base') continue;
    if (tag === 'base' && node.namespaceURI !== parse5Html.NS.HTML) continue;

    const name = tag === 'base' ? 'href' : 'src';
    const attr = node.attrs.find((attr) => attr.name === name);
    const location = node.sourceCodeLocation?.attrs?.[name];
    if (attr && location) {
      targets.push({ tag, start: location.startOffset, value: attr.value });
    } else if (tag === 'script' && !attr && node.childNodes.length) {
      // Data blocks are inert and modules run after parsing. Only classic
      // inline scripts can change the base before the parser continues.
      const type = node.attrs.find((attr) => attr.name === 'type')?.value.trim();
      if (
        !type ||
        /^(?:text|application)\/(?:x-)?(?:java|ecma|live|j)script(?:1\.[0-5])?$/i.test(type)
      ) {
        targets.push({ tag: 'inline', start });
      }
    }
  }
  // The HTML parser can move elements out of source order around tables.
  return targets.sort((a, b) => a.start - b.start);
}

/** Resolve a written base under the document's URL and CSP without changing the live DOM. */
function writtenBase(doc: Document, href: string): string {
  const copy = doc.cloneNode(false) as Document;
  const base = copy.createElement('base');
  base.href = href;
  copy.appendChild(base);
  return copy.baseURI;
}

function rewriteWriteArgs(doc: Document, args: string[]): string[] {
  // A write after parsing implicitly opens a new document, dropping the old base.
  const loading = doc.readyState === 'loading';
  let base = loading ? doc.baseURI : doc.URL;
  let canSetBase = true;
  return args.map((html) => {
    if (typeof html !== 'string' || !/<(?:script|base|meta)[\t\n\f\r />]/i.test(html)) return html;

    let result = '';
    let offset = 0;
    for (const target of writeTargets(html)) {
      if (target.tag === 'inline' || target.tag === 'policy') {
        // Inline code can change the live base. A written CSP can block later
        // bases, but the detached copy only knows the document's current policy.
        if (target.tag === 'inline') base = doc.URL;
        canSetBase = false;
        continue;
      }
      if (target.tag === 'base') {
        // Only the first base with an href applies, including across arguments.
        if (canSetBase && !(loading && doc.querySelector('base[href]'))) {
          base = writtenBase(doc, target.value);
        }
        canSetBase = false;
        continue;
      }
      const { url, didRewrite } = maybeRewrite(target.value, base);
      if (!didRewrite) continue;

      // parse5 can end the range at the attribute name if the next attribute
      // immediately follows a quote. Read the value at the known src offset.
      const assignment = /src[\t\n\f\r ]*=[\t\n\f\r ]*("[^"]*"|'[^']*'|[^\t\n\f\r >]+)/iy;
      assignment.lastIndex = target.start;
      const match = assignment.exec(html);
      if (!match) continue;
      const end = assignment.lastIndex;
      const value = url.replace(/&/g, '&amp;').replace(/"/g, '&quot;');
      result += html.slice(offset, end - match[1].length) + `"${value}"`;
      offset = end;
    }
    return offset ? result + html.slice(offset) : html;
  });
}

function installDocumentWritePatch(): void {
  if (typeof document === 'undefined') return;

  nativeDocWrite = document.write;
  nativeDocWriteln = document.writeln;

  document.write = function patchedWrite(this: Document, ...args: string[]): void {
    const rewrittenArgs = rewriteWriteArgs(this, args);
    nativeDocWrite!.apply(this, rewrittenArgs);
  };

  document.writeln = function patchedWriteln(this: Document, ...args: string[]): void {
    const rewrittenArgs = rewriteWriteArgs(this, args);
    nativeDocWriteln!.apply(this, rewrittenArgs);
  };

  log.info(`${LOG_PREFIX}: document.write/writeln patch installed`);
}

// ---------------------------------------------------------------------------
// Layer 2: Property descriptor on HTMLScriptElement.prototype.src
// ---------------------------------------------------------------------------

function installSrcDescriptor(): boolean {
  if (typeof HTMLScriptElement === 'undefined') return false;

  const descriptor = Object.getOwnPropertyDescriptor(HTMLScriptElement.prototype, 'src');
  if (!descriptor || typeof descriptor.set !== 'function') {
    log.debug(`${LOG_PREFIX}: HTMLScriptElement.prototype.src has no setter, skipping descriptor`);
    return false;
  }
  if (descriptor.configurable === false) {
    log.debug(`${LOG_PREFIX}: HTMLScriptElement.prototype.src is not configurable`);
    return false;
  }

  nativeSrcDescriptor = descriptor;
  nativeSrcSet = descriptor.set;
  nativeSrcGet = typeof descriptor.get === 'function' ? descriptor.get : undefined;

  try {
    Object.defineProperty(HTMLScriptElement.prototype, 'src', {
      configurable: true,
      enumerable: descriptor.enumerable ?? true,
      get(this: HTMLScriptElement): string {
        if (nativeSrcGet) {
          return nativeSrcGet.call(this);
        }
        return this.getAttribute('src') ?? '';
      },
      set(this: HTMLScriptElement, value: string) {
        const raw = String(value ?? '');
        const { url: finalUrl, didRewrite } = maybeRewrite(raw);
        if (didRewrite && !alreadyRewritten(this, finalUrl)) {
          log.info(`${LOG_PREFIX}: intercepted src setter`, { original: raw, rewritten: finalUrl });
          rewritten.set(this, finalUrl);
          applySrc(this, finalUrl);
        } else {
          applySrc(this, raw);
        }
      },
    });
    log.info(`${LOG_PREFIX}: src property descriptor installed`);
    return true;
  } catch (err) {
    log.debug(`${LOG_PREFIX}: failed to install src descriptor`, err);
    return false;
  }
}

// ---------------------------------------------------------------------------
// Layer 3: setAttribute patch on HTMLScriptElement.prototype
// ---------------------------------------------------------------------------

// Track instance-level src patching to avoid redundant work.
let instancePatched = new WeakSet<HTMLScriptElement>();

/**
 * Install a per-instance `src` property descriptor on a script element.
 * Used as a fallback when the prototype-level descriptor cannot be
 * installed, or as belt-and-suspenders from `document.createElement`.
 */
function ensureInstancePatched(element: HTMLScriptElement): void {
  if (instancePatched.has(element)) return;
  instancePatched.add(element);

  try {
    Object.defineProperty(element, 'src', {
      configurable: true,
      enumerable: true,
      get(this: HTMLScriptElement): string {
        if (nativeSrcGet) {
          return nativeSrcGet.call(this);
        }
        return this.getAttribute('src') ?? '';
      },
      set(this: HTMLScriptElement, value: string) {
        const raw = String(value ?? '');
        const { url: finalUrl, didRewrite } = maybeRewrite(raw);
        if (didRewrite && !alreadyRewritten(this, finalUrl)) {
          log.info(`${LOG_PREFIX}: intercepted instance src setter`, {
            original: raw,
            rewritten: finalUrl,
          });
          rewritten.set(this, finalUrl);
          applySrc(this, finalUrl);
        } else {
          applySrc(this, raw);
        }
      },
    });
  } catch {
    // Instance-level defineProperty can fail in some environments.
  }
}

function installSetAttributePatch(): void {
  if (typeof HTMLScriptElement === 'undefined') return;

  nativeSetAttribute = HTMLScriptElement.prototype.setAttribute;

  HTMLScriptElement.prototype.setAttribute = function patchedSetAttribute(
    this: HTMLScriptElement,
    name: string,
    value: string
  ): void {
    if (typeof name === 'string' && name.toLowerCase() === 'src') {
      const raw = String(value ?? '');
      const { url: finalUrl, didRewrite } = maybeRewrite(raw);
      if (didRewrite && !alreadyRewritten(this, finalUrl)) {
        log.info(`${LOG_PREFIX}: intercepted setAttribute('src')`, {
          original: raw,
          rewritten: finalUrl,
        });
        rewritten.set(this, finalUrl);
        nativeSetAttribute!.call(this, name, finalUrl);
        return;
      }
    }
    nativeSetAttribute!.call(this, name, value);
  };

  log.info(`${LOG_PREFIX}: setAttribute patch installed`);
}

// ---------------------------------------------------------------------------
// Layer 4: document.createElement patch
// ---------------------------------------------------------------------------

/**
 * Patch `document.createElement` so that every newly created `<script>`
 * element gets a per-instance `src` descriptor. This ensures coverage
 * even if the prototype-level descriptor failed to install.
 */
function installCreateElementPatch(): void {
  if (typeof document === 'undefined') return;

  nativeCreateElement = document.createElement;

  document.createElement = function patchedCreateElement(
    this: Document,
    tagName: string,
    options?: ElementCreationOptions
  ): HTMLElement {
    const el = nativeCreateElement!.call(this, tagName, options);
    if (typeof tagName === 'string' && tagName.toLowerCase() === 'script') {
      ensureInstancePatched(el as HTMLScriptElement);
    }
    return el;
  } as typeof document.createElement;

  log.info(`${LOG_PREFIX}: document.createElement patch installed`);
}

// ---------------------------------------------------------------------------
// Layer 5: shared DOM insertion dispatcher
// ---------------------------------------------------------------------------

/**
 * Check a node at insertion time and rewrite if it's a GPT script or
 * preload link.
 */
function checkNodeAtInsertion(candidate: DomInsertionCandidate): boolean {
  if (candidate.kind === 'script') {
    return rewriteScriptSrc(candidate.element, candidate.url);
  }

  return rewriteLinkHref(candidate.element, candidate.url, candidate.rel);
}

function installDomInsertionDispatcher(): void {
  if (typeof Element === 'undefined') return;

  unregisterDomInsertionHandler = registerDomInsertionHandler({
    handle: checkNodeAtInsertion,
    id: 'gpt',
    priority: DEFAULT_DOM_INSERTION_HANDLER_PRIORITY,
  });

  log.info(`${LOG_PREFIX}: DOM insertion dispatcher registered`);
}

// ---------------------------------------------------------------------------
// Layer 6: MutationObserver
// ---------------------------------------------------------------------------

function installMutationObserver(): void {
  if (typeof document === 'undefined' || typeof MutationObserver === 'undefined') return;

  mutationObserver?.disconnect();
  mutationObserver = new MutationObserver((records) => {
    for (const record of records) {
      // Attribute mutation on an existing script element.
      if (record.type === 'attributes' && record.attributeName === 'src') {
        const target = record.target;
        if (target instanceof HTMLScriptElement) {
          const src = target.src || target.getAttribute('src') || '';
          if (src) rewriteScriptSrc(target, src);
        }
        continue;
      }

      // New nodes added to the DOM (catches innerHTML, document.write, .append(), etc.)
      if (record.type === 'childList') {
        record.addedNodes.forEach((node) => {
          if (node instanceof HTMLScriptElement) {
            const src = node.src || node.getAttribute('src') || '';
            if (src) rewriteScriptSrc(node, src);
            return;
          }
          if (node instanceof HTMLLinkElement) {
            rewriteLinkHref(node);
            return;
          }
          // Check children of container nodes (e.g. innerHTML sets a subtree).
          if (node instanceof Element) {
            node.querySelectorAll<HTMLScriptElement>('script[src]').forEach((script) => {
              const src = script.src || script.getAttribute('src') || '';
              if (src) rewriteScriptSrc(script, src);
            });
            node
              .querySelectorAll<HTMLLinkElement>('link[rel="preload"][as="script"]')
              .forEach((link) => rewriteLinkHref(link));
          }
        });
      }
    }
  });

  mutationObserver.observe(document, {
    subtree: true,
    childList: true,
    attributes: true,
    attributeFilter: ['src'],
  });

  log.info(`${LOG_PREFIX}: mutation observer active`);
}

// ---------------------------------------------------------------------------
// Guard lifecycle
// ---------------------------------------------------------------------------

let installed = false;

/**
 * Install the GPT guard.
 *
 * Sets up six interception layers (document.write, property descriptor,
 * setAttribute, createElement, DOM insertion, MutationObserver) to catch
 * GPT script URLs regardless of how they are set or inserted.
 */
export function installGptGuard(): void {
  if (installed) {
    log.debug(`${LOG_PREFIX}: already installed, skipping`);
    return;
  }

  if (typeof window === 'undefined') {
    log.debug(`${LOG_PREFIX}: not in browser environment, skipping`);
    return;
  }

  log.info(`${LOG_PREFIX}: installing interception for Google ad scripts`);

  // Layer 1: intercept document.write('<script src="...">') — GPT's primary path
  installDocumentWritePatch();

  // Layer 2: intercept .src = "..." on any HTMLScriptElement
  installSrcDescriptor();

  // Layer 3: intercept .setAttribute('src', "...")
  installSetAttributePatch();

  // Layer 4: intercept document.createElement('script') for instance-level patching
  installCreateElementPatch();

  // Layer 5: intercept appendChild / insertBefore (scripts + link preloads)
  installDomInsertionDispatcher();

  // Layer 6: catch anything else via MutationObserver
  installMutationObserver();

  installed = true;
  log.info(`${LOG_PREFIX}: all interception layers installed`);
}

/**
 * Check if the guard is currently installed.
 */
export function isGuardInstalled(): boolean {
  return installed;
}

/**
 * Reset the guard installation state (primarily for testing).
 */
export function resetGuardState(): void {
  mutationObserver?.disconnect();
  mutationObserver = undefined;

  if (typeof document !== 'undefined') {
    if (nativeDocWrite) {
      document.write = nativeDocWrite;
    }
    if (nativeDocWriteln) {
      document.writeln = nativeDocWriteln;
    }
    if (nativeCreateElement) {
      document.createElement = nativeCreateElement;
    }
  }

  if (typeof HTMLScriptElement !== 'undefined') {
    if (nativeSetAttribute) {
      HTMLScriptElement.prototype.setAttribute = nativeSetAttribute;
    }
    if (nativeSrcDescriptor) {
      try {
        Object.defineProperty(HTMLScriptElement.prototype, 'src', nativeSrcDescriptor);
      } catch {
        // Some test environments do not allow descriptor restoration.
      }
    }
  }

  if (unregisterDomInsertionHandler) {
    unregisterDomInsertionHandler();
    unregisterDomInsertionHandler = undefined;
  }

  nativeDocWrite = undefined;
  nativeDocWriteln = undefined;
  nativeSrcSet = undefined;
  nativeSrcGet = undefined;
  nativeSrcDescriptor = undefined;
  nativeSetAttribute = undefined;
  nativeCreateElement = undefined;

  rewritten = new WeakMap<HTMLScriptElement | HTMLLinkElement, string>();
  instancePatched = new WeakSet<HTMLScriptElement>();

  installed = false;
}
