// The header gets out of the way: it slides up out of sight as the page is
// scrolled down, and comes back as soon as it is scrolled up, or when the
// keyboard reaches it. `header-away` on <html> lets the rest of the page
// know, such as the changelog's versions, which stay below it.

const header = document.querySelector<HTMLElement>('.site-header');

if (header) {
  const root = document.documentElement;
  // Less than this is a tremble of the trackpad, not a direction.
  const NUDGE = 6;
  let last = Math.max(0, scrollY);
  let pending = false;

  const away = (gone: boolean) => {
    header.classList.toggle('away', gone);
    root.classList.toggle('header-away', gone);
  };

  const look = () => {
    pending = false;
    const now = Math.max(0, scrollY);
    if (Math.abs(now - last) < NUDGE) return;
    // Near the top it stays: there is nothing under it to make room for.
    away(now > last && now > header.offsetHeight);
    last = now;
  };

  addEventListener(
    'scroll',
    () => {
      if (pending) return;
      pending = true;
      requestAnimationFrame(look);
    },
    { passive: true },
  );
  header.addEventListener('focusin', () => away(false));
}
