// Digital Wellbeing — background (Chromium: MV3 module service
// worker; Firefox: MV3, built with `wxt build -b firefox --mv3`). Port of
// extension/{chromium,firefox}/background.js unified via wxt/browser.
// FORCED (WXT loader): all browser.* use + listener registration inside
// defineBackground main(); WXT imports entrypoints in Node (fake-browser)
// and top-level browser.* calls fail the build (wxt.dev extension-apis).
import { browser } from 'wxt/browser';

export default defineBackground({
  // MV3 on both targets (see header): the module type serves
  // Chromium's service worker and Firefox's background script alike.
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
    // True once an unfocus has been sent for the current episode in
    // which no browser window is focused; reset on any focus send.
    let unfocusReported = false;
    let blockedHosts = new Map();
    // Serializes port-message handling in frame order: handlers await
    // tabs.query(), so a stale delta could otherwise land after a
    // newer snapshot.
    let portMessageChain = Promise.resolve();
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

    function sendUnfocus(tabId, windowId) {
      sendToBridge({ type: 'unfocus', tabId, windowId });
    }

    function reportForeground() {
      const entry = activeTabPerWindow.get(focusedWindowId);
      const host = entry ? entry.host : null;
      const tabId = entry ? entry.tabId : undefined;
      const windowId = focusedWindowId;
      if (lastReported && lastReported.host === host && lastReported.tabId === tabId) return;
      if (!lastReported && !host) return;
      if (lastReported) {
        sendUnfocus(lastReported.tabId, lastReported.windowId);
      }
      if (host) {
        sendToBridge({ type: 'focus', domain: host, tabId, windowId });
        lastReported = { host, tabId, windowId };
        unfocusReported = false;
      } else {
        lastReported = null;
      }
    }

    // Send exactly one unfocus per focus→unfocus episode, even when
    // lastReported is gone (MV3 restart / reconnect). The bridge
    // prefers its tracked tab, so fallback ids are safe. If no ids
    // are resolvable, leave the flag clear so a later event retries.
    function reportBrowserUnfocus(fallbackTabId, fallbackWindowId) {
      if (unfocusReported) return;
      let tabId;
      let windowId;
      if (lastReported) {
        tabId = lastReported.tabId;
        windowId = lastReported.windowId;
      } else if (fallbackTabId !== undefined && fallbackWindowId !== undefined) {
        tabId = fallbackTabId;
        windowId = fallbackWindowId;
      } else {
        const first = activeTabPerWindow.entries().next().value;
        if (first) {
          windowId = first[0];
          tabId = first[1].tabId;
        }
      }
      if (tabId === undefined || windowId === undefined) return;
      sendUnfocus(tabId, windowId);
      lastReported = null;
      unfocusReported = true;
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

    async function reapplyBlockToAllTabs() {
      const tabs = await browser.tabs.query({});
      for (const tab of tabs) {
        // Firefox gate (spec §5): skip private-window tabs when not allowed.
        // No-op on Chromium (flag never cleared there).
        if (tab.incognito && !allowedIncognitoAccess) continue;
        reapplyBlockToTab(tab);
      }
    }

    async function handleBlockedDomainsSync(message) {
      if (!Array.isArray(message.domains)) return;
      const nextBlockedHosts = new Map();
      for (const entry of message.domains) {
        if (!entry || typeof entry.domain !== 'string' || !entry.domain) continue;
        if (typeof entry.reason !== 'number' || !Number.isFinite(entry.reason)) continue;
        nextBlockedHosts.set(entry.domain, { reason: entry.reason });
      }
      // Replace wholesale (empty snapshot clears all) before any
      // await, so no reapply can observe a half-updated map.
      blockedHosts = nextBlockedHosts;
      await reapplyBlockToAllTabs();
    }

    async function handleDaemonStatus(message) {
      daemonConnected = message.connected === true;
      if (daemonConnected) {
        setBadgeConnected();
        return;
      }
      // Confirmed daemon loss: fail open like the plugin, instead of
      // keeping stale overlays. A mere port disconnect retains the
      // map (see onDisconnect) and resyncs on reconnect.
      setBadgeDisconnected();
      blockedHosts = new Map();
      await reapplyBlockToAllTabs();
    }

    async function handlePortMessage(message) {
      if (!message) return;
      if (message.type === 'daemon_status') {
        await handleDaemonStatus(message);
      } else if (message.type === 'domain_blocked') {
        await handleDomainBlocked(message);
      } else if (message.type === 'blocked_domains_sync') {
        await handleBlockedDomainsSync(message);
      }
    }

    async function rebuildStateFromBrowser() {
      activeTabPerWindow.clear();
      const tabs = await browser.tabs.query({});
      for (const tab of tabs) storeActiveTab(tab);
      const windows = await browser.windows.getAll({ populate: false });
      const focused = windows.find((c) => c.focused);
      focusedWindowId = focused ? focused.id : browser.windows.WINDOW_ID_NONE;
      if (focused) unfocusReported = false;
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
      // A new port may talk to a new bridge process with stale or
      // missing state, so re-report the current focus episode.
      unfocusReported = false;
      if (focusedWindowId === browser.windows.WINDOW_ID_NONE) {
        reportBrowserUnfocus();
      } else {
        reportForeground();
      }
      port.onMessage.addListener((message) => {
        portMessageChain = portMessageChain
          .then(() => handlePortMessage(message))
          .catch((error) =>
            console.warn('Digital Wellbeing: bridge message handling failed', error),
          );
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
      // Fresh snapshot on every port; the bridge coalesces repeats.
      // Covers a port that survived a service-worker restart, where
      // no handshake snapshot follows.
      sendToBridge({ type: 'sync_request' });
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
      if (windowId === browser.windows.WINDOW_ID_NONE) {
        reportBrowserUnfocus();
        return;
      }
      unfocusReported = false;
      const entry = activeTabPerWindow.get(windowId);
      if (entry) {
        await refreshTabById(entry.tabId, windowId);
      } else {
        const active = await browser.tabs.query({ active: true, windowId });
        for (const tab of active) await refreshTabById(tab.id, windowId);
      }
      reportForeground();
    });

    browser.windows.onRemoved.addListener((windowId) => {
      activeTabPerWindow.delete(windowId);
      if (focusedWindowId === windowId) focusedWindowId = browser.windows.WINDOW_ID_NONE;
      reportForeground();
    });

    browser.runtime.onMessage.addListener((message, sender, sendResponse) => {
      if (!message) return;
      // Secondary signal (content-script window blur/focus); the
      // windows.onFocusChanged path above stays primary and the
      // unfocusReported flag prevents double-sends.
      if (message.type === 'wellbeing_window_blur') {
        const tab = sender && sender.tab;
        if (!tab || tab.id === undefined || tab.windowId === undefined) return;
        const isLastReportedTab = lastReported !== null && lastReported.tabId === tab.id;
        const entry = activeTabPerWindow.get(tab.windowId);
        const isActiveTab = entry !== undefined && entry.tabId === tab.id;
        if (!isLastReportedTab && !isActiveTab) return;
        focusedWindowId = browser.windows.WINDOW_ID_NONE;
        reportBrowserUnfocus(tab.id, tab.windowId);
        return;
      }
      if (message.type === 'wellbeing_window_focus') {
        if (focusedWindowId !== browser.windows.WINDOW_ID_NONE) return;
        (async () => {
          const windows = await browser.windows.getAll({ populate: false });
          const focused = windows.find((c) => c.focused);
          if (!focused || focused.id === undefined) return;
          focusedWindowId = focused.id;
          unfocusReported = false;
          const entry = activeTabPerWindow.get(focusedWindowId);
          if (entry) {
            await refreshTabById(entry.tabId, focusedWindowId);
          } else {
            const active = await browser.tabs.query({ active: true, windowId: focusedWindowId });
            for (const tab of active) await refreshTabById(tab.id, focusedWindowId);
          }
          reportForeground();
        })().catch((error) =>
          console.warn('Digital Wellbeing: window focus handling failed', error),
        );
        return;
      }
      if (message.type === 'get_block_state') {
        // Fire-and-forget: answer from the current map immediately;
        // the bridge's snapshot reply heals a stale map.
        sendToBridge({ type: 'sync_request' });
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

    // Incognito-access check: the Firefox promise form may open the
    // fail-closed gate above; the Chromium branch opens it
    // synchronously, no check needed there (spec §4.2/§5).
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
      // Chromium spanning incognito: the extension runs in private
      // windows per the manifest, so there is no gate to resolve.
      // Open synchronously so no block push can observe the
      // fail-closed initial value.
      allowedIncognitoAccess = true;
    }

    rebuildStateFromBrowser()
      .catch((error) => console.warn('Digital Wellbeing: initial state rebuild failed', error))
      .finally(() => connectToBridge());
  },
});
