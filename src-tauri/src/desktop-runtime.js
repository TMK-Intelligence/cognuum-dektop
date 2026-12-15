(function installDesktopRuntime(metadata, origin) {
  if (window !== window.top || location.origin !== origin) return;
  // These are feature hints only. Rust still checks the origin and window
  // on every command. Keep the per-window SDK channel stable for this page.
  for (const value of Object.values(metadata)) {
    if (value && typeof value === 'object') Object.freeze(value);
  }
  Object.defineProperty(window, '__COGNUUM_DESKTOP__', {
    value: Object.freeze(metadata), configurable: false,
  });

  // WKWebView may expose Web Speech even when its recognition service cannot
  // run in this app. Max owns microphone capture through the native bridge;
  // feature detection must not offer a second, non-working browser mic.
  for (const name of ['SpeechRecognition', 'webkitSpeechRecognition']) {
    const property = Object.getOwnPropertyDescriptor(window, name);
    if (!property || property.configurable || property.writable) {
      Object.defineProperty(window, name, { value: undefined, writable: false, configurable: false });
    }
  }

  const mark = () => {
    document.documentElement.dataset.tauri = 'true';
    document.documentElement.dataset.appVersion = window.__COGNUUM_DESKTOP__.version;
  };
  if (document.documentElement) mark();
  else {
    // At document start WKWebView can still be parsing the doctype. Waiting
    // for DOMContentLoaded would let the first route use browser motion.
    const observer = new MutationObserver(() => {
      if (!document.documentElement) return;
      observer.disconnect();
      mark();
    });
    observer.observe(document, { childList: true });
  }
})
