import { once } from "node:events";
import { readFileSync } from "node:fs";
import { createServer, type ServerResponse } from "node:http";
import { resolve } from "node:path";
import { expect, test } from "@playwright/test";

const dist = resolve(__dirname, "../../../../trusted-server-js/dist");

test("requestAds reports a loaded sandboxed banner under script-src 'self'", async ({
  page,
}) => {
  // A real navigation preserves the loopback address space for the opaque
  // frame. Count HTTP requests, not just calls to navigator.sendBeacon.
  const notices: string[] = [];
  const asset = Promise.withResolvers<ServerResponse>();
  const server = createServer((request, response) => {
    const origin = `http://${request.headers.host}`;
    switch (request.url) {
      case "/":
        response.writeHead(200, {
          "Content-Type": "text/html",
          "Content-Security-Policy":
            "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'",
        });
        return response.end('<div id="slot"></div><script src="/core.js"></script>');
      case "/core.js":
      case "/static/tsjs=tsjs-creative_load.min.js": {
        const module = request.url === "/core.js" ? "core" : "creative_load";
        response.setHeader("Content-Type", "application/javascript");
        return response.end(readFileSync(resolve(dist, `tsjs-${module}.js`)));
      }
      case "/auction": {
        const bid = {
          impid: "slot",
          adm: `<img src="${origin}/banner.svg">`,
          nurl: origin + "/win",
          burl: origin + "/bill",
        };
        response.setHeader("Content-Type", "application/json");
        return response.end(JSON.stringify({ seatbid: [{ bid: [bid] }] }));
      }
      case "/banner.svg":
        return asset.resolve(response);
      case "/win":
      case "/bill":
        notices.push(`${request.method} ${request.url}`);
        return response.writeHead(204).end();
      default:
        return response.writeHead(404).end();
    }
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  try {
    const address = server.address();
    if (!address || typeof address === "string") throw new Error("Missing listener");
    const origin = `http://127.0.0.1:${address.port}`;
    await page.goto(origin);
    await page.evaluate(() => {
      const { tsjs } = window as unknown as {
        tsjs: { addAdUnits(units: unknown[]): void; requestAds(): void };
      };
      tsjs.addAdUnits([
        { code: "slot", mediaTypes: { banner: { sizes: [[300, 250]] } } },
      ]);
      tsjs.requestAds();
    });
    const image = await asset.promise;
    expect(notices).toEqual([]);
    image.writeHead(200, { "Content-Type": "image/svg+xml" });
    image.end('<svg xmlns="http://www.w3.org/2000/svg" width="300" height="250"/>');
    const banner = page.frameLocator("#slot iframe").locator("img");
    await expect(banner).toHaveJSProperty("naturalWidth", 300);
    await expect.poll(() => [...notices].sort()).toEqual(["POST /bill", "POST /win"]);
    expect(await banner.evaluate(() => window.origin)).toBe("null");
    expect(
      await banner.evaluate(() =>
        Object.getOwnPropertyDescriptor(window, "__tsCreativeOrigin"),
      ),
    ).toMatchObject({ value: origin, writable: false, configurable: false });
  } finally {
    server.close();
    server.closeAllConnections();
  }
});
