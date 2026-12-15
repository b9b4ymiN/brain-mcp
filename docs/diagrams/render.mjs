// Render every *.mmd in this folder to SVG with Pele (https://pele.run).
// Writes a light and a dark file per diagram to ../assets/diagrams/.
//
//   cd docs/diagrams && npm ci && node render.mjs
//
// GitHub shows the right one through <picture> + prefers-color-scheme.
import { readFileSync, readdirSync, writeFileSync, mkdirSync } from 'node:fs';
import { dirname, join, basename } from 'node:path';
import { fileURLToPath } from 'node:url';
import { render } from 'pele';

const here = dirname(fileURLToPath(import.meta.url));
const out = join(here, '..', 'assets', 'diagrams');
mkdirSync(out, { recursive: true });

// Colors follow GitHub's own light and dark palettes.
const themes = {
  light: {
    '--pele-bg': '#ffffff', '--pele-fg': '#1f2328', '--pele-muted': '#59636e',
    '--pele-line': '#59636e', '--pele-surface': '#f6f8fa', '--pele-surface-alt': '#ddf4ff',
    '--pele-border': '#d1d9e0', '--pele-accent': '#0969da',
  },
  dark: {
    '--pele-bg': '#0d1117', '--pele-fg': '#f0f6fc', '--pele-muted': '#9198a1',
    '--pele-line': '#9198a1', '--pele-surface': '#151b23', '--pele-surface-alt': '#0c2d6b',
    '--pele-border': '#3d444d', '--pele-accent': '#4493f8',
  },
};
const font = '-apple-system, BlinkMacSystemFont, "Segoe UI", "Noto Sans", Helvetica, Arial, sans-serif';

// Render every diagram first and write only when all of them succeed, so a
// syntax error never leaves some SVGs updated and others stale.
const outputs = [];
for (const file of readdirSync(here).filter((f) => f.endsWith('.mmd')).sort()) {
  const name = basename(file, '.mmd');
  const text = readFileSync(join(here, file), 'utf8');
  for (const [theme, vars] of Object.entries(themes)) {
    const { svg, width, height } = render(text, {
      idPrefix: `${name}-${theme}-`,
      fontFamily: font,
      responsive: false,
      maxWidth: 960,
      directionBreakpoint: 1000,
    });
    const style = Object.entries(vars).map(([k, v]) => `${k}:${v}`).join(';') + `;--pele-font:${font.replace(/"/g, "'")}`;
    // Put the theme variables on the root <svg> so the file stands alone in an <img>,
    // and paint the background so text never sits on the wrong page color.
    const themed = svg
      .replace('<svg ', `<svg data-theme="${theme}" `)
      .replace('style="', `style="${style};background:${vars['--pele-bg']};`);
    outputs.push({ file: `${name}-${theme}.svg`, svg: themed, width, height });
  }
}
for (const { file, svg, width, height } of outputs) {
  writeFileSync(join(out, file), svg + '\n');
  console.log(`${file} ${Math.round(width)}x${Math.round(height)}`);
}
