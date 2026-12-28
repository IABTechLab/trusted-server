import { describe, expect, it } from 'vitest';

import { validateTraceRequestContext } from '../../src/trace/context';

function context() {
  return {
    schema_version: 1,
    captured_at: '2026-10-05T10:15:30.123Z',
    network: {},
    cookies: {
      ts_ec: { source: 'request', state: 'absent' },
      ts_eids: { source: 'request', state: 'absent' },
      ts_tester: { source: 'request', state: 'absent' },
      diagnostics_session: { source: 'request', state: 'absent' },
    },
  };
}

describe('redacted trace request context validation', () => {
  it('accepts missing optional platform facts and all specified cookie states', () => {
    expect(validateTraceRequestContext(context())).toBe(true);
    const value = context();
    Object.assign(value.cookies, {
      ts_ec: { source: 'request', state: 'present_valid', detail: 'valid_ec_format' },
      ts_eids: { source: 'request', state: 'present_invalid', detail: 'malformed' },
      ts_tester: { source: 'request', state: 'duplicate', detail: 'multiple_values' },
      diagnostics_session: {
        source: 'request',
        state: 'unavailable',
        detail: 'runtime_header_ambiguous',
      },
    });
    expect(validateTraceRequestContext(value)).toBe(true);
  });

  it('accepts only display-only masked prefixes', () => {
    const cases = [
      ['192.0.2.0/24', true],
      ['2001:db8:1234::/48', true],
      ['::/48', true],
      ['192.0.2.129', false],
      ['192.0.2.129/24', false],
      ['192.0.2.0/32', false],
      ['256.0.2.0/24', false],
      ['01.0.2.0/24', false],
      ['2001:db8:1234:5678::1', false],
      ['2001:db8:1234:1::/48', false],
      ['example.com', false],
    ] as const;
    for (const [masked_client_ip, expected] of cases) {
      const value = context();
      Object.assign(value.network, { masked_client_ip });
      expect(validateTraceRequestContext(value), masked_client_ip).toBe(expected);
    }
  });

  it('rejects invalid capture times and forbidden or invalid platform facts', () => {
    const invalidTimes = [
      '2026-02-30T10:00:00Z',
      '2026-10-05T25:00:00Z',
      '2026-10-05T10:00:00+00:00',
      '2026-10-05',
      '2026-10-05T10:00:60Z',
      '2026-10-05t10:00:00z',
      '2026-10-05T10:15:30Z\n',
      '2026-10-05T10:15:30Z\r',
      '2026-10-05T10:15:30Z\u2028',
      '2026-10-05T10:15:30Z\u2029',
    ];
    const cases = [
      ...invalidTimes.map(
        (captured_at) => [`capture time: ${JSON.stringify(captured_at)}`, { captured_at }] as const
      ),
      ['three-letter country', { network: { country: 'USA' } }],
      ['non-ASCII country', { network: { country: 'é' } }],
      ['negative ASN', { network: { asn: -1 } }],
      ['ASN overflow', { network: { asn: 4_294_967_296 } }],
      ['fractional ASN', { network: { asn: 1.5 } }],
      ['region byte length overflow', { network: { region: 'é'.repeat(17) } }],
      ['TLS cipher length overflow', { network: { tls_cipher: 'x'.repeat(33) } }],
      ['edge hostname length overflow', { network: { edge_hostname: 'x'.repeat(129) } }],
      ['line feed in region', { network: { region: 'a\n' } }],
      ['next line control in region', { network: { region: 'a\u0085' } }],
      ['bidi override in region', { network: { region: 'a\u202e' } }],
      ['unpaired surrogate in region', { network: { region: '\ud800' } }],
      ['unredacted fingerprint', { network: { ja4: 'secret-fingerprint' } }],
      ['unredacted address', { network: { full_client_ip: '192.0.2.129' } }],
    ] as const;
    for (const [label, fields] of cases) {
      expect(validateTraceRequestContext({ ...context(), ...fields }), label).toBe(false);
    }
  });

  it('requires exactly the four owned cookie names and rejects extra envelope fields', () => {
    const value = context();
    expect(validateTraceRequestContext({ ...value, path: '/secret-sentinel' })).toBe(false);
    expect(validateTraceRequestContext({ ...value, schema_version: 2 })).toBe(false);
    expect(
      validateTraceRequestContext({ ...value, cookies: { ...value.cookies, other: {} } })
    ).toBe(false);
    expect(validateTraceRequestContext({ ...value, cookies: {} })).toBe(false);
  });

  it('validates cookie state and detail for each owned cookie', () => {
    const invalidSessions = [
      ['absent with detail', { state: 'absent', detail: 'malformed' }],
      ['valid session with EC detail', { state: 'present_valid', detail: 'valid_ec_format' }],
      [
        'invalid with unavailable detail',
        { state: 'present_invalid', detail: 'runtime_header_ambiguous' },
      ],
      ['unavailable with duplicate detail', { state: 'unavailable', detail: 'multiple_values' }],
      ['duplicate with unavailable detail', { state: 'duplicate', detail: 'header_too_large' }],
      ['absent with raw value', { state: 'absent', value: 'raw-cookie-sentinel' }],
      ['unavailable with unknown detail', { state: 'unavailable', detail: 'unknown_reason' }],
      ['valid without detail', { state: 'present_valid' }],
    ] as const;
    const validDetails = [
      ['ts_ec', 'valid_ec_format'],
      ['ts_eids', 'valid_eids_format'],
      ['ts_tester', 'valid_tester_value'],
      ['diagnostics_session', 'valid_diagnostics_value'],
    ] as const;
    const unavailableDetails = ['header_too_large', 'header_not_utf8', 'runtime_header_ambiguous'];

    for (const [label, health] of invalidSessions) {
      const value = context();
      Object.assign(value.cookies, { diagnostics_session: { source: 'request', ...health } });
      expect(validateTraceRequestContext(value), `diagnostics_session: ${label}`).toBe(false);
    }
    for (const [name, detail] of validDetails) {
      const value = context();
      Object.assign(value.cookies, {
        [name]: { source: 'request', state: 'present_valid', detail },
      });
      expect(validateTraceRequestContext(value), `${name}: ${detail}`).toBe(true);
      const wrongDetail =
        detail === 'valid_ec_format' ? 'valid_diagnostics_value' : 'valid_ec_format';
      Object.assign(value.cookies, {
        [name]: { source: 'request', state: 'present_valid', detail: wrongDetail },
      });
      expect(validateTraceRequestContext(value), `${name}: ${wrongDetail}`).toBe(false);
    }
    for (const detail of unavailableDetails) {
      const value = context();
      for (const name of Object.keys(value.cookies)) {
        Object.assign(value.cookies, {
          [name]: { source: 'request', state: 'unavailable', detail },
        });
      }
      expect(validateTraceRequestContext(value), `all cookies unavailable: ${detail}`).toBe(true);
    }
  });

  it('never coerces objects into a permitted detail or invokes getters', () => {
    const value = context();
    Object.assign(value.cookies, {
      diagnostics_session: {
        source: 'request',
        state: 'unavailable',
        detail: { toString: () => 'runtime_header_ambiguous' },
      },
    });
    expect(validateTraceRequestContext(value)).toBe(false);
    expect(
      validateTraceRequestContext(
        Object.defineProperty(context(), 'network', {
          enumerable: true,
          get: () => {
            throw new Error('should not invoke getters');
          },
        })
      )
    ).toBe(false);
    expect(
      validateTraceRequestContext(
        new Proxy(
          {},
          {
            getPrototypeOf: () => {
              throw new Error('should fail closed');
            },
          }
        )
      )
    ).toBe(false);
  });

  it('preserves valid boundary-sized Unicode and unsigned ASN facts', () => {
    const value = context();
    Object.assign(value.network, {
      country: 'US',
      region: 'é'.repeat(16),
      edge_hostname: 'x'.repeat(128),
      edge_region: 'x'.repeat(128),
      edge_pop: 'x'.repeat(32),
      http_version: 'HTTP/2',
      tls_protocol: 'TLSv1.3',
      tls_cipher: 'example-cipher',
      asn: 4_294_967_295,
    });
    expect(validateTraceRequestContext(value)).toBe(true);
    expect(validateTraceRequestContext({ ...value, captured_at: '2024-02-29T00:00:00Z' })).toBe(
      true
    );
    expect(validateTraceRequestContext({ ...value, captured_at: '1900-02-29T00:00:00Z' })).toBe(
      false
    );
  });
});
