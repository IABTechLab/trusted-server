import { describe, expect, it } from 'vitest';

import { normalizeTrustedOrigin } from '../../src/shared/origin';

describe('shared/origin.ts', () => {
  it('normalizes trusted origins and rejects unusable values', () => {
    const cases = [
      ['https://news.publisher.example', 'https://news.publisher.example'],
      ['http://localhost:7676', 'http://localhost:7676'],
      ['https://publisher.example/some/page?q=1#frag', 'https://publisher.example'],
      ['null', ''],
      ['about:srcdoc', ''],
      ['javascript:alert(1)', ''],
      ['data:text/html,x', ''],
      ['/first-party/proxy', ''],
      ['', ''],
      [undefined, ''],
      [42, ''],
    ] as const;
    for (const [input, expected] of cases) {
      expect(normalizeTrustedOrigin(input), `input ${JSON.stringify(input)}`).toBe(expected);
    }
  });

  it('accepts IPv6 literal origins', () => {
    // A DNS-shaped pattern rejects bracketed hosts, which would drop the stamp
    // and push the opaque-origin runtime onto the <base>-sensitive baseURI.
    expect(normalizeTrustedOrigin('http://[::1]:7676')).toBe('http://[::1]:7676');
    expect(normalizeTrustedOrigin('https://[2001:db8::1]')).toBe('https://[2001:db8::1]');
  });
});
