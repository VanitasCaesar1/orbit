# Orbit's website

The landing page, the roadmap and the changelog at browsewithorbit.com, built
with [Astro](https://astro.build). Every page is built to plain HTML ahead of
time. It sets no cookies, and loads nothing from other servers until someone
opens a tab in the demo: a tab there is the site itself. It does send to one:
visits are counted with PostHog (see "Counting visits").

It needs Node 22.23.4 or newer (`nvm use 24`). Installed with an older Node,
the bundler's native part is left out and `npm run dev` fails.

```sh
npm install
npm run dev        # the site at localhost:4321, rebuilt as you save
npm run build      # the finished site in dist/ (see "Blanks" below)
npm run preview    # serves dist/, to look at what will ship
npm run check      # types, in .astro and .ts files
```

## Where things are

| | |
|---|---|
| `src/pages/` | A file per page: `index.astro`, `privacy.astro`, and `404.astro` for an address that leads nowhere. `changelog.astro` lists the versions in `src/content/changelog/`. The roadmap is put away until the full release, as `_roadmap.astro`: Astro builds no page from a file whose name starts with an underscore. `NAV` in `src/data/site.ts` says how to bring it back. |
| `src/layouts/` | `Base.astro` is the head, header and footer of every page. `Doc.astro` is a page of text on top of it. |
| `src/components/` | The pieces of the front page: `Demo`, `Features`, `Bento` (and two of its tiles, `SplitTile` and `PeekTile`), `KnownIssues`, and `Icon`, `Header`, `Footer`. |
| `src/content/changelog/` | A Markdown file per version. |
| `src/data/` | What is said in more than one place: `site.ts` (links, the download address), `roadmap.ts`, `icons.ts`. |
| `og/` | The picture a shared link shows: `og.html` is it as a page, and `npm run og` draws it with Chrome into `public/og.png`. Draw it again after changing the page. |
| `src/scripts/demo.js` | The demo of the browser's window. |
| `src/scripts/planet.js` | The planet on the demo's Welcome page, a frame at a time, as text. |
| `src/lib/cluster.ts` | Where the extensions' bubbles go round the address pill: the app's reckoning (`cluster.rs`), by hand, for the drawing in the extensions tile. |
| `src/styles/` | A stylesheet per concern. A page gets only the ones its components import. |
| `public/` | Files served as they are: the app's icon (`icon.svg`, and drawn from it with `rsvg-convert` and ImageMagick, `favicon.ico` at 16 and 32 px and `apple-touch-icon.png` at 180 px, cropped to the icon's square), the same planet without the icon's background for use on the page (`mark.svg`), the two fonts with their licenses, `robots.txt` and `.well-known/security.txt` (its `Expires` is 28 November 2027: move it on before then). |

## Keeping it fast

The site was three hand-written files before Astro, and it should stay about
as light as that was. What keeps it so:

- A page's styles are inlined in its HTML (`inlineStylesheets` in
  `astro.config.mjs`), so one request draws it.
- Icons are drawn into the HTML when the site is built (`Icon.astro`).
- The only script of ours that draws anything is the demo's, and only the
  front page loads it. Besides it there is one that slides the header out of
  the way as the page is scrolled down and back as it is scrolled up
  (`src/scripts/header.ts`), a class on an element and no more. The one that
  counts visits waits for the page to be idle.
  Astro adds a small one that fetches a page when the pointer is on a link to
  it (`prefetch`), so the next page is already there on the click.
- The demo's room is kept in CSS before its script has drawn it
  (`.demo-fit`), so nothing under it moves.
- One web font in use, served from here and preloaded: Inter (73 kB, every
  weight), for the text and the headings. Geist Serif (48 kB) is still in
  `public/fonts/` for the headings to go back to (`--serif` in `base.css`);
  while nothing uses it, no browser downloads it, so it is not preloaded.
  Preload it again if it comes back.
- Fonts and the icons are cached for a week, and used while they are
  checked again for a month after (`vercel.json`). Their names carry no
  version, so they cannot be cached for good the way `/_astro/` is: give a
  changed font a new name.
- No UI framework. If something needs React or the like, make it an island
  on the page that needs it, not a layout-wide dependency.

After a change, `npm run build` and look at the sizes in `dist/`. The front
page is about 10 kB of HTML and 11 kB of script, gzipped.

## Changing what it says

