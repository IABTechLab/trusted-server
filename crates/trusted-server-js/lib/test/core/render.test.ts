import { describe, it, expect, beforeEach, vi } from 'vitest';

describe('render', () => {
  beforeEach(() => {
    vi.resetModules();
    document.body.innerHTML = '';
  });

  it('creates a sandboxed iframe with sanitized creative HTML via srcdoc', async () => {
    const { createAdIframe, buildCreativeDocument, sanitizeCreativeHtml } =
      await import('../../src/core/render');
    const div = document.createElement('div');
    div.id = 'slotA';
    document.body.appendChild(div);

    const iframe = createAdIframe(div, { name: 'test', width: 300, height: 250 });
    const sanitization = sanitizeCreativeHtml('<span>ad</span>');

    expect(sanitization.kind).toBe('accepted');
    if (sanitization.kind !== 'accepted') {
      throw new Error('should accept safe creative markup');
    }

    iframe.srcdoc = buildCreativeDocument(sanitization.sanitizedHtml);

    expect(iframe).toBeTruthy();
    expect(iframe.srcdoc).toContain('<span>ad</span>');
    expect(div.querySelector('iframe')).toBe(iframe);
    const sandbox = iframe.getAttribute('sandbox') ?? '';
    expect(sandbox).toContain('allow-forms');
    expect(sandbox).toContain('allow-popups');
    expect(sandbox).toContain('allow-popups-to-escape-sandbox');
    expect(sandbox).toContain('allow-top-navigation-by-user-activation');
    expect(sandbox).toContain('allow-scripts');
    // `allow-scripts` + `allow-same-origin` together defeat the sandbox: creative
    // markup would run with the publisher origin's privileges (cookies, storage,
    // same-origin fetches). Matches APS_RENDERER_SANDBOX and ADM_IFRAME_SANDBOX,
    // which already omit it.
    expect(sandbox).not.toContain('allow-same-origin');
  });

  it('stamps an immutable origin before the creative without changing its markup', async () => {
    const { buildCreativeDocument } = await import('../../src/core/render');
    const creative = '<div id="creative">$& $$ $1 $` $\'</div>';
    const documentHtml = buildCreativeDocument(creative);
    expect(documentHtml).toContain(creative);
    expect(documentHtml).toContain(`value: '${location.origin}'`);

    const parsed = new DOMParser().parseFromString(documentHtml, 'text/html');
    const stamp = parsed.querySelector('head script');
    expect(stamp?.textContent, 'document should carry the stamping script').toBeTruthy();
    const inserted = parsed.getElementById('creative')!;
    expect(
      stamp!.compareDocumentPosition(inserted) & Node.DOCUMENT_POSITION_FOLLOWING
    ).toBeTruthy();

    const host: Record<string, unknown> = {};
    new Function('window', stamp!.textContent!)(host);
    expect(Object.getOwnPropertyDescriptor(host, '__tsCreativeOrigin')).toMatchObject({
      value: location.origin,
      writable: false,
      configurable: false,
    });
    expect(Reflect.set(host, '__tsCreativeOrigin', 'https://other.example.com')).toBe(false);
    expect(host.__tsCreativeOrigin).toBe(location.origin);
  });

  it('accepts safe static markup and keeps inline styles and URI attributes', async () => {
    const { sanitizeCreativeHtml } = await import('../../src/core/render');
    const markup =
      '<div style="color: red"><a href="mailto:test@example.com">Contact</a><img src="https://example.com/ad.png" alt="ad creative"></div>';
    const sanitization = sanitizeCreativeHtml(markup);
    expect(sanitization).toMatchObject({
      kind: 'accepted',
      sanitizedHtml: markup,
      removedCount: 0,
    });
    if (sanitization.kind !== 'accepted') throw new Error('should accept static creative markup');

    const parsed = new DOMParser().parseFromString(sanitization.sanitizedHtml, 'text/html');
    expect(parsed.querySelector('div')?.getAttribute('style')).toBe('color: red');
    expect(parsed.querySelector('a')?.getAttribute('href')).toBe('mailto:test@example.com');
    expect(parsed.querySelector('img')?.getAttribute('src')).toBe('https://example.com/ad.png');
  });

  it('rejects malformed and blank creative HTML with distinct reasons', async () => {
    const { sanitizeCreativeHtml } = await import('../../src/core/render');
    const cases = [
      {
        name: 'non-string markup',
        input: { html: '<div>bad</div>' },
        reason: 'invalid-creative-html',
      },
      { name: 'whitespace', input: '   ', reason: 'empty-after-sanitize' },
    ];
    for (const { name, input, reason } of cases) {
      expect(sanitizeCreativeHtml(input), name).toMatchObject({
        kind: 'rejected',
        rejectionReason: reason,
      });
    }
  });

  it('finds a slot whose ID contains characters that are special in CSS', async () => {
    const { findSlot } = await import('../../src/core/render');
    for (const id of ['slot\\"x', 'slot\nx', 'slot\0x', 'a[0].b:c/d']) {
      const div = document.createElement('div');
      div.id = id;
      document.body.appendChild(div);

      expect(findSlot(id), JSON.stringify(id)).toBe(div);
      expect(findSlot(`#${id}`), JSON.stringify(`#${id}`)).toBe(div);
    }
  });

  it('does not return an element whose ID differs from the slot ID', async () => {
    const { findSlot } = await import('../../src/core/render');
    const cases = [
      { name: 'empty slot ID', slotId: '', elementId: '' },
      {
        name: 'replacement character in place of NUL',
        slotId: 'slot\0x',
        elementId: 'slot\ufffdx',
      },
    ];
    for (const { name, slotId, elementId } of cases) {
      const div = document.createElement('div');
      div.setAttribute('id', elementId);
      document.body.appendChild(div);

      expect(findSlot(slotId), name).toBeNull();
    }
  });
});
