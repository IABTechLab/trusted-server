import { afterEach, beforeEach, describe, expect, it } from 'vitest';

import {
  installDataDomeGuard,
  resetGuardState as resetDataDomeGuard,
} from '../../../src/integrations/datadome/script_guard';
import {
  installGtmGuard,
  resetGuardState as resetGtmGuard,
} from '../../../src/integrations/google_tag_manager/script_guard';
import {
  installGptGuard,
  resetGuardState as resetGptGuard,
} from '../../../src/integrations/gpt/script_guard';
import {
  installLockrGuard,
  resetGuardState as resetLockrGuard,
} from '../../../src/integrations/lockr/script_guard';
import {
  installPermutiveGuard,
  resetGuardState as resetPermutiveGuard,
} from '../../../src/integrations/permutive/script_guard';
import {
  installSourcepointGuard,
  resetGuardState as resetSourcepointGuard,
} from '../../../src/integrations/sourcepoint/script_guard';
import {
  type DomInsertionHandler,
  resetDomInsertionDispatcherForTests,
} from '../../../src/shared/dom_insertion_dispatcher';
import fixture from '../../fixtures/sdk-url-ownership.json';
import { insertSdkElement } from '../../helpers/sdk_insertion';

interface UrlCase {
  name: string;
  url: string;
  owner: string | null;
  insertionOwner?: string;
}

const corpus: UrlCase[] = fixture;

// Rejected URLs that distinguish DOM normalization or give a pass-through control.
// The raw classifier table also covers the other rejected URLs.
const rejectedDomCases = new Set([
  'Lockr SDK prefix host',
  'Lockr identity lookalike',
  'Permutive prefix host',
  'already proxied GPT',
  'relative SDK path',
  'empty input',
  'malformed URL',
  'unrelated script',
  'Lockr normalized userinfo lookalike',
  'Permutive normalized lookalike',
  'Lockr normalized host in path',
  'Permutive normalized host in query',
  'Lockr internal C0 control',
  'Permutive internal C0 control',
]);

function resetGuards(): void {
  resetGptGuard();
  resetDataDomeGuard();
  resetGtmGuard();
  resetLockrGuard();
  resetPermutiveGuard();
  resetSourcepointGuard();
  resetDomInsertionDispatcherForTests();
}

function dispatcherState(): { orderedHandlers: DomInsertionHandler[] } {
  return (globalThis as Record<PropertyKey, unknown>)[
    Symbol.for('trusted-server.domInsertionDispatcher')
  ] as { orderedHandlers: DomInsertionHandler[] };
}

function expectedSrc({ url, owner, insertionOwner }: UrlCase): string {
  // jsdom's http: page resolves https: shorthand to an absolute vendor URL before insertion;
  // on an https: page the same input would resolve to a same-origin path and stay unowned.
  const actualOwner = insertionOwner ?? owner;
  if (!actualOwner) return url;
  const origin = window.location.origin;
  if (actualOwner === 'lockr' || actualOwner === 'permutive') {
    return `${origin}/integrations/${actualOwner}/sdk`;
  }
  const parsed = new URL(url, window.location.href);
  const prefix = actualOwner === 'sourcepoint' ? 'sourcepoint/cdn' : actualOwner;
  const fragment = actualOwner === 'gpt' ? parsed.hash : '';
  return `${origin}/integrations/${prefix}${parsed.pathname}${parsed.search}${fragment}`;
}

describe.each(['normal order', 'Lockr first'])('SDK URL ownership with %s', (order) => {
  beforeEach(() => {
    resetGuards();
    installPermutiveGuard();
    installLockrGuard();
    installSourcepointGuard();
    installGtmGuard();
    installDataDomeGuard();
    installGptGuard();

    if (order === 'Lockr first') {
      // Change real dispatch order, not installation order, only for this test.
      dispatcherState().orderedHandlers.sort(
        (left, right) => Number(right.id === 'lockr') - Number(left.id === 'lockr')
      );
    }
  });

  afterEach(resetGuards);

  it('finds only the expected raw claimant for each URL', () => {
    for (const { name, url, owner } of corpus) {
      const claimants = dispatcherState()
        .orderedHandlers.filter((handler) => {
          // Do not set src: GPT's assignment patch would hide its raw ownership.
          const element = document.createElement('script');
          return handler.handle({ element, kind: 'script', url });
        })
        .map(({ id }) => id);

      expect(claimants, name).toEqual(owner ? [owner] : []);
    }
  });

  it.each(['property', 'native setAttribute'] as const)(
    'leaves scripts assigned through %s to their owners',
    (assignment) => {
      for (const row of corpus) {
        if (!row.owner && !row.insertionOwner && !rejectedDomCases.has(row.name)) continue;
        const script = insertSdkElement('script', row.url, { assignment });
        expect(script.getAttribute('src'), `${assignment}: ${row.name}`).toBe(expectedSrc(row));
      }
    }
  );

  it('preserves owners when inserting script preload and prefetch links', async () => {
    const representatives = [
      'Lockr aim SDK',
      'Lockr identity SDK',
      'Permutive CDN SDK',
      'Lockr shorthand scheme',
      'Lockr leading NUL differs in HTML and URL properties',
      'Lockr SDK prefix host',
      'unrelated script',
    ];
    const observed: { link: HTMLLinkElement; label: string; expected: string }[] = [];
    try {
      for (const name of representatives) {
        const row = corpus.find((candidate) => candidate.name === name);
        if (!row) throw new Error(`Missing SDK ownership fixture: ${name}`);
        for (const rel of ['preload', 'prefetch']) {
          for (const method of ['appendChild', 'insertBefore null'] as const) {
            const link = insertSdkElement('link', row.url, {
              parent: document.head,
              attributes: { rel, as: 'script' },
              method,
            });
            const label = `${rel} / ${method}: ${name}`;
            const expected = expectedSrc(row);
            observed.push({ link, label, expected });
            expect(link.getAttribute('href'), label).toBe(expected);
          }
        }
      }

      // Let GPT's document observer see the attached links as well as the wrapper.
      await Promise.resolve();
      for (const { link, label, expected } of observed) {
        expect(link.getAttribute('href'), `after observer: ${label}`).toBe(expected);
      }
    } finally {
      for (const { link } of observed) link.remove();
    }
  });
});
