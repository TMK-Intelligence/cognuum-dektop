import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';

const source = readFileSync(new URL('../src-tauri/src/desktop-runtime.js', import.meta.url), 'utf8');
const origin = 'https://access.cognuum.com';
const metadata = { version: '0.3.0-preview.1', workspace: { protocol: 1, windowLabel: 'main', maxWindows: 8 }, voice: { protocol: 1, language: 'en' }, unlock: { protocol: 1, method: 'touch-id' } };
function install({ pageOrigin = origin, ready = true, embedded = false, fixedSpeech = false } = {}) {
  const browserSpeech = function BrowserSpeech() {};
  const window = { SpeechRecognition: browserSpeech, webkitSpeechRecognition: browserSpeech };
  window.top = embedded ? {} : window;
  if (fixedSpeech) Object.defineProperty(window, 'SpeechRecognition', { configurable: false, writable: false });
  const listeners = [];
  const document = {
    documentElement: ready ? { dataset: {} } : null,
    addEventListener: (...args) => listeners.push(args),
  };
  let observer;
  class MutationObserver {
    constructor(callback) { this.callback = callback; }
    observe(target, options) { observer = this; this.target = target; this.options = options; }
    disconnect() { observer = null; }
  }
  runInNewContext(`${source}(${JSON.stringify(metadata)}, ${JSON.stringify(origin)});`, {
    window, document, MutationObserver, location: { origin: pageOrigin },
  });
  return { window, document, listeners, browserSpeech, observer: () => observer };
}

test('native windows advertise Max while the unsupported browser speech mic is absent', () => {
  const { window, document } = install();
  assert.equal(window.__COGNUUM_DESKTOP__.voice.protocol, 1);
  assert.equal(window.SpeechRecognition ?? window.webkitSpeechRecognition ?? null, null);
  assert.equal(document.documentElement.dataset.appVersion, metadata.version);
  assert.equal(Object.isFrozen(window.__COGNUUM_DESKTOP__), true);
  assert.throws(() => { window.__COGNUUM_DESKTOP__.workspace.windowLabel = 'workspace-1'; });
  assert.throws(() => { window.__COGNUUM_DESKTOP__.voice.protocol = 2; });
  assert.deepEqual({ ...window.__COGNUUM_DESKTOP__.unlock }, { protocol: 1, method: 'touch-id' });
  assert.throws(() => { window.__COGNUUM_DESKTOP__.unlock.method = 'none'; });
  assert.throws(() => Object.defineProperty(window, 'SpeechRecognition', { value: function () {} }));
});

test('untrusted and fallback origins retain their browser APIs and receive no native hint', () => {
  for (const pageOrigin of ['https://access.cognuum.com.evil.test', 'https://other.test', 'tauri://localhost']) {
    const { window, document, browserSpeech } = install({ pageOrigin });
    assert.equal(window.__COGNUUM_DESKTOP__, undefined);
    assert.equal(window.SpeechRecognition, browserSpeech);
    assert.equal(window.webkitSpeechRecognition, browserSpeech);
    assert.deepEqual(document.documentElement.dataset, {});
  }
});

test('the first document element gets native styling before deferred scripts and the observer disconnects', () => {
  const { document, listeners, window, observer } = install({ ready: false });
  assert.equal(window.SpeechRecognition, undefined);
  assert.equal(observer().target, document);
  assert.equal(observer().options.childList, true);
  observer().callback(); // A doctype may arrive before the root.
  document.documentElement = { dataset: {} };
  observer().callback();
  assert.equal(observer(), null);
  assert.equal(listeners.length, 0);
  assert.equal(document.documentElement.dataset.tauri, 'true');
  assert.equal(document.documentElement.dataset.appVersion, metadata.version);
});

test('same-origin embedded content receives no workspace metadata', () => {
  const { window, document, browserSpeech } = install({ embedded: true });
  assert.equal(window.__COGNUUM_DESKTOP__, undefined);
  assert.equal(window.SpeechRecognition, browserSpeech);
  assert.deepEqual(document.documentElement.dataset, {});
});

test('a non-configurable browser speech property cannot break desktop styling or setup', () => {
  const { window, document } = install({ fixedSpeech: true });
  assert.equal(document.documentElement.dataset.tauri, 'true');
  assert.equal(window.webkitSpeechRecognition, undefined);
  assert.equal(window.__COGNUUM_DESKTOP__.workspace.windowLabel, 'main');
});
