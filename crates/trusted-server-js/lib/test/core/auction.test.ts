import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';

import { buildAdRequest, parseAuctionResponse, sendAuction } from '../../src/core/auction';
import envelope from '../fixtures/aps-renderer-v1.json';

function apsRenderer(creativeId?: string) {
  const bid = envelope.seatbid[0].bid[0];
  return {
    type: 'aps' as const,
    version: 1 as const,
    accountId: 'example-account-id',
    bidId: bid.id,
    ...(creativeId ? { creativeId } : {}),
    tagType: 'iframe' as const,
    creativeUrl: bid.ext.creativeurl,
    aaxResponse: btoa(JSON.stringify(envelope)),
    width: bid.w,
    height: bid.h,
  };
}

describe('auction/buildAdRequest', () => {
  it('builds from tsjs AdUnit objects with and without mediaTypes', () => {
    const units = [
      {
        code: 'div-1',
        mediaTypes: {
          banner: {
            sizes: [
              [300, 250],
              [728, 90],
            ],
          },
        },
        bids: [
          { bidder: 'appnexus', params: { placementId: 123 } },
          { bidder: 'rubicon', params: {} },
        ],
      },
    ];

    const result = buildAdRequest(units);

    expect(result.adUnits).toHaveLength(1);
    expect(result.adUnits[0].code).toBe('div-1');
    expect(result.adUnits[0].mediaTypes.banner?.sizes).toEqual([
      [300, 250],
      [728, 90],
    ]);
    expect(result.adUnits[0].bids).toHaveLength(2);
    expect(result.adUnits[0].bids[0]).toEqual({ bidder: 'appnexus', params: { placementId: 123 } });
    expect(result.adUnits[0].bids[1]).toEqual({ bidder: 'rubicon', params: {} });

    const withoutMediaTypes = buildAdRequest([{ code: 'div-1', bids: [{ bidder: 'appnexus' }] }]);
    expect(withoutMediaTypes.adUnits, 'without mediaTypes').toHaveLength(1);
    expect(withoutMediaTypes.adUnits[0].mediaTypes, 'without mediaTypes').toEqual({});
  });

  it('builds from Prebid BidRequest objects (adUnitCode + bidder)', () => {
    const bidRequests = [
      {
        adUnitCode: 'div-gpt-1',
        bidder: 'appnexus',
        params: { placementId: 456 },
        mediaTypes: { banner: { sizes: [[300, 250]] } },
      },
      {
        adUnitCode: 'div-gpt-1',
        bidder: 'rubicon',
        params: { siteId: 789 },
        mediaTypes: { banner: { sizes: [[300, 250]] } },
      },
      {
        adUnitCode: 'div-gpt-2',
        bidder: 'openx',
        params: {},
        mediaTypes: { banner: { sizes: [[728, 90]] } },
      },
    ];

    const result = buildAdRequest(bidRequests);

    expect(result.adUnits).toHaveLength(2);

    const unit1 = result.adUnits.find((u) => u.code === 'div-gpt-1');
    expect(unit1).toBeDefined();
    expect(unit1!.bids).toHaveLength(2);
    expect(unit1!.bids[0].bidder).toBe('appnexus');
    expect(unit1!.bids[1].bidder).toBe('rubicon');

    const unit2 = result.adUnits.find((u) => u.code === 'div-gpt-2');
    expect(unit2).toBeDefined();
    expect(unit2!.bids).toHaveLength(1);
    expect(unit2!.bids[0].bidder).toBe('openx');
  });

  it('preserves specified bid params and omits undefined params on the wire', () => {
    const cases = [
      { name: 'omitted', intent: {} },
      { name: 'false', intent: { storedRequest: false } },
      { name: 'true', intent: { storedRequest: true } },
      { name: 'null', intent: { storedRequest: null } },
      { name: 'undefined', intent: { storedRequest: undefined } },
    ];
    for (const { name, intent } of cases) {
      const params = { bidderParams: {}, ...intent };
      const inputs = {
        'TSJS unit': [{ code: 'example-slot', bids: [{ bidder: 'trustedServer', params }] }],
        'Prebid bid request': [{ adUnitCode: 'example-slot', bidder: 'trustedServer', params }],
      };
      for (const [format, input] of Object.entries(inputs)) {
        const wire = JSON.parse(JSON.stringify(buildAdRequest(input)));
        const actual = wire.adUnits[0].bids[0].params;
        const label = `${name} / ${format}`;
        if (name === 'undefined') {
          expect(actual, label).toEqual({ bidderParams: {} });
          expect(actual, label).not.toHaveProperty('storedRequest');
        } else {
          expect(actual, label).toEqual(params);
        }
      }
    }
  });

  it('handles empty units array', () => {
    const result = buildAdRequest([]);
    expect(result.adUnits).toEqual([]);
  });

  it('includes auction-level eids when provided', () => {
    const result = buildAdRequest(
      [
        {
          code: 'div-1',
          mediaTypes: { banner: { sizes: [[300, 250]] } },
          bids: [{ bidder: 'appnexus', params: {} }],
        },
      ],
      {
        eids: [
          {
            source: 'adserver.org',
            uids: [
              {
                id: 'uid-123',
                atype: 1,
                ext: { provider: 'liveintent.com', rtiPartner: 'TDID' },
              },
            ],
          },
        ],
      }
    );

    expect(result.eids).toEqual([
      {
        source: 'adserver.org',
        uids: [
          {
            id: 'uid-123',
            atype: 1,
            ext: { provider: 'liveintent.com', rtiPartner: 'TDID' },
          },
        ],
      },
    ]);
  });

  it('deduplicates by code/adUnitCode', () => {
    const units = [
      { code: 'slot-1', mediaTypes: { banner: { sizes: [[300, 250]] } }, bids: [{ bidder: 'a' }] },
      { code: 'slot-1', mediaTypes: { banner: { sizes: [[300, 250]] } }, bids: [{ bidder: 'b' }] },
    ];

    const result = buildAdRequest(units);
    expect(result.adUnits).toHaveLength(1);
    expect(result.adUnits[0].bids).toHaveLength(2);
    expect(result.adUnits[0].bids[0].bidder).toBe('a');
    expect(result.adUnits[0].bids[1].bidder).toBe('b');
  });

  it('sets USD floors only on units whose code has one', () => {
    const units = [
      { adUnitCode: 'slot-floored', bidder: 'trustedServer', params: {} },
      { adUnitCode: 'slot-unfloored', bidder: 'trustedServer', params: {} },
    ];

    const result = buildAdRequest(units, { floors: new Map([['slot-floored', 0.75]]) });

    expect(result.adUnits[0]).toMatchObject({ bidfloor: 0.75, bidfloorcur: 'USD' });
    expect(result.adUnits[1]).not.toHaveProperty('bidfloor');
    expect(result.adUnits[1]).not.toHaveProperty('bidfloorcur');
  });

  it('sends no floors without a floors map', () => {
    const result = buildAdRequest([{ code: 'slot-1', bids: [{ bidder: 'a' }] }]);

    expect(result.adUnits[0]).not.toHaveProperty('bidfloor');
    expect(result.adUnits[0]).not.toHaveProperty('bidfloorcur');
  });
});

