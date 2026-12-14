import { defineConfig } from 'astro/config';
import starlight from '@astrojs/starlight';

// The site is published to GitHub Pages. `actions/configure-pages` supplies
// SITE and BASE_PATH in CI; locally they fall back to a root deployment.
const site = process.env.SITE || 'https://ramon-ariel-et12.github.io';
const base = process.env.BASE_PATH || '/';
const repo = process.env.GITHUB_REPOSITORY || 'Ramon-Ariel-ET12/Wallflux';

export default defineConfig({
  site,
  base,
  integrations: [
    starlight({
      title: 'Wallflux',
      titleDelimiter: '·',
      description:
        'Wallpaper painting, palette extraction and template rendering for Wayland compositors.',
      logo: {
        src: './src/assets/logo.svg',
        alt: 'Wallflux',
      },
      favicon: '/favicon.svg',
      head: [
        { tag: 'meta', attrs: { name: 'theme-color', content: '#0c0e12' } },
        { tag: 'meta', attrs: { property: 'og:type', content: 'website' } },
      ],
      social: [
        {
          icon: 'github',
          label: 'GitHub',
          href: `https://github.com/${repo}`,
        },
      ],
      editLink: {
        baseUrl: `https://github.com/${repo}/edit/master/docs/`,
      },
      components: {
        // Dark is the default appearance, not the system preference.
        ThemeProvider: './src/components/ThemeProvider.astro',
        ThemeSelect: './src/components/ThemeSelect.astro',
      },
      customCss: ['./src/styles/custom.css'],
      expressiveCode: {
        styleOverrides: {
          borderRadius: '0.5rem',
        },
      },
      lastUpdated: true,
      sidebar: [
        {
          label: 'Getting started',
          items: [
            { label: 'Installation', slug: 'getting-started/installation' },
            { label: 'Quick start', slug: 'getting-started/quick-start' },
          ],
        },
        {
          label: 'Guides',
          items: [
            { label: 'Wallpapers', slug: 'guides/wallpapers' },
            { label: 'Palette', slug: 'guides/palette' },
            { label: 'Templates', slug: 'guides/templates' },
          ],
        },
        {
          label: 'Architecture',
          items: [
            { label: 'System overview', slug: 'architecture/overview' },
            { label: 'Design decisions', slug: 'architecture/decisions' },
          ],
        },
        {
          label: 'Reference',
          items: [
            { label: 'CLI', slug: 'reference/cli' },
            { label: 'Configuration', slug: 'reference/configuration' },
            { label: 'IPC', slug: 'reference/ipc' },
            { label: 'Limitations', slug: 'reference/limitations' },
          ],
        },
        {
          label: 'Project',
          items: [{ label: 'Changelog', slug: 'changelog' }],
        },
      ],
    }),
  ],
});
