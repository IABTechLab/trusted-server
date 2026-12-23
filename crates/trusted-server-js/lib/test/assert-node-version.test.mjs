// @vitest-environment node
import { describe, expect, it } from 'vitest';

import { CHECKED_NODE_VERSION_VAR, assertCheckedNodeVersion } from '../assert-node-version.mjs';

describe('assertCheckedNodeVersion', () => {
  it('accepts the checked version, with or without the v prefix', () => {
    const env = { [CHECKED_NODE_VERSION_VAR]: '24.20.0' };

    expect(() => assertCheckedNodeVersion(env, 'v24.20.0')).not.toThrow();
    expect(() => assertCheckedNodeVersion(env, '24.20.0')).not.toThrow();
  });

  it('rejects a different running version', () => {
    const env = { [CHECKED_NODE_VERSION_VAR]: '24.20.0' };

    expect(() => assertCheckedNodeVersion(env, 'v22.1.0')).toThrow(/22\.1\.0.*24\.20\.0/);
  });

  it('does nothing when the build script did not set the variable', () => {
    expect(() => assertCheckedNodeVersion({}, 'v22.1.0')).not.toThrow();
  });
});
