// Browser history around the file viewer, tab titles, the first-visit
// theme picker and the empty state, for tests/contract_walk.rs.
//
//     node scripts/e2e/viewer_history.cjs http://127.0.0.1:8080 'needle'
//
// 'needle' must be a plain-text query with results. Prints one JSON
// object: {"problems": [...]}, empty when the page behaves.
//
// Needs the `playwright` package and its Chromium (see web_walk.cjs).

const { chromium } = require('playwright');

async function main() {
    const [base, query] = process.argv.slice(2);
    if (!base || !query) {
        console.error('usage: viewer_history.cjs URL QUERY');
        process.exit(2);
    }
    const problems = [];
    const check = (ok, what) => { if (!ok) problems.push(what); };
    const browser = await chromium.launch();
    try {
        // `answered`: someone who has already seen the theme question.
        const open = async (path, answered) => {
            const context = await browser.newContext({ viewport: { width: 1280, height: 900 } });
            const page = await context.newPage();
            page.setDefaultTimeout(30000);
            page.on('pageerror', e => problems.push(`the page threw: ${e}`));
            if (answered) await page.addInitScript(() => localStorage.setItem('fcs-theme-asked', '1'));
            await page.goto(`${base}${path}`);
            return page;
        };
        const viewer = page => page.locator('#file-modal');
        const hits = page => page.locator('#results .hit-num-open').count();

        const page = await open('/', true);
        check(await page.title() === 'Fast Code Search', 'the start page has a query in its title');
        await page.fill('#query', query);
        await page.press('#query', 'Enter');
        await page.waitForSelector('#results .result-group');
        const searched = page.url();
        const shown = await hits(page);
        check((await page.title()).startsWith(query), `the title does not name the search: ${await page.title()}`);

        let searches = 0;
        page.on('request', r => { if (r.url().includes('/api/search?')) searches++; });
        const intact = async (when) => {
            check(await page.inputValue('#query') === query, `${when}: the query is gone`);
            check(await hits(page) === shown, `${when}: the results changed`);
            check(page.url() === searched, `${when}: the URL is ${page.url()}`);
            check((await page.title()).startsWith(query), `${when}: the title is ${await page.title()}`);
            check(searches === 0, `${when}: it searched again`);
        };

        // Back closes the viewer and keeps the search; Forward reopens it.
        await page.locator('#results .group-open').first().click();
        await viewer(page).waitFor();
        const opened = page.url();
        check(opened.includes('#file='), 'the open file is not in the URL');
        check(!(await page.title()).startsWith(query), 'the title does not name the open file');
        await page.goBack();
        await viewer(page).waitFor({ state: 'detached' });
        await intact('Back from the viewer');
        await page.goForward();
        await viewer(page).waitFor();
        check(page.url() === opened, 'Forward did not reopen the file');

        // Closing with Escape is the same step: one more Back leaves the search.
        await page.keyboard.press('Escape');
        await page.waitForURL(searched);
        await viewer(page).waitFor({ state: 'detached' });
        await intact('Escape in the viewer');
        await page.goBack();
        await page.waitForFunction(() => document.getElementById('query').value === '');
        check(await viewer(page).count() === 0, 'Back from the search left a viewer open');

        // A shared link shows its file, not the theme question.
        const link = await open(opened.slice(base.replace(/\/$/, '').length), false);
        await viewer(link).waitFor();
        check(await link.locator('.theme-picker').count() === 0, 'the theme picker covers a shared link');
        await link.keyboard.press('Escape');
        await viewer(link).waitFor({ state: 'detached' });
        check(link.url() === searched, `closing a shared file left ${link.url()}`);
        // A first visit with nothing to show still asks.
        const first = await open('/', false);
        await first.locator('.theme-picker').waitFor();

        // Nothing found: the page says which filter did not apply.
        const none = await open(`/?q=${encodeURIComponent(`${query} lang:nosuch`)}`, true);
        await none.locator('.suggestion-btn', { hasText: 'Without lang:nosuch' }).click();
        await none.waitForSelector('#results .result-group');
        check(await none.inputValue('#query') === query, 'the suggestion did not drop the filter');
    } finally {
        await browser.close();
    }
    process.stdout.write(JSON.stringify({ problems }));
}

main().catch(e => {
    console.error(e);
    process.exit(1);
});
