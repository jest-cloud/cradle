// Run with the same Chrome and Playwright setup as acceptance-tabs.cjs.
const { chromium } = require('../target/browser/node_modules/playwright-core');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const read = file => fs.readFileSync(path.resolve(__dirname, '..', file), 'utf8');
const ui = name => read('apps/cradle-build/ui/' + name);
const html = ui('index.html')
  .replace('/*CONTROLS*/', () => ui('controls.js'))
  .replace('/*CONFIGURATION*/', () => ui('configuration.js'))
  .replace('/*EXAMPLE*/null', () => read('results/native.json'));
const memory = read('results/memory.json');

(async () => {
  const browser = await chromium.launch({channel: 'chrome', headless: true});
  try {
    for (const mode of ['projects', 'native', 'containers', 'archive-only']) {
      const page = await browser.newPage({viewport: {width: 940, height: 740}, offline: true});
      const errors = [];
      page.on('pageerror', e => errors.push(e.message));
      await page.evaluate(() => {
        window.commands = [];
        window.ipc = {postMessage: value => window.commands.push(value)};
      });
      const offline = mode !== 'projects';
      const archive = mode === 'containers' ? 'containers' : 'native';
      await page.setContent(html
        .replace('/*ARCHIVE*/null', () => offline ? read('results/' + archive + '.json') : 'null')
        .replace('/*MEMORY*/null', () => mode === 'archive-only' ? 'null' : memory));
      const visible = id => page.locator('#' + id).isVisible();
      const click = id => page.locator('#' + id).click({timeout: 2500});
      const singleColumn = async () => assert(await page.evaluate(() =>
        document.documentElement.scrollWidth <= innerWidth &&
        [...document.querySelectorAll('dialog[open]')].every(d => d.scrollWidth <= d.clientWidth)));
      if (!offline) {
        const dashboard = {kind:'projects', projects:[], updated:true, trust:'existing',
          labs:[], resources:{services:[]}, app:{installed:true, updates:true, version:'0.1.8'}};
        await page.evaluate(data => window.receive(data), dashboard);
        assert.match(await page.locator('header .logo').innerText(), /Cradle Build/);
        assert.equal(await page.locator('#appVersion').innerText(), 'v0.1.8');
        await page.locator('[data-view="settings"]').click();
        for (const choice of ['later', 'escape', 'install']) {
          await click('project-update');
          assert.equal(await page.evaluate(() => window.commands.pop()), 'project-update');
          await page.evaluate(() => window.receive({kind:'update-ready', version:'0.1.9'}));
          assert(await visible('updateReady'));
          assert.match(await page.locator('#updateTitle').innerText(), /0[.]1[.]9/);
          assert.equal(await page.locator('#appVersion').innerText(), 'v0.1.8');
          assert.deepEqual(await page.evaluate(() => window.commands), ['project-list']);
          if (choice === 'escape') await page.keyboard.press('Escape');
          else await page.locator('#updateReady button[value="' + choice + '"]').click();
          await page.waitForFunction(() => window.commands.length === 2, null, {timeout: 2500});
          assert.equal(await page.evaluate(() => window.commands.pop()),
            choice === 'install' ? 'project-install-update' : 'project-defer-update');
          await page.evaluate(data => window.receive(data), dashboard);
        }
        assert.equal(await page.locator('h1').innerText(), 'Projects');
        assert.equal(await page.locator('header button:visible').count(), 1);
        await click('openTools');
        await singleColumn();
        await page.keyboard.press('Escape');
        assert(!await visible('developerTools'));
        assert.equal(await page.evaluate(() => document.activeElement.id), 'openTools');
        await click('openTools');
        await click('toolSample');
        await click('sampleRun');
      } else {
        assert(!await visible('openTools') && !await visible('backProjects'));
      }
      assert.equal(await page.locator('.stepbar button').count(), 8);
      for (let i = 0; i < 8; i++) {
        await click('step' + i);
        assert.equal(await page.locator('#step' + i).getAttribute('aria-pressed'), 'true');
        await singleColumn();
      }
      if (mode === 'archive-only') {
        assert.equal(await page.locator('header button:visible').count(), 0);
      } else {
        if (offline) await click('offlineMemory');
        else { await click('openTools'); await click('viewStudy'); }
        assert.equal(await page.locator('tbody tr').count(), 5);
        assert.equal(await visible('repeat'), !offline);
        await singleColumn();
        if (offline) {
          await click('offlineReport');
          assert.equal(await page.locator('#step7').getAttribute('aria-pressed'), 'true');
        }
      }
      assert.deepEqual(errors, []);
      assert.deepEqual(await page.evaluate(() => window.commands), offline ? [] : ['project-list']);
      await page.close();
      console.log(mode, 'passed without starting any test services');
    }
  } finally {
    await browser.close();
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
