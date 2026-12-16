// Digital Wellbeing — content script overlay + watchdog (spec §4.4).
// Port of extension/{chromium,firefox}/content.js unified via wxt/browser.
// FORCED (WXT loader): DOM/MutationObserver/listener setup inside
// defineContentScript main(); top-level document access would execute
// during WXT's Node-side entrypoint import.
import { browser } from 'wxt/browser';

export default defineContentScript({
  matches: ['http://*/*', 'https://*/*'],
  runAt: 'document_idle',
  main() {
    const REASON_TEXT = {
      0: 'Time limit reached',
      1: 'Time limit reached',
      2: 'Blocked by a Digital Wellbeing policy',
      3: 'Blocked by a Digital Wellbeing policy',
      4: 'Blocked by a Digital Wellbeing policy',
      5: 'Time limit reached for this domain',
    };
    const GENERIC_REASON_TEXT = 'Blocked by Digital Wellbeing';
    const OVERLAY_ID = 'wellbeing-block-overlay';

    let blockedState = null;
    // Incremented by every apply/remove push, so a pull that raced a
    // push can tell its response is stale and drop it.
    let blockStateGeneration = 0;
    let overlayElement = null;
    let overlayObserver = null;
    let isApplyingOverlay = false;

    function reasonText(reason) {
      return Object.prototype.hasOwnProperty.call(REASON_TEXT, reason)
        ? REASON_TEXT[reason]
        : GENERIC_REASON_TEXT;
    }

    function buildOverlayPanel(host, reason) {
      const panel = document.createElement('div');
      panel.style.maxWidth = '34rem';
      panel.style.textAlign = 'center';
      const heading = document.createElement('h1');
      heading.textContent = `${host} is blocked`;
      heading.style.fontSize = '2rem';
      heading.style.lineHeight = '1.25';
      heading.style.margin = '0 0 1rem';
      const reasonLine = document.createElement('p');
      reasonLine.textContent = reasonText(reason);
      reasonLine.style.fontSize = '1.125rem';
      reasonLine.style.lineHeight = '1.5';
      reasonLine.style.margin = '0 0 0.75rem';
      const trackingLine = document.createElement('p');
      trackingLine.textContent = 'Time spent on this site is still being tracked.';
      trackingLine.style.fontSize = '1rem';
      trackingLine.style.lineHeight = '1.5';
      trackingLine.style.margin = '0';
      panel.append(heading, reasonLine, trackingLine);
      return panel;
    }

    function buildOverlay(host, reason) {
      const overlay = document.createElement('div');
      overlay.id = OVERLAY_ID;
      overlay.dataset.wellbeingOverlay = 'true';
      overlay.setAttribute('role', 'alert');
      overlay.setAttribute('aria-label', `${host} is blocked`);
      overlay.style.position = 'fixed';
      overlay.style.inset = '0';
      overlay.style.zIndex = '2147483647';
      overlay.style.background = '#111827';
      overlay.style.color = '#f9fafb';
      overlay.style.display = 'flex';
      overlay.style.alignItems = 'center';
      overlay.style.justifyContent = 'center';
      overlay.style.padding = '2rem';
      overlay.style.fontFamily = 'system-ui, sans-serif';
      overlay.appendChild(buildOverlayPanel(host, reason));
      return overlay;
    }

    function isOverlayIntact() {
      if (!overlayElement || !document.contains(overlayElement)) return false;
      if (overlayElement.dataset.wellbeingOverlay !== 'true' || !blockedState) return false;
      const panel = overlayElement.firstElementChild;
      if (!panel) return false;
      const heading = panel.querySelector('h1');
      return heading !== null && heading.textContent === `${blockedState.host} is blocked`;
    }

    function watchOverlayAttributes() {
      if (overlayObserver) overlayObserver.disconnect();
      overlayObserver = new MutationObserver(() => {
        if (isApplyingOverlay || !blockedState) return;
        if (!isOverlayIntact()) ensureOverlay();
      });
      overlayObserver.observe(overlayElement, { attributes: true, childList: true, subtree: true });
    }

    function ensureOverlay() {
      if (!blockedState || isApplyingOverlay) return;
      if (isOverlayIntact()) return;
      isApplyingOverlay = true;
      try {
        if (overlayElement && overlayElement.isConnected) overlayElement.remove();
        overlayElement = buildOverlay(blockedState.host, blockedState.reason);
        document.documentElement.appendChild(overlayElement);
        watchOverlayAttributes();
      } finally {
        isApplyingOverlay = false;
      }
    }

    function removeOverlay() {
      if (overlayObserver) {
        overlayObserver.disconnect();
        overlayObserver = null;
      }
      if (overlayElement) {
        overlayElement.remove();
        overlayElement = null;
      }
    }

    function applyBlock(message) {
      blockStateGeneration += 1;
      if (location.hostname !== message.host) {
        blockedState = null;
        removeOverlay();
        return;
      }
      blockedState = { host: message.host, reason: message.reason };
      ensureOverlay();
    }

    function removeBlock() {
      blockStateGeneration += 1;
      blockedState = null;
      removeOverlay();
    }

    const pageObserver = new MutationObserver(() => {
      if (isApplyingOverlay || !blockedState) return;
      if (!isOverlayIntact()) ensureOverlay();
    });
    pageObserver.observe(document.documentElement, { childList: true, subtree: true });

    browser.runtime.onMessage.addListener((message) => {
      if (!message) return;
      if (message.type === 'apply_block') applyBlock(message);
      else if (message.type === 'remove_block') removeBlock();
    });

    // Secondary browser-focus signal: covers platforms where
    // windows.onFocusChanged(WINDOW_ID_NONE) is missed. The
    // background deduplicates against that primary path.
    window.addEventListener('blur', () => {
      browser.runtime.sendMessage({ type: 'wellbeing_window_blur' }).catch(() => {});
    });
    window.addEventListener('focus', () => {
      browser.runtime.sendMessage({ type: 'wellbeing_window_focus' }).catch(() => {});
    });

    async function pullBlockState() {
      const generation = blockStateGeneration;
      try {
        const response = await browser.runtime.sendMessage({
          type: 'get_block_state',
          host: location.hostname,
        });
        // A push landed while this pull was in flight; trust it, not
        // the possibly older snapshot this pull carries.
        if (generation !== blockStateGeneration) return;
        if (response && response.blocked) {
          applyBlock({ host: response.host, reason: response.reason });
        } else if (response && response.blocked === false) {
          removeBlock();
        }
      } catch (_) {}
    }
    pullBlockState();
    // Re-pull on return to the page: heals lost pushes without polling.
    window.addEventListener('pageshow', () => {
      pullBlockState();
    });
    document.addEventListener('visibilitychange', () => {
      if (document.visibilityState === 'visible') pullBlockState();
    });
  },
});