describe('auction/parseAuctionResponse', () => {
  it('parses a standard OpenRTB seatbid response', () => {
    const body = {
      seatbid: [
        {
          seat: 'appnexus',
          bid: [
            {
              impid: 'div-1',
              price: 3.5,
              adm: '<div>Creative</div>',
              w: 300,
              h: 250,
              crid: 'cr-123',
              adomain: ['example.com'],
            },
          ],
        },
      ],
    };

    const bids = parseAuctionResponse(body);

    expect(bids).toHaveLength(1);
    expect(bids[0]).toEqual({
      impid: 'div-1',
      adm: '<div>Creative</div>',
      price: 3.5,
      width: 300,
      height: 250,
      seat: 'appnexus',
      creativeId: 'cr-123',
      adomain: ['example.com'],
    });
  });

  it('parses APS renderers without adm and fills omitted creative IDs', () => {
    const cases = [
      {
        name: 'explicit creativeId',
        creativeId: 'fictional-creative-id',
        expected: 'fictional-creative-id',
      },
      { name: 'missing creativeId', creativeId: undefined, expected: 'aps-fictional-slot' },
    ];
    for (const { name, creativeId, expected } of cases) {
      const renderer = apsRenderer(creativeId);
      const bids = parseAuctionResponse({
        seatbid: [
          {
            seat: 'aps',
            bid: [
              {
                id: renderer.bidId,
                impid: 'fictional-slot',
                price: 1.23,
                ...(creativeId ? { crid: creativeId } : {}),
                w: 300,
                h: 250,
                ext: { trusted_server: { renderer } },
              },
            ],
          },
        ],
      });

      expect(bids, name).toHaveLength(1);
      expect(bids[0], name).toMatchObject({
        impid: 'fictional-slot',
        adm: '',
        renderer,
        width: 300,
        height: 250,
        creativeId: expected,
      });
      expect(bids[0].renderer, name).toEqual(renderer);
    }
  });

  it('ignores unrelated or malformed renderer extensions while retaining ordinary adm', () => {
    const bids = parseAuctionResponse({
      seatbid: [
        {
          seat: 'ordinary',
          bid: [
            {
              impid: 'slot-1',
              adm: '<div>ordinary</div>',
              ext: { trusted_server: { renderer: { type: 'aps', version: 99 } } },
            },
          ],
        },
      ],
    });

    expect(bids[0].renderer).toBeUndefined();
    expect(bids[0].adm).toBe('<div>ordinary</div>');
  });

  it('handles multiple seatbids with multiple bids', () => {
    const body = {
      seatbid: [
        {
          seat: 'bidderA',
          bid: [
            { impid: 'slot-1', price: 1.0, adm: '<div>A1</div>', w: 300, h: 250, crid: 'a1' },
            { impid: 'slot-2', price: 2.0, adm: '<div>A2</div>', w: 728, h: 90, crid: 'a2' },
          ],
        },
        {
          seat: 'bidderB',
          bid: [{ impid: 'slot-1', price: 3.0, adm: '<div>B1</div>', w: 300, h: 250, crid: 'b1' }],
        },
      ],
    };

    const bids = parseAuctionResponse(body);
    expect(bids).toHaveLength(3);
  });

  it('returns no bids for absent or empty seatbid payloads', () => {
    for (const [name, payload] of [
      ['null body', null],
      ['undefined body', undefined],
      ['missing seatbid', {}],
      ['empty seatbid', { seatbid: [] }],
    ] as const) {
      expect(parseAuctionResponse(payload), name).toEqual([]);
    }
  });

  it('defaults missing fields gracefully', () => {
    const body = {
      seatbid: [{ bid: [{ impid: 'slot-1', price: 1.5 }] }],
    };

    const bids = parseAuctionResponse(body);
    expect(bids).toHaveLength(1);
    expect(bids[0].seat).toBe('unknown');
    expect(bids[0].adm).toBe('');
    expect(bids[0].width).toBe(300);
    expect(bids[0].height).toBe(250);
    expect(bids[0].adomain).toEqual([]);
  });
});

