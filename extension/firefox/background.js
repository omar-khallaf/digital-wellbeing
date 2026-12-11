// Digital Wellbeing — MV3 background script / event page (spec §4.2/§4.3).
//
// Foreground state machine: report the active tab of the focused window
// to the native bridge on host/tab change only (Q16). Blocked-host state
// lives here; content scripts pull/apply from it (Q17).
//
// Firefox MV3 lifecycle (OPEN-9): the manifest uses background.scripts
// (an event page), not background.service_worker (unsupported in Firefox).
// An event page may unload when idle: the top-level listeners below are
// re-registered on wake and the startup path rebuilds state and reconnects,
// but in-memory values (port, blockedHosts, reconnect timer) do not
// persist across unload.
"use strict";

// Firefox namespace alias: browser.* is promise-style in Firefox (MDN
// WebExtensions API); chrome.* in the Chromium copy is its counterpart.
const browser = globalThis.browser ?? globalThis.chrome;

const BRIDGE_HOST = "com.wellbeing.bridge";
const RECONNECT_START_MS = 1000;
const RECONNECT_MAX_MS = 30000;

let port = null;
let focusedWindowId = browser.windows.WINDOW_ID_NONE;
// windowId -> { tabId, host|null, incognito }
const activeTabPerWindow = new Map();
// { host, tabId, windowId } | null
let lastReported = null;
// host -> { reason }
const blockedHosts = new Map();
let reconnectAttempt = 0;
let reconnectTimer = null;
// Firefox-only gate (§5): stays false until the startup check resolves
// true, so private-window tabs are skipped in block pushes meanwhile and
// whenever access is not allowed. Tracking never branches on this.
let allowedIncognitoAccess = false;

function hostFromUrl(url) {
  if (!url) {
    return null;
  }
  try {
    const parsed = new URL(url);
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
      return null;
    }
    return parsed.hostname || null;
  } catch (_) {
    return null;
  }
}

function sendToBridge(message) {
  if (!port) {
    return;
  }
  try {
    port.postMessage(message);
  } catch (error) {
    console.warn("Digital Wellbeing: bridge port send failed", error);
  }
}

function setBadgeDisconnected() {
  browser.action.setBadgeText({ text: "OFF" });
  browser.action.setTitle({ title: "Digital Wellbeing — bridge disconnected" });
}

function setBadgeConnected() {
  browser.action.setBadgeText({ text: "" });
  browser.action.setTitle({ title: "Digital Wellbeing — domain tracking" });
}

// Foreground = active tab of the focused window; host-change only (Q16).
// Sends unfocus for the previous report before focus for the new one;
// internal/non-http pages send unfocus only.
function reportForeground() {
  const entry = activeTabPerWindow.get(focusedWindowId);
  const host = entry ? entry.host : null;
  const tabId = entry ? entry.tabId : undefined;
  const windowId = focusedWindowId;
  if (lastReported && lastReported.host === host && lastReported.tabId === tabId) {
    return;
  }
  if (!lastReported && !host) {
    return;
  }
  if (lastReported) {
    sendToBridge({ type: "unfocus", tabId: lastReported.tabId, windowId: lastReported.windowId });
  }
  if (host) {
    sendToBridge({ type: "focus", domain: host, tabId: tabId, windowId: windowId });
    lastReported = { host: host, tabId: tabId, windowId: windowId };
  } else {
    lastReported = null;
  }
}

function storeActiveTab(tab) {
  if (!tab || !tab.active || tab.id === undefined || tab.windowId === undefined) {
    return;
  }
  activeTabPerWindow.set(tab.windowId, {
    tabId: tab.id,
    host: hostFromUrl(tab.url),
    incognito: Boolean(tab.incognito),
  });
}

// Refresh one tab via tabs.get; rejection (closed-tab race) means there
// is no active tab for its window. Foreground is recomputed afterwards.
async function refreshTabById(tabId, fallbackWindowId) {
  try {
    const tab = await browser.tabs.get(tabId);
    if (tab.active) {
      storeActiveTab(tab);
    }
    return tab;
  } catch (_) {
    if (fallbackWindowId !== undefined) {
      const entry = activeTabPerWindow.get(fallbackWindowId);
      if (entry && entry.tabId === tabId) {
        activeTabPerWindow.delete(fallbackWindowId);
      }
    }
    return null;
  }
}

function reapplyBlockToTab(tab) {
  const host = hostFromUrl(tab.url);
  if (!host || tab.id === undefined) {
    return;
  }
  const blocked = blockedHosts.get(host);
  const message = blocked
    ? { type: "apply_block", host: host, reason: blocked.reason }
    : { type: "remove_block", host: host };
  sendToTab(tab.id, message);
}

function sendToTab(tabId, message) {
  try {
    const result = browser.tabs.sendMessage(tabId, message);
    if (result && typeof result.catch === "function") {
      // No content script in that tab yet (or tab closed): the on-load
      // pull and the next navigation re-apply cover it (§4.3).
      result.catch(() => {});
    }
  } catch (_) {
    // Receiving end does not exist is expected for un-injected tabs.
  }
}

