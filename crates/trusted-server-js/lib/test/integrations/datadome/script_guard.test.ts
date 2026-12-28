import { afterEach, beforeEach, describe, expect, it } from 'vitest';

import {
  extractDataDomePath,
  installDataDomeGuard,
  isDataDomeSdkUrl,
  resetGuardState,
  rewriteDataDomeUrl,
} from '../../../src/integrations/datadome/script_guard';
import { insertSdkElement } from '../../helpers/sdk_insertion';

const sdk = 'https://js.datadome.co/tags.js';
const unrelatedScript = 'https://example.com/some-script.js';
const proxy = (path: string) => `${window.location.origin}/integrations/datadome${path}`;

describe('DataDome SDK URL handling', () => {
  it('classifies SDK URLs', () => {
    const cases = [
      ['https://js.datadome.co/tags.js', true],
      ['https://js.datadome.co/js/check', true],
      ['//js.datadome.co/tags.js', true],
      ['http://js.datadome.co/tags.js', true],
      ['https://JS.DATADOME.CO/tags.js', true],
      ['https://Js.DataDome.Co/tags.js', true],
      ['https://api.datadome.co/check', false], // allow-domain: api.datadome.co
      ['https://datadome.co/tags.js', false], // allow-domain: datadome.co
      ['https://example.com/tags.js', false],
      ['https://cdn.example.com/js.datadome.co.js', false],
      ['', false],
      [null as unknown as string, false],
      [undefined as unknown as string, false],
    ] as const;
    for (const [url, expected] of cases) {
      expect(isDataDomeSdkUrl(url), String(url)).toBe(expected);
    }
  });

  it('extracts the path and query', () => {
    const cases = [
      ['https://js.datadome.co/tags.js', '/tags.js'],
      ['https://js.datadome.co/js/check', '/js/check'],
      ['http://js.datadome.co/js/foo/bar', '/js/foo/bar'],
      ['//js.datadome.co/tags.js', '/tags.js'],
      ['//js.datadome.co/js/check', '/js/check'],
      ['https://js.datadome.co/tags.js?key=abc', '/tags.js?key=abc'],
      ['https://js.datadome.co/js/check?foo=bar&baz=qux', '/js/check?foo=bar&baz=qux'],
      ['https://js.datadome.co', '/'],
      ['https://js.datadome.co/', '/'],
    ] as const;
    for (const [url, expected] of cases) {
      expect(extractDataDomePath(url), String(url)).toBe(expected);
    }
  });

  it('rewrites to the publisher origin with the original path and query', () => {
    for (const path of ['/tags.js', '/js/check', '/tags.js?key=abc']) {
      expect(rewriteDataDomeUrl(`https://js.datadome.co${path}`), path).toBe(proxy(path));
    }
  });
});

describe('DataDome SDK insertion', () => {
  beforeEach(installDataDomeGuard);
  afterEach(resetGuardState);

  it('preserves DataDome routing and attributes through script insertion methods', () => {
    const metadata = { async: '', crossorigin: 'anonymous', id: 'datadome-sdk' };
    const script = insertSdkElement('script', sdk, {
      attributes: metadata,
      prepare(element) {
        element.type = 'text/javascript';
        element.async = true;
      },
    });
    expect(script.src).toBe(proxy('/tags.js'));
    expect(script.type).toBe('text/javascript');
    expect(script.async).toBe(true);
    for (const [name, value] of Object.entries(metadata)) {
      expect(script.getAttribute(name), name).toBe(value);
    }
    expect(insertSdkElement('script', 'https://js.datadome.co/js/check').src).toBe(
      proxy('/js/check')
    );
    expect(
      insertSdkElement('script', sdk, { assignment: 'setAttribute' }).getAttribute('src')
    ).toBe(proxy('/tags.js'));
    for (const method of ['appendChild', 'insertBefore', 'insertBefore null'] as const) {
      expect(insertSdkElement('script', sdk, { method }).src, method).toBe(proxy('/tags.js'));
      expect(insertSdkElement('script', unrelatedScript, { method }).src, method).toBe(
        unrelatedScript
      );
    }
    const image = 'https://js.datadome.co/image.png';
    expect(insertSdkElement('img', image).src).toBe(image);
  });

  it('routes script preload and prefetch links but leaves other links unchanged', () => {
    for (const rel of ['preload', 'prefetch']) {
      for (const method of ['appendChild', 'insertBefore'] as const) {
        const link = insertSdkElement('link', sdk, {
          attributes: { rel, as: 'script' },
          method,
        });
        expect(link.href, `${rel} / ${method}`).toBe(proxy('/tags.js'));
      }
      const nonScript = insertSdkElement('link', sdk, { attributes: { rel, as: 'style' } });
      expect(nonScript.href, `${rel} / non-script`).toBe(sdk);
      const unrelated = insertSdkElement('link', unrelatedScript, {
        attributes: { rel, as: 'script' },
      });
      expect(unrelated.href, `${rel} / unrelated`).toBe(unrelatedScript);
    }

    const stylesheet = insertSdkElement('link', sdk, {
      attributes: { rel: 'stylesheet', as: 'script' },
    });
    expect(stylesheet.href).toBe(sdk);
  });

  it('preserves preload attributes and sends a matching script to the same proxy URL', () => {
    const parent = document.createElement('div');
    const attributes = {
      rel: 'preload',
      as: 'script',
      crossorigin: 'anonymous',
      id: 'datadome-preload',
    };
    const link = insertSdkElement('link', sdk, { parent, attributes, assignment: 'setAttribute' });
    const script = insertSdkElement('script', sdk, { parent });
    expect(link.getAttribute('href')).toBe(proxy('/tags.js'));
    expect(link.href).toBe(proxy('/tags.js'));
    expect(script.src).toBe(proxy('/tags.js'));
    expect(link.href).toBe(script.src);
    for (const [name, value] of Object.entries(attributes)) {
      expect(link.getAttribute(name), name).toBe(value);
    }
  });
});
