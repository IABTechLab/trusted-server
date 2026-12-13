import { describe, expect, it } from 'vitest';

import {
  deduplicateBidderEids,
  deduplicatePbsEids,
} from '../../../src/integrations/prebid/identity_dedup';

const eid = { source: 'identity.example', uids: [{ id: 'example-id', atype: 1 }] };

describe('identity-mode outgoing EID normalization', () => {
  it('removes exact repeated UIDs while preserving other UIDs and metadata associations', () => {
    const inputs = [
      eid,
      {
        uids: [
          { atype: 1, id: 'example-id' },
          { id: 'another-id', atype: 1 },
        ],
        source: eid.source,
      },
      { ...eid, ext: { matcher: 'example' } },
      { ...eid, uids: [{ id: 'example-id', atype: 2 }] },
      { ...eid, uids: [{ id: 'example-id', atype: 1, ext: { partner: 'example' } }] },
    ];
    const original = structuredClone(inputs);
    const ext = { eids: inputs };
    // Prebid freezes the FPD root, but its request-local nested objects remain mutable.
    const request = { ortb2: Object.freeze({ user: { ext } }) };
    deduplicateBidderEids(request);
    expect(ext.eids).toEqual([
      eid,
      { source: eid.source, uids: [{ id: 'another-id', atype: 1 }] },
      ...inputs.slice(2),
    ]);
    expect(inputs).toEqual(original);
    expect(ext.eids[0]).toBe(eid);
  });

  it('compares nested metadata independently of JSON property order', () => {
    const first = { ...eid, ext: { a: 1, b: { c: 2, d: 3 } } };
    const second = { ...eid, ext: { b: { d: 3, c: 2 }, a: 1 } };
    const ext = { eids: [first, second] };
    deduplicateBidderEids({ ortb2: { user: { ext } } });
    expect(ext.eids).toEqual([first]);
  });

  it('keeps nonduplicate event data and arrays unchanged', () => {
    const eids = [eid];
    const ext = { eids };
    deduplicateBidderEids({ ortb2: { user: { ext } } });
    expect(ext.eids).toBe(eids);
    for (const event of [
      undefined,
      null,
      false,
      {},
      { ortb2: { user: { ext: { eids: 'invalid' } } } },
    ]) {
      expect(() => deduplicateBidderEids(event)).not.toThrow();
    }
  });

  it('normalizes final PBS global and per-bidder EIDs while preserving the request envelope', () => {
    const ortb2 = { user: { eids: [eid, eid], ext: { eids: [eid, eid] } } };
    const payload = {
      id: 'example-auction',
      ...ortb2,
      ext: { prebid: { bidderconfig: [{ bidders: ['example'], config: { ortb2 } }] } },
    };
    const data = {
      endpointUrl: 'https://pbs.example.com/auction',
      customHeaders: { 'Example-Header': 'example' },
      requestJson: JSON.stringify(payload),
    };
    const original = structuredClone(data);
    deduplicatePbsEids(data);
    const expected = { user: { eids: [eid], ext: { eids: [eid] } } };
    expect(JSON.parse(data.requestJson)).toEqual({
      id: payload.id,
      ...expected,
      ext: { prebid: { bidderconfig: [{ bidders: ['example'], config: { ortb2: expected } }] } },
    });
    expect(data.endpointUrl).toBe(original.endpointUrl);
    expect(data.customHeaders).toEqual(original.customHeaders);
    expect(payload.user.eids).toEqual([eid, eid]);
  });

  it('preserves original PBS serialization on a no-op and tolerates unavailable payloads', () => {
    const requestJson = JSON.stringify({ user: { ext: { eids: [eid] } } }, null, 2);
    const data = { requestJson };
    deduplicatePbsEids(data);
    expect(data.requestJson).toBe(requestJson);
    for (const event of [
      undefined,
      null,
      false,
      {},
      { requestJson: false },
      { requestJson: '{' },
    ]) {
      const original = structuredClone(event);
      expect(() => deduplicatePbsEids(event)).not.toThrow();
      expect(event).toEqual(original);
    }
  });

  it('does not throw when publisher listeners freeze the outgoing event data', () => {
    const ext = Object.freeze({ eids: [eid, eid] });
    expect(() => deduplicateBidderEids({ ortb2: { user: { ext } } })).not.toThrow();
    const data = Object.freeze({ requestJson: JSON.stringify({ user: { ext } }) });
    expect(() => deduplicatePbsEids(data)).not.toThrow();
  });
});
