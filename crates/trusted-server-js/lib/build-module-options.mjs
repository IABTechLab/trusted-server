import path from 'node:path';
import { fileURLToPath } from 'node:url';

const libDir = path.dirname(fileURLToPath(import.meta.url));

function releaseBuild(env = process.env) {
  if (!Object.hasOwn(env, 'TRUSTED_SERVER__RELEASE_BUILD')) return false;
  if (Object.hasOwn(env, 'TSJS_SKIP_BUILD')) throw new Error('TSJS_SKIP_BUILD is forbidden');
  if (env.TRUSTED_SERVER__RELEASE_BUILD !== '1')
    throw new Error('Release build control must be exactly 1');
  if (!/^[a-f0-9]{40}$/.test(env.TRUSTED_SERVER__GIT_VERSION ?? ''))
    throw new Error('Release requires full source commit');
  return true;
}

/** Production Vite options for one independently bundled tsjs IIFE. */
export function moduleBuildOptions({ name, entryPath, outDir }) {
  const release = releaseBuild();
  return {
    configFile: false,
    ...(release ? { mode: 'production', envDir: false } : {}),
    root: libDir,
    build: {
      emptyOutDir: false,
      outDir,
      assetsDir: '.',
      sourcemap: false,
      minify: 'esbuild',
      rollupOptions: {
        input: entryPath,
        output: {
          format: 'iife',
          dir: outDir,
          entryFileNames: `tsjs-${name}.js`,
          inlineDynamicImports: true,
          extend: false,
          // Use a unique IIFE name per module to avoid conflicts.
          name: name === 'core' ? 'tsjs' : `tsjs_${name}`,
        },
      },
    },
    logLevel: 'warn',
  };
}
