'use strict';
// Text must read at 4.5:1 (WCAG 2.1 AA) on every background it is drawn on,
// in every theme: code on plain, matched, current and hovered lines, muted
// text on headers, and the focus outline (3:1) on everything it surrounds.
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');

const css = fs.readFileSync(path.join(__dirname, '..', 'app.css'), 'utf8');

/** A theme's colour tokens, with var() references to its own tokens followed. */
function theme(selector) {
    const start = css.indexOf(`${selector} {`);
    assert.ok(start >= 0, `no ${selector} block`);
    const block = css.slice(start, css.indexOf('\n}', start));
    const raw = Object.fromEntries([...block.matchAll(/(--[a-z0-9-]+):\s*([^;]+);/g)].map((m) => [m[1], m[2].trim()]));
    return (name) => {
        let value = raw[name];
        for (let m; (m = /^var\((--[a-z0-9-]+)\)$/.exec(value || ''));) value = raw[m[1]];
        assert.match(value || '', /^#([0-9a-f]{3}|[0-9a-f]{6})$/i, `${selector} ${name} is ${value}`);
        return value;
    };
}

function luminance(hex) {
    const h = hex.length === 4 ? [...hex.slice(1)].map((c) => c + c).join('') : hex.slice(1);
    const [r, g, b] = [0, 2, 4].map((i) => parseInt(h.slice(i, i + 2), 16) / 255)
        .map((c) => (c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4));
    return 0.2126 * r + 0.7152 * g + 0.0722 * b;
}

function contrast(a, b) {
    const [hi, lo] = [luminance(a), luminance(b)].sort((x, y) => y - x);
    return (hi + 0.05) / (lo + 0.05);
}

const SYNTAX = ['text', 'keyword', 'title', 'constant', 'string', 'builtin', 'comment', 'tag', 'bullet']
    .map((n) => `--syn-${n}`);
const CODE_LINES = ['--surface', '--surface-1', '--hl-line-bg', '--accent-wash', '--accent-faint', '--surface-2'];
const PANELS = ['--page', '--surface', '--surface-1', '--surface-2', '--surface-3', '--surface-head'];
const PAIRS = [
    [SYNTAX, CODE_LINES, 4.5],
    [['--text', '--text-2', '--text-3'], PANELS, 4.5],
    [['--text-4'], ['--surface'], 4.5], // placeholders in inputs
    [['--focus'], PANELS, 3],
];

for (const selector of [':root, [data-theme="bold"]', '[data-theme="corporate"]', '[data-theme="corporate-dark"]']) {
    test(`text and focus outlines stand out: ${selector}`, () => {
        const token = theme(selector);
        const low = [];
        for (const [fronts, backs, least] of PAIRS) {
            for (const f of fronts) {
                for (const b of backs) {
                    const c = contrast(token(f), token(b));
                    if (c < least) low.push(`${f} on ${b}: ${c.toFixed(2)}, needs ${least}`);
                }
            }
        }
        assert.deepEqual(low, []);
    });
}
