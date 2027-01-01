import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import {
  installGptGuard,
  isGuardInstalled,
  resetGuardState,
} from '../../../src/integrations/gpt/script_guard';

describe('GPT script guard', () => {
  let originalDocumentWrite: typeof document.write;
  let originalDocumentWriteln: typeof document.writeln;
  let originalSetAttribute: typeof HTMLScriptElement.prototype.setAttribute;
  let originalCreateElement: typeof document.createElement;
  let originalAppendChild: typeof Element.prototype.appendChild;
  let originalInsertBefore: typeof Element.prototype.insertBefore;

  beforeEach(() => {
    resetGuardState();
    originalDocumentWrite = document.write;
    originalDocumentWriteln = document.writeln;
    originalSetAttribute = HTMLScriptElement.prototype.setAttribute;
    originalCreateElement = document.createElement;
    originalAppendChild = Element.prototype.appendChild;
    originalInsertBefore = Element.prototype.insertBefore;
  });

  afterEach(() => {
    resetGuardState();
    document.write = originalDocumentWrite;
    document.writeln = originalDocumentWriteln;
    HTMLScriptElement.prototype.setAttribute = originalSetAttribute;
    document.createElement = originalCreateElement;
  });

  it('restores patched globals on reset', () => {
    installGptGuard();
    expect(isGuardInstalled()).toBe(true);
    expect(document.write).not.toBe(originalDocumentWrite);
    expect(document.writeln).not.toBe(originalDocumentWriteln);
    expect(HTMLScriptElement.prototype.setAttribute).not.toBe(originalSetAttribute);
    expect(document.createElement).not.toBe(originalCreateElement);
    expect(Element.prototype.appendChild).not.toBe(originalAppendChild);
    expect(Element.prototype.insertBefore).not.toBe(originalInsertBefore);

    resetGuardState();

    expect(isGuardInstalled()).toBe(false);
    expect(document.write).toBe(originalDocumentWrite);
    expect(document.writeln).toBe(originalDocumentWriteln);
    expect(HTMLScriptElement.prototype.setAttribute).toBe(originalSetAttribute);
    expect(document.createElement).toBe(originalCreateElement);
    expect(Element.prototype.appendChild).toBe(originalAppendChild);
    expect(Element.prototype.insertBefore).toBe(originalInsertBefore);
  });

  it('reinstalls without recursive document.write calls', () => {
    installGptGuard();
    resetGuardState();
    installGptGuard();

    expect(() => {
      document.write('<script src="https://example.com/loader.js"></script>');
    }).not.toThrow();
  });

  it('rewrites through instance patch when src descriptor install is unavailable', () => {
    const nativeGetOwnPropertyDescriptor = Object.getOwnPropertyDescriptor;
    const descriptorSpy = vi
      .spyOn(Object, 'getOwnPropertyDescriptor')
      .mockImplementation(
        (target: object, property: PropertyKey): PropertyDescriptor | undefined => {
          if (target === HTMLScriptElement.prototype && property === 'src') {
            return undefined;
          }
          return nativeGetOwnPropertyDescriptor(target, property);
        }
      );

    try {
      installGptGuard();

      const script = document.createElement('script');
      script.src =
        'https://securepubads.g.doubleclick.net/pagead/managed/js/gpt/m202603020101/pubads_impl.js';

      expect(script.getAttribute('src')).toContain(
        '/integrations/gpt/pagead/managed/js/gpt/m202603020101/pubads_impl.js'
      );
    } finally {
      descriptorSpy.mockRestore();
    }
  });

  it('does not rewrite URLs that only mention GPT domains in query text', () => {
    installGptGuard();

    const container = document.createElement('div');
    const script = document.createElement('script');
    const originalUrl =
      'https://cdn.example.com/loader.js?ref=securepubads.g.doubleclick.net/tag/js/gpt.js';

    script.src = originalUrl;
    container.appendChild(script);

    expect(script.src).toBe(originalUrl);
  });

  it('rewrites GPT URLs by hostname', () => {
    installGptGuard();

    const container = document.createElement('div');
    const script = document.createElement('script');

    script.src =
      'https://securepubads.g.doubleclick.net/pagead/managed/js/gpt/m202603020101/pubads_impl.js?foo=bar';
    container.appendChild(script);

    expect(script.src).toContain(window.location.host);
    expect(script.src).toContain(
      '/integrations/gpt/pagead/managed/js/gpt/m202603020101/pubads_impl.js?foo=bar'
    );
  });

  const gptHost = 'securepubads.g.doubleclick.net';
  const currentPath = '/pagead/managed/js/gpt/current/pubads_impl.js';

  it('rewrites GPT scripts and passes unrelated URLs through in document.write and writeln', () => {
    const nativeWrites = {
      write: vi.fn<(...args: string[]) => void>(),
      writeln: vi.fn<(...args: string[]) => void>(),
    };
    document.write = nativeWrites.write;
    document.writeln = nativeWrites.writeln;
    installGptGuard();

    const versionedPath = '/pagead/managed/js/gpt/m202603020101/pubads_impl.js?foo=bar';
    const currentUrl = `https://${gptHost}${currentPath}`;
    const currentHtml = `<script src="${currentUrl}"></script>`;
    const rewrittenCurrent = [window.location.host, `/integrations/gpt${currentPath}`];
    const cases = [
      {
        label: 'hostname and query',
        method: 'write',
        html: `<script src="https://${gptHost}${versionedPath}"></script>`,
        contains: [window.location.host, `/integrations/gpt${versionedPath}`],
      },
      {
        label: 'GPT hostname only in the query',
        method: 'write',
        html: `<script src="https://cdn.example.com/loader.js?ref=${gptHost}/tag/js/gpt.js"></script>`,
        unchanged: true,
      },
      {
        label: 'single-quoted src',
        method: 'write',
        html: `<script src='${currentUrl}'></script>`,
        contains: rewrittenCurrent,
        excludesGptHost: true,
      },
      {
        label: 'whitespace around src assignment',
        method: 'write',
        html: `<script  src  =  "${currentUrl}" ></script>`,
        contains: rewrittenCurrent,
        excludesGptHost: true,
      },
      {
        label: 'multiple scripts',
        method: 'write',
        html:
          `<script src="https://${gptHost}/pagead/a.js"></script>` +
          `<script src="https://${gptHost}/pagead/b.js"></script>`,
        contains: ['/integrations/gpt/pagead/a.js', '/integrations/gpt/pagead/b.js'],
        excludesGptHost: true,
      },
      {
        label: 'writeln',
        method: 'writeln',
        html: currentHtml,
        contains: rewrittenCurrent,
        excludesGptHost: true,
      },
      {
        label: 'unrelated script',
        method: 'write',
        html: '<script src="https://example.com/tracker.js"></script>',
        unchanged: true,
      },
      {
        label: 'protocol-relative URL',
        method: 'write',
        html: `<script src="//${gptHost}${currentPath}"></script>`,
        contains: rewrittenCurrent,
        excludesGptHost: true,
      },
      {
        label: 'HTML-escaped query',
        method: 'write',
        html: `<script src="${currentUrl}?x=1&amp;y=2"></script>`,
        contains: rewrittenCurrent,
        excludesGptHost: true,
      },
    ] as const;

    for (const row of cases) {
      const { html, label, method } = row;
      const nativeWrite = nativeWrites[method];
      nativeWrite.mockClear();
      document[method](html);

      expect(nativeWrite, label).toHaveBeenCalledTimes(1);
      if ('unchanged' in row) {
        expect(nativeWrite, label).toHaveBeenCalledWith(html);
      } else {
        const [writtenHtml] = nativeWrite.mock.calls[0] ?? [];
        for (const fragment of row.contains) {
          expect(writtenHtml, label).toContain(fragment);
        }
        if ('excludesGptHost' in row) {
          expect(writtenHtml, label).not.toContain(gptHost);
        }
      }
    }
  });

  it('changes only GPT sources in a table fragment, including encoded and mixed-case hosts', () => {
    const nativeWrite = vi.fn<typeof document.write>();
    document.write = nativeWrite;
    installGptGuard();

    const encoded = gptHost.replace('.', '&#46;');
    const prefix = "<td class='slot'>Publisher</td><!-- keep -->";
    const proxy = `${window.location.origin}/integrations/gpt`;
    document.write(
      prefix +
        `<SCRIPT SRC='https://${encoded}/a.js?x=1&amp;y=2'async></SCRIPT>` +
        `<script src=//${gptHost.toUpperCase()}/b.js></script>`
    );

    expect(nativeWrite).toHaveBeenCalledWith(
      prefix +
        `<SCRIPT SRC="${proxy}/a.js?x=1&amp;y=2"async></SCRIPT>` +
        `<script src="${proxy}/b.js"></script>`
    );
  });

  it('uses the first base href across writeln arguments without changing the live document', () => {
    const nativeWriteln = vi.fn<typeof document.writeln>();
    document.writeln = nativeWriteln;
    installGptGuard();

    const initialBase = document.baseURI;
    const base = `<base target="_blank"><base href="//${gptHost}/tag/"><base href="/">`;
    const relative = '<script src="js/gpt.js?x=1&amp;y=2#part"></script>';
    document.writeln(relative, base, relative);
    document.writeln(relative);

    expect(nativeWriteln.mock.calls).toEqual([
      [
        relative,
        base,
        `<script src="${window.location.origin}/integrations/gpt/tag/js/gpt.js?x=1&amp;y=2#part"></script>`,
      ],
      [relative],
    ]);
    expect(document.baseURI).toBe(initialBase);
  });

  it('leaves uncertain relative sources to the parser across writeln arguments', () => {
    const nativeWriteln = vi.fn<typeof document.writeln>();
    document.writeln = nativeWriteln;
    installGptGuard();

    const base = `<base href="https://${gptHost}/tag/">`;
    const change = "<script>document.querySelector('base').remove()</script>";
    const relative = '<script src="app.js"></script>';
    const explicit = `<script src="//${gptHost}/tag/js/gpt.js"></script>`;
    document.writeln(base, change, relative, explicit);
    document.writeln(base, relative);

    const proxy = `${window.location.origin}/integrations/gpt/tag`;
    expect(nativeWriteln.mock.calls).toEqual([
      [base, change, relative, `<script src="${proxy}/js/gpt.js"></script>`],
      [base, `<script src="${proxy}/app.js"></script>`],
    ]);
  });

  it.each(['missing', 'rejecting'])('preserves ordinary writes with a %s DOMParser', (mode) => {
    const nativeWrite = vi.fn<typeof document.write>();
    document.write = nativeWrite;
    const parseFromString = vi.fn(() => {
      throw new TypeError('parser rejected');
    });
    vi.stubGlobal(
      'DOMParser',
      mode === 'missing'
        ? undefined
        : class {
            parseFromString = parseFromString;
          }
    );
    try {
      installGptGuard();
      const source = `https://${gptHost}/a.js`;
      const writes = [
        '<p>Hello, world!</p>',
        '<script src="https://example.com/tracker.js"></script>',
        `<script-panel src="${source}"></script-panel>`,
        `<!-- <script src="${source}"></script> -->`,
        `<script>const text = '<script src="${source}">';</script>`,
        `<script src="/first.js" src="${source}"></script>`,
      ];
      for (const html of writes) document.write(html);
      document.write(`<script src="${source}"></script>`);

      expect(nativeWrite.mock.calls).toEqual([
        ...writes.map((html) => [html]),
        [`<script src="${window.location.origin}/integrations/gpt/a.js"></script>`],
      ]);
      expect(parseFromString).not.toHaveBeenCalled();
    } finally {
      vi.unstubAllGlobals();
    }
  });
});
