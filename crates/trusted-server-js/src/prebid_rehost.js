;(function () {
  const pbjs = (window.pbjs ??= {});
  if (pbjs.libLoaded || (pbjs.que != null && !Array.isArray(pbjs.que))) {
    console.warn('[tsjs-prebid] cannot install before the publisher queue: Prebid already loaded or queue is not an array');
    return;
  }
  const install = function () {
    const config = window.__tsjs_prebid;
    if (config?.rehostProtocolVersion !== __TS_REHOST_PROTOCOL__) {
      console.warn('[tsjs-prebid] missing or incompatible server rehost protocol; leaving publisher Prebid in control');
      return;
    }
    const packagerVersion = __TS_REHOST_GIT_VERSION__;
    if (packagerVersion && config.tsGitVersion && packagerVersion !== config.tsGitVersion) {
      console.warn('[tsjs-prebid] bundle and server TS versions differ', packagerVersion, config.tsGitVersion);
    }
/* TS_PREBID_INSTALLER */
  };
  try {
    (pbjs.que ??= []).unshift(install);
  } catch {
    console.warn('[tsjs-prebid] cannot prepend to the publisher queue; leaving publisher Prebid in control');
  }
})();
