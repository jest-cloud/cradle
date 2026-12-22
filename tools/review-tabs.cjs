// Keep two documents open through actual review expiry. No reloads or heartbeats.
const { chromium } = require('../target/browser/node_modules/playwright-core');
const { once } = require('node:events');
(async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const pages = await Promise.all([browser.newPage(), browser.newPage()]);
    const visit = async page => {
      await page.goto(process.argv[2], { waitUntil: 'domcontentloaded', timeout: 90000 });
      await page.waitForFunction(() => document.body?.innerText.startsWith('review-'), null, {timeout: 90000});
      return (await page.locator('body').innerText()).trim();
    };
    console.log(await visit(pages[0]));
    await visit(pages[1]);
    process.stdin.resume();
    const [signal] = await Promise.race([once(process.stdin,'data'),once(process.stdin,'end')]);
    process.stdin.pause();
    if (!signal) return;
    console.log((await Promise.all(pages.map(visit))).join(' '));
  } finally {
    await browser.close();
  }
})().catch(err => { console.error(err); process.exitCode = 1; });
