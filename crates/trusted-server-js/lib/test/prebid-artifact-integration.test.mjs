// @vitest-environment node

// Exercise the rehost prelude and production shim with a real publisher-style
// Prebid build. Unit tests mock window.pbjs.

import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { gunzipSync } from 'node:zlib';

import { JSDOM, requestInterceptor } from 'jsdom';
import { afterAll, beforeAll, describe, expect, it, vi } from 'vitest';

import { usnat } from './helpers/gpp_cmp';
import { moduleBuildOptions } from '../build-module-options.mjs';
import {
  buildPublisherPrebid,
  exampleRtdSubmoduleSource,
  prebidFixtureConsentModules,
  wrapPublisherFixture,
} from './fixtures/publisher-prebid.mjs';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const libDir = path.resolve(__dirname, '..');
const prebidVersion = JSON.parse(fs.readFileSync(path.join(libDir, 'package-lock.json'), 'utf8'))
  .packages['node_modules/prebid.js'].version;

let outputDirectory;
let analyticsArtifact;
let noAnalyticsArtifact;
let managedUserIdArtifact;
let rtdArtifact;
let serverArtifact;
let floorsArtifact;
let shimCode;
// The EID the test RTD submodule adds to each auction's global first-party data.
const rtdEid = { source: 'rtd.example.com', uids: [{ id: 'rtd-example-uid', atype: 3 }] };
let coreCode;
let permutiveCode;

beforeAll(async () => {
  outputDirectory = fs.mkdtempSync(path.join(os.tmpdir(), 'trusted-server-prebid-artifacts-'));
  const modules = [...prebidFixtureConsentModules, 'rubiconBidAdapter', 'sharedIdSystem'];
  analyticsArtifact = await buildPublisherPrebid(outputDirectory, 'analytics', [
    ...modules,
    'atsAnalyticsAdapter',
  ]);
  noAnalyticsArtifact = await buildPublisherPrebid(outputDirectory, 'basic', modules);
  floorsArtifact = await buildPublisherPrebid(outputDirectory, 'floors', [
    ...modules,
    'priceFloors',
  ]);
  managedUserIdArtifact = await buildPublisherPrebid(outputDirectory, 'managed', [
    ...modules,
    'identityLinkIdSystem',
  ]);

  rtdArtifact = await buildPublisherPrebid(
    outputDirectory,
    'rtd',
    [...modules, 'rtdModule'],
    exampleRtdSubmoduleSource('exampleRtd', [rtdEid])
  );

  serverArtifact = await buildPublisherPrebid(outputDirectory, 'publisher-pbs', [
    ...prebidFixtureConsentModules,
    'prebidServerBidAdapter',
    'sharedIdSystem',
  ]);

  const { build } = await import('vite');
  await build(
    moduleBuildOptions({
      name: 'prebid',
      entryPath: path.join(libDir, 'src', 'integrations', 'prebid', 'index.ts'),
      outDir: outputDirectory,
    })
  );
  shimCode = fs.readFileSync(path.join(outputDirectory, 'tsjs-prebid.js'), 'utf8');
  await build(
    moduleBuildOptions({
      name: 'permutive',
      entryPath: path.join(libDir, 'src', 'integrations', 'permutive', 'index.ts'),
      outDir: outputDirectory,
    })
  );
  permutiveCode = fs.readFileSync(path.join(outputDirectory, 'tsjs-permutive.js'), 'utf8');
  await build({
    configFile: false,
    root: libDir,
    build: {
      emptyOutDir: false,
      outDir: outputDirectory,
      assetsDir: '.',
      sourcemap: false,
      minify: 'esbuild',
      rollupOptions: {
        input: path.join(libDir, 'src', 'core', 'index.ts'),
        output: {
          format: 'iife',
          dir: outputDirectory,
          entryFileNames: 'tsjs-core.js',
          inlineDynamicImports: true,
          extend: false,
          name: 'tsjs_core',
        },
      },
    },
    logLevel: 'warn',
  });
  coreCode = fs.readFileSync(path.join(outputDirectory, 'tsjs-core.js'), 'utf8');
}, 240_000);

afterAll(() => {
  fs.rmSync(outputDirectory, { recursive: true, force: true });
});

function createPage() {
  const blockedResourceRequests = [];
  const dom = new JSDOM('<!doctype html><html><head></head><body></body></html>', {
    url: 'https://pub.example.com/article',
    runScripts: 'outside-only',
    pretendToBeVisual: true,
    resources: {
      interceptors: [
        requestInterceptor(async (request) => {
          blockedResourceRequests.push(request.url);
          return new Response('', { status: 204 });
        }),
      ],
    },
  });
  dom.window.__blockedResourceRequests = blockedResourceRequests;
  return dom;
}

function installNetworkAndConsoleStubs(pageWindow) {
  const requests = [];
  const unexpectedTransports = [];
  const fetchSpy = vi.fn(async (resource, init) => {
    requests.push({ transport: 'fetch', resource, init });
    return new Response('{}', {
      status: 200,
      headers: { 'Content-Type': 'application/json' },
    });
  });
  pageWindow.fetch = fetchSpy;
  pageWindow.Request = class PageRequest extends Request {
    constructor(resource, init) {
      super(
        typeof resource === 'string' ? new URL(resource, 'https://pub.example.com').href : resource,
        init
      );
    }
  };
  pageWindow.Headers = Headers;
  pageWindow.Response = Response;
  pageWindow.AbortController = AbortController;

  pageWindow.XMLHttpRequest = class StubXmlHttpRequest {
    readyState = 0;
    status = 0;
    responseText = '';
    onreadystatechange;
    onload;
    onerror;

    open(method, url) {
      this.method = method;
      this.url = new URL(url, 'https://pub.example.com').href;
      this.readyState = 1;
    }

    setRequestHeader() {}

    send(body) {
      requests.push({ transport: 'xhr', method: this.method, url: this.url, body });
      this.readyState = 4;
      this.status = 200;
      this.responseText = '{}';
      queueMicrotask(() => {
        this.onreadystatechange?.();
        this.onload?.();
      });
    }

    abort() {}
  };

  Object.defineProperty(pageWindow.navigator, 'sendBeacon', {
    configurable: true,
    value: vi.fn((url, body) => {
      requests.push({ transport: 'beacon', url, body });
      return true;
    }),
  });

  pageWindow.Image = class StubImage {
    set src(url) {
      requests.push({ transport: 'image', url });
    }
  };
  pageWindow.WebSocket = class BlockedWebSocket {
    constructor(url) {
      unexpectedTransports.push({ transport: 'websocket', url: String(url) });
      throw new Error('WebSocket is blocked in the Prebid artifact test');
    }
  };
  pageWindow.EventSource = class BlockedEventSource {
    constructor(url) {
      unexpectedTransports.push({ transport: 'eventsource', url: String(url) });
      throw new Error('EventSource is blocked in the Prebid artifact test');
    }
  };

  if (!('isSecureContext' in pageWindow)) {
    pageWindow.isSecureContext = true;
  }

  const consoleErrors = [];
  const consoleWarnings = [];
  pageWindow.console.error = vi.fn((...args) => consoleErrors.push(args.map(String).join(' ')));
  pageWindow.console.warn = vi.fn((...args) => consoleWarnings.push(args.map(String).join(' ')));

  return {
    fetchSpy,
    requests,
    consoleErrors,
    consoleWarnings,
    unexpectedTransports,
    blockedResourceRequests: pageWindow.__blockedResourceRequests,
  };
}

function expectNoUnexpectedNetworkActivity(stubs) {
  expect(stubs.unexpectedTransports).toEqual([]);
  expect(stubs.blockedResourceRequests).toEqual([]);
  expect(
    stubs.requests
      .map((entry) => new URL(requestUrl(entry.url ?? entry.resource), 'https://pub.example.com'))
      .filter((url) => url.origin !== 'https://pub.example.com')
      .map(String)
  ).toEqual([]);
}

function installServerState(
  pageWindow,
  { analytics = false, managedUserIds, auctionEnabled, relaySoftVendorException } = {}
) {
  pageWindow.eval('window.pbjs = { que: [], cmd: [] };');
  pageWindow.__tsjs_prebid = {
    rehostProtocolVersion: 1,
    clientSideBidders: [],
    serverSideBidders: ['appnexus'],
    ...(managedUserIds ? { managedUserIds } : {}),
    ...(auctionEnabled === undefined ? {} : { auctionEnabled }),
    ...(relaySoftVendorException === undefined ? {} : { relaySoftVendorException }),
  };

  if (analytics) {
    pageWindow.__analyticsLifecycle = {
      started: false,
      completed: false,
      error: undefined,
    };
    pageWindow.eval(`
      window.pbjs.que.push(function () {
        const state = window.__analyticsLifecycle;
        state.started = true;
        try {
          window.pbjs.enableAnalytics({
            provider: 'atsAnalytics',
            options: { pid: 'example-publisher-id' },
          });
          state.completed = true;
        } catch (error) {
          state.error = String(error && error.message ? error.message : error);
        }
      });
    `);
  }
}

function requestUrl(resource) {
  return typeof resource === 'string' ? resource : String(resource?.url ?? resource);
}

