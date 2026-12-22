// The parent inserts this classic script first, with an absolute first-party
// URL. Neither about:srcdoc nor the inherited document base identifies it.
const script = document.currentScript;
if (script instanceof HTMLScriptElement && script.dataset.report) {
  const origin = new URL(script.src).origin;
  const message = script.dataset.report;
  Object.defineProperty(window, '__tsCreativeOrigin', { value: origin });
  window.addEventListener('load', () => window.parent.postMessage(message, origin), { once: true });
}
