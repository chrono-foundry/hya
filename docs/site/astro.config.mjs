import { defineConfig } from 'astro/config';
import { unified } from '@astrojs/markdown-remark';
import starlight from '@astrojs/starlight';
import remarkDocs from './src/lib/remark-docs.mjs';
import { resolveDocsBase } from './src/lib/paths.mjs';

const base = resolveDocsBase();

export default defineConfig({
  site: process.env.DOCS_SITE || 'https://chrono-foundry.github.io',
  base,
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
    components: { MarkdownContent: './src/components/MarkdownContent.astro' },
    expressiveCode: { shiki: { langAlias: { 'rust,ignore': 'rust', caddyfile: 'text' } } },
    credits: true,
    sidebar: [
      { label: 'Home', slug: 'index' },
      {
        label: 'Get Started',
        items: [
          { label: 'What is Hya?', slug: 'getting-started/overview' },
          { label: 'Installation', slug: 'getting-started/installation' },
          { label: '5-Minute Quickstart', slug: 'getting-started/quickstart' },
          { label: 'Common Workflows', slug: 'getting-started/common-workflows' },
        ],
      },
      {
        label: 'Guides',
        items: [
          { label: 'Interactive Mode (TUI & WebUI)', slug: 'guide/interactive-mode' },
          { label: 'Editor Integration (ACP)', slug: 'guide/editor-integration' },
          { label: 'Headless & Automation', slug: 'guide/headless-and-automation' },
          { label: 'Models, Providers & Auth', slug: 'guide/models-and-providers' },
          { label: 'Projects, Permissions & Safety', slug: 'guide/projects-and-permissions' },
          { label: 'Context, Memory & Compaction', slug: 'guide/context-and-memory' },
          { label: 'Subagents & Multi-Agent Teams', slug: 'guide/subagents-and-teams' },
          { label: 'Workflows', slug: 'guide/workflows' },
          { label: 'Skills, Commands & MCP', slug: 'guide/skills-commands-and-mcp' },
          { label: 'Background Server & Remote Relay', slug: 'guide/daemon-and-relay' },
          { label: 'Migrating from v1 to v2', slug: 'guide/migration-v1-to-v2' },
          { label: 'Migrating from v2 to v3', slug: 'guide/migration-v2-to-v3' },
        ],
      },
      {
        label: 'Reference',
        items: [
          { label: 'CLI Reference', slug: 'reference/cli' },
          { label: 'Configuration Reference', slug: 'reference/configuration' },
          { label: 'Slash Commands & Keybindings', slug: 'reference/commands-and-keybindings' },
          { label: 'Tools, Agents & Bundles', slug: 'reference/tools-and-presets' },
          { label: 'Environment & File Paths', slug: 'reference/env-and-paths' },
          { label: 'Troubleshooting', slug: 'reference/troubleshooting' },
        ],
      },
      {
        label: 'Extending Hya',
        collapsed: true,
        items: [
          { label: 'Overview', slug: 'extend/overview' },
          { label: 'Skills & Slash Commands', slug: 'extend/skills-and-commands' },
          { label: 'Authoring Workflows & Evaluators', slug: 'extend/authoring-workflows' },
          { label: 'Bundles: Develop, Install & Publish', slug: 'extend/bundles' },
          { label: 'hyabundle Specification', slug: 'extend/hyabundle-spec' },
          { label: 'Open Static Registry Protocol', slug: 'extend/registry-protocol' },
          { label: 'Native Runtime ABI v3', slug: 'extend/native-abi' },
          { label: 'Native ABI v2 → v3 Migration Guide', slug: 'extend/native-abi-migration' },
          { label: 'Historical Native ABI v2 Usage Inventory', slug: 'extend/abi-v2-inventory' },
          { label: 'Native ABI v3 conformance kit', slug: 'extend/native-v3-kit' },
          { label: 'Rust bundle SDK', slug: 'extend/rust-bundle-sdk' },
          { label: 'Migrating Rust native bundles to ABI v3', slug: 'extend/native-v2-to-v3-rust' },
          { label: 'Native ABI v3 batch conduits', slug: 'extend/native-v3-conduits' },
          { label: 'Native ABI v3 projection reducers', slug: 'extend/native-v3-reducers' },
          { label: 'Native ABI v3 hooks and stream admission', slug: 'extend/native-v3-hooks' },
          { label: 'Native ABI v3 service bindings', slug: 'extend/native-v3-services' },
          { label: 'Native ABI v3 tool batches', slug: 'extend/native-v3-tools' },
          { label: 'Native ABI v3 providers and rewrites', slug: 'extend/native-v3-providers-and-rewrites' },
          { label: 'Native ABI v2 to v3 Contract Map', slug: 'extend/abi-v3-contract-map' },
          { label: 'Plugins, Tools & Hooks', slug: 'extend/plugins-and-hooks' },
          { label: 'TUI Extensions (@hya/tui-sdk v2)', slug: 'extend/tui-extensions' },
        ],
      },
      {
        label: 'Protocol & SDK',
        collapsed: true,
        items: [
          { label: 'hya.v2 Protocol Overview', slug: 'protocol/index' },
          { label: 'hya-sdk Reference', slug: 'protocol/sdk' },
          { label: 'Generated API Reference', slug: 'protocol/api-reference' },
        ],
      },
      {
        label: 'Architecture',
        collapsed: true,
        items: [
          { label: 'Architecture Overview', slug: 'architecture/overview' },
          { label: 'Repository & Crate Map', slug: 'architecture/codebase-map' },
          { label: 'Kernel & Context Engine', slug: 'architecture/kernel-and-context' },
          { label: 'Event Model & Storage', slug: 'architecture/events-and-storage' },
          { label: 'Session Engine & Subagents', slug: 'architecture/engine-and-subagents' },
          { label: 'Providers, Tool Plane & Scoping', slug: 'architecture/providers-and-tools' },
          { label: 'Server, Relay & Frontend', slug: 'architecture/server-relay-and-tui' },
          { label: 'Domain Glossary', slug: 'architecture/glossary' },
          { label: 'Native ABI v3 (ADR)', slug: 'architecture/native-abi-v3' },
          { label: 'Permissions & Execution v2 (ADR)', slug: 'architecture/permissions-and-execution-v2' },
        ],
      },
      {
        label: 'Contributing',
        collapsed: true,
        items: [
          { label: 'Development & Coding Standards', slug: 'contributing/development' },
          { label: 'Plan Template', slug: 'templates/plan' },
          { label: 'Testing & Verification', slug: 'contributing/testing' },
          { label: 'Performance Bottleneck Harness', slug: 'contributing/perf-harness' },
          { label: 'Native ABI v3 Prototype Benchmark', slug: 'contributing/perf-baselines/abi-v3-prototype-bench' },
          { label: 'Read-in-code Baseline', slug: 'contributing/perf-baselines/read-in-code-baseline' },
          { label: 'Performance Bottleneck Report', slug: 'contributing/perf-baselines/report' },
          { label: 'Whole-process Load Baseline', slug: 'contributing/perf-baselines/whole-process-baseline' },
          { label: 'Performance SLOs and Regression Gates', slug: 'contributing/perf-slos' },
          { label: 'Dev Tooling & Docs Site', slug: 'contributing/tooling-and-docs-site' },
          { label: 'Versioning & Release Guide', slug: 'contributing/release' },
        ],
      },
    ],
  })],
});
