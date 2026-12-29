import { defineConfig } from 'astro/config';
import { unified } from '@astrojs/markdown-remark';
import starlight from '@astrojs/starlight';
import remarkDocs from './src/lib/remark-docs.mjs';
import { resolveDocsBase } from './src/lib/paths.mjs';

const base = resolveDocsBase();

export default defineConfig({
  site: process.env.DOCS_SITE || 'https://hyagent.ai',
  base,
  cacheDir: './.astro/cache',
  trailingSlash: 'always',
  publicDir: '../assets',
  markdown: { processor: unified({ remarkPlugins: [[remarkDocs, { base }]] }) },
  integrations: [starlight({
    title: 'Hya',
    description: 'Agent built for the long horizon — verified at every step, modular by design, work in swarm.',
    logo: {
      light: '../assets/hya-logo-light.svg',
      dark: '../assets/hya-logo-dark.svg',
      alt: 'Hya',
      replacesTitle: true,
    },
    favicon: '/hya-icon.svg',
    social: [{ icon: 'github', label: 'GitHub', href: 'https://github.com/chrono-foundry/hya' }],
    components: {
      Header: './src/components/Header.astro',
      MarkdownContent: './src/components/MarkdownContent.astro',
      PageTitle: './src/components/PageTitle.astro',
      MobileMenuToggle: './src/components/Navigation.astro',
      Sidebar: './src/components/Sidebar.astro',
    },
    customCss: ['./src/styles/docs.css'],
    expressiveCode: { shiki: { langAlias: { 'rust,ignore': 'rust', caddyfile: 'text' } } },
    credits: true,
    sidebar: [
      { label: 'Home', slug: 'index' },
      {
        label: 'Get Started',
        collapsed: true,
        items: [
          { label: 'Hya Basics', slug: 'getting-started/introduction' },
          { label: 'Installation', slug: 'getting-started/installation' },
          { label: 'Connect a model', slug: 'getting-started/connect-a-model' },
          { label: '5-Minute Quickstart', slug: 'getting-started/quickstart' },
        ],
      },
      {
        label: 'Guides',
        collapsed: true,
        items: [
          { label: 'Basic Usage', slug: 'guide/overview' },
          { label: 'Interactive Mode (TUI & WebUI)', slug: 'guide/interactive' },
          { label: 'Models, Providers & Auth', slug: 'guide/models-and-auth' },
          { label: 'Migrating from Claude Code, Codex & Pi', slug: 'guide/migrating-to-hya' },
          { label: 'Projects, Permissions & Trust', slug: 'guide/projects-and-permissions' },
          { label: 'Auto permission mode', slug: 'guide/auto-review' },
          { label: 'Context, Memory & AGENTS.md', slug: 'guide/context-and-memory' },
          { label: 'Skills, Commands & MCP', slug: 'guide/skills-commands-and-mcp' },
          { label: 'Subagents & Workflows', slug: 'guide/subagents-and-workflows' },
          { label: 'Editor Integration (ACP)', slug: 'guide/editor-integration' },
        ],
      },
      {
        label: 'Advanced',
        collapsed: true,
        items: [
          { label: 'Advanced Usage', slug: 'advanced/overview' },
          { label: 'Headless CLI & Autopilot', slug: 'advanced/automation' },
          { label: 'Background Server & Relay', slug: 'advanced/daemon-and-relay' },
          { label: 'Profiles, Bundles & REPL Mode', slug: 'advanced/profiles-and-bundles' },
          { label: 'Offline Mirrors & Source Builds', slug: 'advanced/offline-and-source' },
          { label: 'Concurrency, Limits & Diagnostics', slug: 'advanced/tuning' },
        ],
      },
      {
        label: 'Reference',
        collapsed: true,
        items: [
          { label: 'Reference Overview', slug: 'reference/overview' },
          { label: 'CLI Reference', slug: 'reference/cli' },
          { label: 'Configuration Reference', slug: 'reference/configuration' },
          { label: 'Slash Commands & Keybindings', slug: 'reference/commands-and-keybindings' },
          { label: 'Built-in Tools, Agents & Bundles', slug: 'reference/tools-and-bundles' },
          { label: 'Troubleshooting, Paths & Env', slug: 'reference/troubleshooting' },
        ],
      },
      {
        label: 'Developers',
        collapsed: true,
        items: [
          { label: 'Developer Basics', slug: 'developers/overview' },
          { label: 'Extending Hya', slug: 'developers/extending-overview' },
          { label: 'Authoring Skills, Commands & Workflows', slug: 'developers/authoring-skills-and-workflows' },
          { label: 'Creating & Publishing Bundles', slug: 'developers/bundles' },
          { label: 'Sidecar Plugins, Tools & Hooks', slug: 'developers/plugins-and-hooks' },
          { label: 'TUI Extensions (@hya/tui-sdk)', slug: 'developers/tui-extensions' },
          { label: 'hya-bus', slug: 'developers/hya-bus' },
          { label: 'Native ABI v3 & Rust SDK', slug: 'developers/native-abi' },
          { label: 'hya.v2 Protocol & Client SDK', slug: 'developers/protocol-and-sdk' },
          { label: 'ACP Session Steering', slug: 'developers/acp-steering' },
          { label: 'Generated hya.v2 API Reference', slug: 'protocol/api-reference' },
          { label: 'Architecture & Contributing', slug: 'developers/contributing' },
        ],
      },
    ],
  })],
});
