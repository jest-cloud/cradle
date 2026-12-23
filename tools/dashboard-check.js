// Loaded only in the temporary --ui-test build made by test-dashboard.py.
// The desktop delivers real manager responses to selfTest after rendering them.
let nextReply;
function selfTest(message) {
  nextReply(message);
}

async function verifyDashboard() {
  function assert(ok, description) {
    if (!ok) throw Error(description);
  }
  async function reply(label) {
    const m = await new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(Error('Timed out waiting for ' + label)), 90000);
      nextReply = message => { clearTimeout(timer); resolve(message); };
    });
    if (m.error) throw Error(m.error);
    if (m.kind === 'projects') {
      assert(m.updated && !m.unavailable && !m.labs.length, 'Private manager unavailable');
      assert(m.agents_can_add === false, 'Agent enrollment enabled');
    }
    return m;
  }
  function click(button, label) {
    assert(button && !button.disabled && button.getClientRects().length, 'Missing ' + label);
    button.click();
  }
  function press(id, label) {
    const button = $(id);
    if (label) assert(button?.textContent === label, 'Expected ' + label);
    click(button, id);
    return reply(id);
  }
  async function waitForJob(m, path) {
    for (;;) {
      const p = m.projects.find(row => row.root === path);
      assert(p && p.state !== 'failed', p?.first_failure || p?.latest_event || path);
      if (!p.job && p.state !== 'starting') return p;
      m = await reply('job refresh'); // Normal dashboard refresh while a job is in flight.
    }
  }
  async function checkAndOpen(ready) {
    const {root, id, url} = ready;
    assert(ready.state === 'ready' && url?.startsWith('https://'), ready.blocker || root);
    const name = root.split('/').pop() + '.smoke';
    const passed = name + ' (exit 0). Approved Compose check and HTTPS verification passed.';
    const successes = p => p.events.filter(line => line.includes(passed)).length;
    const before = successes(ready);
    const result = await waitForJob(await press('project-check0-' + id, 'Run ' + name), root);
    const card = $('environment-local-' + id);
    assert(successes(result) === before + 1 && result.url === url &&
      card.textContent.includes(passed) && card.textContent.includes('Verified HTTPS'), result.latest_event);
    await press('project-open-' + id, 'Open site');
  }

  const paths = /*PROJECTS*/null;
  const clients = ['codex', 'claude'];
  function page(name) {
    click(document.querySelector('[data-view="' + name + '"]'), name);
  }
  function manage(path) {
    page('worktrees');
    const project = projectsData.projects.find(row => row.root === path);
    assert(project, 'Missing saved worktree ' + path);
    const card = 'environment-local-' + project.id;
    click(el.querySelector('.checkouts [data-jump="' + card + '"]'), 'Manage ' + path);
    assert($(card)?.getClientRects().length, 'Wrong worktree detail');
    return project;
  }
  function connections(connected) {
    page('settings');
    for (const client of clients) {
      const connect = $('project-' + client);
      const disconnect = $('project-disconnect-' + client);
      const button = connected ? disconnect : connect;
      assert(projectsData[client] === connected && button?.getClientRects().length &&
        button.textContent === (connected ? 'Disconnect' : 'Connect') &&
        !!button.closest('.tools').querySelector('.dot.idle') === !connected &&
        !(connect && disconnect), 'Unexpected connection status for ' + client);
    }
  }

  assert(AUTOMATED, 'Launch the isolated dashboard in test mode');
  tab = 'projects';
  send('project-list');
  const initial = await reply('initial dashboard');
  // The empty client profile has no CA. Only the separate manager issues TLS.
  assert(initial.trust === 'setup', 'Unexpected client signing authority');
  assert(tab === 'projects' && !busy && !live && !report, 'Unexpected fixture on launch');
  const state = projectsData;
  click($('openTools'), 'Developer tools');
  click($('toolSample'), 'View sample');
  assert($('sample').open && !live && !busy && projectsData === state, 'Sample disturbed the dashboard');
  click($('closeSample'), 'Close sample');
  if (!initial.projects.length) {
    click($('openTools'), 'Developer tools');
    await press('startSandbox', 'Start sandbox');
    assert(Object.keys(live.instances).length === 10, 'Expected ten test services');
    const refreshed = await press('backProjects');
    assert(!refreshed.projects.length && !el.querySelector('.project'), 'Sample appeared in Projects');
    await press('quickStop', 'Stop sandbox');
    assert(!live && $('resumeSandbox').hidden && !busy && tab === 'projects', 'Sandbox did not stop');
    connections(false);
    const catalog = await press('project-config-machine');
    assert(catalog.path === /*CATALOG*/null && catalog.original === null, 'Wrong catalog destination');
    assert($('policyText').value === /*MACHINE*/null, 'Unexpected proposed catalog');
    const review = await press('comparePolicy');
    assert(review.machine && review.approval && el.querySelector('.policy-diff'), 'Missing catalog review');
    await press('project-config-save');
    page('environments');
    for (const path of paths) {
      const candidate = await press('project-choose');
      assert(candidate.project.root === path && candidate.project.compose.length &&
        el.textContent.includes(path), 'Wrong checkout in review');
      const added = await press('project-approve');
      const p = added.projects.find(row => row.root === path);
      assert(p && p.state === 'sleeping' && !p.url && p.wake_url?.startsWith('https://'),
        'Expected a sleeping worktree with a signed address');
      assert(el.querySelector('[data-worktree-action="open-' + p.id + '"]')?.textContent === p.wake_url,
        'Missing worktree address before startup');
    }
    connections(false);
    for (const client of clients) await press('project-' + client, 'Connect');
    connections(true);
    return; // Python verifies both registrations and calls stack_inspect.
  }
  if (initial.codex || initial.claude) {
    connections(true);
    for (const path of paths) {
      const {id} = manage(path);
      const ready = await waitForJob(await press('project-start-' + id), path);
      await checkAndOpen(ready);
    }
    connections(true);
    for (const client of clients) await press('project-disconnect-' + client, 'Disconnect');
    connections(false);
    return; // Python verifies both registrations and grants are gone.
  }
  connections(false);
  await checkAndOpen(manage(paths[0]));
}

verifyDashboard().then(() => window.ipc.postMessage('test-end passed'))
  .catch(error => window.ipc.postMessage('test-end ' + String(error).slice(0, 160)));
