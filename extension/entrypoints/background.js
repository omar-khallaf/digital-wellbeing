// Digital Wellbeing — background (MV3 service worker on Chromium;
// MV3 event-page script on Firefox). Port of
// extension/{chromium,firefox}/background.js unified via wxt/browser.
// FORCED (WXT loader): all browser.* use + listener registration inside
// defineBackground main(); WXT imports entrypoints in Node (fake-browser)
// and top-level browser.* calls fail the build (wxt.dev extension-apis).
import { browser } from 'wxt/browser';

export default defineBackground({
  // Chrome MV3: module service worker. Firefox MV3: event-page
  // script, still under the module type in its manifest.
  type: 'module',
  main() {
    const BRIDGE_HOST = 'com.wellbeing.bridge';
    const RECONNECT_START_MS = 1000;
    const RECONNECT_MAX_MS = 30000;

    let port = null;
    // Daemon truth from the bridge's daemon_status frames: null until
    // the first frame on this port (unknown), then true/false.
    let daemonConnected = null;
    let focusedWindowId = browser.windows.WINDOW_ID_NONE;
    const activeTabPerWindow = new Map();
    let lastReported = null;
    const blockedHosts = new Map();
    let reconnectAttempt = 0;
    let reconnectTimer = null;
    // Fail-closed gate: starts false. The Chromium startup branch below
    // sets it true synchronously (no gate there, spec §4.2); on Firefox
    // it stays false until the async isAllowedIncognitoAccess() check
    // resolves true (spec §5).
    let allowedIncognitoAccess = false;

    function hostFromUrl(url) {
      if (!url) return null;
      try {
        const parsed = new URL(url);
        if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') return null;
        return parsed.hostname || null;
      } catch (_) {
        return null;
      }
    }

    function sendToBridge(message) {
      if (!port) return;
      try {
        port.postMessage(message);
      } catch (error) {
        console.warn('Digital Wellbeing: bridge port send failed', error);
      }
    }

    // Badge API is MV3 action only (both targets build MV3 manifests).
    function setBadgeDisconnected() {
      browser.action.setBadgeText({ text: 'OFF' });
      browser.action.setTitle({ title: 'Digital Wellbeing — not connected to daemon' });
    }

    function setBadgeConnected() {
      browser.action.setBadgeText({ text: '' });
      browser.action.setTitle({ title: 'Digital Wellbeing — domain tracking' });
    }

    function reportForeground() {
      const entry = activeTabPerWindow.get(focusedWindowId);
      const host = entry ? entry.host : null;
      const tabId = entry ? entry.tabId : undefined;
      const windowId = focusedWindowId;
      if (lastReported && lastReported.host === host && lastReported.tabId === tabId) return;
      if (!lastReported && !host) return;
      if (lastReported) {
        sendToBridge({ type: 'unfocus', tabId: lastReported.tabId, windowId: lastReported.windowId });
      }
      if (host) {
        sendToBridge({ type: 'focus', domain: host, tabId, windowId });
        lastReported = { host, tabId, windowId };
      } else {
        lastReported = null;
      }
    }

    function storeActiveTab(tab) {
      if (!tab || !tab.active || tab.id === undefined || tab.windowId === undefined) return;
      activeTabPerWindow.set(tab.windowId, {
        tabId: tab.id,
        host: hostFromUrl(tab.url),
        incognito: Boolean(tab.incognito),
      });
    }

    async function refreshTabById(tabId, fallbackWindowId) {
      try {
        const tab = await browser.tabs.get(tabId);
        if (tab.active) storeActiveTab(tab);
        return tab;
      } catch (_) {
        if (fallbackWindowId !== undefined) {
          const entry = activeTabPerWindow.get(fallbackWindowId);
          if (entry && entry.tabId === tabId) activeTabPerWindow.delete(fallbackWindowId);
        }
        return null;
      }
    }

    function reapplyBlockToTab(tab) {
      const host = hostFromUrl(tab.url);
      if (!host || tab.id === undefined) return;
      const blocked = blockedHosts.get(host);
      const message = blocked
        ? { type: 'apply_block', host, reason: blocked.reason }
        : { type: 'remove_block', host };
      sendToTab(tab.id, message);
    }

    function sendToTab(tabId, message) {
      try {
        const result = browser.tabs.sendMessage(tabId, message);
        if (result && typeof result.catch === 'function') result.catch(() => {});
      } catch (_) {}
    }

    async function handleDomainBlocked(message) {
      const host = message.domain;
      if (!host) return;
      if (message.blocked) blockedHosts.set(host, { reason: message.reason });
      else blockedHosts.delete(host);
      const tabs = await browser.tabs.query({});
      const push = message.blocked ? 'apply_block' : 'remove_block';
      for (const tab of tabs) {
        // Firefox gate (spec §5): skip private-window tabs when not allowed.
        // No-op on Chromium (flag never cleared there).
        if (tab.incognito && !allowedIncognitoAccess) continue;
        if (hostFromUrl(tab.url) === host && tab.id !== undefined) {
          sendToTab(tab.id, { type: push, host, reason: message.reason });
        }
      }
    }

    async function rebuildStateFromBrowser() {
      activeTabPerWindow.clear();
      const tabs = await browser.tabs.query({});
      for (const tab of tabs) storeActiveTab(tab);
      const windows = await browser.windows.getAll({ populate: false });
      const focused = windows.find((c) => c.focused);
      focusedWindowId = focused ? focused.id : browser.windows.WINDOW_ID_NONE;
    }

    function scheduleReconnect() {
      if (reconnectTimer !== null) return;
      const delay = Math.min(RECONNECT_START_MS * 2 ** reconnectAttempt, RECONNECT_MAX_MS);
      reconnectAttempt += 1;
      reconnectTimer = setTimeout(() => {
        reconnectTimer = null;
        connectToBridge();
      }, delay);
    }

    function connectToBridge() {
      if (port) return;
      let candidate;
      try {
        candidate = browser.runtime.connectNative(BRIDGE_HOST);
      } catch (error) {
        console.warn('Digital Wellbeing: connectNative failed', error);
        setBadgeDisconnected();
        scheduleReconnect();
        return;
      }
      port = candidate;
      reconnectAttempt = 0;
      // Port up alone is not daemon truth: stay OFF until the bridge
      // reports daemon_status true on this port.
      setBadgeDisconnected();
      lastReported = null;
      reportForeground();
      port.onMessage.addListener((message) => {
        if (!message) return;
        if (message.type === 'daemon_status') {
          daemonConnected = message.connected === true;
          if (daemonConnected) setBadgeConnected();
          else setBadgeDisconnected();
        } else if (message.type === 'domain_blocked') {
          handleDomainBlocked(message).catch((error) =>
            console.warn('Digital Wellbeing: domain_blocked handling failed', error),
          );
        }
      });
      port.onDisconnect.addListener(() => {
        if (browser.runtime.lastError) {
          console.warn('Digital Wellbeing: bridge port disconnected', browser.runtime.lastError.message);
        }
        port = null;
        daemonConnected = null;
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
      if (refreshed && (changeInfo.status === 'complete' || changeInfo.url !== undefined)) {
        reapplyBlockToTab(refreshed);
      }
      reportForeground();
    });

    browser.tabs.onRemoved.addListener((tabId) => {
      for (const [windowId, entry] of activeTabPerWindow) {
        if (entry.tabId === tabId) activeTabPerWindow.delete(windowId);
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
          const active = await browser.tabs.query({ active: true, windowId });
          for (const tab of active) await refreshTabById(tab.id, windowId);
        }
      }
      reportForeground();
    });

    browser.windows.onRemoved.addListener((windowId) => {
      activeTabPerWindow.delete(windowId);
      if (focusedWindowId === windowId) focusedWindowId = browser.windows.WINDOW_ID_NONE;
      reportForeground();
    });

    browser.runtime.onMessage.addListener((message, _sender, sendResponse) => {
      if (!message) return;
      if (message.type === 'get_block_state') {
        const blocked = blockedHosts.get(message.host);
        if (blocked) {
          sendResponse({ type: 'block_state', host: message.host, blocked: true, reason: blocked.reason });
        } else {
          sendResponse({ type: 'block_state', host: message.host, blocked: false });
        }
        return;
      }
      if (message.type === 'get_status') {
        const currentHost = lastReported?.host ?? null;
        const host = message.host ?? currentHost;
        const blocked = host ? blockedHosts.get(host) : undefined;
        sendResponse({
          portConnected: port !== null,
          daemonConnected,
          currentHost,
          hostBlocked: blocked !== undefined,
          hostBlockReason: blocked ? blocked.reason : null,
          blockedCount: blockedHosts.size,
        });
      }
    });

    // Incognito-access check: Firefox promise form may open the
    // fail-closed gate above; the Chromium branch opens it
    // synchronously and only logs (spec §4.2/§5).
    if (import.meta.env.FIREFOX) {
      (async () => {
        try {
          allowedIncognitoAccess = await browser.extension.isAllowedIncognitoAccess();
          console.log('Digital Wellbeing: allowed in private browsing windows:', allowedIncognitoAccess);
          if (!allowedIncognitoAccess) {
            console.log(
              'Digital Wellbeing: private-window tabs skipped in block pushes; ' +
                "enable 'Run in Private Windows' in about:addons to allow",
            );
          }
        } catch (error) {
          allowedIncognitoAccess = false;
          console.warn('Digital Wellbeing: private browsing access check failed', error);
        }
      })();
    } else {
      // Chromium: no incognito gate (spec §4.2) — open synchronously so
      // no block push can observe the fail-closed initial value.
      allowedIncognitoAccess = true;
      if (typeof browser.extension?.isAllowedIncognitoAccess === 'function') {
        browser.extension.isAllowedIncognitoAccess((allowed) => {
          console.log('Digital Wellbeing: allowed in incognito windows:', allowed);
        });
      }
    }

    rebuildStateFromBrowser()
      .catch((error) => console.warn('Digital Wellbeing: initial state rebuild failed', error))
      .finally(() => connectToBridge());
  },
});