async function runAuction(pageWindow, fetchSpy) {
  const slot = pageWindow.document.createElement('div');
  slot.id = 'ad-slot-1';
  pageWindow.document.body.appendChild(slot);

  pageWindow.pbjs.requestBids({
    adUnits: [
      {
        code: 'ad-slot-1',
        mediaTypes: { banner: { sizes: [[300, 250]] } },
        bids: [
          { bidder: 'appnexus', params: { placementId: 1 } },
          { bidder: 'trustedServer', params: { storedRequest: undefined } },
        ],
      },
      {
        code: 'ad-slot-2',
        mediaTypes: { banner: { sizes: [[300, 250]] } },
        bids: [],
      },
    ],
    timeout: 1000,
  });

  await vi.waitFor(
    () => {
      expect(
        fetchSpy.mock.calls.some(([resource]) => requestUrl(resource).includes('/auction'))
      ).toBe(true);
    },
    { timeout: 10_000 }
  );

  const [resource, init] = fetchSpy.mock.calls.find(([target]) =>
    requestUrl(target).includes('/auction')
  );
  const body = init?.body ?? (typeof resource === 'object' ? await resource.text() : undefined);
  const method = init?.method ?? resource?.method;
  expect(method).toBe('POST');
  const payload = JSON.parse(body);
  const adUnit = payload.adUnits[0];
  expect(adUnit.code).toBe('ad-slot-1');
  const trustedServerBid = adUnit.bids.find((bid) => bid.bidder === 'trustedServer');
  expect(trustedServerBid.params.bidderParams).toEqual({ appnexus: { placementId: 1 } });
  expect(trustedServerBid.params).not.toHaveProperty('storedRequest');
  const generated = payload.adUnits.find((unit) => unit.code === 'ad-slot-2');
  expect(generated.bids[0].params).toEqual({ bidderParams: {}, storedRequest: false });
  return payload;
}

// Run one auction whose ad unit carries a trustedServer bid and a bid from a
// publisher alias of trustedServer, and wait for Prebid to finish it.
function runAliasAuction(pageWindow) {
  pageWindow.pbjs.aliasBidder('trustedServer', 'exampleAlias');
  const slot = pageWindow.document.createElement('div');
  slot.id = 'ad-slot-1';
  pageWindow.document.body.appendChild(slot);

  return new Promise((resolve) =>
    pageWindow.pbjs.requestBids({
      adUnits: [
        {
          code: 'ad-slot-1',
          mediaTypes: { banner: { sizes: [[300, 250]] } },
          bids: [
            { bidder: 'trustedServer', params: {} },
            { bidder: 'exampleAlias', params: {} },
          ],
        },
      ],
      timeout: 1000,
      bidsBackHandler: resolve,
    })
  );
}

// Every request, on any transport, that went to the auction endpoint.
function auctionRequests(stubs) {
  return stubs.requests.filter((entry) =>
    requestUrl(entry.url ?? entry.resource).includes('/auction')
  );
}

async function readPostedJson({ resource, init, body }) {
  const text =
    init?.body ?? body ?? (typeof resource === 'object' ? await resource.text() : undefined);
  return JSON.parse(text);
}

async function postedBidders(entry) {
  return (await readPostedJson(entry)).adUnits.flatMap((unit) =>
    unit.bids.map((bid) => bid.bidder)
  );
}

// The ad-unit codes in every POST /auction payload, sorted.
async function postedUnitCodes(stubs) {
  const codes = await Promise.all(
    auctionRequests(stubs).map(async (entry) =>
      (await readPostedJson(entry)).adUnits.map((unit) => unit.code)
    )
  );
  return codes.flat().sort();
}

function bannerUnit(code) {
  return { code, mediaTypes: { banner: { sizes: [[300, 250]] } }, bids: [] };
}

// Run one auction through the real requestBids and wait for Prebid to finish it.
function requestBidsAndWait(pageWindow, options) {
  for (const code of ['ad-slot-1', 'ad-slot-2']) {
    const slot = pageWindow.document.createElement('div');
    slot.id = code;
    pageWindow.document.body.appendChild(slot);
  }
  return new Promise((resolve) =>
    pageWindow.pbjs.requestBids({ ...options, timeout: 1000, bidsBackHandler: resolve })
  );
}

function hasTrustedServerBid(unit) {
  return unit.bids.some((bid) => bid.bidder === 'trustedServer');
}

function loadBundle(pageWindow, publisher, release = null) {
  pageWindow.eval(coreCode);
  pageWindow.eval(wrapPublisherFixture(publisher, shimCode, release));
}

function loadSynchronousBundle(pageWindow, publisher, beforeQueue) {
  pageWindow.pbjs.yield = false;
  pageWindow.__beforePublisherQueue = beforeQueue;
  loadBundle(pageWindow, publisher);
  expect(pageWindow.__tsjsPrebidShimInstalled).toBe(true);
}

