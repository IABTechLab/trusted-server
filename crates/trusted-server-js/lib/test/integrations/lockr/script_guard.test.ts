import { afterEach, beforeEach, describe, expect, it } from 'vitest';

import { installLockrGuard, resetGuardState } from '../../../src/integrations/lockr/script_guard';
import { insertSdkElement } from '../../helpers/sdk_insertion';

const sdk = 'https://aim.loc.kr/identity-lockr-v1.0.js';
const identitySdk = 'https://identity.loc.kr/identity-lockr-v2.0.js';
const unrelatedScript = 'https://example.com/other-script.js';
const proxy = () => `${window.location.origin}/integrations/lockr/sdk`;

describe('Lockr SDK Script Interception Guard', () => {
  beforeEach(installLockrGuard);
  afterEach(resetGuardState);

  it('rewrites Lockr scripts without changing their other attributes', () => {
    const attributes = {
      type: 'text/javascript',
      async: '',
      crossorigin: 'anonymous',
      id: 'lockr-sdk',
      'data-framework': 'nextjs',
      'data-nscript': 'beforeInteractive',
    };
    const script = insertSdkElement('script', sdk, {
      attributes,
      prepare(element) {
        element.async = true;
      },
    });
    expect(script.src).toBe(proxy());
    expect(script.async).toBe(true);
    for (const [name, value] of Object.entries(attributes)) {
      expect(script.getAttribute(name), name).toBe(value);
    }
  });

  it('preserves Lockr ownership across script insertion methods and node types', () => {
    const lookalikes = [
      'https://notaim.loc.kr/identity-lockr.js', // allow-domain: notaim.loc.kr
      'https://notidentity.loc.kr/identity-lockr.js', // allow-domain: notidentity.loc.kr
    ];
    for (const url of lookalikes) {
      const script = insertSdkElement('script', url, { assignment: 'setAttribute' });
      expect(script.getAttribute('src'), url).toBe(url);
    }
    const attributeScript = insertSdkElement('script', sdk, { assignment: 'setAttribute' });
    expect(attributeScript.getAttribute('src')).toBe(proxy());

    for (const method of ['insertBefore', 'insertBefore null'] as const) {
      expect(insertSdkElement('script', sdk, { method }).src, method).toBe(proxy());
    }
    expect(insertSdkElement('script', unrelatedScript, { method: 'insertBefore' }).src).toBe(
      unrelatedScript
    );
    expect(insertSdkElement('img', sdk).src).toBe(sdk);
  });

  it('routes matching preload links and scripts to the same URL without changing metadata', () => {
    const parent = document.createElement('div');
    const attributes = {
      rel: 'preload',
      as: 'script',
      crossorigin: 'anonymous',
      id: 'lockr-preload',
    };
    const link = insertSdkElement('link', sdk, { parent, attributes });
    const script = insertSdkElement('script', sdk, { parent });
    expect(link.href).toBe(proxy());
    expect(script.src).toBe(proxy());
    expect(link.href).toBe(script.src);
    for (const [name, value] of Object.entries(attributes)) {
      expect(link.getAttribute(name), name).toBe(value);
    }

    const identity = insertSdkElement('link', identitySdk, {
      attributes: { rel: 'preload', as: 'script' },
      method: 'insertBefore',
      assignment: 'setAttribute',
    });
    expect(identity.getAttribute('href')).toBe(proxy());

    const unmatched = [
      { name: 'non-script preload', url: sdk, rel: 'preload', as: 'style' },
      { name: 'stylesheet', url: sdk, rel: 'stylesheet', as: 'script' },
      { name: 'another vendor', url: unrelatedScript, rel: 'preload', as: 'script' },
    ];
    for (const { name, url, rel, as } of unmatched) {
      expect(insertSdkElement('link', url, { attributes: { rel, as } }).href, name).toBe(url);
    }
  });
});
