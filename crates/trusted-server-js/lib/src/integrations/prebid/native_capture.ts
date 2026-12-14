/** Samples native IDs while this document is visible, including BFCache restores. */
export function installNativeIdCapture(capture: () => void): void {
  let timer: ReturnType<typeof setInterval> | undefined;
  let active = true;
  const stop = (): void => {
    clearInterval(timer);
    timer = undefined;
  };
  const start = (): void => {
    if (!active || document.visibilityState === 'hidden' || timer !== undefined) return;
    timer = setInterval(capture, 1000);
    capture();
  };
  const onVisibilityChange = (): void => {
    if (document.visibilityState === 'hidden') stop();
    else if (timer !== undefined) capture();
    else start();
  };
  const onPageShow = (): void => {
    active = true;
    start();
  };
  const onPageHide = (event: PageTransitionEvent): void => {
    active = false;
    stop();
    if (!event.persisted) {
      window.removeEventListener('pagehide', onPageHide);
      window.removeEventListener('pageshow', onPageShow);
      document.removeEventListener('visibilitychange', onVisibilityChange);
    }
  };
  window.addEventListener('pagehide', onPageHide);
  window.addEventListener('pageshow', onPageShow);
  document.addEventListener('visibilitychange', onVisibilityChange);
  start();
}
