// Test-only publisher build. Product packaging never builds Prebid.js.
import fs from 'node:fs';
import { createRequire } from 'node:module';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { build } from 'vite';
import { moduleBuildOptions } from '../../build-module-options.mjs';

const require = createRequire(import.meta.url);
const here = path.dirname(fileURLToPath(import.meta.url));
const lib = path.resolve(here, '../..');
const prelude = fs.readFileSync(path.resolve(lib, '../src/prebid_rehost.js'), 'utf8');

export async function buildPublisherPrebid(outDir, name, modules) {
  fs.mkdirSync(outDir, { recursive: true });
  const entryPath = path.join(outDir, `${name}-entry.mjs`);
  const imports = ['prebid.js', ...modules.map((stem) => `prebid.js/modules/${stem}.js`)];
  fs.writeFileSync(
    entryPath,
    `${imports.map((specifier) => `import ${JSON.stringify(require.resolve(specifier))};`).join('\n')}
window.__beforePublisherQueue?.();
window.pbjs.processQueue();\n`
  );
  try {
    const bundleName = name.replaceAll('-', '_');
    await build(moduleBuildOptions({ name: bundleName, entryPath, outDir }));
    const code = fs.readFileSync(path.join(outDir, `tsjs-${bundleName}.js`), 'utf8');
    return `if (!window.pbjs?.libLoaded) {\n${code}\n}\n`;
  } finally {
    fs.rmSync(entryPath, { force: true });
  }
}

export function wrapPublisherFixture(publisher, shim, release = null) {
  return (
    prelude
      .replace('__TS_REHOST_PROTOCOL__', '1')
      .replace('__TS_REHOST_GIT_VERSION__', () => JSON.stringify(release))
      .replace('/* TS_PREBID_INSTALLER */', () => shim) + publisher
  );
}

export const prebidFixtureConsentModules = [
  'consentManagementTcf',
  'consentManagementGpp',
  'consentManagementUsp',
  'tcfControl',
  'userId',
];

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  if (!process.argv[2]) throw new Error('expected an output path for the publisher fixture');
  const target = path.resolve(process.argv[2]);
  const code = await buildPublisherPrebid(path.dirname(target), 'publisher-fixture', [
    ...prebidFixtureConsentModules,
    'rubiconBidAdapter',
    'sharedIdSystem',
  ]);
  fs.writeFileSync(target, code);
}
