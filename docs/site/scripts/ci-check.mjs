import { spawn } from 'node:child_process';
import { readdirSync } from 'node:fs';
import path from 'node:path';
import { performance } from 'node:perf_hooks';
import { fileURLToPath } from 'node:url';
import { build, sync } from 'astro';
import { repoRoot } from '../src/lib/paths.mjs';

const siteDir = fileURLToPath(new URL('..', import.meta.url));
const astroBin = path.join(siteDir, 'node_modules/astro/bin/astro.mjs');
const skipWeb = process.argv.includes('--skip-web');
const withAstroCheck = process.argv.includes('--with-astro-check');

function runProcess(label, cmd, args, cwd = siteDir) {
  const startedAt = performance.now();
  return new Promise((resolve) => {
    const child = spawn(cmd, args, { cwd, env: process.env, stdio: ['ignore', 'pipe', 'pipe'] });
    const chunks = [];
    child.stdout.on('data', (chunk) => chunks.push(chunk));
    child.stderr.on('data', (chunk) => chunks.push(chunk));
    child.on('error', (err) => {
      resolve({
        label,
        ok: false,
        durationMs: performance.now() - startedAt,
        output: `${Buffer.concat(chunks).toString('utf8')}\n${err.stack || err.message}`.trim(),
      });
    });
    child.on('close', (code) => {
      resolve({
        label,
        ok: code === 0,
        durationMs: performance.now() - startedAt,
        output: Buffer.concat(chunks).toString('utf8').trim(),
      });
    });
  });
}

async function runPhase(label, fn) {
  const startedAt = performance.now();
  try {
    const output = (await fn()) ?? '';
    return { label, ok: true, durationMs: performance.now() - startedAt, output };
  } catch (err) {
    return {
      label,
      ok: false,
      durationMs: performance.now() - startedAt,
      output: err instanceof Error ? (err.stack || err.message) : String(err),
    };
  }
}

const totalStart = performance.now();
const testFiles = readdirSync(path.join(siteDir, 'test'))
  .filter((file) => file.endsWith('.test.mjs'))
  .sort()
  .map((file) => path.join('test', file));

// Phase 1: run independent static checks in parallel with a single `astro sync`.
const webPromise = skipWeb
  ? Promise.resolve(null)
  : runProcess('check_web.py', 'python3', ['.github/scripts/check_web.py'], repoRoot);
const testPromise = runProcess('unit tests', process.execPath, ['--test', ...testFiles], siteDir);
const syncResult = await runPhase('astro sync', () => sync({ root: siteDir }));

const results = [];
if (syncResult.ok) {
  // Phase 2: `build(..., { sync: false })` skips `syncInternal()` (zero writes to `.astro/` or
  // `.astro/cache/`), so optional `astro check --noSync` can run safely in parallel when requested.
  const checkPromise = withAstroCheck
    ? runProcess(
        'astro check --noSync',
        process.execPath,
        [astroBin, 'check', '--noSync'],
        siteDir,
      )
    : Promise.resolve(null);
  const buildPipelinePromise = (async () => {
    const buildResult = await runPhase('astro build (no-sync)', () =>
      build({ root: siteDir }, { sync: false }),
    );
    if (!buildResult.ok) return [buildResult];
    const assembleResult = await runProcess(
      'assemble-pages.mjs',
      process.execPath,
      ['scripts/assemble-pages.mjs'],
      siteDir,
    );
    if (!assembleResult.ok) return [buildResult, assembleResult];
    const checkBuildResult = await runProcess(
      'check-build.mjs',
      process.execPath,
      ['scripts/check-build.mjs'],
      siteDir,
    );
    return [buildResult, assembleResult, checkBuildResult];
  })();

  const [webResult, testResult, checkResult, buildResults] = await Promise.all([
    webPromise,
    testPromise,
    checkPromise,
    buildPipelinePromise,
  ]);
  if (webResult) results.push(webResult);
  results.push(testResult, syncResult);
  if (checkResult) results.push(checkResult);
  results.push(...buildResults);
} else {
  const [webResult, testResult] = await Promise.all([webPromise, testPromise]);
  if (webResult) results.push(webResult);
  results.push(testResult, syncResult);
}

let failed = false;
for (const res of results) {
  const status = res.ok ? 'PASS' : 'FAIL';
  const sec = (res.durationMs / 1000).toFixed(2);
  console.log(`\n=== [${status}] ${res.label} (${sec}s) ===`);
  if (res.output) {
    (res.ok ? console.log : console.error)(res.output);
  }
  if (!res.ok) failed = true;
}

const totalSec = ((performance.now() - totalStart) / 1000).toFixed(2);
console.log(`\nDocs CI verification ${failed ? 'FAILED' : 'PASSED'} in ${totalSec}s.`);
if (failed) process.exit(1);
