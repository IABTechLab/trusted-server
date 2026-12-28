import {
  test,
  expect,
  type APIRequestContext,
  type Locator,
  type Page,
  type Response,
} from "@playwright/test";
import {
  createServer,
  type IncomingMessage,
  type Server,
  type ServerResponse,
} from "node:http";
import { runtimeUrl } from "../../helpers/state.js";

// `/first-party/proxy` serves upstream documents from the publisher's origin.
// The runtime adds a CSP `sandbox` without `allow-same-origin`, so a proxied
// document runs in an opaque origin even when nothing else sandboxes it, and
// `nosniff`. These tests load real proxied documents from a loopback fixture
// server through the shared runtime, which permits `127.0.0.1` targets.
const CREATIVE_DOCUMENT_SANDBOX = [
  "sandbox",
  "allow-forms",
  "allow-popups",
  "allow-popups-to-escape-sandbox",
  "allow-scripts",
  "allow-top-navigation-by-user-activation",
].join(" ");

let fixtures: Server;
let fixtureOrigin: string;

function creativePage(origin: string, autoNavigate: boolean): string {
  // Without user activation, a script-initiated top navigation must be
  // refused. The attempt runs from the document's own script, never from a
  // Playwright evaluation, which would carry a user gesture.
  const attempt = autoNavigate
    ? `<p id="nav-result"></p>
<script>
  setTimeout(function () {
    var result = "none";
    try {
      window.top.location.href = "${origin}/landing.html?unactivated=1";
    } catch (error) {
      result = error && error.name ? error.name : "error";
    }
    document.getElementById("nav-result").textContent = result;
  }, 0);
</script>`
    : "";
  return `<!doctype html>
<html>
  <head><title>Proxied creative</title></head>
  <body>
    <a id="top-link" href="${origin}/landing.html" target="_top"
       style="display:block;width:200px;height:60px">Visit the advertiser</a>
    <p id="origin-marker"></p>
    <script>
      document.getElementById("origin-marker").textContent = String(window.origin);
    </script>
    ${attempt}
  </body>
</html>`;
}

function serveFixture(request: IncomingMessage, response: ServerResponse) {
  const origin = `http://${request.headers.host}`;
  const path = new URL(request.url ?? "/", origin).pathname;
  switch (path) {
    case "/creative.html":
    case "/auto-nav.html":
      response.writeHead(200, { "content-type": "text/html" });
      response.end(creativePage(origin, path === "/auto-nav.html"));
      return;
    case "/image.svg":
      response.writeHead(200, { "content-type": "image/svg+xml" });
      response.end(
        `<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10">
  <script>document.documentElement.setAttribute("data-origin", String(window.origin));</script>
</svg>`,
      );
      return;
    case "/landing.html":
      response.writeHead(200, { "content-type": "text/html" });
      response.end(
        "<!doctype html><html><head><title>Landing</title></head><body>landed</body></html>",
      );
      return;
    default:
      response.writeHead(404, { "content-type": "text/plain" });
      response.end("not found");
  }
}

// Signed URLs carry a short `tsexp`, so each test signs just before use.
async function sign(request: APIRequestContext, path: string): Promise<string> {
  const response = await request.post(runtimeUrl("/first-party/sign"), {
    data: { url: `${fixtureOrigin}${path}` },
  });
  expect(response.ok(), `should sign ${path}`).toBe(true);
  const href = ((await response.json()) as { href: string }).href;
  expect(new URL(href).pathname).toBe("/first-party/proxy");
  return href;
}

// `headers()` comma-joins repeated fields, so read every field separately.
async function expectIsolationHeaders(
  response: Response | null,
  label: string,
): Promise<void> {
  expect(response, `${label}: should have a response`).not.toBeNull();
  const fields = await response!.headersArray();
  const values = (name: string) =>
    fields
      .filter((field) => field.name.toLowerCase() === name)
      .map((field) => field.value);
  expect(
    values("content-security-policy"),
    `${label}: should carry the sandbox policy`,
  ).toContain(CREATIVE_DOCUMENT_SANDBOX);
  expect(
    values("x-content-type-options"),
    `${label}: should carry a single nosniff`,
  ).toEqual(["nosniff"]);
}

// Embed `signed` in a page on the runtime origin, without a sandbox attribute,
// so only the response's CSP can make the frame opaque. The parent is the
// runtime's `/health` document: it carries no framework scripts, whereas the
// publisher pages hydrate and replace the document after `setContent`.
// Resolves with the proxied document's response.
async function embedInRuntimeParent(
  page: Page,
  signed: string,
): Promise<Response> {
  const runtimeOrigin = new URL(runtimeUrl("/")).origin;
  await page.goto(runtimeUrl("/health"), { waitUntil: "load" });
  const [documentResponse] = await Promise.all([
    page.waitForResponse((response) => response.url() === signed),
    page.setContent(
      `<!doctype html><html><head><title>Publisher</title></head><body>
<iframe id="proxied" src="${signed}" width="320" height="200"></iframe>
</body></html>`,
    ),
  ]);
  // The parent must be same-origin with the proxy, or an opaque frame proves
  // nothing about the sandbox.
  expect(await page.evaluate(() => String(window.origin))).toBe(runtimeOrigin);
  expect(new URL(signed).origin).toBe(runtimeOrigin);
  return documentResponse;
}

