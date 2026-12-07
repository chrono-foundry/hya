import { readdir, readFile } from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { defineCollection } from 'astro:content';
import { glob, type Loader } from 'astro/loaders';
import { docsSchema } from '@astrojs/starlight/schema';
import { docsRoot, documentId, isDocumentation, repository } from './lib/paths.mjs';

// Adapt existing GitHub-friendly Markdown without copying it or adding frontmatter.
const source = glob({
  base: docsRoot,
  pattern: ['**/*.md', '!changes/**', '!examples/**', '!site/**', '!templates/**'],
  generateId: ({ entry }) => documentId(entry),
});

const libDir = fileURLToPath(new URL('./lib/', import.meta.url));
const CACHE_SIGNATURE_KEY = 'hya-docs-cache-signature';

const EXCLUDED_TOP_DIRS = new Set(['changes', 'examples', 'site', 'templates']);

async function listDocEntries(dir: string, prefix = ''): Promise<string[]> {
  const out: string[] = [];
  for (const dirent of await readdir(dir, { withFileTypes: true })) {
    if (!prefix && dirent.isDirectory() && EXCLUDED_TOP_DIRS.has(dirent.name)) continue;
    const rel = prefix ? `${prefix}/${dirent.name}` : dirent.name;
    if (dirent.isDirectory()) {
      out.push(...await listDocEntries(path.join(dir, dirent.name), rel));
    } else if (isDocumentation(rel)) {
      out.push(rel);
    }
  }
  return out;
}

async function computeCacheSignature(generateDigest: (data: string) => string): Promise<string> {
  // Re-render all pages if the set of doc files changes (affects `existsSync` cross-file link
  // rewriting in `paths.mjs`) or if the link/markdown adaptation modules themselves change.
  const entries = (await listDocEntries(docsRoot)).sort();
  const [pathsSrc, remarkSrc] = await Promise.all([
    readFile(path.join(libDir, 'paths.mjs'), 'utf8'),
    readFile(path.join(libDir, 'remark-docs.mjs'), 'utf8'),
  ]);
  return generateDigest(JSON.stringify({ entries, pathsSrc, remarkSrc }));
}

const loader: Loader = {
  name: 'hya-documentation',
  async load(context) {
    const signature = await computeCacheSignature(context.generateDigest);
    if (context.meta.get(CACHE_SIGNATURE_KEY) !== signature) {
      context.store.clear();
    }
    await source.load({
      ...context,
      async parseData(entry) {
        const filePath = entry.filePath!;
        const markdown = await readFile(filePath, 'utf8');
        const title = /^#\s+(.+)$/m.exec(markdown)?.[1]?.replace(/[`*]/g, '') ?? entry.id;
        const relativePath = path.relative(docsRoot, filePath).split(path.sep).join('/');
        return context.parseData({
          ...entry,
          data: {
            title,
            editUrl: `${repository}/edit/main/docs/${relativePath}`,
            ...entry.data,
          },
        });
      },
    });
    context.meta.set(CACHE_SIGNATURE_KEY, signature);
  },
};

export const collections = {
  docs: defineCollection({ loader, schema: docsSchema() }),
};
