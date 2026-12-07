// Raw HTML pages for the GPT bootstrap preload browser test. Both pages
// preload gpt.js; one loads it with a static tag, the other inserts it at
// runtime. Route handlers keep the markup free of React rewriting.

const GPT_URL =
  "https://securepubads.g.doubleclick.net/tag/js/gpt.js?network-code=123";

const LOADERS = new Map<string, string>([
  ["static", `<script async src="${GPT_URL}"></script>`],
  [
    "runtime",
    `<script>
document.addEventListener("DOMContentLoaded", function () {
  var script = document.createElement("script");
  script.async = true;
  script.src = "${GPT_URL}";
  document.head.appendChild(script);
});
</script>`,
  ],
]);

export const dynamic = "force-dynamic";

export async function GET(
  _request: Request,
  { params }: { params: { variant: string } },
) {
  const loader = LOADERS.get(params.variant);
  if (!loader) {
    return new Response("Not found", { status: 404 });
  }

  const html = `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>GPT bootstrap fixture: ${params.variant}</title>
<link rel="preload" href="${GPT_URL}" as="script">
${loader}
</head>
<body>
<h1>GPT bootstrap fixture: ${params.variant}</h1>
<div id="ad-slot" style="width:300px;height:250px"></div>
</body>
</html>`;

  return new Response(html, {
    headers: { "content-type": "text/html; charset=utf-8" },
  });
}