describe('auction/sendAuction', () => {
  let originalFetch: typeof globalThis.fetch;

  beforeEach(() => {
    originalFetch = globalThis.fetch;
  });

  afterEach(() => {
    globalThis.fetch = originalFetch;
  });

  it('POSTs AdRequest and returns parsed bids', async () => {
    const mockResponse = {
      ok: true,
      status: 200,
      headers: { get: () => 'application/json' },
      json: async () => ({
        seatbid: [
          {
            seat: 'appnexus',
            bid: [
              { impid: 'slot-1', price: 2.5, adm: '<div>Ad</div>', w: 300, h: 250, crid: 'c1' },
            ],
          },
        ],
      }),
    };
    globalThis.fetch = vi.fn().mockResolvedValue(mockResponse) as unknown as typeof fetch;

    const request = {
      adUnits: [
        {
          code: 'slot-1',
          mediaTypes: { banner: { sizes: [[300, 250]] } },
          bids: [{ bidder: 'appnexus', params: {} }],
        },
      ],
    };

    const bids = await sendAuction('/auction', request);

    expect(globalThis.fetch).toHaveBeenCalledWith(
      '/auction',
      expect.objectContaining({
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify(request),
      })
    );
    expect(bids).toHaveLength(1);
    expect(bids[0].price).toBe(2.5);
  });

  it('returns no bids on network, content-type, or HTTP errors', async () => {
    // Each failing HTTP response still carries a parseable bid, so only the guard can drop it.
    const bidBody = JSON.stringify({
      seatbid: [{ seat: 'appnexus', bid: [{ impid: 'slot-1', price: 2.5, adm: '<div>Ad</div>' }] }],
    });
    for (const [name, stub] of [
      ['network rejection', vi.fn().mockRejectedValue(new Error('network error'))],
      [
        'non-JSON',
        vi
          .fn()
          .mockResolvedValue(new Response(bidBody, { headers: { 'content-type': 'text/html' } })),
      ],
      [
        'non-OK',
        vi.fn().mockResolvedValue(
          new Response(bidBody, {
            status: 500,
            headers: { 'content-type': 'application/json' },
          })
        ),
      ],
    ] as const) {
      globalThis.fetch = stub;
      const bids = await sendAuction('/auction', { adUnits: [] });
      expect(bids, name).toEqual([]);
    }
  });
});
