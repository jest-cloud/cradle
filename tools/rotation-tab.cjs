// Used by the opt-in Rust test. Chrome gets a temporary profile and the
// platform trust store. Neither page bypasses certificate verification.
const { chromium } = require('../target/browser/node_modules/playwright-core');
const { once } = require('node:events');
const assert = require('node:assert/strict');

(async () => {
  const browser = await chromium.launch({ channel:'chrome', headless:true });
  try {
    const url = new URL(process.argv[2]).href;
    const open = async () => {
      const page = await browser.newPage();
      const session = await page.context().newCDPSession(page);
      let certificate;
      session.on('Security.visibleSecurityStateChanged', ({visibleSecurityState}) => {
        certificate = visibleSecurityState.certificateSecurityState?.certificate?.[0];
      });
      await session.send('Security.enable');
      const response = await page.goto(url);
      assert.equal(response.status(), 200);
      assert.equal(await page.locator('body').innerText(), 'renewal');
      assert.equal(page.url(), url);
      assert.ok(await page.evaluate(() => window.isSecureContext));
      assert.ok(certificate, 'Chrome did not report a certificate');
      return [page, certificate];
    };
    const [tab, before] = await open();
    await tab.evaluate(() => { window.testMarker = 'unchanged'; });
    console.log('connected');
    process.stdin.resume();
    await Promise.race([once(process.stdin,'data'),once(process.stdin,'end')]);
    process.stdin.pause();
    const [, after] = await open();
    assert.notEqual(before, after);
    assert.equal(await tab.evaluate(() => window.testMarker), 'unchanged');
    assert.equal(await tab.evaluate(async () => (await fetch('/')).text()), 'renewal');
    assert.equal(tab.url(), url);
    console.log(tab.url());
  } finally {
    await browser.close();
  }
})().catch(err => { console.error(err); process.exitCode = 1; });