// Embed the creative and resolve with its `_top` link once the injected click
// guard owns it. The creative pass wraps the link in a signed click, so a click
// on it runs through the guard's navigation instead of the browser's default.
async function embedGuardedTopLink(page: Page): Promise<Locator> {
  const signed = await sign(page.request, "/creative.html");
  await expectIsolationHeaders(
    await embedInRuntimeParent(page, signed),
    "clicked document",
  );

  const frame = page.frameLocator("#proxied");
  await expect(frame.locator("#origin-marker")).toHaveText("null");
  const link = frame.locator("#top-link");
  await expect(link).toHaveAttribute("data-tsclick", /\/first-party\/click\?/);
  await expect(link).toHaveAttribute("target", "_top");
  const handle = await page.locator("#proxied").elementHandle();
  const contentFrame = await handle!.contentFrame();
  await contentFrame!.waitForFunction(
    () =>
      (window as { __ts_creative_installed?: boolean })
        .__ts_creative_installed === true,
  );
  return link;
}

test.describe("Documents served through /first-party/proxy", () => {
  test.beforeAll(async () => {
    fixtures = createServer(serveFixture);
    await new Promise<void>((resolve, reject) => {
      fixtures.once("error", reject);
      fixtures.listen(0, "127.0.0.1", resolve);
    });
    const address = fixtures.address();
    if (!address || typeof address === "string")
      throw new Error("Missing fixture listener");
    fixtureOrigin = `http://127.0.0.1:${address.port}`;
  });

  test.afterAll(async () => {
    if (fixtures)
      await new Promise<void>((resolve, reject) =>
        fixtures.close((error) => (error ? reject(error) : resolve())),
      );
  });

  test("an embedded proxied document is opaque and cannot navigate the top page without activation", async ({
    page,
  }) => {
    const signed = await sign(page.request, "/auto-nav.html");
    const documentResponse = await embedInRuntimeParent(page, signed);
    const topUrl = page.url();
    await expectIsolationHeaders(documentResponse, "embedded document");

    const frame = page.frameLocator("#proxied");
    await expect(frame.locator("#origin-marker")).toHaveText("null");
    await expect(frame.locator("#nav-result")).not.toBeEmpty();
    const result = await frame.locator("#nav-result").textContent();
    expect(["SecurityError", "none"]).toContain(result);
    // A refused navigation that does not throw must still leave the top page.
    await page.waitForTimeout(500);
    expect(page.url()).toBe(topUrl);
  });

  test("a user click on a _top link in an embedded proxied document navigates the top page", async ({
    page,
  }) => {
    const link = await embedGuardedTopLink(page);

    const clickRedirect = page.waitForResponse(
      (response) =>
        new URL(response.url()).pathname === "/first-party/click" &&
        response.request().frame() === page.mainFrame(),
    );
    await link.click();

    expect((await clickRedirect).status()).toBe(302);
    await page.waitForURL(`${fixtureOrigin}/landing.html`);
    await expect(page.locator("body")).toHaveText("landed");
  });

  test("a Ctrl or Cmd click on a _top link in an embedded proxied document opens a new tab", async ({
    page,
    context,
  }) => {
    const link = await embedGuardedTopLink(page);
    const topUrl = page.url();

    const newTab = context.waitForEvent("page");
    await link.click({ modifiers: ["ControlOrMeta"] });

    const opened = await newTab;
    await opened.waitForURL(`${fixtureOrigin}/landing.html`);
    await expect(opened.locator("body")).toHaveText("landed");
    expect(page.url()).toBe(topUrl);
  });

  test("a proxied document opened directly cannot read the publisher's cookies", async ({
    page,
    context,
  }) => {
    const runtimeOrigin = new URL(runtimeUrl("/")).origin;
    await context.addCookies([
      { name: "ts_sandbox_canary", value: "1", url: runtimeOrigin },
    ]);
    const signed = await sign(page.request, "/creative.html");

    const response = await page.goto(signed, { waitUntil: "load" });
    await expectIsolationHeaders(response, "direct document");

    const observed = await page.evaluate(() => {
      let cookie: string;
      try {
        cookie = `read:${document.cookie}`;
      } catch (error) {
        cookie = `threw:${(error as Error).name}`;
      }
      return { origin: String(window.origin), cookie };
    });
    expect(observed).toEqual({ origin: "null", cookie: "threw:SecurityError" });
  });

  test("a proxied SVG document opened directly runs in an opaque origin", async ({
    page,
  }) => {
    const signed = await sign(page.request, "/image.svg");

    const response = await page.goto(signed, { waitUntil: "load" });
    await expectIsolationHeaders(response, "direct SVG");

    await expect(page.locator("svg")).toHaveAttribute("data-origin", "null");
    expect(await page.evaluate(() => String(window.origin))).toBe("null");
  });
});
