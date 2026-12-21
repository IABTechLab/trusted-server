/** Environment variable carrying the Node.js version the Rust build script checked. */
export const CHECKED_NODE_VERSION_VAR = 'TSJS_CHECKED_NODE_VERSION';

/**
 * Fail when this process runs a different Node.js than the one `build.rs` checked.
 *
 * `build.rs` checks the `node` on Cargo's PATH, but `npm run build` resolves
 * `node` again with `node_modules/.bin` prepended, so the bundler could run
 * on another version. Does nothing when the variable is unset, so running the
 * build by hand keeps working.
 */
export function assertCheckedNodeVersion(env = process.env, running = process.version) {
  const checked = env[CHECKED_NODE_VERSION_VAR];
  if (!checked) {
    return;
  }
  const normalized = running.replace(/^v/, '');
  if (normalized !== checked) {
    throw new Error(
      `[build-all] bundling on Node.js ${normalized}, but the Rust build script checked ` +
        `Node.js ${checked}. Make the same node first on PATH for both.`
    );
  }
}
