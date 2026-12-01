// The first-run page: a few steps, each worth doing once and each one press
// away. On a first start it is all there is of the window until its last
// step is done. What the browser knows comes in through `orbit.listen`; what
// was pressed goes out through `orbit.send`, to `on_page_request` in pages.rs.
const $ = (id) => document.getElementById(id);
const steps = [...document.querySelectorAll('.step')];
const defaultButton = $('default-browser');
// How long a step takes to go, before the next comes: `leave` in welcome.css.
const LEAVE = 160;
// And how long the whole page takes to let go at the end.
const FAREWELL = 420;

// Asked only of an official release, and only until it is answered.
let askUsage = false;
let at = null;
let turn = 0;

orbitPlanet.turning($('planet'));

// The usage step is there only while there is a question to ask, and the
// Safari one only once Safari has been picked to import from.
let viaSafari = false;
const shown = () => steps.filter(({ dataset: { step } }) => (step !== 'usage' || askUsage) && (step !== 'safari' || viaSafari));

const rail = () => {
  const list = shown();
  const index = list.indexOf(at);
  // No way back to the first step: there is nothing on it to change.
  $('back').hidden = index <= 1;
  $('fill').style.setProperty('--p', `${((index + 1) / list.length) * 100}%`);
};

// Shows a step: the one showing goes first, the way it is being left.
const show = (step) => {
  if (!step || step === at) return rail();
  const from = at;
  const list = shown();
  document.body.dataset.dir = from && list.indexOf(step) < list.indexOf(from) ? 'back' : 'on';
  document.body.dataset.step = step.dataset.step;
  at = step;
  rail();
  const mine = ++turn;
  const arrive = () => {
    if (mine !== turn) return;
    for (const other of steps) other.classList.remove('on', 'out');
    // A short window may have been scrolled down to the last step's buttons.
    scrollTo(0, 0);
    step.classList.add('on');
    if (step.dataset.step === 'import' && !scanned) scan();
  };
  if (!from) return arrive();
  from.classList.add('out');
  setTimeout(arrive, LEAVE);
};
const move = (by) => {
  const list = shown();
  const from = list.indexOf(at);
  if (by < 0 && from <= 1) return;
  show(list[Math.max(0, Math.min(from + by, list.length - 1))]);
};
const goTo = (name) => show(shown().find((step) => step.dataset.step === name));

for (const button of document.querySelectorAll('[data-next]')) button.onclick = () => move(1);
$('back').onclick = () => move(-1);
// Return is the step's main button and Escape the way back, with nothing
// focused to say so: a ring round a button nobody tabbed to is noise. The
// usage step has no main button, so Return does nothing there: consent is
// only ever a click on Count Me In, never a key pressed to get past a step.
addEventListener('keydown', (event) => {
  if (event.key === 'Escape' && !$('others').hidden) return closeOthers();
  if (event.key === 'Escape') move(-1);
  if (event.key !== 'Enter' || event.target.closest('button, input, label')) return;
  if (at?.dataset.step === 'usage') return;
  const main = [...(at?.querySelectorAll('button.primary') ?? [])].find((button) => !button.hidden && !button.disabled);
  main?.click();
});
defaultButton.onclick = () => orbit.send('default-browser');
// No page menu: its Back would leave for the empty page this one loaded
// over, and its Reload start the steps over, with nothing to get back by.
addEventListener('contextmenu', (event) => event.preventDefault());

// Usage counts: the answer goes to the browser, which sends nothing until
// it has one.
for (const button of document.querySelectorAll('[data-usage]')) {
  button.onclick = () => {
    orbit.send('usage', { agreed: button.dataset.usage === 'yes' });
    goTo('done');
  };
}

// Ads: asked here, and the blocker is added when the browser is there to
// add it to.
let blockAds = false;
for (const button of document.querySelectorAll('[data-ads]')) {
  button.onclick = () => {
    blockAds = button.dataset.ads === 'yes';
    move(1);
  };
}

