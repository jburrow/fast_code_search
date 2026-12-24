// The list of files beside the search results, for tests/contract_walk.rs:
// it names every file with hits in rank order, goes to a file's hits by
// mouse and keyboard, including files Load more has not reached, and fits
// narrow screens.
//
//     node scripts/e2e/file_list.cjs http://127.0.0.1:8080 'needle' [scratch-dir]
//
// 'needle' must be a plain-text query with hits in at least three files.
// With a scratch directory, screenshots go there. Prints one JSON object:
// {"problems": [...]}, empty when the page behaves.
//
// Needs the `playwright` package and its Chromium (see web_walk.cjs).

const { chromium } = require('playwright');

async function main() {
    const [base, query, shots] = process.argv.slice(2);
    if (!base || !query) {
        console.error('usage: file_list.cjs URL QUERY [SCREENSHOT-DIR]');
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
        const paths = selector => page.$$eval(selector, els => els.map(e => e.dataset.filePath));
        const selectedFile = () => page.$eval('#results .result-group:is([aria-selected="true"], [aria-current="true"])', g => g.dataset.filePath).catch(() => null);
        const currentFile = () => page.$eval('.hit-file[aria-current]', r => r.dataset.filePath).catch(() => null);

        // What the server says for the same page: every file, in rank order.
        const api = async (params) => (await fetch(`${base}/api/search?${new URLSearchParams({ q: query, max: '2', ...params })}`)).json();
        const all = await api({ hit_files: '1000000' });
        const order = all.hit_files.map(f => f.file_path);
        check(order.length === all.total_hit_files && order.length >= 3, `the server lists ${order.length} of ${all.total_hit_files} files`);

        // Two hits a page, so most files are beyond the first one.
        await page.goto(`${base}/?q=${encodeURIComponent(query)}&max=2`);
        await page.waitForSelector('.hit-file');
        await page.evaluate(() => renderHitFileRows(Infinity));
        check(JSON.stringify(await paths('.hit-file')) === JSON.stringify(order.slice(0, 200)), 'the list is not the files in rank order');
        const loaded = await paths('#results .result-group');
        check(JSON.stringify(loaded) === JSON.stringify(order.slice(0, loaded.length)), 'the results are not in the list\'s order');
        check(await currentFile() === order[0], 'the first file is not marked as the current one');
        // Path matches above it, when there are any, keep their rows in view.
        const squashed = await page.$$eval('.file-match-row', rows => rows.filter(r => r.offsetParent).some(r =>
            r.getBoundingClientRect().bottom > r.closest('.file-matches').getBoundingClientRect().bottom));
        check(!squashed, 'the path matches are cut off');
        await shot('file-list');

        // A click on the last listed file shows all its hits after Load more.
        const lastPath = order.slice(0, 200).at(-1);
        const row = path => page.locator(`.hit-file[data-file-path="${path}"]`);
        await row(lastPath).click();
        await page.waitForSelector('#picked-groups .result-group, .hit-files-error');
        const failed = await page.locator('.hit-files-error').allTextContents();
        check(!failed.length, `the page says: ${failed}`);
        check(await selectedFile() === lastPath, `a click selected ${await selectedFile()}, not ${lastPath}`);
        check(await currentFile() === lastPath, 'the file clicked is not marked in the list');
        const wanted = all.hit_files.find(f => f.file_path === lastPath);
        const shown = await page.$$eval('#picked-groups .result-group .hit-num-open', els => els.length);
        const extra = await page.$$eval('#picked-groups .group-more-btn', els => els.length);
        check(shown === wanted.hits || (extra > 0 && shown < wanted.hits), `${shown} of ${wanted.hits} hits shown for ${lastPath}`);
        const top = await page.$eval('#picked-groups .result-group', g => g.getBoundingClientRect().top);
        check(top >= 0 && top < 900, `the file opened is at ${top}px, off the screen`);
        check(await page.locator('#load-more-row').count() === 1, 'Load more went away');
        await shot('file-list-picked');

        // By keyboard: f, down, Enter, and Escape back.
        await page.keyboard.press('f');
        check(await page.evaluate(() => document.activeElement.dataset.filePath) === lastPath, 'f did not go to the current file in the list');
        await page.keyboard.press('ArrowUp');
        await page.keyboard.press('Enter');
        const before = order.slice(0, 200).at(-2);
        await page.waitForFunction(p => document.querySelector('#results .result-group:is([aria-selected="true"], [aria-current="true"])')?.dataset.filePath === p, before)
            .catch(() => problems.push(`Enter in the list did not open ${before}`));
        await page.keyboard.press('f');
        await page.keyboard.press('Escape');
        check(await page.evaluate(() => !!document.activeElement.closest('#results')), 'Escape did not return to the results');

        // Load more takes the opened files into their place, none twice.
        for (let i = 0; i < 40 && await page.locator('#load-more-btn').count(); i++) {
            await page.click('#load-more-btn');
            await page.waitForFunction(() => !document.querySelector('#load-more-btn[disabled]'));
        }
        await page.evaluate(() => ensureGroupsRendered(Infinity));
        const now = await paths('#results .result-group');
        check(new Set(now).size === now.length, 'a file is on the page twice');
        const inOrder = await page.evaluate(() => _render.groups.map(g => g.filePath));
        check(JSON.stringify(inOrder) === JSON.stringify((await page.evaluate(() => _currentSearch.last.hit_files.map(f => f.file_path))).slice(0, inOrder.length)), 'Load more left rank order');

        // Hidden and shown again; the browser remembers. The query is a
        // recent search by then, and that list must not open over the
        // results of a page that was only loaded.
        await page.press('#query', 'Enter');
        await page.waitForSelector('#results .result-group');
        await page.click('#files-toggle');
        check(!await page.locator('#hit-files').isVisible(), 'Hide files left the list on the page');
        await page.reload();
        await page.waitForSelector('#results .result-group');
        await page.waitForTimeout(300);
        check(!await page.locator('#search-history-dropdown').isVisible(), 'recent searches opened over the results on load');
        check(!await page.locator('#hit-files').isVisible(), 'the choice to hide the list was forgotten');
        await page.click('#files-toggle');
        check(await page.locator('#hit-files').isVisible(), 'Show files did not bring the list back');

        // Narrow: folded with its count, no sideways scroll, and it opens.
        for (const width of [400, 720]) {
            await page.setViewportSize({ width, height: 800 });
            await page.reload();
            await page.waitForSelector('#results .result-group');
            const fold = page.locator('.list-fold');
            check(await fold.isVisible() && !await page.locator('.hit-file').first().isVisible(), `at ${width}px the list is not folded`);
            await fold.click();
            check(await page.locator('.hit-file').first().isVisible(), `at ${width}px the list does not open`);
            const wide = await page.evaluate(() => document.documentElement.scrollWidth - innerWidth);
            check(wide <= 0, `at ${width}px the page is ${wide}px too wide`);
            await shot(`file-list-${width}`);
        }
    } finally {
        await browser.close();
    }
    console.log(JSON.stringify({ problems }));
}

main().catch(e => { console.error(e); process.exit(1); });