describe('tsjs-prebid production artifacts', () => {
  it.each([
    { relaySoftVendorException: undefined, purpose2: true, mapping: undefined, auctionRequests: 0 },
    { relaySoftVendorException: false, purpose2: true, mapping: undefined, auctionRequests: 0 },
    { relaySoftVendorException: true, purpose2: true, mapping: undefined, auctionRequests: 1 },
    { relaySoftVendorException: true, purpose2: false, mapping: undefined, auctionRequests: 0 },
    { relaySoftVendorException: true, purpose2: true, mapping: 1, auctionRequests: 0 },
  ])(
    'enforces actual TCF rules for relay consent: %j',
    async ({ relaySoftVendorException, purpose2, mapping, auctionRequests }) => {
      const dom = createPage();
      try {
        const pageWindow = dom.window;
        const stubs = installNetworkAndConsoleStubs(pageWindow);
        installServerState(pageWindow, { relaySoftVendorException });
        loadSynchronousBundle(pageWindow, noAnalyticsArtifact);
        expect(pageWindow.pbjs.installedModules).toContain('tcfControl');

        // Grant purposes but no vendor identities: the first-party relay must
        // not inherit a third-party bidder's GVL identity or vendor exemption.
        const gdpr = {
          cmpApi: 'static',
          consentData: {
            gdprApplies: true,
            tcString: 'example-consent',
            purpose: { consents: { 1: true, 2: purpose2 }, legitimateInterests: {} },
            vendor: { consents: {}, legitimateInterests: {} },
          },
        };
        pageWindow.pbjs.setConfig({
          ...(mapping === undefined ? {} : { gvlMapping: { trustedServer: mapping } }),
          consentManagement: { gdpr },
        });
        const slot = pageWindow.document.createElement('div');
        slot.id = 'consent-slot';
        pageWindow.document.body.appendChild(slot);

        await new Promise((resolve) => {
          pageWindow.pbjs.requestBids({
            adUnits: [
              {
                code: slot.id,
                mediaTypes: { banner: { sizes: [[300, 250]] } },
                bids: [
                  { bidder: 'appnexus', params: { placementId: 1 } },
                  { bidder: 'rubicon', params: { accountId: 1, siteId: 1, zoneId: 1 } },
                ],
              },
            ],
            timeout: 1000,
            bidsBackHandler: resolve,
          });
        });

        const requests = stubs.fetchSpy.mock.calls.filter(
          ([resource]) => new URL(requestUrl(resource)).pathname === '/auction'
        );
        expect(requests).toHaveLength(auctionRequests);
        if (relaySoftVendorException !== true) {
          expect(pageWindow.pbjs.getConfig('consentManagement').gdpr).toEqual(gdpr);
        }
        const enforcement = pageWindow.pbjs
          .getEvents()
          .filter(({ eventType }) => eventType === 'tcf2Enforcement')
          .at(-1).args;
        expect(enforcement.biddersBlocked).toContain('rubicon');
        expect(enforcement.biddersBlocked.includes('trustedServer')).toBe(auctionRequests === 0);
        expectNoUnexpectedNetworkActivity(stubs);
      } finally {
        dom.window.close();
      }
    }
  );

  it.each([
    { label: 'an empty auction', auctionEnabled: true, adUnits: [] },
    {
      label: 'an auction while the relay is off',
      auctionEnabled: false,
      adUnits: [
        {
          code: 'relay-off-slot',
          mediaTypes: { banner: { sizes: [[300, 250]] } },
          bids: [{ bidder: 'rubicon', params: { accountId: 1, siteId: 1, zoneId: 1 } }],
        },
      ],
    },
  ])('leaves publisher consent rules unchanged for $label', async ({ auctionEnabled, adUnits }) => {
    const dom = createPage();
    try {
      const pageWindow = dom.window;
      const stubs = installNetworkAndConsoleStubs(pageWindow);
      installServerState(pageWindow, { relaySoftVendorException: true, auctionEnabled });
      loadSynchronousBundle(pageWindow, noAnalyticsArtifact);
      const gdpr = {
        cmpApi: 'static',
        consentData: {
          gdprApplies: true,
          tcString: 'example-consent',
          purpose: { consents: { 1: true, 2: true }, legitimateInterests: {} },
          vendor: { consents: {}, legitimateInterests: {} },
        },
      };
      pageWindow.pbjs.setConfig({ consentManagement: { gdpr } });

      await new Promise((resolve) => {
        pageWindow.pbjs.requestBids({ adUnits, timeout: 1000, bidsBackHandler: resolve });
      });

      expect(pageWindow.pbjs.getConfig('consentManagement').gdpr).toEqual(gdpr);
      expectNoUnexpectedNetworkActivity(stubs);
    } finally {
      dom.window.close();
    }
  });

  // Prebid 10.26's tcfControl falls back to each purpose's default rule when
  // an explicit `gdpr.rules` array omits it. The relay guard relies on that:
  // writing `rules: [basicAds]` must leave Purpose 1 enforcement in place, and
  // adding `basicAds` to a publisher's storage-only rules must match the
  // default Purpose 2 gate. These cases fail if a Prebid upgrade changes it.
  async function runRelayRulesPage({ relaySoftVendorException, purpose1, rules }) {
    const dom = createPage();
    const pageWindow = dom.window;
    const stubs = installNetworkAndConsoleStubs(pageWindow);
    installServerState(pageWindow, { relaySoftVendorException });
    loadSynchronousBundle(pageWindow, noAnalyticsArtifact);

    const gdpr = {
      cmpApi: 'static',
      consentData: {
        gdprApplies: true,
        tcString: 'example-consent',
        purpose: { consents: { 1: purpose1, 2: true }, legitimateInterests: {} },
        vendor: { consents: {}, legitimateInterests: {} },
        // Prebid checks vendorless modules such as SharedID against publisher
        // purpose consents.
        publisher: { consents: { 1: purpose1 }, legitimateInterests: {} },
      },
      ...(rules === undefined ? {} : { rules }),
    };
    pageWindow.pbjs.setConfig({
      consentManagement: { gdpr },
      userSync: {
        syncEnabled: false,
        userIds: [{ name: 'sharedId', storage: { type: 'cookie', name: '_pubcid', expires: 1 } }],
      },
    });
    const slot = pageWindow.document.createElement('div');
    slot.id = 'relay-rules-slot';
    pageWindow.document.body.appendChild(slot);

    await new Promise((resolve) => {
      pageWindow.pbjs.requestBids({
        adUnits: [
          {
            code: slot.id,
            mediaTypes: { banner: { sizes: [[300, 250]] } },
            bids: [
              { bidder: 'appnexus', params: { placementId: 1 } },
              { bidder: 'rubicon', params: { accountId: 1, siteId: 1, zoneId: 1 } },
            ],
          },
        ],
        timeout: 1000,
        bidsBackHandler: resolve,
      });
    });

    const enforcement = pageWindow.pbjs
      .getEvents()
      .filter(({ eventType }) => eventType === 'tcf2Enforcement')
      .at(-1).args;
    return {
      dom,
      stubs,
      enforcement,
      rules: pageWindow.pbjs.getConfig('consentManagement').gdpr.rules,
    };
  }

  it.each([
    { relaySoftVendorException: undefined, purpose1: false },
    { relaySoftVendorException: true, purpose1: false },
    { relaySoftVendorException: undefined, purpose1: true },
    { relaySoftVendorException: true, purpose1: true },
  ])(
    'keeps default Purpose 1 storage enforcement when the relay writes basic-ads rules: %j',
    async ({ relaySoftVendorException, purpose1 }) => {
      const page = await runRelayRulesPage({ relaySoftVendorException, purpose1 });
      try {
        if (relaySoftVendorException) {
          // The relay replaced the absent rule set with a basic-ads rule only.
          expect(page.rules).toEqual([
            expect.objectContaining({
              purpose: 'basicAds',
              softVendorExceptions: ['trustedServer'],
            }),
          ]);
        } else {
          expect(page.rules).toBeUndefined();
        }
        // SharedID is vendorless, so Purpose 1 alone decides its device access.
        expect(page.enforcement.storageBlocked.includes('sharedId')).toBe(!purpose1);
        expectNoUnexpectedNetworkActivity(page.stubs);
      } finally {
        page.dom.window.close();
      }
    }
  );

  it.each([undefined, true])(
    'keeps the default basic-ads gate for publisher storage-only rules, relay exception %s',
    async (relaySoftVendorException) => {
      const storageRule = { purpose: 'storage', enforcePurpose: true, enforceVendor: true };
      const page = await runRelayRulesPage({
        relaySoftVendorException,
        purpose1: true,
        rules: [storageRule],
      });
      try {
        expect(page.rules[0]).toEqual(storageRule);
        // Without the relay rule, Prebid still applies its default basic-ads
        // gate: the vendorless relay and rubicon are both blocked. The relay
        // rule changes only the relay's outcome.
        expect(page.enforcement.biddersBlocked).toContain('rubicon');
        expect(page.enforcement.biddersBlocked.includes('trustedServer')).toBe(
          relaySoftVendorException !== true
        );
        expectNoUnexpectedNetworkActivity(page.stubs);
      } finally {
        page.dom.window.close();
      }
    }
  );

  it('keeps the served shim Prebid-free', () => {
    expect(analyticsArtifact).toContain(prebidVersion);
    expect(analyticsArtifact).toContain('_pbjsGlobals');
    expect(shimCode).not.toContain(prebidVersion);
    expect(shimCode).not.toContain('_pbjsGlobals');
    // The minified rehost + identity shim, with Relay consent handling, the GPP
    // US refusal rule, auction floors, auction context and forward-only EIDs,
    // measures 76,455 bytes. Leave about 1 KB for small changes without
    // letting Prebid itself slip into the shim.
    expect(Buffer.byteLength(shimCode)).toBeLessThan(77_500);
    expect(shimCode).toContain('markWinningBidAsUsed');
  });

  it.each([true, false])(
    'installs before publisher callbacks with yield=%s',
    async (yieldQueue) => {
      const dom = createPage();
      try {
        const pageWindow = dom.window;
        const stubs = installNetworkAndConsoleStubs(pageWindow);
        installServerState(pageWindow, { analytics: true });

        pageWindow.pbjs.yield = yieldQueue;
        pageWindow.__tsjs_prebid.tsGitVersion = 'example-server-release';
        let readyAtFirstCallback = false;
        pageWindow.pbjs.que.unshift(() => {
          readyAtFirstCallback = pageWindow.__tsjsPrebidShimInstalled === true;
        });
        let registerSpy;
        pageWindow.__beforePublisherQueue = () => {
          const register = pageWindow.pbjs.registerBidAdapter.bind(pageWindow.pbjs);
          registerSpy = vi.fn(register);
          pageWindow.pbjs.registerBidAdapter = registerSpy;
        };
        loadBundle(pageWindow, analyticsArtifact, 'example-package-release');
        await vi.waitFor(() => {
          const state = pageWindow.__analyticsLifecycle;
          expect(state.error).toBeUndefined();
          expect(state.completed).toBe(true);
        });

        expect(readyAtFirstCallback).toBe(true);
        expect(
          stubs.consoleWarnings.some((message) =>
            message.includes('bundle and server TS versions differ')
          )
        ).toBe(true);
        expect(pageWindow.__analyticsLifecycle.started).toBe(true);
        expect(
          stubs.consoleErrors.some((message) =>
            message.includes("no analytics adapter found in registry for 'atsAnalytics'")
          )
        ).toBe(false);
        expect(
          [...stubs.consoleErrors, ...stubs.consoleWarnings].some((message) =>
            message.includes('Error processing command')
          )
        ).toBe(false);

        const trustedServerRegistrations = registerSpy.mock.calls.filter(
          ([, bidderCode]) => bidderCode === 'trustedServer'
        );
        expect(trustedServerRegistrations).toHaveLength(1);
        const wrappedRequestBids = pageWindow.pbjs.requestBids;
        pageWindow.eval(wrapPublisherFixture(analyticsArtifact, shimCode));
        expect(pageWindow.pbjs.requestBids).toBe(wrappedRequestBids);
        expect(pageWindow.__tsjsPrebidShimInstalled).toBe(true);

        await runAuction(pageWindow, stubs.fetchSpy);
        expectNoUnexpectedNetworkActivity(stubs);
      } finally {
        dom.window.close();
      }
    },
    60_000
  );

  it('owns the managed User ID entry against publisher setConfig and mergeConfig', async () => {
    const dom = createPage();
    try {
      const pageWindow = dom.window;
      installNetworkAndConsoleStubs(pageWindow);
      installServerState(pageWindow, {
        managedUserIds: [
          {
            name: 'identityLink',
            params: { pid: '999', notUse3P: false },
            storage: {
              type: 'cookie',
              name: 'idl_env',
              expires: 15,
              refreshInSeconds: 1800,
            },
          },
        ],
      });

      pageWindow.pbjs.yield = false;
      loadBundle(pageWindow, managedUserIdArtifact);
      expect(pageWindow.pbjs.installedModules).toEqual(
        expect.arrayContaining(['sharedIdSystem', 'identityLinkIdSystem'])
      );

      pageWindow.pbjs.setConfig({ userSync: { userIds: [{ name: 'sharedId' }] } });

      // Managed IDs remain deferred until the publisher supplies its consent policy.
      expect(
        pageWindow.pbjs.getConfig('userSync.userIds').some(({ name }) => name === 'identityLink')
      ).toBe(false);

      pageWindow.pbjs.setConfig({
        consentManagement: {
          gdpr: { cmpApi: 'static', consentData: { gdprApplies: false } },
        },
      });

      pageWindow.pbjs.requestBids({ adUnits: [] });

      expect(pageWindow.pbjs.getConfig('userSync.userIds')).toEqual(
        expect.arrayContaining([
          expect.objectContaining({ name: 'sharedId' }),
          expect.objectContaining({
            name: 'identityLink',
            params: { pid: '999', notUse3P: false },
            storage: expect.objectContaining({ name: 'idl_env' }),
          }),
        ])
      );

      // Characterize the pinned Prebid artifact: partial userSync updates retain
      // its effective User ID list, including the operator-managed entry.
      pageWindow.pbjs.setConfig({ userSync: { syncDelay: 50 } });

      const userIdsAfterPartialUpdate = pageWindow.pbjs.getConfig('userSync.userIds');
      expect(userIdsAfterPartialUpdate.filter(({ name }) => name === 'identityLink')).toEqual([
        expect.objectContaining({
          name: 'identityLink',
          params: { pid: '999', notUse3P: false },
        }),
      ]);
      expect(userIdsAfterPartialUpdate).toEqual(
        expect.arrayContaining([expect.objectContaining({ name: 'sharedId' })])
      );
      expect(pageWindow.pbjs.getConfig('userSync.syncDelay')).toBe(50);

      // Exercise the real Prebid mergeConfig implementation. It closes over
      // Prebid's internal setConfig, so the shim must guard mergeConfig itself
      // to prevent a publisher-owned duplicate from bypassing the setConfig guard.
      pageWindow.pbjs.mergeConfig({
        userSync: {
          userIds: [
            { name: 'sharedId' },
            { name: 'identityLink', params: { pid: 'publisher-value' } },
          ],
        },
      });

      const mergedUserIds = pageWindow.pbjs.getConfig('userSync.userIds');
      expect(mergedUserIds.filter(({ name }) => name === 'identityLink')).toEqual([
        expect.objectContaining({
          name: 'identityLink',
          params: { pid: '999', notUse3P: false },
        }),
      ]);
      expect(mergedUserIds).toEqual(
        expect.arrayContaining([expect.objectContaining({ name: 'sharedId' })])
      );

      // requestBids leaves User ID submodule work in flight. Let it settle
      // before closing the window, or jsdom tears down under it and the
      // rejection surfaces as an unhandled error.
      await new Promise((resolve) => setTimeout(resolve, 100));
    } finally {
      dom.window.close();
    }
  }, 60_000);

  it('preserves auction behavior when analytics is omitted', async () => {
    const dom = createPage();
    try {
      const pageWindow = dom.window;
      const stubs = installNetworkAndConsoleStubs(pageWindow);
      installServerState(pageWindow);

      pageWindow.pbjs.yield = false;
      loadBundle(pageWindow, noAnalyticsArtifact);
      expect(pageWindow.pbjs.installedModules).not.toContain('atsAnalyticsAdapter');
      await runAuction(pageWindow, stubs.fetchSpy);
      expectNoUnexpectedNetworkActivity(stubs);
    } finally {
      dom.window.close();
    }
  }, 60_000);

  it('sends Permutive context registered by a separate bundle to /auction', async () => {
    const dom = createPage();
    try {
      const pageWindow = dom.window;
      const stubs = installNetworkAndConsoleStubs(pageWindow);
      installServerState(pageWindow);
      // A present SDK global stops the Permutive bundle from polling for it.
      pageWindow.permutive = { config: {} };
      pageWindow.localStorage.setItem(
        'permutive-app',
        JSON.stringify({ core: { cohorts: { all: ['111', '222'] } } })
      );

      // Core and Permutive are separate IIFEs from the deferred Prebid
      // artifact, so each carries its own copy of the context registry code.
      pageWindow.pbjs.yield = false;
      pageWindow.eval(coreCode);
      pageWindow.eval(permutiveCode);
      pageWindow.eval(wrapPublisherFixture(noAnalyticsArtifact, shimCode, null));
      const payload = await runAuction(pageWindow, stubs.fetchSpy);

      expect(payload.config).toEqual({ permutive_segments: ['111', '222'] });
      expectNoUnexpectedNetworkActivity(stubs);
    } finally {
      dom.window.close();
    }
  }, 60_000);

  it('sends no POST /auction from trustedServer or its alias while the auction is off', async () => {
    const dom = createPage();
    try {
      const pageWindow = dom.window;
      const stubs = installNetworkAndConsoleStubs(pageWindow);
      installServerState(pageWindow, { auctionEnabled: false });

      loadSynchronousBundle(pageWindow, noAnalyticsArtifact);
      await runAliasAuction(pageWindow);

      expect(auctionRequests(stubs)).toEqual([]);
      expectNoUnexpectedNetworkActivity(stubs);
    } finally {
      dom.window.close();
    }
  }, 60_000);

  it('posts to /auction from trustedServer and its alias when the injected config omits auctionEnabled', async () => {
    const dom = createPage();
    try {
      const pageWindow = dom.window;
      const stubs = installNetworkAndConsoleStubs(pageWindow);
      installServerState(pageWindow);

      loadSynchronousBundle(pageWindow, noAnalyticsArtifact);
      await runAliasAuction(pageWindow);

      const bidders = await Promise.all(auctionRequests(stubs).map(postedBidders));
      expect(bidders.flat().sort()).toEqual(['exampleAlias', 'trustedServer']);
      expectNoUnexpectedNetworkActivity(stubs);
    } finally {
      dom.window.close();
    }
  }, 60_000);

  // RTD providers merge EIDs into the auction's copy of the global ortb2
  // config, which the trustedServer adapter receives as bidderRequest.ortb2.
  it('forwards an EID an RTD submodule adds to the auction as forwardOnlyEids', async () => {
    const dom = createPage();
    try {
      const pageWindow = dom.window;
      const stubs = installNetworkAndConsoleStubs(pageWindow);
      installServerState(pageWindow);

      const configuredEid = {
        source: 'configured.example.com',
        uids: [{ id: 'configured-uid', atype: 1 }],
      };
      loadSynchronousBundle(pageWindow, rtdArtifact);
      expect(pageWindow.pbjs.installedModules).toEqual(expect.arrayContaining(['rtdModule']));
      pageWindow.pbjs.setConfig({
        ortb2: { user: { ext: { eids: [configuredEid] } } },
        realTimeData: {
          auctionDelay: 100,
          dataProviders: [{ name: 'exampleRtd', waitForIt: true }],
        },
      });
      await requestBidsAndWait(pageWindow, { adUnits: [bannerUnit('ad-slot-1')] });

      const posted = auctionRequests(stubs);
      expect(posted).toHaveLength(1);
      const { resource, init, body } = posted[0];
      const payload = JSON.parse(
        init?.body ?? body ?? (typeof resource === 'object' ? await resource.text() : undefined)
      );
      expect(payload.eids).toEqual([configuredEid]);
      expect(payload.forwardOnlyEids).toEqual([rtdEid]);
      expect(JSON.stringify(pageWindow.pbjs.getConfig('ortb2'))).not.toContain(rtdEid.source);
      expectNoUnexpectedNetworkActivity(stubs);
    } finally {
      dom.window.close();
    }
  }, 60_000);

  // Real Prebid 10.26 decides which units an auction covers. The shim must add
  // its bid to exactly those units: the /auction payload shows the units it
  // missed, and the untouched units show the ones it would have over-selected.
  it.each([
    ['a single adUnitCodes string', { adUnitCodes: 'ad-slot-1' }, ['ad-slot-1']],
    ['an empty adUnitCodes list', { adUnitCodes: [] }, ['ad-slot-1', 'ad-slot-2']],
  ])(
    'selects global ad units as Prebid does for %s',
    async (_, options, selected) => {
      const dom = createPage();
      try {
        const pageWindow = dom.window;
        const stubs = installNetworkAndConsoleStubs(pageWindow);
        installServerState(pageWindow);

        loadSynchronousBundle(pageWindow, noAnalyticsArtifact);
        pageWindow.pbjs.addAdUnits([bannerUnit('ad-slot-1'), bannerUnit('ad-slot-2')]);
        await requestBidsAndWait(pageWindow, options);

        expect(await postedUnitCodes(stubs)).toEqual(selected);
        for (const unit of pageWindow.pbjs.adUnits) {
          expect(
            hasTrustedServerBid(unit),
            `${unit.code} should get a bid only when selected`
          ).toBe(selected.includes(unit.code));
        }
        expectNoUnexpectedNetworkActivity(stubs);
      } finally {
        dom.window.close();
      }
    },
    60_000
  );

  it('sends the publisher priceFloors floor on the folded trustedServer unit', async () => {
    const dom = createPage();
    try {
      const pageWindow = dom.window;
      const stubs = installNetworkAndConsoleStubs(pageWindow);
      installServerState(pageWindow);

      loadSynchronousBundle(pageWindow, floorsArtifact);
      expect(pageWindow.pbjs.installedModules).toContain('priceFloors');
      pageWindow.pbjs.setConfig({
        floors: {
          data: {
            currency: 'USD',
            schema: { fields: ['mediaType'] },
            values: { banner: 0.1, video: 0.25 },
          },
        },
      });
      await requestBidsAndWait(pageWindow, {
        adUnits: [
          {
            code: 'ad-slot-1',
            mediaTypes: { banner: { sizes: [[300, 250]] } },
            bids: [{ bidder: 'appnexus', params: { placementId: 1 } }],
          },
        ],
      });

      const [request] = auctionRequests(stubs);
      const text = request.init?.body ?? request.body ?? (await request.resource.text());
      const [unit] = JSON.parse(text).adUnits;
      expect(unit.code).toBe('ad-slot-1');
      expect(unit.bids.map((bid) => bid.bidder)).toEqual(['trustedServer']);
      expect(unit).toMatchObject({ bidfloor: 0.1, bidfloorcur: 'USD' });
      expectNoUnexpectedNetworkActivity(stubs);
    } finally {
      dom.window.close();
    }
  }, 60_000);

  it('sends the lowest per-size priceFloors floor, not a higher default', async () => {
    const dom = createPage();
    try {
      const pageWindow = dom.window;
      const stubs = installNetworkAndConsoleStubs(pageWindow);
      installServerState(pageWindow);

      loadSynchronousBundle(pageWindow, floorsArtifact);
      // priceFloors stores `default` as the `*|*` rule, which a wildcard-size
      // getFloor query matches before any per-size rule.
      pageWindow.pbjs.setConfig({
        floors: {
          data: {
            currency: 'USD',
            schema: { fields: ['mediaType', 'size'] },
            values: { 'banner|300x250': 0.5, 'banner|728x90': 0.8 },
            default: 1.0,
          },
        },
      });
      await requestBidsAndWait(pageWindow, {
        adUnits: [
          {
            code: 'ad-slot-1',
            mediaTypes: {
              banner: {
                sizes: [
                  [300, 250],
                  [728, 90],
                ],
              },
            },
            bids: [{ bidder: 'appnexus', params: { placementId: 1 } }],
          },
        ],
      });

      const [request] = auctionRequests(stubs);
      const text = request.init?.body ?? request.body ?? (await request.resource.text());
      const [unit] = JSON.parse(text).adUnits;
      expect(unit).toMatchObject({ bidfloor: 0.5, bidfloorcur: 'USD' });
      expectNoUnexpectedNetworkActivity(stubs);
    } finally {
      dom.window.close();
    }
  }, 60_000);

  it('narrows explicit adUnits by adUnitCodes as Prebid does', async () => {
    const dom = createPage();
    try {
      const pageWindow = dom.window;
      const stubs = installNetworkAndConsoleStubs(pageWindow);
      installServerState(pageWindow);

      loadSynchronousBundle(pageWindow, noAnalyticsArtifact);
      const selectedUnit = bannerUnit('ad-slot-1');
      const otherUnit = bannerUnit('ad-slot-2');
      await requestBidsAndWait(pageWindow, {
        adUnits: [selectedUnit, otherUnit],
        adUnitCodes: ['ad-slot-1'],
      });

      expect(await postedUnitCodes(stubs)).toEqual(['ad-slot-1']);
      expect(hasTrustedServerBid(selectedUnit)).toBe(true);
      expect(otherUnit.bids).toEqual([]);
      expectNoUnexpectedNetworkActivity(stubs);
    } finally {
      dom.window.close();
    }
  }, 60_000);

  it.each([undefined, 99])('does not stall the publisher queue for protocol %s', (protocol) => {
    const dom = createPage();
    try {
      const pageWindow = dom.window;
      const stubs = installNetworkAndConsoleStubs(pageWindow);
      installServerState(pageWindow);
      pageWindow.pbjs.yield = false;
      pageWindow.__tsjs_prebid.rehostProtocolVersion = protocol;
      const callback = vi.fn();
      pageWindow.pbjs.que.push(callback);
      loadBundle(pageWindow, noAnalyticsArtifact);
      expect(callback).toHaveBeenCalledTimes(1);
      expect(pageWindow.__tsjsPrebidShimInstalled).toBeUndefined();
      expect(
        stubs.consoleWarnings.some((message) =>
          message.includes('incompatible server rehost protocol')
        )
      ).toBe(true);
    } finally {
      dom.window.close();
    }
  });

  it('leaves the publisher script running if its queue cannot be prepended to', () => {
    const dom = createPage();
    try {
      const pageWindow = dom.window;
      const stubs = installNetworkAndConsoleStubs(pageWindow);
      installServerState(pageWindow);
      pageWindow.pbjs.que = Object.preventExtensions([]);
      loadBundle(pageWindow, 'window.publisherSuffixRan = true;');
      expect(pageWindow.publisherSuffixRan).toBe(true);
      expect(pageWindow.__tsjsPrebidShimInstalled).toBeUndefined();
      expect(stubs.consoleWarnings.some((message) => message.includes('cannot prepend'))).toBe(
        true
      );
    } finally {
      dom.window.close();
    }
  });

  it('reports an already loaded publisher build without installing', () => {
    const dom = createPage();
    try {
      const pageWindow = dom.window;
      const stubs = installNetworkAndConsoleStubs(pageWindow);
      installServerState(pageWindow);
      pageWindow.pbjs.yield = false;
      pageWindow.eval(noAnalyticsArtifact);
      const original = pageWindow.pbjs.requestBids;
      loadBundle(pageWindow, noAnalyticsArtifact);
      expect(pageWindow.pbjs.requestBids).toBe(original);
      expect(pageWindow.__tsjsPrebidShimInstalled).toBeUndefined();
      expect(
        stubs.consoleWarnings.some((message) => message.includes('Prebid already loaded'))
      ).toBe(true);
    } finally {
      dom.window.close();
    }
  });
});