// §4.3: a domain_blocked transition updates the set, then pushes to all
// open matching http/https tabs.
async function handleDomainBlocked(message) {
  const host = message.domain;
  if (!host) {
    return;
  }
  if (message.blocked) {
    blockedHosts.set(host, { reason: message.reason });
  } else {
    blockedHosts.delete(host);
  }
  // OPEN-2 (accepted v1 gap): a block that began while the extension or
  // bridge was disconnected is not re-pushed to a fresh bridge/extension
  // until the daemon emits a transition or the tab re-navigates. The
  // only mitigation is re-reporting foreground on (re)connect below;
  // there is deliberately no resync pull channel (Q15 freeze).
  const tabs = await browser.tabs.query({});
  const push = message.blocked ? "apply_block" : "remove_block";
  for (const tab of tabs) {
    // Firefox-only gate (§5): skip private-window tabs in pushes when
    // private browsing access is not allowed (tabs carry `incognito`).
    if (tab.incognito && !allowedIncognitoAccess) {
      continue;
    }
    if (hostFromUrl(tab.url) === host && tab.id !== undefined) {
      sendToTab(tab.id, { type: push, host: host, reason: message.reason });
    }
  }
}

async function rebuildStateFromBrowser() {
  activeTabPerWindow.clear();
  const tabs = await browser.tabs.query({});
  for (const tab of tabs) {
    storeActiveTab(tab);
  }
  const windows = await browser.windows.getAll({ populate: false });
  const focused = windows.find((candidate) => candidate.focused);
  focusedWindowId = focused ? focused.id : browser.windows.WINDOW_ID_NONE;
}

function scheduleReconnect() {
  if (reconnectTimer !== null) {
    return;
  }
  const delay = Math.min(RECONNECT_START_MS * 2 ** reconnectAttempt, RECONNECT_MAX_MS);
  reconnectAttempt += 1;
  reconnectTimer = setTimeout(() => {
    reconnectTimer = null;
    connectToBridge();
  }, delay);
}

function connectToBridge() {
  if (port) {
    return;
  }
  let candidate;
  try {
    candidate = browser.runtime.connectNative(BRIDGE_HOST);
  } catch (error) {
    console.warn("Digital Wellbeing: connectNative failed", error);
    setBadgeDisconnected();
    scheduleReconnect();
    return;
  }
  port = candidate;
  reconnectAttempt = 0;
  setBadgeConnected();
  // A fresh bridge process has empty focused state, so force a
  // re-report of the current foreground (complements bridge resync).
  lastReported = null;
  reportForeground();
  port.onMessage.addListener((message) => {
    if (message && message.type === "domain_blocked") {
      handleDomainBlocked(message).catch((error) =>
        console.warn("Digital Wellbeing: domain_blocked handling failed", error),
      );
    }
  });
  port.onDisconnect.addListener(() => {
    if (browser.runtime.lastError) {
      console.warn("Digital Wellbeing: bridge port disconnected", browser.runtime.lastError.message);
    }
    port = null;
    setBadgeDisconnected();
    scheduleReconnect();
  });
}

browser.tabs.onActivated.addListener(async (info) => {
  await refreshTabById(info.tabId, info.windowId);
  reportForeground();
});

browser.tabs.onUpdated.addListener(async (tabId, changeInfo, tab) => {
  const refreshed = await refreshTabById(tabId, tab.windowId);
  if (refreshed && (changeInfo.status === "complete" || changeInfo.url !== undefined)) {
    reapplyBlockToTab(refreshed);
  }
  reportForeground();
});

browser.tabs.onRemoved.addListener((tabId) => {
  for (const [windowId, entry] of activeTabPerWindow) {
    if (entry.tabId === tabId) {
      activeTabPerWindow.delete(windowId);
    }
  }
  reportForeground();
});

browser.windows.onFocusChanged.addListener(async (windowId) => {
  focusedWindowId = windowId;
  if (windowId !== browser.windows.WINDOW_ID_NONE) {
    const entry = activeTabPerWindow.get(windowId);
    if (entry) {
      await refreshTabById(entry.tabId, windowId);
    } else {
      const active = await browser.tabs.query({ active: true, windowId: windowId });
      for (const tab of active) {
        await refreshTabById(tab.id, windowId);
      }
    }
  }
  reportForeground();
});

browser.windows.onRemoved.addListener((windowId) => {
  activeTabPerWindow.delete(windowId);
  if (focusedWindowId === windowId) {
    focusedWindowId = browser.windows.WINDOW_ID_NONE;
  }
  reportForeground();
});

// Content-script pull (§4.4): answer from the in-memory blocked set.
browser.runtime.onMessage.addListener((message, _sender, sendResponse) => {
  if (!message || message.type !== "get_block_state") {
    return;
  }
  const blocked = blockedHosts.get(message.host);
  if (blocked) {
    sendResponse({ type: "block_state", host: message.host, blocked: true, reason: blocked.reason });
  } else {
    sendResponse({ type: "block_state", host: message.host, blocked: false });
  }
});

// Firefox-only gate (§5, OPEN-9): browser.extension.isAllowedIncognitoAccess()
// is promise-style in Firefox (MDN syntax takes no callback). Checked at
// startup: false => log + skip private-window tabs in tabs.query pushes
// (above). Tracking is not branched on this (Q11/Q22).
async function checkIncognitoAccess() {
  try {
    allowedIncognitoAccess = await browser.extension.isAllowedIncognitoAccess();
    console.log("Digital Wellbeing: allowed in private browsing windows:", allowedIncognitoAccess);
    if (!allowedIncognitoAccess) {
      console.log(
        "Digital Wellbeing: private-window tabs skipped in block pushes; " +
          "enable 'Run in Private Windows' in about:addons to allow",
      );
    }
  } catch (error) {
    allowedIncognitoAccess = false;
    console.warn("Digital Wellbeing: private browsing access check failed", error);
  }
}

checkIncognitoAccess();
rebuildStateFromBrowser()
  .catch((error) => console.warn("Digital Wellbeing: initial state rebuild failed", error))
  .finally(() => connectToBridge());
