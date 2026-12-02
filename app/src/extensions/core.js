// The hidden page of Orbit's own extension. It does for the browser what only
// an extension can: find out each page's tab id, and turn extensions on and
// off without losing their data, which uninstalling would. It also carries
// messages between the browser and Orbit's own pages, and looks things up in
// what only extensions can reach: history, and the privacy switches.
const toBrowser = (message) => console.debug(`gpui-cef:message:${JSON.stringify(message)}`);
const manage = new BroadcastChannel('orbit-manage');

const pages = new BroadcastChannel('orbit-pages');
// How many pages of history go in one console line.
const HISTORY_LINE = 200;

manage.onmessage = ({ data }) => toBrowser({ manage: data });

// Pages hear each other on this channel too: only their requests name a page.
pages.onmessage = ({ data }) => {
  if (data.page) toBrowser({ page: data });
};

window.__orbitPage = (state) => pages.postMessage(state);

window.__orbitManage = (state) => manage.postMessage(state);

window.__orbitTargets = async () => {
  const targets = (await chrome.debugger.getTargets())
    .filter((target) => target.tabId !== undefined)
    .map((target) => [target.id, target.tabId]);
  toBrowser(targets);
};

window.__orbitSetEnabled = async (id, enabled) => {
  await chrome.management.setEnabled(id, enabled);
  toBrowser({ enabled: id, on: enabled });
};

// Off, then on: Chromium drops the extension's service worker and registers
// the one its files name now, which nothing else makes it do in this profile.
// One at a time, in order, so the second never overtakes the first. It always
// answers, with whether the extension is on now, so the browser never waits
// on one that failed half way.
window.__orbitRestart = async (id) => {
  let error;
  try {
    await chrome.management.setEnabled(id, false);
    await chrome.management.setEnabled(id, true);
  } catch (failure) {
    error = String(failure?.message ?? failure);
  } finally {
    let on = false;
    try {
      on = (await chrome.management.get(id)).enabled;
    } catch (failure) {
      error ??= String(failure?.message ?? failure);
    }
    toBrowser({ enabled: id, on, restarted: true, ...(error ? { error } : {}) });
  }
};

window.__orbitHistory = async (text, startTime, maxResults) => {
  const items = await chrome.history.search({ text, startTime, maxResults });
  for (let at = 0; at < items.length; at += HISTORY_LINE) {
    const history = items
      .slice(at, at + HISTORY_LINE)
      .map(({ url, title, visitCount, typedCount, lastVisitTime }) => (
        { url, title, visitCount, typedCount, lastVisitTime }
      ));
    toBrowser({ history });
  }
};

// One page, out of this profile's history for good.
window.__orbitForget = async (url) => {
  await chrome.history.deleteUrl({ url });
};

window.__orbitPrivacy = async ({ blockThirdPartyCookies, doNotTrack }) => {
  try {
    const { websites } = chrome.privacy;
    await websites.thirdPartyCookiesAllowed.set({ value: !blockThirdPartyCookies });
    await websites.doNotTrackEnabled.set({ value: doNotTrack });
  } catch (error) {
    toBrowser({ privacyError: String(error) });
  }
};

toBrowser({ ready: true });