describe('active trace through real Prebid 10.26 registered adapters', () => {
  function tracedPage(mode) {
    const dom = createPage();
    const pageWindow = dom.window;
    const stubs = installNetworkAndConsoleStubs(pageWindow);
    installServerState(pageWindow);
    pageWindow.TextEncoder = TextEncoder;
    pageWindow.__tsjs_trace_active = true;
    let spec;
    pageWindow.pbjs.yield = false;
    pageWindow.__beforePublisherQueue = () => {
      pageWindow.pbjs.setConfig({ bidderTimeout: 25 });
      const register = pageWindow.pbjs.registerBidAdapter.bind(pageWindow.pbjs);
      pageWindow.pbjs.registerBidAdapter = (adapter, code, registered) => {
        if (code === 'trustedServer') {
          spec = registered;
          if (typeof registered.onTimeout === 'function')
            registered.onTimeout = vi.fn(registered.onTimeout);
          if (typeof registered.onBidderError === 'function')
            registered.onBidderError = vi.fn(registered.onBidderError);
        }
        return register(adapter, code, registered);
      };
    };
    if (mode === 'timeout') stubs.fetchSpy.mockImplementation(() => new Promise(() => {}));
    if (mode === 'error') stubs.fetchSpy.mockRejectedValue(new Error('private-network-error'));
    loadBundle(pageWindow, noAnalyticsArtifact);
    return { dom, pageWindow, stubs, spec };
  }
  function auction(pageWindow, timeout = 25, bidId) {
    return new Promise((resolve) =>
      pageWindow.pbjs.requestBids({
        adUnits: [
          {
            code: 'example-trace-unit',
            mediaTypes: { banner: { sizes: [[300, 250]] } },
            bids: [{ bidder: 'trustedServer', params: {}, ...(bidId ? { bid_id: bidId } : {}) }],
          },
        ],
        timeout,
        bidsBackHandler: resolve,
      })
    );
  }
  it.each(['timeout', 'error'])(
    'routes actual %s through registerBidAdapter/newBidder/adapterManager exactly once',
    async (mode) => {
      const { dom, pageWindow, stubs, spec } = tracedPage(mode);
      try {
        expect(spec.onTimeout).toEqual(expect.any(Function));
        expect(spec.onBidderError).toEqual(expect.any(Function));
        const bidderEvents = [];
        pageWindow.pbjs.onEvent(mode === 'timeout' ? 'bidTimeout' : 'bidderError', (event) =>
          bidderEvents.push(event)
        );
        const completed = auction(pageWindow);
        await vi.waitFor(
          () => expect(mode === 'timeout' ? spec.onTimeout : spec.onBidderError).toHaveBeenCalled(),
          { timeout: 5000 }
        );
        await completed;
        const captured = pageWindow.tsjs.traceEvidence.snapshot();
        expect(pageWindow.tsjs.traceEvidence.captureStatus()).toBe('unavailable');
        expect(captured.value.issues).toEqual(['evidence_transport_failed']);
        expect(captured.value.slotCorrelations).toEqual([]);
        expect(bidderEvents.length).toBeGreaterThan(0);
        expect(JSON.stringify(captured)).not.toContain('private-network-error');
        const callback = mode === 'timeout' ? spec.onTimeout : spec.onBidderError;
        callback(...callback.mock.calls[0]);
        expect(pageWindow.tsjs.traceEvidence.snapshot()).toEqual(captured);
        expectNoUnexpectedNetworkActivity(stubs);
      } finally {
        dom.window.dispatchEvent(new dom.window.PageTransitionEvent('pagehide'));
        dom.window.close();
      }
    },
    10000
  );
  it('consumes readable optional evidence in the real registered interpretResponse before the ordinary no-bid callback', async () => {
    const { dom, pageWindow, stubs } = tracedPage('response');
    try {
      stubs.fetchSpy.mockImplementation(async (_resource, init) => {
        const payload = JSON.parse(init?.body ?? (await _resource.text()));
        const ref = payload.adUnits[0].ext.trusted_server.trace_slot_ref;
        return new Response(
          JSON.stringify({
            seatbid: [],
            ext: {
              trusted_server: {
                trace_auction: {
                  schema_version: 1,
                  evidence: {
                    schema_version: 1,
                    diagnostic_auction_id: 'ts-auc-1234567812344abc8def123456789abc',
                    source: 'auction_api',
                    terminal_status: 'completed',
                    provider_calls: [],
                    slots: [
                      {
                        slot_number: 1,
                        slot_ref: ref,
                        requested_sizes: [[300, 250]],
                        returned_bid_count: 0,
                        candidate: 'no_candidate',
                      },
                    ],
                    truncation: {
                      omitted_provider_calls: 0,
                      omitted_slots: 0,
                      omitted_nested_values: 0,
                    },
                    coverage: { provider_to_slot_no_bid: 'unavailable' },
                  },
                },
              },
            },
          }),
          { status: 200, headers: { 'Content-Type': 'application/json' } }
        );
      });
      await auction(pageWindow, 1000);
      expect(pageWindow.tsjs.traceEvidence.captureStatus()).toBe('complete');
      const captured = pageWindow.tsjs.traceEvidence.snapshot().value;
      expect(captured.serverAuctions).toHaveLength(1);
      expect(captured.issues).toEqual(['correlation_unavailable']);
      expect(captured.slotCorrelations).toEqual([]);
      expectNoUnexpectedNetworkActivity(stubs);
    } finally {
      dom.window.dispatchEvent(new dom.window.PageTransitionEvent('pagehide'));
      dom.window.close();
    }
  }, 10000);
  it.each(['timeout', 'error'])(
    'preserves a newer reused bid ID through a repeated old actual %s hook',
    async (mode) => {
      const { dom, pageWindow, stubs, spec } = tracedPage(mode);
      try {
        const callback = mode === 'timeout' ? spec.onTimeout : spec.onBidderError;
        const first = auction(pageWindow, 25, 'example-reused-bid');
        await vi.waitFor(() => expect(callback).toHaveBeenCalled(), { timeout: 5000 });
        await first;
        const oldArguments = callback.mock.calls[0];
        const oldBids = mode === 'timeout' ? oldArguments[0] : oldArguments[0].bidderRequest.bids;
        expect(oldBids[0].bidId).toBe('example-reused-bid');
        expect(oldBids[0].bidderRequestId).toEqual(expect.any(String));
        let deliver;
        let nextPayload;
        stubs.fetchSpy.mockImplementation(async (resource, init) => {
          nextPayload = JSON.parse(init?.body ?? (await resource.text()));
          return await new Promise((resolve) => {
            deliver = resolve;
          });
        });
        const build = spec.buildRequests;
        let nextBids;
        spec.buildRequests = (...args) => {
          nextBids = args[0];
          return build(...args);
        };
        const next = auction(pageWindow, 2000, 'example-reused-bid');
        await vi.waitFor(() => expect(deliver).toEqual(expect.any(Function)));
        expect(nextBids[0].bidId).toBe(oldBids[0].bidId);
        expect(nextBids[0].bidderRequestId).not.toBe(oldBids[0].bidderRequestId);
        callback(...oldArguments);
        deliver(
          new Response(
            JSON.stringify({
              seatbid: [],
              ext: {
                trusted_server: {
                  trace_auction: {
                    schema_version: 1,
                    evidence: {
                      schema_version: 1,
                      diagnostic_auction_id: 'ts-auc-1234567812344abc8def123456789abc',
                      source: 'auction_api',
                      terminal_status: 'completed',
                      provider_calls: [],
                      slots: [
                        {
                          slot_number: 1,
                          slot_ref: nextPayload.adUnits[0].ext.trusted_server.trace_slot_ref,
                          requested_sizes: [[300, 250]],
                          returned_bid_count: 0,
                          candidate: 'no_candidate',
                        },
                      ],
                      truncation: {
                        omitted_provider_calls: 0,
                        omitted_slots: 0,
                        omitted_nested_values: 0,
                      },
                      coverage: { provider_to_slot_no_bid: 'unavailable' },
                    },
                  },
                },
              },
            }),
            { status: 200, headers: { 'Content-Type': 'application/json' } }
          )
        );
        await next;
        const capture = pageWindow.tsjs.traceEvidence.snapshot().value;
        expect(capture.serverAuctions).toHaveLength(1);
        expect(capture.issues).toEqual(['evidence_transport_failed', 'correlation_unavailable']);
        expect(capture.slotCorrelations).toEqual([]);
        expectNoUnexpectedNetworkActivity(stubs);
      } finally {
        dom.window.dispatchEvent(new dom.window.PageTransitionEvent('pagehide'));
        dom.window.close();
      }
    },
    10000
  );
});

