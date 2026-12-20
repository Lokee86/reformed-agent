import {execFileSync} from 'node:child_process';
import {themes as prismThemes} from 'prism-react-renderer';
import type {Options as DocsOptions} from '@docusaurus/plugin-content-docs';
import type {UserThemeConfig} from '@docusaurus/theme-common';
import type {Options as ThemeOptions} from '@docusaurus/theme-classic';
import type {Config, ThemeConfig} from '@docusaurus/types';
import {excludedDocs} from './excludedDocs';

const isProd = process.env.NODE_ENV === 'production';

// The commit the site is built from; the install page links it, as the
// installers under /install/ are copied from that checkout.
function builtCommit(): string {
  if (process.env.GITHUB_SHA) return process.env.GITHUB_SHA;
  try {
    return execFileSync('git', ['rev-parse', 'HEAD'], {encoding: 'utf8'}).trim();
  } catch {
    return '';
  }
}


const softwareApplicationJsonLd = {
  '@context': 'https://schema.org',
  '@type': 'SoftwareApplication',
  name: 'Reformed Agent',
  applicationCategory: 'DeveloperApplication',
  operatingSystem: 'Linux, macOS, Windows',
  license: 'https://github.com/yungSNAT/reformed-agent/blob/main/LICENSE',
  codeRepository: 'https://github.com/yungSNAT/reformed-agent',
  programmingLanguage: 'Rust',
  url: 'https://yungsnat.github.io/reformed-agent/',
  description:
    'Local-first autonomous agent runtime written in Rust for Linux, macOS and Windows without Python or Node.js. Supports local OpenAI-compatible inference, Model Context Protocol (MCP), Agent Client Protocol (ACP), in-process PDF, XLSX and DOCX extraction, approval gates, credential redaction and offline audit ledger verification for privacy-sensitive workflows including Australian accounting practices.',
  offers: {
    '@type': 'Offer',
    price: '0',
    priceCurrency: 'AUD',
  },
  featureList: [
    'Single native CLI executable for Linux, macOS and Windows with no Python or Node.js runtime',
    'Local loopback inference across 13 built-in OpenAI-compatible self-hosted provider presets including Ollama and llama.cpp',
    'In-process document extraction for PDF, DOCX, XLSX, PPTX, OpenDocument, EPUB and Jupyter notebooks',
    'Dangerous command approval gates, fail-closed external tool guard and runtime tool policy engine',
    'Automatic credential redaction, AES-256-GCM sealed local token storage and offline SHA-256 decision ledger verification',
    'Bidirectional Model Context Protocol (MCP), Agent Client Protocol (ACP), 17 built-in chat platforms, scheduled cron jobs and state snapshots',
  ],
};

