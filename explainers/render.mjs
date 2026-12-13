import { spawnSync } from 'node:child_process';
import { mkdtempSync, readFileSync, renameSync, rmSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const [cli, receipts] = process.argv.slice(2);
if (!cli) throw new Error('Usage: node explainers/render.mjs ARCHIFY_CLI [RECEIPT_DIRECTORY]');

// Layer the proof-sheet palette on Archify's editorial style without changing its markup or behavior.
const logo = encodeURIComponent(readFileSync(new URL('../assets/logo.svg', import.meta.url), 'utf8'));
const dark = `
  --paper: #221e1a;
  --panel: #2c2520;
  --surface: #2c2520;
  --sunk: #332a24;
  --zebra: #2f2822;
  --code: #332a24;
  --ink: #f6f0e5;
  --secondary: #e4d7c9;
  --muted: #c6b5a5;
  --rule: #4e4035;
  --rule-strong: #6d594a;
  --accent: #f2a894;
  --accent-ink: #ffc0ac;
  --accent-soft: #4b2a24;
  --marker: #633b32;
`;
const brand = `<style id="revkit-brand">
:root[data-style=editorial] {
  --paper: #f6f0e5;
  --panel: #fcf8f0;
  --surface: #fcf8f0;
  --sunk: #eee6d9;
  --zebra: #f1e9dc;
  --code: #eee6d9;
  --ink: #221e1a;
  --secondary: #42372e;
  --muted: #62554a;
  --rule: #d4c8b7;
  --rule-strong: #b6aa99;
  --accent: #a02b21;
  --accent-ink: #8b241b;
  --accent-soft: #f0dad0;
  --marker: #ebc5b7;
}
@media screen {
  :root[data-style=editorial][data-theme=dark] {${dark}}
}
@media screen and (prefers-color-scheme: dark) {
  :root[data-style=editorial]:not([data-theme]) {${dark}}
}
[data-style=editorial] .masthead h1 {
  padding-inline-start: 2.6rem;
  background: url("data:image/svg+xml,${logo}") left .17em / 2rem no-repeat;
}
[data-style=editorial] .style-swatch[data-swatch=editorial] {
  background: linear-gradient(135deg, #f6f0e5 50%, #a02b21 50%);
}
</style>`;

const here = fileURLToPath(new URL('.', import.meta.url));
const repo = resolve(here, '..');
const staging = mkdtempSync(join(here, '.render-'));
const artifact = join(staging, 'overview.html');
try {
  const result = spawnSync(process.execPath, [
    resolve(cli), 'finalize', 'explainer', join(here, 'overview.archify.md'), artifact,
    '--repo-root', repo, '--out-dir', receipts ? resolve(receipts) : staging, '--json',
  ], { cwd: repo, stdio: 'inherit' });
  if (result.error) throw result.error;
  if (result.status !== 0) throw new Error('Archify did not finalize the explainer');
  const html = readFileSync(artifact, 'utf8');
  const headEnd = html.indexOf('</head>');
  if (headEnd === -1) throw new Error('The finalized explainer has no HTML head');
  writeFileSync(artifact, `${html.slice(0, headEnd)}${brand}\n${html.slice(headEnd)}`);
  renameSync(artifact, join(here, 'overview.html'));
} finally {
  rmSync(staging, { recursive: true, force: true });
}