describe('GPP US refusal through the production artifacts', () => {
  const nativeEid = { source: 'pubcid.org', uids: [{ id: 'synthetic-pubcid', atype: 1 }] };

  // A synthetic GPP 1.1 CMP holding one ready usnat reading. The publisher does
  // not configure Prebid's GPP consent management, so only the shim reads it.
  function installGppCmp(pageWindow, refused) {
    const optOut = refused ? 1 : 2;
    const state = {
      gppVersion: '1.1',
      cmpStatus: 'loaded',
      signalStatus: 'ready',
      gppString: 'DBABLA~synthetic',
      applicableSections: [7],
      parsedSections: {
        usnat: usnat({
          SaleOptOut: optOut,
          SharingOptOut: optOut,
          TargetedAdvertisingOptOut: optOut,
        }),
      },
    };
    pageWindow.eval(`
      (function () {
        const state = ${JSON.stringify(state)};
        window.__gpp = function (command, callback) {
          if (command === 'ping') callback(state, true);
          else if (command === 'addEventListener') {
            callback({ eventName: 'listenerRegistered', listenerId: 1, data: true, pingData: state }, true);
          } else callback(undefined, false);
        };
      })();
    `);
  }

  async function auctionWithGpp(refused) {
    const dom = createPage();
    try {
      const pageWindow = dom.window;
      const stubs = installNetworkAndConsoleStubs(pageWindow);
      installServerState(pageWindow);
      installGppCmp(pageWindow, refused);
      pageWindow.pbjs.que.push(() =>
        pageWindow.pbjs.setConfig({
          userSync: {
            auctionDelay: 0,
            syncEnabled: false,
            userIds: [{ name: 'sharedId', value: { pubcid: 'synthetic-pubcid' } }],
          },
        })
      );
      loadSynchronousBundle(pageWindow, noAnalyticsArtifact);
      await requestBidsAndWait(pageWindow, {
        adUnits: [
          {
            code: 'ad-slot-1',
            mediaTypes: { banner: { sizes: [[300, 250]] } },
            bids: [{ bidder: 'trustedServer', params: {} }],
          },
        ],
      });

      const posted = auctionRequests(stubs);
      expect(posted).toHaveLength(1);
      const payload = await readPostedJson(posted[0]);
      expect(pageWindow.pbjs.getUserIdsAsEids()).toEqual([nativeEid]);
      expectNoUnexpectedNetworkActivity(stubs);
      return {
        payload,
        eidsCookie: pageWindow.document.cookie
          .split('; ')
          .some((part) => part.startsWith('ts-eids=')),
      };
    } finally {
      dom.window.close();
    }
  }

  it('posts /auction without EIDs or ts-eids after an applicable refusal', async () => {
    const { payload, eidsCookie } = await auctionWithGpp(true);
    expect(payload.adUnits.map((unit) => unit.code)).toEqual(['ad-slot-1']);
    expect(payload).not.toHaveProperty('eids');
    expect(eidsCookie).toBe(false);
  }, 60_000);

  it('posts /auction with the native EID when the applicable section allows it', async () => {
    const { payload, eidsCookie } = await auctionWithGpp(false);
    expect(payload.adUnits.map((unit) => unit.code)).toEqual(['ad-slot-1']);
    expect(payload.eids).toEqual([nativeEid]);
    expect(eidsCookie).toBe(true);
  }, 60_000);
});

