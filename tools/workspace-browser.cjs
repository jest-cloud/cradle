// Only called with the disposable checkout from test-workspace.py. The random
// server-side marker arrives over stdin so it stays out of the process list.
const { chromium } = require('../target/browser/node_modules/playwright-core');
const fs = require('node:fs');
const path = require('node:path');
const assert = require('node:assert/strict');

(async () => {
  const marker = fs.readFileSync(0, 'utf8');
  assert.ok(marker.startsWith('sb_secret_'));
  const [url, app, pkg] = process.argv.slice(2);
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const page = await browser.newPage();
    const scripts = [];
    page.on('response', response => {
      if (response.request().resourceType() === 'script') {
        scripts.push(response.body().then(body => !body.includes(marker)).catch(() => false));
      }
    });
    const response = await page.goto(url, { waitUntil: 'networkidle', timeout: 60000 });
    assert.equal(response.status(), 200);
    assert.ok(!(await response.body()).includes(marker));
    const live = page.locator('#live');
    assert.equal(await live.getAttribute('data-project'), 'https://db.example.test');
    assert.equal(await live.getAttribute('data-publishable'), 'sb_publishable_fixture');
    await live.click();
    const id = (await live.innerText()).match(/[0-9a-f-]{36}/)?.[0];
    assert.ok(id, 'The fixture did not hydrate');
    const edit = async (file, from, to, selector) => {
      const source = fs.readFileSync(file, 'utf8');
      assert.ok(source.includes(from));
      const check = async text => {
        await page.locator(selector).filter({hasText: text}).waitFor({timeout: 30000});
        assert.ok((await live.innerText()).includes(id), 'Client state lost across edit');
      };
      try {
        fs.writeFileSync(file, source.replace(from, to));
        await check(to);
      } finally {
        fs.writeFileSync(file, source);
      }
      await check(from);
    };
    await edit(path.join(app, 'src/app/page.tsx'), 'App edit 0', 'App live', 'h1');
    await edit(path.join(pkg, 'src/index.ts'), 'Package edit 0', 'Package live', '#live');
    assert.equal(page.url(), new URL(url).href);
    assert.ok(scripts.length > 0 && (await Promise.all(scripts)).every(Boolean));
    assert.ok(!(await page.content()).includes(marker));
    console.log('Chrome kept client state during app and package edits. Public settings present, server marker absent from page and scripts.');
  } finally {
    await browser.close();
  }
})().catch(err => { console.error(err); process.exitCode = 1; });
