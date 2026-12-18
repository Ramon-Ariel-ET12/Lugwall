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
        { tag: 'meta', attrs: { property: 'og:site_name', content: 'Wallflux' } },
      ],
      social: [
        {
          icon: 'github',
          label: 'GitHub',
          href: `https://github.com/${repo}`,
        },
      ],
      editLink: {
        baseUrl: `https://github.com/${repo}/edit/master/web/`,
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
      locales: {
        root: { label: 'English', lang: 'en' },
        es: { label: 'Español', lang: 'es' },
      },
      sidebar: [
        {
          label: 'Getting started',
          translations: { es: 'Primeros pasos' },
          items: [
            {
              label: 'Installation',
              translations: { es: 'Instalación' },
              slug: 'getting-started/installation',
            },
            {
              label: 'Quick start',
              translations: { es: 'Inicio rápido' },
              slug: 'getting-started/quick-start',
            },
          ],
        },
        {
          label: 'Guides',
          translations: { es: 'Guías' },
          items: [
            {
              label: 'Wallpapers',
              translations: { es: 'Fondos de pantalla' },
              slug: 'guides/wallpapers',
            },
            { label: 'Palette', translations: { es: 'Paleta' }, slug: 'guides/palette' },
            {
              label: 'Templates',
              translations: { es: 'Plantillas' },
              slug: 'guides/templates',
            },
          ],
        },
        {
          label: 'Architecture',
          translations: { es: 'Arquitectura' },
          items: [
            {
              label: 'System overview',
              translations: { es: 'Visión general del sistema' },
              slug: 'architecture/overview',
            },
            {
              label: 'Design decisions',
              translations: { es: 'Decisiones de diseño' },
              slug: 'architecture/decisions',
            },
            {
              label: 'Development',
              translations: { es: 'Desarrollo' },
              slug: 'architecture/development',
            },
          ],
        },
        {
          label: 'Reference',
          translations: { es: 'Referencia' },
          items: [
            { label: 'CLI', translations: { es: 'CLI' }, slug: 'reference/cli' },
            {
              label: 'Configuration',
              translations: { es: 'Configuración' },
              slug: 'reference/configuration',
            },
            { label: 'IPC', translations: { es: 'IPC' }, slug: 'reference/ipc' },
            {
              label: 'Limitations',
              translations: { es: 'Limitaciones' },
              slug: 'reference/limitations',
            },
            {
              label: 'Troubleshooting',
              translations: { es: 'Solución de problemas' },
              slug: 'reference/troubleshooting',
            },
          ],
        },
        {
          label: 'Project',
          translations: { es: 'Proyecto' },
          items: [{ label: 'Changelog', translations: { es: 'Registro de cambios' }, slug: 'changelog' }],
        },
      ],
    }),
  ],
});
