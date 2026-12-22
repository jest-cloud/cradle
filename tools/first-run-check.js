// Loaded only in a disposable WebKit build. The native controller still
// handles every action. Test dialogs never ask macOS to change user trust.
let nextReply;
function selfTest(m) { if (nextReply) nextReply(m); }
function requireStep(condition, message) { if (!condition) throw Error(message); }
function response(label) {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(Error('Timeout waiting for ' + label)), 360000);
    nextReply = m => {
      nextReply = null;
      clearTimeout(timer);
      if (m.error) reject(Error(m.error));
      else resolve(m);
    };
  });
}
function clickButton(id) {
  const button = $(id);
  requireStep(button && button.getClientRects().length && !button.disabled, 'Missing ' + id);
  button.click();
}
async function action(id) {
  const reply = response(id);
  clickButton(id);
  return reply;
}
async function firstRun() {
  requireStep(AUTOMATED, 'Requires the isolated WebKit build');
  tab = 'projects';
  const initial = response('initial dashboard');
  send('project-list');
  let m = await initial;
  document.querySelector('[data-view="settings"]').click();
  if (!m.readiness.runtime_cached) {
    requireStep(!m.readiness.docker && !m.readiness.mkcert && m.trust === 'setup', 'Profile already configured');
    clickButton('runtime-download');
    requireStep($('runtimeReview').open && $('runtimeSource').textContent.includes('Download Lighter'), 'Runtime review missing');
    clickButton('skipRuntime');
    requireStep(!$('runtimeReview').open && !busy, 'Could not cancel');
    clickButton('runtime-download');
    m = await action('acceptRuntime');
    requireStep(m.readiness.runtime_cached && m.readiness.docker && m.readiness.mkcert && !m.engine_active, 'Incomplete runtime');
    clickButton('runtime-check');
    m = await action('acceptRuntime');
    requireStep(m.readiness.last_checked && !m.engine_active, 'Readiness check failed');
    m = await action('project-trust');
    requireStep(m.trust === 'setup' && m.note.includes('unchanged'), 'Decline did not leave trust unchanged');
    return;
  }
  const remove = m.trust === 'owned' ||
    (m.trust === 'repair' && m.projects.every(p => p.state === 'sleeping'));
  requireStep(remove || ['setup','repair'].includes(m.trust), 'Unexpected authority');
  const result = await action(remove ? 'project-untrust' : 'project-trust');
  requireStep(result.trust === (remove ? 'setup' : 'owned'), 'Unexpected trust status ' + result.trust);
}
firstRun().then(() => window.ipc.postMessage('test-end passed'))
  .catch(error => window.ipc.postMessage('test-end ' + String(error).slice(0, 200)));
