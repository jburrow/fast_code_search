// The start page, the filters offered while typing, the phone search button
// and the Index page, for tests/contract_walk.rs.
//
//     node scripts/e2e/start_page.cjs http://127.0.0.1:8080 'needle' [scratch-dir]
//
// 'needle' must be a plain-text query with hits. With a scratch directory,
// screenshots go there. Prints one JSON object: {"problems": [...]}, empty
// when the pages behave.
//
// Needs the `playwright` package and its Chromium (see web_walk.cjs).

const { chromium } = require('playwright');

async function main() {
    const [base, query, shots] = process.argv.slice(2);
    if (!base || !query) {
        console.error('usage: start_page.cjs URL QUERY [SCREENSHOT-DIR]');
        process.exit(2);
    }
    const problems = [];
    const check = (ok, what) => { if (!ok) problems.push(what); };
    const browser = await chromium.launch();
    try {
        const context = await browser.newContext({ viewport: { width: 1280, height: 900 }, deviceScaleFactor: shots ? 2 : 1 });
        const page = await context.newPage();
        page.setDefaultTimeout(30000);
        page.on('pageerror', e => problems.push(`the page threw: ${e}`));
        await page.addInitScript(() => localStorage.setItem('fcs-theme-asked', '1'));
        const shot = async (name) => { if (shots) await page.screenshot({ path: `${shots}/${name}.png` }); };
        const box = page.locator('#query');
        const list = page.locator('#search-history-dropdown');
        const filters = () => page.$$eval('.history-filter b', els => els.filter(e => e.offsetParent).map(e => e.textContent));
        const wide = () => page.evaluate(() => document.documentElement.scrollWidth - innerWidth);

        // Every example shown finds something, in its own mode only.
        await page.goto(base);
        await page.waitForSelector('#start-examples .suggestion-btn');
        const examples = await page.$$eval('#start-examples .suggestion-btn code', els => els.map(e => e.textContent));
        check(examples.length >= 1, 'no examples');
        check(!await list.isVisible(), 'recent searches opened over the start page');
        await shot('start-page');
        for (let i = 0; i < examples.length; i++) {
            await page.goto(base);
            await page.locator('#start-examples .suggestion-btn').nth(i).click();
            await page.waitForSelector('#results .result-group, #results .no-results');
            check(await page.locator('#results .result-group').count() > 0, `the example ${examples[i]} finds nothing`);
        }
        check(await box.inputValue() === examples.at(-1), 'an example changed on its way into the box');

        // The latest searches are there, newest first, and run on a click.
        await page.goto(base);
        await page.waitForSelector('#start-examples .suggestion-btn');
        const recent = await page.$$eval('[data-recent] code', els => els.map(e => e.textContent));
        check(JSON.stringify(recent) === JSON.stringify([...examples].reverse().slice(0, 5)), `recent searches: ${recent}`);
        await page.locator('[data-recent]').last().click();
        check(await box.inputValue() === recent.at(-1), 'a recent search did not go into the box');
        await box.fill('');
        await page.waitForSelector('.start-page');

        // The header says what is indexed, and never "Trigrams".
        const stats = await (await fetch(`${base}/api/stats`)).json();
        const header = await page.locator('#header-index').innerText();
        check(header.includes(stats.num_files.toLocaleString('en-US')), `header: ${header}`);
        for (const folder of stats.folders.slice(0, 2)) check(header.includes(folder), `the header does not name ${folder}`);

        // Filters: offered while typing, taken with the keyboard, and the
        // text above the first row is what was typed.
        for (const mode of ['regex', 'symbols']) {
            if (await page.locator(`#${mode}-mode`).isChecked()) await page.locator(`label:has(#${mode}-mode)`).click();
        }
        await page.keyboard.press('Escape');
        await box.fill('');
        await box.pressSequentially(`${query} la`);
        check((await filters()).join() === 'lang:', `"la" offers ${await filters()}`);
        await shot('filters');
        await page.keyboard.press('ArrowDown');
        check(await box.inputValue() === `${query} lang:`, 'Down does not go to the filter');
        await page.keyboard.press('ArrowUp');
        check(await box.inputValue() === `${query} la`, 'Up does not go back to what was typed');
        await page.keyboard.press('ArrowDown');
        await page.keyboard.press('Enter');
        check((await filters()).includes('lang:python'), 'lang: does not list the languages');
        check(await box.inputValue() === `${query} lang:`, 'Enter on lang: searched instead of asking for a language');
        await shot('languages');
        await box.pressSequentially('py');
        check((await filters()).join() === 'lang:python', `"lang:py" offers ${await filters()}`);
        await page.locator('.history-filter').first().click();
        check(await box.inputValue() === `${query} lang:python `, 'a click does not complete the language');
        check(await box.evaluate(el => el === document.activeElement), 'a click on a filter loses the box');
        await page.waitForFunction(q => new URLSearchParams(location.search).get('q') === q, `${query} lang:python`);
        await page.waitForSelector('#results .result-group, #results .no-results');
        // With nothing offered, Down still goes to the results.
        await box.fill(query);
        await page.waitForFunction(q => new URLSearchParams(location.search).get('q') === q, query);
        await page.waitForSelector('#results .result-group');
        check((await filters()).length === 0, 'filters offered for a finished word');
        await page.keyboard.press('ArrowDown');
        check(await page.locator('#results .result-group:is([aria-selected="true"], [aria-current="true"])').count() === 1, 'Down does not go to the results');
        // A regex has no filters.
        await page.locator('label:has(#regex-mode)').click();
        await box.fill('');
        await box.pressSequentially('foo la');
        check((await filters()).length === 0, 'filters offered for a regex');
        await page.locator('label:has(#regex-mode)').click();

        // Phone and tablet: the search button is in the box, big enough.
        for (const [width, height] of [[320, 640], [390, 844], [820, 1000]]) {
            await page.setViewportSize({ width, height });
            await page.goto(base);
            await page.waitForSelector('#start-examples .suggestion-btn');
            check(!await page.locator('#search-btn').isVisible(), `at ${width}px the wide search button shows`);
            const button = page.locator('#search-btn-phone');
            const [b, q] = [await button.boundingBox(), await box.boundingBox()];
            check(b && b.width >= 44 && b.height >= 44, `at ${width}px the search button is ${b?.width}x${b?.height}`);
            check(b && b.y >= q.y && b.y + b.height <= q.y + q.height && b.x + b.width <= q.x + q.width, `at ${width}px the search button is not in the box`);
            // The mode buttons stand in full rows, one size, with nothing cut.
            const modes = await page.$$eval('#mode-toggle-group > *', els => els.map((e) => {
                const r = e.getBoundingClientRect();
                return { y: Math.round(r.y), w: Math.round(r.width), h: r.height, cut: e.scrollWidth > e.clientWidth };
            }));
            const rows = Object.values(Object.groupBy(modes, m => m.y)).map(r => r.length);
            check(new Set(rows).size === 1, `at ${width}px the mode buttons wrap unevenly: ${rows}`);
            check(!modes.some(m => m.cut), `at ${width}px a mode button is cut off`);
            check(modes.every(m => m.h >= 44), `at ${width}px a mode button is too low to tap`);
            if (width < 768) check(Math.max(...modes.map(m => m.w)) - Math.min(...modes.map(m => m.w)) <= 1, `at ${width}px the mode buttons are not one size`);
            check(await wide() <= 0, `at ${width}px the start page is ${await wide()}px too wide`);
            await shot(`start-page-${width}`);
            await box.fill(query);
            await button.click();
            await page.waitForSelector('#results .result-group');
        }

        // The Graph page: a file with many importers lists ten, then all of
        // them on a click, in a box that leaves the source on the screen.
        await page.setViewportSize({ width: 1280, height: 900 });
        for (const total of [61, 799]) {
            await page.route('**/api/graph/neighborhood?*depth=1&*', async (route) => {
                const params = new URL(route.request().url()).searchParams;
                const answer = await (await route.fetch()).json();
                const level = Math.min(total, params.get('expand') === '1' ? 500 : Number(params.get('limit')));
                const importers = Array.from({ length: level }, (_, i) => ({ ...answer.nodes[0], path: `made/up/importer_${i}.py`, depth: 1 }));
                answer.nodes = answer.nodes.filter(n => n.depth !== 1).concat(importers);
                answer.hidden = level < total ? [{ depth: 1, count: total - level, folders: 1 }] : [];
                await route.fulfill({ json: answer });
            });
            await page.goto(`${base}/graph.html`);
            const row = page.locator('.chips[data-depth="1"]');
            await row.waitFor();
            check(await row.locator('.chip').count() === 10, `of ${total} importers ${await row.locator('.chip').count()} show at first`);
            const all = row.locator('.chip-all');
            check(await all.innerText() === (total > 500 ? `Show 500 of ${total}` : `Show all ${total}`), `the link says ${await all.innerText()}`);
            await all.click();
            await page.waitForSelector('.chips-open');
            check(await row.locator('.chip').count() === Math.min(500, total), `Show all shows ${await row.locator('.chip').count()} of ${total}`);
            check((await row.innerText()).includes('+299 more') === (total > 500), 'the files over 500 are not counted');
            check((await row.boundingBox()).height <= 180, 'the open list pushes the source down');
            check(await page.evaluate(() => document.activeElement.matches('.chip')), 'the keyboard loses its place in the list');
            await shot(`graph-chips-${total}`);
            await page.unrouteAll({ behavior: 'wait' });
        }

        // The Index page: what is indexed first, and every list complete.
        await page.setViewportSize({ width: 1280, height: 900 });
        await page.goto(`${base}/diagnostics.html`);
        await page.waitForSelector('#left-out');
        const headings = await page.$$eval('#content h2, #content h3', els => els.map(e => e.textContent));
        const at = text => headings.findIndex(h => h.startsWith(text));
        check(at('What is indexed') > 0 && at('What is indexed') < at('Files by extension') && at('Files by extension') < at('Index internals') && at('Index internals') < at('Self-test'), `Index page order: ${headings.join(' | ')}`);
        const diagnostics = await (await fetch(`${base}/api/diagnostics`)).json();
        check(await page.locator('.extension-item').count() === diagnostics.index.files_by_extension.length, 'the Index page leaves out extensions');
        const counted = diagnostics.index.files_by_extension.reduce((n, e) => n + e.count, 0);
        check(counted === diagnostics.index.num_files, `extensions add up to ${counted} of ${diagnostics.index.num_files} files`);
        const hints = await page.$$eval('.scroll-list', els => els.every(el =>
            el.nextElementSibling.hidden === (el.scrollHeight <= el.clientHeight + 1)));
        check(hints, 'a list that scrolls does not say so');
        await shot('index-page');
        await page.locator('#count-left-out').click();
        await page.waitForSelector('#left-out .value');
        const report = await (await fetch(`${base}/api/check?content=0&examples=5`)).json();
        const leftOut = Object.values(report.skipped).reduce((n, r) => n + r.files, 0);
        check(await page.locator('#left-out .value').innerText() === leftOut.toLocaleString(), 'the files not indexed are not the server\'s count');
        check(await page.locator('.left-out > li').count() === Object.keys(report.skipped).length, 'a reason is missing');
        await page.evaluate(() => loadDiagnostics(false));
        check(await page.locator('#left-out .value').count() === 1, 'a refresh loses the count');
        await shot('index-page-counted');
        await page.setViewportSize({ width: 390, height: 844 });
        check(await wide() <= 0, `the Index page is ${await wide()}px too wide on a phone`);
        await shot('index-page-390');
    } finally {
        await browser.close();
    }
    console.log(JSON.stringify({ problems }));
}

main().catch(e => { console.error(e); process.exit(1); });