// The end.
$('finish').onclick = () => {
  $('finish').disabled = true;
  document.body.classList.add('leaving');
  setTimeout(() => orbit.send('finish', { ads: blockAds }), FAREWELL);
  // The browser closes this page when it hears. Still here a while later,
  // it did not: the page comes back, to be pressed again.
  setTimeout(() => {
    document.body.classList.remove('leaving');
    $('finish').disabled = false;
  }, FAREWELL + 5000);
};

// An address to read, not a link: there is nowhere to follow one to yet.
const privacy = $('privacy-address');
privacy.textContent = privacy.dataset.url.replace(/^https?:\/\//, '');

// Importing from another browser on this Mac.
let scanned = false;
// Whether this build saves passwords, and so has somewhere to import them to.
let passwordsCome = false;
let sources = [];

const scan = () => {
  scanned = true;
  orbit.send('import-scan');
};

const plural = (n, one, many) => `${n} ${n === 1 ? one : many}`;

const describe = (source) => {
  const parts = [];
  if (source.spaces > 0) parts.push(plural(source.spaces, 'space', 'spaces'));
  if (source.bookmarks > 0) parts.push(plural(source.bookmarks, 'bookmark', 'bookmarks'));
  if (source.history) parts.push('history');
  if (source.extensions > 0) parts.push(plural(source.extensions, 'extension', 'extensions'));
  return parts.join(', ') || 'Nothing to bring over';
};

// One card per browser found, its own icon on it.
let picked = null;

const browsers = () => {
  const byKey = new Map();
  for (const source of sources) {
    const key = source.key ?? source.browser;
    // On a card it is Chrome, as everyone calls it.
    const name = key === 'chrome' ? 'Chrome' : source.browser;
    if (!byKey.has(key)) byKey.set(key, { key, name, icon: source.icon, guided: Boolean(source.guided), profiles: [] });
    byKey.get(key).profiles.push(source);
  }
  return [...byKey.values()];
};

const isIcon = (icon) => typeof icon === 'string' && icon.startsWith('data:image/png;base64,');

// Picking a browser takes all of it: every profile, and everything each has
// that can come. What is not wanted is quicker to clear out afterwards than
// to choose among here. Nothing is picked to begin with.
// An import under way: nothing to press until it says how it went.
let importing = false;

const pick = (key) => {
  picked = key;
  const browser = browsers().find((one) => one.key === key);
  drawTiles();
  // Safari cannot be read where it is: its import is a step of its own.
  $('import-run').textContent = browser.guided ? 'Continue' : `Import from ${browser.name}`;
  $('import-run').disabled = importing;
};

const showSources = (found) => {
  sources = found;
  if (found.length === 0) {
    $('import-lead').textContent = 'No other browser was found on this Mac, so there is nothing to bring over.';
    for (const id of ['sources', 'import-run', 'import-skip']) $(id).hidden = true;
    $('import-continue').hidden = false;
    return;
  }
  $('import-lead').textContent = 'Pick the browser you use, and your bookmarks, history and extensions come with you. Nothing changes in the old one.';
  drawTiles();
  for (const id of ['sources', 'import-run']) $(id).hidden = false;
};

// The three most people come from are there to pick, and the rest are behind
// a fourth card, Other, which opens a list of them beside it. The one picked
// from the list takes the card's place, so there are never more than four.
const FIRST = ['arc', 'chrome', 'safari', 'dia', 'brave', 'zen', 'firefox', 'edge', 'helium', 'comet', 'vivaldi', 'opera', 'opera-gx', 'chromium'];
const PRESETS = 3;
let fromOthers = null;

const inOrder = () => {
  const place = (browser) => (FIRST.indexOf(browser.key) + 1) || FIRST.length + 1;
  return browsers().sort((a, b) => place(a) - place(b));
};

const art = (browser) => {
  if (isIcon(browser.icon)) {
    const icon = orbit.node('img');
    icon.src = browser.icon;
    icon.alt = '';
    return icon;
  }
  return orbit.node('span', 'initial', browser.name.slice(0, 1));
};

const card = (browser) => {
  const tile = orbit.node('button', 'tile');
  tile.type = 'button';
  tile.dataset.key = browser.key;
  tile.setAttribute('aria-pressed', String(browser.key === picked));
  // Everything of it comes, every profile: say so when there are several.
  const words = orbit.node('span', 'words');
  words.append(orbit.node('span', 'name', browser.name));
  if (browser.profiles.length > 1) words.append(orbit.node('span', 'sub', `${browser.profiles.length} profiles`));
  tile.append(art(browser), words);
  tile.onclick = () => pick(browser.key);
  return tile;
};

const closeOthers = () => {
  $('others').hidden = true;
  document.querySelector('#sources .tile.other')?.setAttribute('aria-expanded', 'false');
};

function drawTiles() {
  const all = inOrder();
  // One left over is shown as itself: a card that hid a single browser
  // would be no shorter.
  const cut = all.length <= PRESETS + 1 ? all.length : PRESETS;
  const tiles = all.slice(0, cut).map(card);
  const rest = all.slice(cut);
  if (rest.length) {
    const chosen = rest.find((browser) => browser.key === fromOthers);
    const other = orbit.node('button', 'tile other');
    other.type = 'button';
    other.setAttribute('aria-haspopup', 'true');
    other.setAttribute('aria-expanded', 'false');
    other.setAttribute('aria-pressed', String(Boolean(chosen) && chosen.key === picked));
    const words = orbit.node('span', 'words');
    if (chosen) {
      // The one taken from the list, where Other was. A press brings the
      // list back, to change it.
      words.append(orbit.node('span', 'name', chosen.name), orbit.node('span', 'sub', 'Other'));
      other.append(art(chosen), words);
    } else {
      const stack = orbit.node('span', 'stack');
      stack.append(...rest.slice(0, 3).map(art));
      words.append(orbit.node('span', 'name', 'Other'), orbit.node('span', 'sub', plural(rest.length, 'more', 'more')));
      other.append(stack, words);
    }
    other.onclick = (event) => {
      event.stopPropagation();
      const open = $('others').hidden;
      $('others').hidden = !open;
      other.setAttribute('aria-expanded', String(open));
    };
    tiles.push(other);
    $('others').replaceChildren(...rest.map((browser) => {
      const row = orbit.node('button', 'row');
      row.type = 'button';
      row.setAttribute('aria-pressed', String(browser.key === picked));
      row.append(art(browser), orbit.node('span', 'name', browser.name));
      row.onclick = () => {
        fromOthers = browser.key;
        closeOthers();
        pick(browser.key);
      };
      return row;
    }));
  }
  $('sources').replaceChildren(...tiles);
}
// The list goes away at a press anywhere else.
addEventListener('click', (event) => {
  if (!event.target.closest('#others')) closeOthers();
});

const chosen = () => sources.filter((source) => (source.key ?? source.browser) === picked).map((source) => source.id);

$('import-run').onclick = () => {
  if (browsers().find((one) => one.key === picked)?.guided) {
    viaSafari = true;
    return goTo('safari');
  }
  // Once: a second press before the browser answers would start another,
  // nor is another browser to be picked meanwhile.
  importing = true;
  $('import-run').disabled = true;
  for (const control of document.querySelectorAll('#sources button')) control.disabled = true;
  // From the press, not from the browser's answer: should that never come,
  // the way on comes back all the same.
  slow ??= setTimeout(() => {
    $('import-continue').hidden = false;
  }, PATIENCE);
  orbit.send('import-run', { sources: chosen(), bookmarks: true, history: true, extensions: true });
};

// Safari: the browser asks for the file Safari exported, and reads it.
for (const id of ['safari-zone', 'safari-choose']) $(id).onclick = () => orbit.send('import-safari');

const showSafari = (state) => {
  const say = (text) => {
    $('safari-status').hidden = !text;
    $('safari-status').textContent = text ?? '';
  };
  const busy = Boolean(state.running);
  $('safari-zone').disabled = busy;
  $('safari-choose').disabled = busy;
  if (busy) return say(state.step ?? 'Bringing it over…');
  if (state.error) return say(`That didn't work: ${state.error}`);
  if (!state.done) return say('');
  const done = state.done;
  const parts = [];
  if (done.bookmarks) parts.push(plural(done.bookmarks, 'bookmark', 'bookmarks'));
  if (done.history) parts.push(plural(done.history, 'page of history', 'pages of history'));
  say(parts.length ? `Brought over ${parts.join(', ')}.` : 'There was nothing in that file to bring over.');
  const warnings = done.warnings ?? [];
  $('safari-warnings').hidden = warnings.length === 0;
  $('safari-warnings').replaceChildren(...warnings.map((warning) => orbit.node('li', '', warning)));
  // The steps are done with.
  document.querySelector('.guide').hidden = true;
  $('safari-lead').hidden = true;
  $('safari-zone').hidden = true;
  $('safari-choose').hidden = true;
  $('safari-skip').hidden = true;
  $('safari-continue').hidden = false;
};

const status = (text) => {
  $('import-status').hidden = !text;
  $('import-status').textContent = text ?? '';
};

// How long an import runs before the way on comes back: it goes on behind,
// and says how it went if the step is still showing.
const PATIENCE = 20000;
let slow = null;

const showImport = (state) => {
  if (state.sources) return showSources(state.sources);
  if (state.running) {
    status(state.step ?? 'Bringing it over…');
    closeOthers();
    for (const control of document.querySelectorAll('#sources button')) control.disabled = true;
    $('import-run').disabled = true;
    $('import-skip').hidden = true;
    return;
  }
  clearTimeout(slow);
  slow = null;
  // Gone on past the step while it ran: said at the end instead, where it
  // will be seen.
  const late = at?.dataset.step !== 'import' && importing;
  if (late && (state.error || state.done?.warnings?.length)) {
    const why = state.error ?? state.done.warnings[0];
    $('import-late').textContent = `The import didn't all come over: ${why}`;
    $('import-late').hidden = false;
  }
  if (state.error) {
    // Another page's import, as from a second Settings tab, is not this
    // page's to undo.
    const mine = importing;
    importing = false;
    status(`That didn't work: ${state.error}`);
    // Any browser again, not only the one that failed.
    drawTiles();
    $('import-run').disabled = false;
    if (mine) $('import-continue').hidden = true;
    $('import-skip').hidden = false;
    return;
  }
  if (state.done) {
    const done = state.done;
    const parts = [];
    if (done.spaces) parts.push(plural(done.spaces, 'space', 'spaces'));
    if (done.bookmarks) parts.push(plural(done.bookmarks, 'bookmark', 'bookmarks'));
    if (done.history) parts.push(plural(done.history, 'page of history', 'pages of history'));
    if (done.extensions) parts.push(plural(done.extensions, 'extension', 'extensions'));
    status(parts.length ? `Brought over ${parts.join(', ')}.` : 'There was nothing new to bring over.');
    const warnings = done.warnings ?? [];
    $('import-warnings').hidden = warnings.length === 0;
    $('import-warnings').replaceChildren(...warnings.map((warning) => orbit.node('li', '', warning)));
    // What did not come, said once there is something that did.
    $('import-passwords').hidden = !passwordsCome;
    $('import-run').hidden = true;
    $('import-skip').hidden = true;
    $('import-continue').hidden = false;
  }
};

orbit.listen((message) => {
  if (message.import) return showImport(message.import);
  if (message.safari) return showSafari(message.safari);
  const { defaultBrowser, savesPasswords, usageQuestion } = message;
  // Only a CEF built with the password patches saves them.
  passwordsCome = Boolean(savesPasswords);
  $('default-note').textContent = defaultBrowser
    ? '{{short_name}} is your default browser.'
    : 'macOS will ask you to confirm.';
  defaultButton.disabled = defaultBrowser;
  defaultButton.textContent = defaultBrowser ? 'Done' : 'Make Default';
  // Asked or answered since: the step comes or goes.
  askUsage = Boolean(usageQuestion);
  rail();
});

// `welcome#import` opens straight at the import step, as Settings asks for,
// and so for any other step by its name.
orbit.send('load');
show(steps.find((step) => step.dataset.step === location.hash.slice(1)) ?? steps[0]);
