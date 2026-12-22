// Keep each handoff open in the same disposable Chrome profile.
const { chromium } = require('../target/browser/node_modules/playwright-core');
const assert = require('node:assert/strict');

(async () => {
  const links = process.argv.slice(2).map(s => new URL(s));
  assert.equal(new Set(links.map(url => url.origin)).size, 3);
  for (const url of links) {
    assert.equal(url.protocol, 'https:');
    assert.match(url.hostname, /^[a-z0-9-]+\.localhost$/);
  }
  const browser = await chromium.launch({channel:'chrome', headless:true});
  try {
    const ctx = await browser.newContext();
    const pages = await Promise.all(links.map(async url => {
      const page = await ctx.newPage();
      assert.equal((await page.goto(url.href)).status(), 200);
      assert.equal(page.url(), url.href);
      assert(await page.evaluate(() => window.isSecureContext));
      return page;
    }));
    for (let pass = 0; pass < 2; pass++) {
      if (pass) await Promise.all(pages.map(page => page.reload()));
      assert.equal(await pages[0].locator('footer').innerText(), 'Thank you for your business');
      assert.match(await pages[1].locator('body').innerText(), /Shared PDF renderer is ready/);
      assert.equal(await pages[2].locator('footer').innerText(), 'New invoice footer');
    }
    console.log('Three concurrent trusted Chrome tabs maintained branch identity through reload');
  } finally {
    await browser.close();
  }
})().catch(error => {console.error(error); process.exitCode = 1});
