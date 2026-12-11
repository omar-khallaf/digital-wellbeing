// Digital Wellbeing — content script overlay + watchdog (spec §4.4).
//
// Shows an opaque, undismissable overlay on blocked hosts (Q7/Q17).
// The MutationObserver watchdog rebuilds the overlay if page scripts or
// devtools remove/alter it; recovery is in-page only (D7 accepted).
"use strict";

// Firefox namespace alias: browser.* is promise-style in Firefox (MDN
// WebExtensions API); chrome.* in the Chromium copy is its counterpart.
const browser = globalThis.browser ?? globalThis.chrome;

// Numeric reason byte -> display text. Values mirror BlockReason in
// crates/core/src/domain/window_types.rs (0=AppTimeLimit,
// 1=CategoryTimeLimit, 2=AppBlock, 3=CategoryBlock, 4=DomainBlock,
// 5=DomainTimeLimit); unknown bytes use the generic fallback (OPEN-6).
const REASON_TEXT = {
  0: "Time limit reached",
  1: "Time limit reached",
  2: "Blocked by a Digital Wellbeing policy",
  3: "Blocked by a Digital Wellbeing policy",
  4: "Blocked by a Digital Wellbeing policy",
  5: "Time limit reached for this domain",
};
const GENERIC_REASON_TEXT = "Blocked by Digital Wellbeing";
const OVERLAY_ID = "wellbeing-block-overlay";

// { host, reason } | null
let blockedState = null;
let overlayElement = null;
let overlayObserver = null;
let isApplyingOverlay = false;

function reasonText(reason) {
  return Object.prototype.hasOwnProperty.call(REASON_TEXT, reason)
    ? REASON_TEXT[reason]
    : GENERIC_REASON_TEXT;
}

function buildOverlayPanel(host, reason) {
  const panel = document.createElement("div");
  panel.style.maxWidth = "34rem";
  panel.style.textAlign = "center";
  const heading = document.createElement("h1");
  heading.textContent = `${host} is blocked`;
  heading.style.fontSize = "2rem";
  heading.style.lineHeight = "1.25";
  heading.style.margin = "0 0 1rem";
  const reasonLine = document.createElement("p");
  reasonLine.textContent = reasonText(reason);
  reasonLine.style.fontSize = "1.125rem";
  reasonLine.style.lineHeight = "1.5";
  reasonLine.style.margin = "0 0 0.75rem";
  const trackingLine = document.createElement("p");
  trackingLine.textContent = "Time spent on this site is still being tracked.";
  trackingLine.style.fontSize = "1rem";
  trackingLine.style.lineHeight = "1.5";
  trackingLine.style.margin = "0";
  panel.append(heading, reasonLine, trackingLine);
  return panel;
}

function buildOverlay(host, reason) {
  const overlay = document.createElement("div");
  overlay.id = OVERLAY_ID;
  overlay.dataset.wellbeingOverlay = "true";
  overlay.setAttribute("role", "alert");
  overlay.setAttribute("aria-label", `${host} is blocked`);
  overlay.style.position = "fixed";
  overlay.style.inset = "0";
  overlay.style.zIndex = "2147483647";
  overlay.style.background = "#111827";
  overlay.style.color = "#f9fafb";
  overlay.style.display = "flex";
  overlay.style.alignItems = "center";
  overlay.style.justifyContent = "center";
  overlay.style.padding = "2rem";
  overlay.style.fontFamily = "system-ui, sans-serif";
  overlay.appendChild(buildOverlayPanel(host, reason));
  return overlay;
}

function isOverlayIntact() {
  if (!overlayElement || !document.contains(overlayElement)) {
    return false;
  }
  if (overlayElement.dataset.wellbeingOverlay !== "true" || !blockedState) {
    return false;
  }
  const panel = overlayElement.firstElementChild;
  if (!panel) {
    return false;
  }
  const heading = panel.querySelector("h1");
  return heading !== null && heading.textContent === `${blockedState.host} is blocked`;
}

function watchOverlayAttributes() {
  if (overlayObserver) {
    overlayObserver.disconnect();
  }
  overlayObserver = new MutationObserver(() => {
    if (isApplyingOverlay || !blockedState) {
      return;
    }
    if (!isOverlayIntact()) {
      ensureOverlay();
    }
  });
  overlayObserver.observe(overlayElement, { attributes: true, childList: true, subtree: true });
}

function ensureOverlay() {
  if (!blockedState || isApplyingOverlay) {
    return;
  }
  if (isOverlayIntact()) {
    return;
  }
  isApplyingOverlay = true;
  try {
    if (overlayElement && overlayElement.isConnected) {
      overlayElement.remove();
    }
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
  // Stale-message/SPA guard: only block when this page is still the host.
  if (location.hostname !== message.host) {
    blockedState = null;
    removeOverlay();
    return;
  }
  blockedState = { host: message.host, reason: message.reason };
  ensureOverlay();
}

function removeBlock() {
  blockedState = null;
  removeOverlay();
}

// Watch the whole document: if the overlay is deleted or altered while
// blocked, rebuild it. The isApplyingOverlay flag stops self-triggers.
const pageObserver = new MutationObserver(() => {
  if (isApplyingOverlay || !blockedState) {
    return;
  }
  if (!isOverlayIntact()) {
    ensureOverlay();
  }
});
pageObserver.observe(document.documentElement, { childList: true, subtree: true });

browser.runtime.onMessage.addListener((message) => {
  if (!message) {
    return;
  }
  if (message.type === "apply_block") {
    applyBlock(message);
  } else if (message.type === "remove_block") {
    removeBlock();
  }
});

// On load: pull current block state from the background service worker
// (covers the block-before-injection race, §4.3).
async function pullBlockState() {
  try {
    const response = await browser.runtime.sendMessage({
      type: "get_block_state",
      host: location.hostname,
    });
    if (response && response.blocked) {
      applyBlock({ host: response.host, reason: response.reason });
    }
  } catch (_) {
    // Background unavailable: fail open, page unaffected (Q5).
  }
}
pullBlockState();