describe('identity-only mode through the production Prebid bidder consumer', () => {
  it.each([false, true])(
    'deduplicates native overlap in the publisher PBS payload with gzip=%s',
    async (gzip) => {
      const dom = createPage();
      try {
        const pageWindow = dom.window;
        const stubs = installNetworkAndConsoleStubs(pageWindow);
        installServerState(pageWindow);
        pageWindow.TextDecoder = TextDecoder;
        pageWindow.TextEncoder = TextEncoder;
        pageWindow.Blob = Blob;
        pageWindow.CompressionStream = CompressionStream;
        // Prebid 11.41+ probes gzip support with a DecompressionStream round trip via Response.
        pageWindow.DecompressionStream = DecompressionStream;
        pageWindow.Response = Response;
        pageWindow.__tsjs_prebid.mode = 'identity';
        loadSynchronousBundle(pageWindow, serverArtifact);
        const pbjs = pageWindow.pbjs;
        const native = { source: 'pubcid.org', uids: [{ id: 'server-overlap', atype: 1 }] };
        pageWindow.document.cookie = `__Host-ts-eids-mirror=${Buffer.from(JSON.stringify({ v: 1, eids: [native] })).toString('base64url')}; Path=/; Secure`;
        // Gzip compresses the payload asynchronously before sending; a short
        // auction timeout let a loaded runner end the auction before the request.
        pbjs.setConfig({
          bidderTimeout: 1000,
          s2sConfig: {
            enabled: true,
            endpointCompression: gzip,
            accountId: 'example-account',
            bidders: ['exampleServer'],
            allowUnknownBidderCodes: true,
            timeout: 1000,
            endpoint: 'https://pbs.example.com/openrtb2/auction',
          },
          userSync: {
            auctionDelay: 100,
            userIds: [{ name: 'sharedId', value: { pubcid: 'server-overlap' } }],
          },
        });
        await pbjs.requestBids({
          adUnits: [
            {
              code: 'server-duplicate-unit',
              mediaTypes: { banner: { sizes: [[300, 250]] } },
              bids: [{ bidder: 'exampleServer', params: { placementId: 'example' } }],
            },
          ],
        });
        const requests = stubs.requests.filter((request) =>
          requestUrl(request.url ?? request.resource).includes('pbs.example.com/openrtb2/auction')
        );
        expect(requests).toHaveLength(1);
        const request = requests[0];
        const body =
          request.body ??
          request.init?.body ??
          (typeof request.resource === 'object'
            ? new Uint8Array(await request.resource.arrayBuffer())
            : new URL(requestUrl(request.url ?? request.resource)).searchParams.get('data'));
        const payload = JSON.parse(
          gzip
            ? gunzipSync(body).toString()
            : typeof body === 'string'
              ? body
              : Buffer.from(body).toString()
        );
        expect(new URL(requestUrl(request.url ?? request.resource)).searchParams.has('gzip')).toBe(
          gzip
        );
        expect(payload.user.ext.eids).toEqual([native]);
        expect(pbjs.getUserIdsAsEids()).toEqual([native]);
      } finally {
        dom.window.close();
      }
    }
  );

  it.each(
    ['cold', 'warm'].flatMap((initialization) =>
      ['same', 'id', 'atype', 'uid-metadata', 'eid-metadata', 'publisher'].map((variant) => [
        initialization,
        variant,
      ])
    )
  )(
    'deduplicates native overlap after %s initialization while preserving %s identity data',
    async (initialization, variant) => {
      const dom = createPage();
      try {
        const pageWindow = dom.window;
        const stubs = installNetworkAndConsoleStubs(pageWindow);
        installServerState(pageWindow);
        pageWindow.TextDecoder = TextDecoder;
        pageWindow.__tsjs_prebid.mode = 'identity';
        loadSynchronousBundle(pageWindow, noAnalyticsArtifact);
        const pbjs = pageWindow.pbjs;
        const received = [];
        const code = 'exampleDuplicateConsumer';
        pbjs.registerBidAdapter(undefined, code, {
          code,
          supportedMediaTypes: ['banner'],
          isBidRequestValid: () => true,
          buildRequests(bids, request) {
            received.push({
              eids: structuredClone(request.ortb2.user?.ext?.eids ?? []),
              bidEids: structuredClone(bids[0].userIdAsEids ?? []),
            });
            return [];
          },
          interpretResponse: () => [],
        });
        const native = { source: 'pubcid.org', uids: [{ id: 'overlap-native', atype: 1 }] };
        const mirrors = {
          same: native,
          publisher: native,
          id: { ...native, uids: [{ id: 'another-id', atype: 1 }] },
          atype: { ...native, uids: [{ id: 'overlap-native', atype: 2 }] },
          'uid-metadata': {
            ...native,
            uids: [{ id: 'overlap-native', atype: 1, ext: { partner: 'example' } }],
          },
          'eid-metadata': { ...native, ext: { partner: 'example' } },
        };
        const mirror = variant === 'publisher' ? [] : [mirrors[variant]];
        const expected =
          variant === 'publisher' ? [native] : variant === 'same' ? mirror : [...mirror, native];
        pageWindow.document.cookie = `__Host-ts-eids-mirror=${Buffer.from(JSON.stringify({ v: 1, eids: mirror })).toString('base64url')}; Path=/; Secure`;
        pbjs.setConfig({
          bidderTimeout: 50,
          ...(variant === 'publisher'
            ? { ortb2: { user: { ext: { eids: [native, native] } } } }
            : {}),
          userSync: {
            auctionDelay: 100,
            userIds: [{ name: 'sharedId', value: { pubcid: 'overlap-native' } }],
          },
        });
        const originalGlobal = structuredClone(pbjs.getConfig('ortb2'));
        if (initialization === 'warm') {
          await expect.poll(() => pbjs.getUserIdsAsEids()).toEqual([native]);
        }
        const earlyNative = [];
        pbjs.requestBids.before((next, options) => {
          earlyNative.push(structuredClone(pbjs.getUserIdsAsEids()));
          next(options);
        }, 4);
        const adUnits = [
          {
            code: 'duplicate-unit',
            mediaTypes: { banner: { sizes: [[300, 250]] } },
            bids: [{ bidder: code }],
          },
        ];
        await pbjs.requestBids({ adUnits });
        expect(earlyNative).toEqual([initialization === 'cold' ? [] : [native]]);
        expect(pbjs.getUserIdsAsEids()).toEqual([native]);
        expect(received).toEqual([{ eids: expected, bidEids: expected }]);
        pageWindow.document.cookie = '__Host-ts-eids-mirror=; Path=/; Secure; Max-Age=0';
        await pbjs.requestBids({ adUnits });
        expect(received[1]).toEqual({ eids: [native], bidEids: [native] });
        expect(pbjs.getConfig('ortb2')).toEqual(originalGlobal);
        expectNoUnexpectedNetworkActivity(stubs);
      } finally {
        dom.window.close();
      }
    }
  );

  it('clears unconfirmed carried capture during queued startup and recaptures native IDs', async () => {
    const dom = createPage();
    try {
      const pageWindow = dom.window;
      const stubs = installNetworkAndConsoleStubs(pageWindow);
      installServerState(pageWindow);
      pageWindow.__tsjs_prebid.mode = 'identity';
      const expected = [{ source: 'pubcid.org', uids: [{ id: 'queued-native', atype: 1 }] }];
      pageWindow.document.cookie = `ts-eids=${pageWindow.btoa(JSON.stringify(expected))}; Path=/; Secure`;
      pageWindow.pbjs.que.push(() =>
        pageWindow.pbjs.setConfig({
          userSync: { userIds: [{ name: 'sharedId', value: { pubcid: 'queued-native' } }] },
        })
      );
      loadSynchronousBundle(pageWindow, noAnalyticsArtifact);
      const cookie = () =>
        pageWindow.document.cookie.split('; ').find((part) => part.startsWith('ts-eids='));
      // An empty getter cannot distinguish initialization from consent denial.
      // Keep fail-closed clearing; never grant a startup grace period to IDs.
      expect(cookie()).toBeUndefined();
      await expect
        .poll(
          () => {
            const value = cookie();
            return value ? JSON.parse(pageWindow.atob(value.slice('ts-eids='.length))) : undefined;
          },
          { timeout: 5000 }
        )
        .toEqual(expected);
      expectNoUnexpectedNetworkActivity(stubs);
    } finally {
      dom.window.close();
    }
  });

  it('recovers managed IDs after a silent CMP is replaced without auctions or config calls', async () => {
    const dom = createPage();
    try {
      const pageWindow = dom.window;
      const stubs = installNetworkAndConsoleStubs(pageWindow);
      installServerState(pageWindow, {
        managedUserIds: [
          {
            name: 'sharedId',
            params: { create: false },
            storage: { type: 'cookie', name: 'example-shared-id', expires: 1 },
          },
        ],
      });
      pageWindow.__tsjs_prebid.mode = 'identity';
      pageWindow.__tcfapi = vi.fn();
      pageWindow.document.cookie = 'example-shared-id=managed-retry; Path=/; Secure';
      loadSynchronousBundle(pageWindow, noAnalyticsArtifact);
      const pbjs = pageWindow.pbjs;
      await expect.poll(() => pageWindow.document.readyState).toBe('complete');
      const request = vi.spyOn(pbjs, 'requestBids');
      const publisherConfig = vi.spyOn(pbjs, 'setConfig');
      expect(pbjs.getUserIdsAsEids()).toEqual([]);
      const replacement = vi.fn((command, _version, callback) => {
        if (command === 'addEventListener')
          callback({ gdprApplies: false, eventStatus: 'tcloaded', listenerId: 1 }, true);
        else if (command === 'removeEventListener') callback(true);
      });
      pageWindow.__tcfapi = replacement;
      await expect
        .poll(() => pbjs.getUserIdsAsEids(), { timeout: 3500 })
        .toEqual([{ source: 'pubcid.org', uids: [{ id: 'managed-retry', atype: 1 }] }]);
      expect(replacement).toHaveBeenCalledWith('addEventListener', 2, expect.any(Function));
      expect(request).not.toHaveBeenCalled();
      expect(publisherConfig).not.toHaveBeenCalled();
      expectNoUnexpectedNetworkActivity(stubs);
    } finally {
      dom.window.close();
    }
  });

  it.each([
    ['complete', false],
    ['complete', true],
    ['loading', false],
    ['loading', true],
  ])(
    'preserves publisher User Sync policy when installed during %s with custom filters=%s',
    (readyState, customFilters) => {
      const dom = createPage();
      try {
        const pageWindow = dom.window;
        installNetworkAndConsoleStubs(pageWindow);
        installServerState(pageWindow);
        pageWindow.__tsjs_prebid.mode = 'identity';
        let before;
        Object.defineProperty(pageWindow.document, 'readyState', {
          configurable: true,
          value: readyState,
        });
        loadSynchronousBundle(pageWindow, noAnalyticsArtifact, () => {
          const pbjs = pageWindow.pbjs;
          pbjs.setConfig({
            userSync: {
              syncEnabled: false,
              auctionDelay: 800,
              syncDelay: 900,
              ...(customFilters
                ? { filterSettings: { iframe: { bidders: ['example'], filter: 'exclude' } } }
                : {}),
            },
          });
          before = structuredClone(pbjs.getConfig('userSync'));
        });
        const pbjs = pageWindow.pbjs;
        pageWindow.dispatchEvent(new pageWindow.Event('load'));
        expect(pbjs.getConfig('userSync')).toEqual(before);
        pbjs.setConfig({
          userSync: { filterSettings: { iframe: { bidders: ['example'], filter: 'exclude' } } },
        });
        const configured = structuredClone(pbjs.getConfig('userSync'));
        pageWindow.dispatchEvent(new pageWindow.Event('load'));
        expect(pbjs.getConfig('userSync')).toEqual(configured);
      } finally {
        dom.window.close();
      }
    }
  );

  it.each(['remove', 'replace'])(
    'preserves request hooks and reads the mirror after prerender admission: %s',
    async (action) => {
      const dom = createPage();
      try {
        const pageWindow = dom.window;
        const stubs = installNetworkAndConsoleStubs(pageWindow);
        installServerState(pageWindow);
        pageWindow.TextDecoder = TextDecoder;
        pageWindow.__tsjs_prebid.mode = 'identity';

        const received = [];
        const code = 'exampleAdmissionConsumer';
        const publisherHook = vi.fn((next, options) => next(options));
        pageWindow.pbjs.que.push(() => pageWindow.pbjs.requestBids.before(publisherHook, 20));
        let nativeRequest;
        loadSynchronousBundle(pageWindow, noAnalyticsArtifact, () => {
          const pbjs = pageWindow.pbjs;
          nativeRequest = pbjs.requestBids;
          pbjs.registerBidAdapter(undefined, code, {
            code,
            supportedMediaTypes: ['banner'],
            isBidRequestValid: () => true,
            buildRequests(_bids, request) {
              received.push(structuredClone(request.ortb2.user?.ext?.eids ?? []));
              return [];
            },
            interpretResponse: () => [],
          });
          pbjs.setConfig({ bidderTimeout: 50 });
        });
        const pbjs = pageWindow.pbjs;
        for (const method of ['before', 'after', 'getHooks', 'removeAll']) {
          expect(pbjs.requestBids[method]).toBeTypeOf('function');
        }
        expect(nativeRequest.getHooks({ hook: publisherHook })).toHaveLength(1);
        let prerendering = true;
        Object.defineProperty(pageWindow.document, 'prerendering', { get: () => prerendering });
        const mirror = (id) => {
          const eids = [{ source: 'admission.example', uids: [{ id, atype: 1 }] }];
          pageWindow.document.cookie = `__Host-ts-eids-mirror=${Buffer.from(JSON.stringify({ v: 1, eids })).toString('base64url')}; Path=/; Secure`;
          return eids;
        };
        mirror('old-id');
        const options = {
          adUnits: [
            {
              code: 'admission-unit',
              mediaTypes: { banner: { sizes: [[300, 250]] } },
              bids: [{ bidder: code }],
            },
          ],
          ortb2: { site: { name: 'publisher' } },
        };
        const original = structuredClone(options);
        const pending = pbjs.requestBids(options);
        expect(received).toEqual([]);
        let expected = [];
        if (action === 'replace') expected = mirror('new-id');
        else pageWindow.document.cookie = '__Host-ts-eids-mirror=; Path=/; Secure; Max-Age=0';
        prerendering = false;
        pageWindow.document.dispatchEvent(new pageWindow.Event('prerenderingchange'));
        await pending;
        expect(received).toEqual([expected]);
        expect(publisherHook).toHaveBeenCalledOnce();
        expect(options).toEqual(original);
        expectNoUnexpectedNetworkActivity(stubs);
      } finally {
        dom.window.close();
      }
    }
  );

  it('captures native IDs without an auction and follows actual native consent filtering', async () => {
    const dom = createPage();
    try {
      const pageWindow = dom.window;
      const stubs = installNetworkAndConsoleStubs(pageWindow);
      installServerState(pageWindow);
      pageWindow.__tsjs_prebid.mode = 'identity';
      // A publisher ATS callback that has not completed keeps Prebid's actual
      // async initialization pending while the synchronous shared ID is usable.
      pageWindow.ats = { retrieveEnvelope: vi.fn() };
      const consent = (allowed) => ({
        consentManagement: {
          gdpr: {
            cmpApi: 'static',
            consentData: {
              gdprApplies: true,
              tcString: 'CPexampleConsent',
              purpose: { consents: { 1: allowed }, legitimateInterests: {} },
              vendor: { consents: { 123: allowed }, legitimateInterests: {} },
              publisher: { restrictions: {} },
              specialFeatureOptins: {},
            },
            rules: [{ purpose: 'storage', enforcePurpose: true, enforceVendor: true }],
          },
        },
      });
      const publisher = {
        user: {
          ext: { eids: [{ source: 'publisher.example', uids: [{ id: 'configured-only' }] }] },
        },
      };
      loadSynchronousBundle(pageWindow, managedUserIdArtifact, () => {
        const pbjs = pageWindow.pbjs;
        pbjs.setConfig({
          ...consent(true),
          gvlMapping: { sharedId: 123, identityLink: 123 },
          userSync: {
            auctionDelay: 0,
            syncDelay: 3000,
            autoRefresh: true,
            userIds: [
              { name: 'sharedId', value: { pubcid: 'no-auction-native' } },
              { name: 'identityLink', params: { pid: 'example-publisher-id', notUse3P: true } },
            ],
          },
        });
        pbjs.setConfig({ ortb2: publisher });
      });
      const pbjs = pageWindow.pbjs;
      const requestBids = vi.spyOn(pbjs, 'requestBids');
      let asyncIdsSettled = false;
      pbjs.getUserIdsAsync().then(() => {
        asyncIdsSettled = true;
      });
      const cookieEids = () => {
        const encoded = pageWindow.document.cookie
          .split('; ')
          .find((part) => part.startsWith('ts-eids='))
          ?.slice('ts-eids='.length);
        return encoded === undefined ? undefined : JSON.parse(pageWindow.atob(encoded));
      };
      await expect
        .poll(cookieEids, { timeout: 5000 })
        .toEqual([{ source: 'pubcid.org', uids: [{ id: 'no-auction-native', atype: 1 }] }]);
      expect(asyncIdsSettled).toBe(false);
      expect(pbjs.getConfig('userSync.auctionDelay')).toBe(0);
      const mirror = [{ source: 'mirror.example', uids: [{ id: 'not-native', atype: 1 }] }];
      pageWindow.document.cookie = `__Host-ts-eids-mirror=${Buffer.from(JSON.stringify({ v: 1, eids: mirror })).toString('base64url')}; Path=/; Secure`;
      pbjs.setConfig(consent(false));
      await expect.poll(() => pbjs.getUserIdsAsEids(), { timeout: 5000 }).toEqual([]);
      await expect.poll(cookieEids, { timeout: 5000 }).toBeUndefined();
      expect(pbjs.getConfig('ortb2')).toEqual(publisher);
      pbjs.setConfig(consent(true));
      await expect
        .poll(cookieEids, { timeout: 5000 })
        .toEqual([{ source: 'pubcid.org', uids: [{ id: 'no-auction-native', atype: 1 }] }]);
      expect(requestBids).not.toHaveBeenCalled();
      expect(asyncIdsSettled).toBe(false);
      expect(stubs.requests).toEqual([]);
      expectNoUnexpectedNetworkActivity(stubs);
    } finally {
      dom.window.dispatchEvent(new dom.window.PageTransitionEvent('pagehide'));
      dom.window.close();
    }
  }, 20000);

  it.each([false, true])(
    'keeps mirror data request-local and honors transmitEids denial=%s',
    async (denied) => {
      const dom = createPage();
      try {
        const pageWindow = dom.window;
        const stubs = installNetworkAndConsoleStubs(pageWindow);
        installServerState(pageWindow);
        pageWindow.TextDecoder = TextDecoder;
        pageWindow.__tsjs_prebid.mode = 'identity';
        const received = [];
        const adapterCode = 'exampleIdentityConsumer';
        let registration;
        const refresh = vi.fn();
        const pubads = { refresh };
        pageWindow.googletag = {
          cmd: { push: (callback) => callback() },
          pubads: () => pubads,
        };
        loadSynchronousBundle(pageWindow, noAnalyticsArtifact, () => {
          const pbjs = pageWindow.pbjs;
          pbjs.registerBidAdapter(undefined, adapterCode, {
            code: adapterCode,
            gvlid: 123,
            supportedMediaTypes: ['banner'],
            isBidRequestValid: () => true,
            buildRequests(bids, bidderRequest) {
              received.push({
                eids: structuredClone(bidderRequest.ortb2.user?.ext?.eids ?? []),
                bidEids: structuredClone(bids[0].userIdAsEids ?? []),
              });
              return [];
            },
            interpretResponse: () => [],
          });
          pbjs.setConfig({
            bidderTimeout: 50,
            gvlMapping: { sharedId: 123 },
            consentManagement: {
              gdpr: {
                cmpApi: 'static',
                consentData: {
                  getTCData: {
                    gdprApplies: true,
                    tcString: 'CPexampleTCStringForTests',
                    purpose: {
                      consents: { 1: true, 2: true, 4: !denied },
                      legitimateInterests: {},
                    },
                    vendor: { consents: { 123: true }, legitimateInterests: {} },
                    publisher: { restrictions: {} },
                    specialFeatureOptins: {},
                  },
                },
                rules: [
                  {
                    purpose: 'personalizedAds',
                    enforcePurpose: true,
                    enforceVendor: true,
                    eidsRequireP4Consent: true,
                  },
                ],
              },
            },
            userSync: { userIds: [{ name: 'sharedId', value: { pubcid: 'native-fixture-id' } }] },
          });
          registration = vi.spyOn(pbjs, 'registerBidAdapter');
        });
        const pbjs = pageWindow.pbjs;
        const globalPublisher = {
          source: 'global-overlap.example',
          ext: { owner: 'publisher' },
          uids: [{ id: 'global-overlap', atype: 1 }],
        };
        const requestPublisher = {
          source: 'request-overlap.example',
          ext: { owner: 'publisher' },
          uids: [{ id: 'request-overlap', atype: 1 }],
        };
        pbjs.setConfig({ ortb2: { user: { eids: [globalPublisher] } } });
        const originalGlobal = structuredClone(pbjs.getConfig('ortb2'));
        const mirror = [
          {
            source: 'mirror.example',
            ext: { origin: 'fixture' },
            uids: [{ id: 'server-fixture-id', atype: 1 }],
          },
        ];
        mirror.push(
          { ...globalPublisher, ext: { owner: 'mirror' } },
          { ...requestPublisher, ext: { owner: 'mirror' } }
        );
        pageWindow.document.cookie = `__Host-ts-eids-mirror=${Buffer.from(JSON.stringify({ v: 1, eids: mirror })).toString('base64url')}; Path=/; Secure`;
        const adUnits = [
          {
            code: 'identity-unit',
            mediaTypes: { banner: { sizes: [[300, 250]] } },
            bids: [{ bidder: adapterCode, params: {} }],
          },
        ];
        const requestData = { user: { ext: { eids: [requestPublisher] } } };
        const originalRequest = structuredClone(requestData);
        const run = () =>
          new Promise((resolve) =>
            pbjs.requestBids({ adUnits, ortb2: requestData, bidsBackHandler: resolve })
          );
        await run();
        expect(received).toHaveLength(1);
        const native = pbjs.getUserIdsAsEids();
        expect(native.flatMap((eid) => eid.uids).map((uid) => uid.id)).toContain(
          'native-fixture-id'
        );
        if (denied) {
          expect(received[0]).toEqual({ eids: [], bidEids: [] });
        } else {
          expect(received[0].eids).toEqual(
            expect.arrayContaining([mirror[0], globalPublisher, requestPublisher, ...native])
          );
          expect(received[0].bidEids).toEqual(received[0].eids);
          for (const publisher of [globalPublisher, requestPublisher]) {
            expect(received[0].eids.filter((eid) => eid.source === publisher.source)).toEqual([
              publisher,
            ]);
          }
        }
        const ingestCookie = pageWindow.document.cookie
          .split('; ')
          .find((part) => part.startsWith('ts-eids='));
        expect(JSON.parse(pageWindow.atob(ingestCookie.slice('ts-eids='.length)))).toEqual(native);
        pageWindow.document.cookie = '__Host-ts-eids-mirror=; Path=/; Secure; Max-Age=0';
        await run();
        expect(received).toHaveLength(2);
        expect(received[1].eids.some((eid) => eid.source === 'mirror.example')).toBe(false);
        expect(pbjs.getConfig('ortb2')).toEqual(originalGlobal);
        expect(requestData).toEqual(originalRequest);
        expect(registration).not.toHaveBeenCalled();
        expect(pageWindow.googletag.pubads().refresh).toBe(refresh);
        expect(adUnits[0].bids.map((bid) => bid.bidder)).toEqual([adapterCode]);
        expect(
          stubs.requests.some((request) =>
            requestUrl(request.url ?? request.resource).includes('/auction')
          )
        ).toBe(false);
        expectNoUnexpectedNetworkActivity(stubs);
      } finally {
        dom.window.close();
      }
    }
  );
});