**A release.** Add `src/content/changelog/<version>.md` with `version`,
`title` and `date` at the top, written for someone using the browser. The
changelog page and the line about the latest version on the front page follow
from it. A file with no `date` shows as "Not released yet". Set `DOWNLOAD_URL`
in `src/data/site.ts` to the new disk image.

**The roadmap.** `src/data/roadmap.ts`: Now, Next, Later and Not planned. `TEASER` in the same file is the line on the front page and
names what is under Now, so the two change together.

**Features.** The grid (`Bento.astro`) is for the five the page is selling:
Spaces, the command bar, Split View, Peek and Chrome extensions, each with a
drawing made of HTML and CSS. Keep it to those: a sixth tile makes all of them
smaller. Each says what the browser does, and should stop saying it if the
browser stops.

**How it performs.** The benchmarks, in `src/data/benchmarks.ts`. They are measured:
`scripts/bench.py` at the top of the repository runs them, and what each run
wrote is in `docs/benchmarks/`, with how it was done and what is not like for
like in the README there. The page shows the numbers and not the method, so
that README is where a claim on the page is answered for. Put in only what a
run gave, the bad with the good. With `MEASURED` false the page marks the
numbers as samples.

**The look.** Black, white and the greys between, with no tint: the colors
are at the top of `src/styles/base.css`. Color is only where it is the
feature, in a space's own colors, and those show once a space is switched to
in the demo or the pointer is on the Spaces tile. The demo runs the width of
the page (`--page`) and everything else sits in from it (`--column`).

**The demo.** `demo.js` draws Orbit's window in HTML. It imitates the browser
and shares no code with it, so it is kept true by hand: when the sidebar, the
command bar or a space's colors change in `app/`, look at the demo too.

Its tabs are real: each is the site in an iframe, loaded when the tab is
first shown and kept while the tab is open. Only a site that allows being
framed can be one, and most do not (they send `X-Frame-Options` or a
`frame-ancestors` policy). Before adding one, open it in the demo and look,
and look again now and then: a site that starts refusing shows as an empty
page. An address typed into the command bar that the demo does not know
(`FRAMED` in `demo.js`) gets a page saying so, with a button to try anyway.

It is worked with the pointer. Orbit's shortcuts are not bound in it: a
browser keeps Cmd-T, Cmd-W and Cmd-L from every page, and Arc and Orbit,
having the same shortcuts, keep all of them, so they could not be relied on.
What it has in their place is movement: a space's tabs and page come in from
its side, a Split View opens like a door, the sidebar slides away. The
timings are in `demo.css`, and `--ease` there is the curve they share.

## Not real yet

- The benchmarks under "How it performs" compare Orbit on an empty profile with Arc
  and Dia on one in daily use, because those two cannot be given an empty one
  from a script. The page does not say so; docs/benchmarks/README.md does.
  Measuring them on fresh accounts would make it like for like.
- The known issues section is gone from the front page, but the app's
  Help › Known Issues still opens `/#known-issues`, which now lands at the top
  of the front page. Take the menu item out of the app, and the Beta label
  above the headline at the full release.

## Counting visits

`src/scripts/analytics.ts` sends a pageview, a pageleave and a
`download_clicked` to the same PostHog project the browser's usage counts go
to (`POSTHOG` in `src/data/site.ts`; null turns it off). It runs in PostHog's
cookieless mode: no cookie, nothing in storage, no banner. It counts only on
browsewithorbit.com, so previews and local builds send nothing, and it keeps
to Do Not Track.

Cookieless mode has to be on in the project too, or PostHog drops the events:
Settings, Project, Web analytics, "Enable cookieless tracking".

PostHog's library is the slim build with nothing fetched from PostHog's CDN,
about 54 kB gzipped, in a file of its own that is fetched when the page is
idle. The privacy page says what is counted: change the two together.

## Hosting, and code on the server

The site is static, so any static host can serve `dist/`. `vercel.json` tells
Vercel it is an Astro project, whatever the project's own settings say.

Nothing runs on a server today. When something has to (a `/download` that
always leads to the newest disk image, the update feed, a form), add the
adapter with `npx astro add vercel` and put `export const prerender = false`
in that one page or endpoint under `src/pages/`. Everything else stays built
ahead of time.

hello@ on the domain is the one address the site gives, and has to reach
someone: an alias that forwards is enough.

The privacy page names no person and no company, on purpose: the project and
hello@ are who it gives. Keep it so when changing it.
