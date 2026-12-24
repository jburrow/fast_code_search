// What a link shows whoever opens it, what the keyboard and a screen reader
// get, and an accessibility scan (axe) of every page in every theme, for
// tests/contract_walk.rs.
//
//     node scripts/e2e/accessibility.cjs http://127.0.0.1:8080 'needle'
//
// 'needle' must be a plain-text query with hits. Prints one JSON object:
// {"problems": [...]}, empty when the pages behave.
//
// Needs the `playwright` package and its Chromium (see web_walk.cjs), and
// `axe-core` for the scan. Without axe-core the scan is skipped, unless
// FCS_REQUIRE_BROWSER is set.

const { chromium } = require('playwright');
const fs = require('node:fs');

const THEMES = ['bold', 'corporate', 'corporate-dark'];

function axeSource() {
    try {
        return fs.readFileSync(require.resolve('axe-core/axe.min.js'), 'utf8');
    } catch (e) {
        if (process.env.FCS_REQUIRE_BROWSER) throw e;
        console.error('axe-core not found; skipping the accessibility scan');
        return null;
    }
}

async function main() {
    const [base, query] = process.argv.slice(2);
    if (!base || !query) {
        console.error('usage: accessibility.cjs URL QUERY');
        process.exit(2);
    }
    const problems = [];
    const check = (ok, what) => { if (!ok) problems.push(what); };
    const axe = axeSource();
    const browser = await chromium.launch();
    const open = async (theme) => {
        const context = await browser.newContext({ viewport: { width: 1280, height: 900 } });
        const page = await context.newPage();
        page.setDefaultTimeout(30000);
        page.on('pageerror', e => problems.push(`the page threw: ${e}`));
        if (theme) {
            await page.addInitScript((t) => {
                localStorage.setItem('fcs-theme-asked', '1');
                localStorage.setItem('fcs-theme', t);
            }, theme);
        }
        return page;
    };
    const link = `${base}/?q=${encodeURIComponent(query)}`;
    const results = page => page.waitForSelector('#results .result-group');

    try {
        // --- A link shows its own search, not the reader's last one.
        {
            const page = await open('corporate');
            const shown = () => page.evaluate(() => ({
                count: document.getElementById('results-count').textContent,
                on: [...document.querySelectorAll('.mode-toggle input:checked')].map(i => i.id),
                only: document.getElementById('include-filter').value,
                saved: localStorage.getItem('fcs_settings'),
            }));
            await page.goto(link);
            await results(page);
            const fresh = await shown();
            // Use other settings, as the reader's own choice.
            await page.goto(`${base}/`);
            await page.click('label:has(#symbols-mode)');
            await page.click('label:has(#case-mode)');
            await page.click('#filter-toggle-btn');
            await page.fill('#include-filter', 'no/such/folder/**');
            await page.press('#include-filter', 'Enter');
            await page.waitForFunction(() => /no\/such/.test(localStorage.getItem('fcs_settings') || ''));
            const saved = (await shown()).saved;
            await page.goto(link);
            await results(page);
            const again = await shown();
            check(again.count === fresh.count && !again.on.length && !again.only,
                `a link follows the reader's settings: ${JSON.stringify(again)}, not ${JSON.stringify(fresh)}`);
            check(again.saved === saved, 'opening a link changed the saved settings');
            await page.goto(`${base}/`);
            const plain = await shown();
            check(plain.on.join() === 'case-mode,symbols-mode' && plain.only === 'no/such/folder/**',
                `a plain visit does not restore the settings: ${JSON.stringify(plain)}`);
            await page.context().close();
        }

        // --- Moving through the hits says what each one is.
        {
            const page = await open('corporate');
            await page.goto(link);
            await results(page);
            await page.press('#query', 'ArrowDown');
            const hit = await page.evaluate(() => {
                const row = document.activeElement.closest('.hit-line');
                return {
                    name: document.activeElement.getAttribute('aria-label') || '',
                    code: row ? row.querySelector('.ctx-line-content').textContent.trim() : '',
                };
            });
            check(hit.code && hit.name.includes(hit.code.slice(0, 100)), `a hit is named ${JSON.stringify(hit.name)}, without its code ${JSON.stringify(hit.code)}`);

            // Recent searches: the arrows are announced, and the keyboard can remove one.
            await page.fill('#query', 'fcs_recent_search');
            await page.press('#query', 'Enter');
            await page.goto(`${base}/`);
            await page.focus('#query');
            await page.keyboard.press('ArrowUp');
            const active = await page.evaluate(() => {
                const id = document.getElementById('query').getAttribute('aria-activedescendant');
                return id && document.getElementById(id)?.textContent;
            });
            check(active === 'fcs_recent_search', `the recent search picked is announced as ${JSON.stringify(active)}`);
            await page.focus('.history-delete');
            await page.keyboard.press('Enter');
            check(!(await page.evaluate(() => localStorage.getItem('fcs_history') || '')).includes('fcs_recent_search'),
                'Enter on the remove button keeps the recent search');
            await page.context().close();
        }

        // --- Tab stays inside the first-visit theme picker, both ways.
        {
            const page = await open(null);
            await page.goto(`${base}/`);
            await page.waitForSelector('.theme-picker');
            for (const key of [...Array(6).fill('Tab'), ...Array(6).fill('Shift+Tab')]) {
                await page.keyboard.press(key);
                if (await page.evaluate(() => !document.activeElement.closest('.theme-picker'))) {
                    problems.push(`${key} leaves the theme picker`);
                    break;
                }
            }
            await page.context().close();
        }

        // --- Every page, in every theme.
        const views = {
            'start page': async (page) => { await page.goto(`${base}/`); await page.waitForSelector('#start-examples .suggestion-btn'); },
            filters: async (page) => {
                await page.goto(`${base}/`);
                await page.locator('#query').pressSequentially('def lang:');
                await page.waitForSelector('.history-filter');
                await page.keyboard.press('ArrowDown');
            },
            results: async (page) => {
                await page.goto(link);
                await results(page);
                await page.click('#filter-toggle-btn');
                await page.press('#query', 'ArrowDown');
            },
            'no results': async (page) => { await page.goto(`${base}/?q=no_such_text_anywhere`); await page.waitForSelector('.no-results'); },
            'recent searches': async (page) => {
                await page.goto(link);
                await results(page);
                await page.fill('#query', 'fcs_recent_search');
                await page.press('#query', 'Enter');
                await page.press('#query', 'ArrowUp');
                await page.waitForSelector('#search-history-grid');
            },
            'file viewer': async (page) => {
                await page.goto(link);
                await results(page);
                await page.locator('#results .group-open').first().click();
                await page.waitForSelector('#file-modal .file-line');
                await page.keyboard.press('o');
                await page.waitForSelector('.file-outline:not([hidden]) button, .file-outline-note');
            },
            graph: async (page) => {
                await page.goto(`${base}/graph.html`);
                await page.waitForSelector('#graphwrap .gnode, #graphwrap .empty');
                // Every box is named by the file name it shows, then its path
                const misnamed = await page.$$eval('#graphwrap .gnode', boxes => boxes
                    .map(b => [b.querySelector('.t').textContent.replace(/…$/, ''), b.getAttribute('aria-label') || ''])
                    .filter(([shown, said]) => !said.startsWith(shown)).map(pair => pair.join(' / ')));
                check(misnamed.length === 0, `graph boxes are not named by what they show: ${misnamed[0]}`);
            },
            index: async (page) => { await page.goto(`${base}/diagnostics.html`); await page.click('#count-left-out'); await page.waitForSelector('#left-out .value'); },
            docs: async (page) => { await page.goto(`${base}/docs.html`); },
        };
        for (const theme of axe ? THEMES : []) {
            for (const [name, show] of Object.entries(views)) {
                const page = await open(theme);
                await show(page);
                await page.waitForTimeout(300); // colours fade for up to 150 ms
                await page.evaluate(axe);
                const found = await page.evaluate(() => window.axe.run(document, {
                    runOnly: ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'],
                    resultTypes: ['violations'],
                }));
                for (const v of found.violations) {
                    // axe reads a graph box's two lines as one word, arrows and
                    // all ("utils.pydjango/test/ ↓213"), aria-hidden or not. The
                    // graph view checks the names of the boxes itself.
                    const nodes = v.id !== 'label-content-name-mismatch' ? v.nodes
                        : v.nodes.filter(n => !/class="gnode/.test(n.html));
                    if (!nodes.length) continue;
                    const n = nodes[0];
                    problems.push(`${name}, ${theme}: ${v.id} on ${nodes.length} (${n.target.join(' ')}): ${n.any[0]?.message || v.help}`);
                }
                await page.context().close();
            }
        }
    } finally {
        await browser.close();
    }
    console.log(JSON.stringify({ problems }));
}

main().catch((e) => { console.error(e); process.exit(1); });
