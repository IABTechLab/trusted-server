import { execFileSync } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { expect, test } from "@playwright/test";
import {
  startViceroy,
  stopViceroy,
  viceroyConfigGeneratorPath,
} from "../../helpers/infra.js";
import { readState } from "../../helpers/state.js";

// A page that preloads gpt.js must fetch it once through Trusted Server,
// whether it loads GPT with a static tag or inserts it at runtime (#1757).
// The server rewrites the preload; the TSJS guard rewrites the runtime insert.
// Both must produce the same first-party URL, or the preload goes unused.

const FIXTURE_CONFIGS = resolve(__dirname, "../../../fixtures/configs");
const ORIGIN_PORT = process.env.INTEGRATION_ORIGIN_PORT || "8888";
const WASM_PATH =
  process.env.WASM_BINARY_PATH ||
  resolve(
    __dirname,
    "../../../../../target/wasm32-wasip1/release/trusted-server-adapter-fastly.wasm",
  );
const GPT_HOST_URL = /^https?:\/\/securepubads\.g\.doubleclick\.net\//i;
const EXPECTED_BOOTSTRAP = "/integrations/gpt/script?network-code=123";
const UNUSED_PRELOAD_WARNING = "was preloaded using link preload but not used";
const GPT_STUB = "window.__gptStubRuns = (window.__gptStubRuns || 0) + 1;";

let runtime: Awaited<ReturnType<typeof startViceroy>> | undefined;
let configDir: string | undefined;

test.beforeAll(async () => {
  test.skip(
    readState().framework !== "nextjs",
    "GPT bootstrap pages live in the Next.js fixture",
  );

  // The shared browser config keeps GPT disabled, so run a dedicated
  // GPT-enabled runtime in front of the same origin.
  configDir = mkdtempSync(join(tmpdir(), "ts-gpt-bootstrap-"));
  const viceroyConfig = join(configDir, "viceroy.toml");
  execFileSync(viceroyConfigGeneratorPath(), [
    "--template",
    join(FIXTURE_CONFIGS, "viceroy-template.toml"),
    "--app-config",
    join(FIXTURE_CONFIGS, "trusted-server.gpt.toml"),
    "--origin-url",
    `http://127.0.0.1:${ORIGIN_PORT}`,
    "--output",
    viceroyConfig,
  ]);
  runtime = await startViceroy(WASM_PATH, viceroyConfig);
});

test.afterAll(async () => {
  try {
    if (runtime?.process.pid) await stopViceroy(runtime.process.pid);
  } finally {
    if (configDir) rmSync(configDir, { recursive: true, force: true });
    runtime = undefined;
    configDir = undefined;
  }
});

for (const variant of ["static", "runtime"]) {
  test(`${variant} GPT load reuses the preloaded bootstrap`, async ({
    page,
  }) => {
    const gptProxyRequests: string[] = [];
    const gptHostRequests: string[] = [];
    const consoleMessages: string[] = [];

    page.on("console", (message) => consoleMessages.push(message.text()));
    // Keep every GPT load local: count first-party GPT requests and fail on
    // any request that escapes to Google.
    await page.route(GPT_HOST_URL, async (route) => {
      gptHostRequests.push(route.request().url());
      await route.abort();
    });
    await page.route("**/integrations/gpt/**", async (route) => {
      const url = new URL(route.request().url());
      gptProxyRequests.push(`${url.pathname}${url.search}`);
      await route.fulfill({
        contentType: "application/javascript",
        body: GPT_STUB,
      });
    });

    await page.goto(
      new URL(`/gpt-bootstrap/${variant}`, runtime!.baseUrl).href,
      {
        waitUntil: "load",
      },
    );
    // Chrome reports an unused preload a few seconds after the load event.
    await page.waitForTimeout(4_000);

    expect(
      gptProxyRequests,
      "should fetch the GPT bootstrap once, from the script route",
    ).toEqual([EXPECTED_BOOTSTRAP]);
    expect(
      await page.evaluate(
        () => (window as unknown as { __gptStubRuns?: number }).__gptStubRuns,
      ),
      "should run the GPT bootstrap once",
    ).toBe(1);
    expect(gptHostRequests, "should not request GPT from Google").toEqual([]);
    expect(
      consoleMessages.filter((text) => text.includes(UNUSED_PRELOAD_WARNING)),
      "should use the preloaded GPT bootstrap",
    ).toEqual([]);
  });
}