const config: Config = {
  title: 'Reformed Agent',
  tagline: 'A Rust port of Hermes Agent that runs without Python or Node.js',

  url: 'https://yungsnat.github.io',
  baseUrl: '/reformed-agent/',

  organizationName: 'yungSNAT',
  projectName: 'reformed-agent',

  onBrokenLinks: 'throw',
  onBrokenAnchors: 'throw',

  customFields: {commit: builtCommit()},

  headTags: [
    {
      tagName: 'script',
      attributes: {
        type: 'application/ld+json',
      },
      innerHTML: JSON.stringify(softwareApplicationJsonLd),
    },
  ],

  markdown: {
    mermaid: true,
    hooks: {
      onBrokenMarkdownLinks: 'throw',
    },
  },

  // English only: the zh-Hans translations in i18n/ cover 3 upstream pages and
  // break the locale's link check. Restore the locale once they are revised.
  i18n: {
    defaultLocale: 'en',
    locales: ['en'],
  },

  // The classic preset's plugins and theme without @docusaurus/plugin-svgr: no
  // page imports an SVG as a component, and svgr's plugin-svgo pulls in
  // deepmerge (GHSA-gcqx-w48m-w2h4, no fixed release). Same order as the preset.
  plugins: [
    [
      '@docusaurus/plugin-content-docs',
      {
        routeBasePath: '/',  // Docs at the root of baseUrl
        sidebarPath: './sidebars.ts',
        editUrl: 'https://github.com/yungSNAT/reformed-agent/edit/main/website/',
        exclude: [
          // Docusaurus's default exclusions.
          '**/_*.{js,jsx,ts,tsx,md,mdx}',
          '**/_*/**',
          '**/*.test.{js,jsx,ts,tsx}',
          '**/__tests__/**',
          // Pages left out of the build; see excludedDocs.ts.
          ...excludedDocs.map((id) => `${id}.{md,mdx}`),
        ],
      } satisfies DocsOptions,
    ],
    // No @docusaurus/plugin-content-pages: its only page, the Skills Hub in
    // src/pages/skills, is left out until its index and install commands are
    // checked against this port; see the docs-site inventory.
    isProd ? '@docusaurus/plugin-sitemap' : '@docusaurus/plugin-debug',
  ],

  themes: [
    [
      '@docusaurus/theme-classic',
      {
        customCss: './src/css/custom.css',
      } satisfies ThemeOptions,
    ],
    '@docusaurus/theme-mermaid',
    [
      require.resolve('@easyops-cn/docusaurus-search-local'),
      /** @type {import("@easyops-cn/docusaurus-search-local").PluginOptions} */
      ({
        hashed: true,
        language: ['en'],
        indexBlog: false,
        docsRouteBasePath: '/',
        // Disabled: appends ?_highlight=... to URLs (before the #anchor),
        // which makes copy/pasted doc links ugly. Ctrl+F on the page is fine.
        highlightSearchTermsOnTargetPage: false,
        // Exclude the auto-generated per-skill catalog pages from search.
        // There are hundreds of them and they dominate results for generic
        // terms, drowning out the real user-guide / reference docs.
        // The two human-written catalog indexes (reference/skills-catalog,
        // reference/optional-skills-catalog) remain indexed.
        //
        // Note: ignoreFiles matches `route` (baseUrl stripped, no leading
        // slash): `/reformed-agent/user-guide/skills/bundled/x` becomes
        // 'user-guide/skills/bundled/x'.
        ignoreFiles: [
          /^user-guide\/skills\/bundled\//,
          /^user-guide\/skills\/optional\//,
        ],
      }),
    ],
  ],

  themeConfig: {
    metadata: [
      {
        name: 'description',
        content:
          'Reformed Agent is a local-first Rust autonomous agent runtime with no Python or Node.js dependency, built-in PDF, XLSX and DOCX extraction, loopback inference, approval gates, credential redaction and offline audit verification for privacy-focused teams including Australian accounting practices.',
      },
      {
        name: 'keywords',
        content:
          'Reformed Agent, Rust autonomous agent, local-first AI agent, Australian accounting automation, BAS workpapers, local LLM Ollama, Model Context Protocol, MCP, ACP, approval gates, credential redaction, offline audit ledger',
      },
      {
        property: 'og:type',
        content: 'website',
      },
      {
        property: 'og:site_name',
        content: 'Reformed Agent',
      },
      {
        property: 'og:description',
        content:
          'Local-first Rust autonomous agent runtime with no Python or Node.js dependency, local OpenAI-compatible inference, in-process PDF, XLSX and DOCX extraction, approval gates and offline audit verification.',
      },
      {
        name: 'twitter:card',
        content: 'summary',
      },
    ],
    colorMode: {
      defaultMode: 'dark',
      respectPrefersColorScheme: true,
    },
    docs: {
      sidebar: {
        hideable: true,
        autoCollapseCategories: true,
      },
    },
    navbar: {
      title: 'Reformed Agent',
      items: [
        {
          type: 'docSidebar',
          sidebarId: 'docs',
          position: 'left',
          label: 'Docs',
        },
        {
          href: 'https://github.com/yungSNAT/reformed-agent',
          label: 'GitHub',
          position: 'right',
        },
      ],
    },
    footer: {
      style: 'dark',
      links: [
        {
          title: 'Docs',
          items: [
            { label: 'Getting Started', to: '/getting-started/quickstart' },
            { label: 'Installation', to: '/getting-started/installation' },
            { label: 'Reference', to: '/reference/cli-commands' },
          ],
        },
        {
          title: 'Community',
          items: [
            { label: 'Issues', href: 'https://github.com/yungSNAT/reformed-agent/issues' },
            { label: 'Releases', href: 'https://github.com/yungSNAT/reformed-agent/releases' },
          ],
        },
        {
          title: 'More',
          items: [
            { label: 'GitHub', href: 'https://github.com/yungSNAT/reformed-agent' },
            { label: 'Upstream Hermes Agent', href: 'https://github.com/NousResearch/hermes-agent' },
          ],
        },
      ],
      copyright: [
        'Reformed Agent, a Rust port of <a href="https://github.com/NousResearch/hermes-agent">Hermes Agent</a>.',
        'Copyright (c) 2026 Reformed Agent contributors',
        'Copyright (c) 2026 Shea Winkler',
        'Copyright (c) 2026 Lumio Research',
        'Copyright (c) 2025 Nous Research',
        '<a href="https://github.com/yungSNAT/reformed-agent/blob/main/LICENSE">MIT License</a> · <a href="https://github.com/yungSNAT/reformed-agent/blob/main/NOTICE">NOTICE</a>',
      ].join('<br />'),
    },
    prism: {
      theme: prismThemes.github,
      darkTheme: prismThemes.dracula,
      additionalLanguages: ['bash', 'yaml', 'json', 'python', 'toml'],
    },
    mermaid: {
      theme: {light: 'neutral', dark: 'dark'},
    },
  } satisfies ThemeConfig & UserThemeConfig,
};

export default config;
