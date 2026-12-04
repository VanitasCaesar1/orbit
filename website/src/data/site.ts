// What the pages say about Orbit in more than one place.

export const EMAIL = 'hello@browsewithorbit.com';

// How many months PostHog keeps the usage counts and crash summaries: the
// project's setting in PostHog, said on the privacy page. Change the two
// together.
export const RETENTION_MONTHS = '84';

// The repository. With null here, every link to it and every word about the
// source is left out of the pages.
export const GITHUB: string | null = 'https://github.com/emilnator/orbit';

// The latest disk image: updates.browsewithorbit.com sends this on to the
// newest release (docs/release.md in the repository).
export const DOWNLOAD_URL: string | null = 'https://updates.browsewithorbit.com/download';

// Where visits to the site are counted (scripts/analytics.ts). The key is not
// a secret: it can only send events. Null counts nothing.
export const POSTHOG: { key: string; host: string } | null = {
  key: 'phc_DdoMpR36rEuVBgRejoRtzBLNKgE9rT4A4AEkgo6hyagh',
  host: 'https://eu.i.posthog.com',
};

export const REQUIRES = 'macOS 13 or later, on a Mac with Apple silicon';

// The pages linked from the header and the footer. The roadmap is put away
// until the full release: its page is `_roadmap.astro`, which Astro leaves
// unbuilt for the underscore. To bring it back, rename the file and add
// { href: '/roadmap', label: 'Roadmap' } here.
export const NAV: { href: string; label: string }[] = [{ href: '/changelog', label: 'Changelog' }];
