// The search page from the keyboard: from the box into the results, hit by
// hit and file by file, then the file viewer's keys, for
// tests/contract_walk.rs.
//
//     node scripts/e2e/keyboard.cjs http://127.0.0.1:8080 'needle' [scratch-dir]
//
// 'needle' must be a plain-text query with hits in at least two files, two
// of them in one file. With a scratch directory, screenshots go there.
// Prints one JSON object: {"problems": [...]}, empty when the page behaves.
//
// Needs the `playwright` package and its Chromium (see web_walk.cjs).

const { chromium } = require('playwright');

async function main() {
    const [base, query, shots] = process.argv.slice(2);
    if (!base || !query) {
        console.error('usage: keyboard.cjs URL QUERY [SCREENSHOT-DIR]');
        process.exit(2);
    }
    const problems = [];
    const check = (ok, what) => { if (!ok) problems.push(what); };
    const browser = await chromium.launch();
    try {
        const context = await browser.newContext({ viewport: { width: 1280, height: 900 }, deviceScaleFactor: shots ? 2 : 1 });
        await context.grantPermissions(['clipboard-read', 'clipboard-write']);
        const page = await context.newPage();
        page.setDefaultTimeout(30000);
        page.on('pageerror', e => problems.push(`the page threw: ${e}`));
        await page.addInitScript(() => localStorage.setItem('fcs-theme-asked', '1'));
        const shot = async (name) => { if (shots) await page.screenshot({ path: `${shots}/${name}.png` }); };
        const press = key => page.keyboard.press(key);
        const copied = () => page.evaluate(() => navigator.clipboard.readText());
        // Which file and hit are selected, and whether focus and the frame agree.
        const at = () => page.evaluate(() => {
            const groups = [...document.querySelectorAll('#results .result-group')];
            const file = groups.findIndex(g => g.getAttribute('aria-selected') === 'true');
            const stops = file < 0 ? [] : [...groups[file].querySelectorAll('.hit-num-open, .group-more-btn')];
            const hit = stops.indexOf(document.activeElement);
            const framed = [...document.querySelectorAll('.hit-selected')];
            const box = framed[0]?.getBoundingClientRect();
            return {
                file, hit,
                framed: framed.length === 1 && framed[0].contains(document.activeElement),
                onScreen: !!box && box.top >= 0 && box.bottom <= innerHeight,
            };
        });
        const expectAt = async (file, hit, when) => {
            const a = await at();
            check(a.file === file && a.hit === hit, `${when}: at file ${a.file} hit ${a.hit}, not file ${file} hit ${hit}`);
            check(a.framed && a.onScreen, `${when}: the selected hit is not framed on screen`);
        };

        await page.goto(`${base}/`);
        await page.fill('#query', query);
        await page.press('#query', 'Enter');
        await page.waitForSelector('#results .result-group');
        // Every place j stops, from the page itself.
        const stops = await page.evaluate(() => {
            ensureGroupsRendered(Infinity);
            return [...document.querySelectorAll('#results .result-group')].map(g =>
                [...g.querySelectorAll('.hit-num-open, .group-more-btn')].map(b => ({
                    file: b.dataset.filePath, line: Number(b.dataset.lineNumber) || null,
                })));
        });
        check(stops.length >= 2 && stops.some(s => s.length >= 2), 'the query is too small for this script');

        // Down from the box, then every hit in order without skipping one.
        await press('ArrowDown');
        await expectAt(0, 0, 'Down from the search box');
        const order = stops.flatMap((s, file) => s.map((_, hit) => [file, hit])).slice(0, 60);
        for (const [file, hit] of order.slice(1)) {
            await press('j');
            await expectAt(file, hit, 'j');
        }
        for (const [file, hit] of order.slice(0, -1).reverse()) {
            await press('k');
            await expectAt(file, hit, 'k');
        }
        await press('J');
        await expectAt(1, 0, 'J');
        await shot('results');
        await press('K');
        await expectAt(0, 0, 'K');
        await press('c');
        const first = stops[0][0];
        check(await copied() === `${first.file}:${first.line}`, `c copied ${await copied()}`);

        // Up from the first hit is the box again; Escape twice leaves it.
        const inBox = () => page.evaluate(() => document.activeElement.id === 'query');
        await press('ArrowUp');
        check(await inBox(), 'Up from the first hit did not go back to the box');
        await press('Escape');
        await press('Escape');
        check(!await inBox(), 'Escape did not leave the search box');
        await press('/');
        check(await inBox(), '/ did not go to the search box');
        await press('ArrowUp');
        check(await page.locator('#search-history-dropdown .bg-primary-container').count() === 1, 'Up did not pick a recent search');
        await press('Escape');
        await press('ArrowDown');
        await expectAt(0, 0, 'Down again');

        // The shortcuts list opens over the results and closes alone.
        await press('?');
        await page.locator('#shortcuts-modal').waitFor();
        await shot('shortcuts');
        await press('j');
        await press('Escape');
        await page.locator('#shortcuts-modal').waitFor({ state: 'detached' });
        await expectAt(0, 0, 'after the shortcuts list');

        // Enter opens the selected hit; n and p go round the file's matches.
        const file = stops.findIndex(s => s.filter(b => b.line).length >= 2);
        for (let i = 0; i < file; i++) await press('J');
        await press('j');
        const opened = stops[file][1];
        await press('Enter');
        const viewer = page.locator('#file-modal');
        await viewer.locator('.file-line-highlight').waitFor();
        const state = () => page.evaluate(() => ({
            line: Number(document.querySelector('#file-modal .file-line-highlight').dataset.line),
            counter: document.querySelector('#file-modal .ctx-nav-pos').textContent,
            hash: Number(new URLSearchParams(location.hash.slice(1)).get('line')),
            source: document.querySelector('#file-modal a[title*="(e)"]')?.href || null,
        }));
        const start = await state();
        check(start.line === opened.line, `Enter opened line ${start.line}, not ${opened.line}`);
        const total = Number((start.counter.match(/of ([\d,]+)$/) || [])[1]?.replace(/,/g, ''));
        check(total >= 2, `the counter says ${start.counter}`);
        const seen = new Set();
        for (let i = 0; i < Math.min(total, 40); i++) {
            const s = await state();
            check(s.line === s.hash, `line ${s.line} is selected but the URL says ${s.hash}`);
            if (s.source) check(s.source.includes(String(s.line)), `the source link ${s.source} is not for line ${s.line}`);
            check(await page.locator(`#file-line-${s.line} mark.highlight`).count() > 0, `line ${s.line} does not match`);
            seen.add(s.line);
            await press('n');
        }
        if (total <= 40) {
            check(seen.size === total, `n visited ${seen.size} of ${total} matches`);
            check((await state()).line === start.line, 'n did not come round to where it began');
        }
        await press('n');
        await press('p');
        await shot('viewer');
        const now = await state();
        await press('c');
        await page.waitForFunction(() => /Copied/.test(document.querySelector('.file-modal-tools').textContent));
        check(await copied() === `${opened.file}:${now.line}`, `c in the viewer copied ${await copied()}`);

        // The outline: open, jump, and Escape still closes the viewer.
        await press('o');
        const outline = viewer.locator('.file-outline');
        await outline.locator('button, .file-outline-note:not(:text("Loading"))').first().waitFor();
        const defs = outline.locator('button');
        if (await defs.count()) {
            const last = defs.last();
            const line = Number(await last.getAttribute('data-line'));
            await last.click();
            check((await state()).line === line, 'a click in the outline did not go to its line');
            check(await outline.locator('[aria-current]').count() === 1, 'the outline does not show where the line is');
        }
        await shot('outline');
        await press('?');
        await press('Escape');
        check(await viewer.count() === 1, 'closing the shortcuts list closed the viewer');
        await press('Escape');
        await viewer.waitFor({ state: 'detached' });
        await expectAt(file, 1, 'back from the viewer');

        // Load more is the stop after the last hit, and goes on from there.
        const more = page.locator('#load-more-btn');
        if (await more.count()) {
            const files = stops.length;
            for (let i = 0; i < files; i++) await press('J');
            check(await page.evaluate(() => document.activeElement.id === 'load-more-btn'), 'J past the last file is not on Load more');
            await press('Enter');
            await page.waitForFunction(n => totalResultGroups() > n, files);
            await expectAt(files, 0, 'after Load more');
        }
    } finally {
        await browser.close();
    }
    process.stdout.write(JSON.stringify({ problems }));
}

main().catch(e => {
    console.error(e);
    process.exit(1);
});
