// Runs first in every page and the service worker of an installed extension.
//
// Orbit's tabs are Chromium's real pages, so most of the extension APIs work on
// them untouched. What Chromium cannot do is list them, or find "the current
// window": those go through its tab strip, and Orbit has none. This fills that
// gap with the browser's own state, reached through the extension's hidden
// host page (see host.js).
(() => {
  const chrome = globalThis.chrome;
  if (globalThis.__orbitBridge || !chrome?.runtime?.getManifest) return;
  globalThis.__orbitBridge = true;

  // Taken now: hardened extensions (MetaMask's LavaMoat) take globals away
  // once they start.
  const setInterval = globalThis.setInterval.bind(globalThis);
  const clearInterval = globalThis.clearInterval.bind(globalThis);
  const setTimeout = globalThis.setTimeout.bind(globalThis);
  const clearTimeout = globalThis.clearTimeout.bind(globalThis);
  const location = globalThis.location;
  const Set = globalThis.Set;

  const define = (object, name, value) => {
    try {
      Object.defineProperty(object, name, { value, configurable: true, writable: true });
    } catch {
      object[name] = value;
    }
  };

  // Chromium forgets extensions loaded at launch, so it tells each one it was
  // just installed every time Orbit starts, and many then open their welcome
  // page again. The version that was here last launch is kept in the
  // extension's own cache storage: a reinstall of it is Chrome's silence, and
  // of another version an update.
  const installed = chrome.runtime.onInstalled;
  if (typeof installed?.addListener === 'function' && globalThis.caches) {
    const version = chrome.runtime.getManifest().version;
    const MARK = 'https://orbit.invalid/installed-version';
    // What the cache and the mark were called while the browser was Bark:
    // read once, so an extension from then is not told it is new.
    const OLD_CACHE = 'bark';
    const OLD_MARK = 'https://bark.invalid/installed-version';
    const before = caches
      .open('orbit')
      .then(async (cache) => {
        const had =
          (await cache.match(MARK)) ??
          (await caches.match(OLD_MARK, { cacheName: OLD_CACHE }).catch(() => undefined));
        const known = had ? await had.text() : null;
        await cache.put(MARK, new Response(version));
        // Only once the new mark is there: the worker and a page may both be
        // at this for the first time.
        caches.delete(OLD_CACHE).catch(() => {});
        return known;
      })
      .catch(() => null);
    const relays = new WeakMap();
    const relayFor = (listener) => {
      if (typeof listener !== 'function') return listener;
      if (!relays.has(listener)) {
        relays.set(listener, (details) => {
          if (details?.reason !== 'install') return listener(details);
          before.then((known) => {
            if (known === null) listener(details);
            else if (known !== version) listener({ ...details, reason: 'update', previousVersion: known });
          });
        });
      }
      return relays.get(listener);
    };
    for (const name of ['addListener', 'removeListener', 'hasListener']) {
      const original = installed[name].bind(installed);
      define(installed, name, (listener) => original(relayFor(listener)));
    }
  }

  // Talking to the browser. Calls are repeated until the host page has them:
  // at startup the service worker can run before the page is up.
  const channel = new BroadcastChannel('orbit-bridge');
  const prefix = crypto.randomUUID();
  const pending = new Map();
  let nextCall = 0;
  const events = new Map();

  channel.onmessage = ({ data }) => {
    if (data.kind === 'hello') {
      for (const name of events.keys()) channel.postMessage({ kind: 'listen', name });
      return;
    }
    const call = pending.get(data.id);
    if (!call) return;
    if (data.kind === 'ack') {
      clearInterval(call.resend);
    } else if (data.kind === 'hold') {
      // Kept for after a first run, which can take the user a while, though
      // not for ever: awake meanwhile, as a patient call is. Held, it has
      // arrived, so no more sending it either.
      clearInterval(call.resend);
      clearTimeout(call.timeout);
      call.timeout = setTimeout(call.expire, HELD);
      call.awake ??= setInterval(() => chrome.runtime.getPlatformInfo(() => {}), 20000);
    } else if (data.kind === 'reply') {
      pending.delete(data.id);
      clearInterval(call.resend);
      clearTimeout(call.timeout);
      clearInterval(call.awake);
      data.error ? call.reject(new Error(data.error)) : call.resolve(data.value);
    }
  };

  // A patient call waits on the user, who may take a while, and whose answer
  // would otherwise find the service worker asleep.
  const call = (method, args, { patient = false, limit = 30000 } = {}) =>
    new Promise((resolve, reject) => {
      const id = `${prefix}:${++nextCall}`;
      const message = { kind: 'call', id, method, args };
      const entry = { resolve, reject };
      entry.resend = setInterval(() => channel.postMessage(message), 200);
      entry.expire = () => {
        pending.delete(id);
        clearInterval(entry.resend);
        clearInterval(entry.awake);
        reject(new Error(`The browser did not answer ${method}`));
      };
      entry.timeout = patient ? null : setTimeout(entry.expire, limit);
      entry.awake = patient
        ? setInterval(() => chrome.runtime.getPlatformInfo(() => {}), 20000)
        : null;
      pending.set(id, entry);
      channel.postMessage(message);
    });

  // How long a call the browser holds may wait: see `kind: 'hold'`.
  const HELD = 30 * 60000;
  // What the browser says to something a first run has no room for.
  const NOT_YET = "The browser isn't open yet";
  // Whether a tab may be reloaded, taken back or forward, or unloaded: not a
  // first run's welcome page. Quick, and if the browser cannot say, as when
  // this extension's host page is down, it goes ahead as it always has.
  const mayChange = (id) =>
    call('tabs.mayChange', [id], { limit: 2000 }).catch((error) => {
      if (error.message === NOT_YET) throw error;
    });

  const failWith = (callback) => (error) => {
    define(chrome.runtime, 'lastError', { message: error.message });
    try {
      callback();
    } finally {
      delete chrome.runtime.lastError;
    }
  };

  // Extensions call these with a callback or for a promise.
  const api = (object, name, run) => {
    if (!object) return;
    define(object, name, (...args) => {
      const callback = typeof args.at(-1) === 'function' ? args.pop() : null;
      const result = Promise.resolve().then(() => run(...args));
      if (!callback) return result;
      result.then(callback, failWith(callback));
    });
  };

  class OrbitEvent {
    listeners = new Set();
    constructor(name) {
      this.name = name;
    }
    addListener(listener) {
      this.listeners.add(listener);
      channel.postMessage({ kind: 'listen', name: this.name });
    }
    removeListener(listener) {
      this.listeners.delete(listener);
    }
    hasListener(listener) {
      return this.listeners.has(listener);
    }
    hasListeners() {
      return this.listeners.size > 0;
    }
  }

  const event = (object, property, name) => {
    if (!object) return;
    const orbitEvent = new OrbitEvent(name);
    events.set(name, orbitEvent);
    define(object, property, orbitEvent);
  };

  // Events arrive as runtime messages, because those wake a sleeping service
  // worker. The extension's own listeners must not see them. Its content
  // scripts can send it messages too, and wallets pass on what pages post, so
  // an event counts only if it comes from the host page.
  const hostPage = chrome.runtime.getURL('orbit_bridge/host.html');
  const isEvent = (message, sender) => message?.__orbit === 'event' && sender?.url === hostPage;
  const onMessage = chrome.runtime.onMessage;
  onMessage.addListener((message, sender) => {
    if (!isEvent(message, sender)) return;
    for (const listener of events.get(message.name)?.listeners ?? []) listener(...message.args);
  });
  const filtered = new WeakMap();
  const filter = (listener) => {
    if (!filtered.has(listener)) {
      filtered.set(listener, (message, sender, respond) =>
        isEvent(message, sender) ? undefined : listener(message, sender, respond),
      );
    }
    return filtered.get(listener);
  };
  define(chrome.runtime, 'onMessage', {
    addListener: (listener) => onMessage.addListener(filter(listener)),
    removeListener: (listener) => onMessage.removeListener(filter(listener)),
    hasListener: (listener) => onMessage.hasListener(filter(listener)),
    hasListeners: () => onMessage.hasListeners(),
  });

  const manifest = chrome.runtime.getManifest();

  // Tabs carry their address only for extensions allowed to see it: the
  // browser takes it out before they get here.
  const state = () => call('state', []);

  const matches = (pattern, url) => {
    if (pattern === '<all_urls>') return /^(https?|file|ftp):/.test(url);
    const parts = /^(\*|[^:]+):\/\/([^/]*)(\/.*)$/.exec(pattern);
    if (!parts) return false;
    const glob = (text) => text.replace(/[.+?^${}()|[\]\\]/g, '\\$&').replace(/\*/g, '.*');
    const scheme = parts[1] === '*' ? 'https?' : glob(parts[1]);
    const host =
      parts[2] === '*'
        ? '[^/]*'
        : parts[2].startsWith('*.')
          ? `([^/]*\\.)?${glob(parts[2].slice(2))}`
          : glob(parts[2]);
    return new RegExp(`^${scheme}://${host}${glob(parts[3])}$`).test(url);
  };

  const isCurrent = (windowId) =>
    windowId === chrome.windows?.WINDOW_ID_CURRENT || windowId === -2;

  const query = (info, { tabs, windows, focused }) =>
    tabs.filter((tab) => {
      const urls = info.url === undefined ? null : [info.url].flat();
      const titled = (title) =>
        new RegExp(`^${title.split('*').map((part) => part.replace(/[.+?^${}()|[\]\\]/g, '\\$&')).join('.*')}$`, 'i');
      return (
        (info.active === undefined || tab.active === info.active) &&
        (info.pinned === undefined || tab.pinned === info.pinned) &&
        (info.audible === undefined || tab.audible === info.audible) &&
        (info.muted === undefined || tab.mutedInfo.muted === info.muted) &&
        (info.status === undefined || tab.status === info.status) &&
        (info.index === undefined || tab.index === info.index) &&
        (!info.currentWindow || tab.windowId === focused) &&
        (!info.lastFocusedWindow || tab.windowId === focused) &&
        (info.windowId === undefined ||
          tab.windowId === (isCurrent(info.windowId) ? focused : info.windowId)) &&
        (info.windowType === undefined ||
          windows.find((window) => window.id === tab.windowId)?.type === info.windowType) &&
        (info.title === undefined || titled(info.title).test(tab.title)) &&
        (!urls || urls.some((pattern) => matches(pattern, tab.url)))
      );
    });

  const activeId = async () => {
    const current = await state();
    const tab = query({ active: true, currentWindow: true }, current)[0];
    if (!tab) throw new Error('No active tab');
    return tab.id;
  };

  const { tabs, windows, action, sidePanel, identity, contextMenus, commands } = chrome;

  // The tab this page is in, if it is in one the browser lists. A popup, a
  // side panel and the service worker are not.
  const nativeGetCurrent = tabs?.getCurrent?.bind(tabs);
  const ownTab = async (current) => {
    const tab = await nativeGetCurrent?.();
    return current.tabs.find((known) => known.id === tab?.id);
  };

  if (tabs) {
    api(tabs, 'query', async (info = {}) => query(info, await state()));
    api(tabs, 'get', async (id) => {
      const tab = (await state()).tabs.find((tab) => tab.id === id);
      if (!tab) throw new Error(`No tab with id: ${id}.`);
      return tab;
    });
    api(tabs, 'getCurrent', async () => ownTab(await state()));
    api(tabs, 'create', (properties = {}) => call('tabs.create', [properties]));
    api(tabs, 'duplicate', async (id) => {
      const tab = (await state()).tabs.find((tab) => tab.id === id);
      if (!tab) throw new Error(`No tab with id: ${id}.`);
      return call('tabs.create', [{ url: tab.url }]);
    });
    api(tabs, 'remove', (ids) => call('tabs.remove', [[ids].flat()]));
    api(tabs, 'update', async (...args) => {
      const properties = args.pop() ?? {};
      const id = args[0] ?? (await activeId());
      return call('tabs.update', [id, properties]);
    });
    api(tabs, 'captureVisibleTab', (...args) => {
      const windowId = typeof args[0] === 'number' ? args[0] : null;
      const options = args.find((arg) => arg && typeof arg === 'object') ?? {};
      return call('tabs.captureVisibleTab', [windowId, options]);
    });
    const nativeReload = tabs.reload.bind(tabs);
    api(tabs, 'reload', async (...args) => {
      const given = typeof args[0] === 'number' || args[0] == null ? args.shift() : null;
      const id = given ?? (await activeId().catch(() => null));
      // No tab Orbit knows showing, as with a popup in front: Chromium's
      // own, which no first run has.
      if (id == null) return nativeReload(...args);
      // Asked first: a first run's welcome page reloaded would start over.
      await mayChange(id);
      return nativeReload(id, ...args);
    });
    // As are the ways back, forward and out of memory, which would leave
    // that page for the blank one before it, or none.
    for (const name of ['goBack', 'goForward', 'discard']) {
      if (typeof tabs[name] !== 'function') continue;
      const native = tabs[name].bind(tabs);
      api(tabs, name, async (...args) => {
        const given = typeof args[0] === 'number' || args[0] == null ? args.shift() : null;
        // Discard with no tab is Chromium's to choose, the least needed,
        // which is never the tab showing: so never a first run's welcome
        // page, whatever is behind it.
        if (given == null && name === 'discard') return native(...args);
        const id = given ?? (await activeId().catch(() => null));
        if (id == null) return native(...args);
        await mayChange(id);
        return native(id, ...args);
      });
    }
    event(tabs, 'onActivated', 'tabs.onActivated');
    event(tabs, 'onCreated', 'tabs.onCreated');
    event(tabs, 'onRemoved', 'tabs.onRemoved');
    event(tabs, 'onUpdated', 'tabs.onUpdated');
  }

  // Orbit's own extension, whose id its key fixes: it is the browser's
  // pages, the welcome page among them, so no other extension turns it off.
  const ORBIT = 'eaeakgfkglejjkogeeofpjipolgpfmgo';
  const { management } = chrome;
  if (management) {
    for (const name of ['setEnabled', 'uninstall']) {
      if (typeof management[name] !== 'function') continue;
      const native = management[name].bind(management);
      api(management, name, async (id, ...args) => {
        if (id === ORBIT) throw new Error("Orbit's own extension can't be changed");
        return native(id, ...args);
      });
    }
  }

  if (windows) {
    const withTabs = (window, tabs, options) =>
      options?.populate
        ? { ...window, tabs: tabs.filter((tab) => tab.windowId === window.id) }
        : window;
    const windowOf = async (pick, options) => {
      const current = await state();
      const id = await pick(current);
      const window = current.windows.find((window) => window.id === id);
      if (!window) throw new Error('No window');
      return withTabs(window, current.tabs, options);
    };
    // A wallet's confirmation window asks this to learn that it is a popup,
    // and may no longer have the focus.
    api(windows, 'getCurrent', (options) =>
      windowOf(async (current) => (await ownTab(current))?.windowId ?? current.focused, options),
    );
    api(windows, 'getLastFocused', (options) => windowOf(({ focused }) => focused, options));
    api(windows, 'get', (id, options) =>
      windowOf(({ focused }) => (isCurrent(id) ? focused : id), options),
    );
    api(windows, 'getAll', async (options) => {
      const current = await state();
      return current.windows.map((window) => withTabs(window, current.tabs, options));
    });
    api(windows, 'create', (data = {}) => call('windows.create', [data]));
    api(windows, 'update', (id, info = {}) => call('windows.update', [id, info]));
    api(windows, 'remove', (id) => call('windows.remove', [id]));
    event(windows, 'onFocusChanged', 'windows.onFocusChanged');
    event(windows, 'onCreated', 'windows.onCreated');
    event(windows, 'onRemoved', 'windows.onRemoved');
  }

  if (action) {
    // Chromium keeps these, but only shows them in a toolbar Orbit does not
    // have, so the browser is told as well.
    for (const name of ['setBadgeText', 'setBadgeBackgroundColor', 'setPopup', 'setTitle']) {
      const native = action[name].bind(action);
      api(action, name, async (details) => {
        await native(details);
        await call('action.set', [name, details]);
      });
    }
    api(action, 'getUserSettings', async () => ({ isOnToolbar: true }));
    api(action, 'openPopup', () => call('action.openPopup', []));
    event(action, 'onClicked', 'action.onClicked');
  }

  if (sidePanel) {
    api(sidePanel, 'open', (options = {}) => call('sidePanel.open', [options]));
    api(sidePanel, 'close', () => call('sidePanel.close', []));
    // Chromium holds these too and gives them back, but never acts on them.
    for (const name of ['setOptions', 'setPanelBehavior']) {
      const native = sidePanel[name]?.bind(sidePanel);
      api(sidePanel, name, async (options = {}) => {
        await native?.(options);
        await call(`sidePanel.${name}`, [options]);
      });
    }
    event(sidePanel, 'onOpened', 'sidePanel.onOpened');
    event(sidePanel, 'onClosed', 'sidePanel.onClosed');
  }

  if (contextMenus) {
    const clicks = new Map();
    let nextItem = 0;
    let hearing = false;
    // Returns its id right away, as Chromium's does, before the browser knows.
    define(contextMenus, 'create', (properties, done) => {
      const { onclick, ...item } = properties;
      item.id ??= `${prefix}:${++nextItem}`;
      if (onclick) {
        clicks.set(item.id, onclick);
        if (!hearing) {
          hearing = true;
          contextMenus.onClicked.addListener((info, tab) =>
            clicks.get(info.menuItemId)?.(info, tab),
          );
        }
      }
      const result = call('contextMenus.create', [item]);
      result.then(() => done?.(), done ? failWith(done) : () => {});
      return item.id;
    });
    api(contextMenus, 'update', (id, properties = {}) => {
      const { onclick, ...changes } = properties;
      return call('contextMenus.update', [id, changes]);
    });
    api(contextMenus, 'remove', (id) => call('contextMenus.remove', [id]));
    api(contextMenus, 'removeAll', () => call('contextMenus.removeAll', []));
    event(contextMenus, 'onClicked', 'contextMenus.onClicked');
  }

  if (commands) event(commands, 'onCommand', 'commands.onCommand');

  if (identity) {
    const patient = { patient: true };
    api(identity, 'launchWebAuthFlow', (details = {}) =>
      call('identity.launchWebAuthFlow', [details], patient),
    );
    // Promises get an object, and callbacks the two values apart.
    define(identity, 'getAuthToken', (...args) => {
      const callback = typeof args.at(-1) === 'function' ? args.pop() : null;
      const result = call('identity.getAuthToken', [args[0] ?? {}], patient);
      if (!callback) return result;
      result.then(({ token, grantedScopes }) => callback(token, grantedScopes), failWith(callback));
    });
    api(identity, 'removeCachedAuthToken', (details = {}) =>
      call('identity.removeCachedAuthToken', [details]),
    );
    api(identity, 'clearAllCachedAuthTokens', () => call('identity.clearAllCachedAuthTokens', []));
    // Orbit has no signed-in browser profile to say anything about.
    api(identity, 'getProfileUserInfo', async () => ({ email: '', id: '' }));
    api(identity, 'getAccounts', async () => []);
    define(identity, 'getRedirectURL', (path = '') =>
      `https://${chrome.runtime.id}.chromiumapp.org/${`${path}`.replace(/^\//, '')}`,
    );
  }

  const nativeContexts = chrome.runtime.getContexts?.bind(chrome.runtime);
  if (nativeContexts) {
    // Chromium takes a popup or panel here for an ordinary tab.
    api(chrome.runtime, 'getContexts', async (filter = {}) => {
      const known = await call('runtime.contexts', []);
      const pages = new Set(known.map((context) => context.documentUrl));
      const wanted = (context) =>
        !filter.contextTypes || filter.contextTypes.includes(context.contextType);
      const native = await nativeContexts(filter);
      return [...native.filter((context) => !pages.has(context.documentUrl)), ...known.filter(wanted)];
    });
  }

  api(chrome.runtime, 'openOptionsPage', async () => {
    const page = manifest.options_ui?.page ?? manifest.options_page;
    if (page) await call('tabs.create', [{ url: chrome.runtime.getURL(page) }]);
  });

  if (typeof window !== 'undefined') {
    // Chromium would close the browser behind the app's back. A popup that
    // closes itself after a click, a side panel, and a page in a tab or window
    // all go through here.
    window.close = () => {
      const href = location.href;
      const closing = chrome.tabs?.getCurrent ? chrome.tabs.getCurrent() : Promise.resolve();
      closing.catch(() => {}).then((tab) => call('page.close', [tab?.id ?? null, href]));
    };
  }
})();
