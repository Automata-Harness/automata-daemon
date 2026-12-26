import { chromium } from 'playwright';
import { spawn } from 'node:child_process';
import http from 'node:http';
import net from 'node:net';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');
const target = process.env.AUTOMATA_TARGET_DIR || path.join(root, 'target');
const artifacts = path.join(root, 'tests/web/artifacts');
fs.mkdirSync(artifacts, { recursive: true });

async function freePort() {
  return await new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.on('error', reject);
    srv.listen(0, '127.0.0.1', () => {
      const { port } = srv.address();
      srv.close(() => resolve(port));
    });
  });
}

function makeFixture() {
  const state = { mode: 'cell' };
  const server = http.createServer((req, res) => {
    let body = '';
    req.on('data', (chunk) => {
      body += chunk;
    });
    req.on('end', () => {
      let payload = {};
      try {
        payload = JSON.parse(body);
      } catch {}
      const messages = Array.isArray(payload.messages) ? payload.messages : [];
      const lastUserIndex = messages.map((m) => m.role).lastIndexOf('user');
      const toolResult =
        lastUserIndex >= 0 && messages.slice(lastUserIndex + 1).some((m) => m.role === 'tool');
      const lastUser = lastUserIndex >= 0 ? messages[lastUserIndex].content || '' : '';
      const permission = String(lastUser).toLowerCase().includes('permission');
      res.writeHead(200, {
        'Content-Type': 'text/event-stream',
        'Cache-Control': 'no-cache',
        Connection: 'close',
      });
      const send = (obj) => res.write('data: ' + JSON.stringify(obj) + '\n\n');
      if (!toolResult) {
        const code = permission
          ? "result = ai.fs.write(path='allowed.txt', text='ok')\nshow(str(result.get('bytes')))\nresult"
          : "show('fixture ran')\n21 * 2";
        send({ choices: [{ delta: { content: 'Working through the Rust daemon.' } }] });
        send({
          choices: [
            {
              delta: {
                tool_calls: [
                  {
                    index: 0,
                    id: 'call_daemon_' + Date.now(),
                    type: 'function',
                    function: { name: 'repl', arguments: '' },
                  },
                ],
              },
            },
          ],
        });
        send({
          choices: [
            {
              delta: {
                tool_calls: [{ index: 0, function: { arguments: JSON.stringify({ code }) } }],
              },
            },
          ],
        });
        send({
          choices: [{ delta: {}, finish_reason: 'tool_calls' }],
          usage: { prompt_tokens: 120, completion_tokens: 24, total_tokens: 144 },
        });
      } else {
        send({
          choices: [
            {
              delta: {
                content: '## Fixture done\n\nThe Rust daemon ran the cell and completed.\nSTOP',
              },
            },
          ],
        });
        send({
          choices: [{ delta: {}, finish_reason: 'stop' }],
          usage: { prompt_tokens: 140, completion_tokens: 18, total_tokens: 158 },
        });
      }
      res.write('data: [DONE]\n\n');
      res.end();
    });
  });
  return { server, state };
}

const fixture = makeFixture();
await new Promise((resolve) => fixture.server.listen(0, '127.0.0.1', resolve));
const fixturePort = fixture.server.address().port;
const ws = fs.mkdtempSync(path.join(os.tmpdir(), 'automata-web-daemon-'));
const stateDir = fs.mkdtempSync(path.join(os.tmpdir(), 'automata-web-daemon-state-'));
const homeDir = fs.mkdtempSync(path.join(os.tmpdir(), 'automata-web-daemon-home-'));
fs.mkdirSync(path.join(ws, '.automata'), { recursive: true });
fs.mkdirSync(path.join(homeDir, '.automata'), { recursive: true });
fs.writeFileSync(
  path.join(homeDir, '.automata/config.toml'),
  `schema_version = 1
[providers.catalog.local-fixture]
kind = "local"
base_url = "http://127.0.0.1:${fixturePort}/v1"
default_model = "fixture-model"
[routing]
approved = ["local-fixture"]
[routing.roles]
implementation = ["fixture-model"]
[routing.models.fixture-model]
provider = "local-fixture"
model = "fixture-model"
context = 65536
cost = "low"
languages = ["python"]
vision = false
max_size = 4
`,
);
fs.writeFileSync(
  path.join(ws, '.automata/workspace.toml'),
  `version = "1.0"

[permissions]
mode = "allow"
ask = ["fs.write:**"]
`,
);

const port = await freePort();
const base = `http://127.0.0.1:${port}`;
function resolvePython() {
  if (process.env.AUTOMATA_PYTHON_PATH) return process.env.AUTOMATA_PYTHON_PATH;
  for (const candidate of [
    path.join(root, 'python'),
    path.join(root, '..', 'automata-base', 'python'),
    path.join(root, '..', 'base', 'python'),
    path.join(root, '..', '..', 'components', 'base', 'python'),
  ]) {
    if (fs.existsSync(path.join(candidate, 'automata_runtime'))) return candidate;
  }
  return path.join(root, '..', 'automata-base', 'python');
}
const server = spawn(
  path.join(target, 'debug/automata-web'),
  ['--port', String(port), '--daemon-workspace', ws],
  {
    stdio: ['ignore', 'pipe', 'pipe'],
    cwd: ws,
    env: {
      ...process.env,
      HOME: homeDir,
      XDG_CONFIG_HOME: homeDir,
      AUTOMATA_STATE_DIR: stateDir,
      AUTOMATA_PYTHON_PATH: resolvePython(),
    },
  },
);
let serverLog = '';
server.stdout.on('data', (d) => {
  serverLog += d;
});
server.stderr.on('data', (d) => {
  serverLog += d;
});
async function waitHealth() {
  for (let i = 0; i < 300; i++) {
    try {
      const res = await fetch(base + '/api/health');
      if (res.ok) return await res.json();
    } catch {}
    await new Promise((r) => setTimeout(r, 50));
  }
  throw new Error('daemon-backed service did not start: ' + serverLog);
}
async function post(body) {
  const res = await fetch(base + '/api/action', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'X-Automata-UI': '1' },
    body: JSON.stringify(body),
  });
  return await res.json();
}
let passed = 0;
const failures = [];
async function test(name, fn) {
  try {
    await fn();
    passed += 1;
    console.log('ok ' + passed + ' - ' + name);
  } catch (error) {
    failures.push({ name, error: error?.stack || String(error) });
    console.log('not ok - ' + name + ': ' + (error?.message || error));
  }
}
function assert(cond, msg) {
  if (!cond) throw new Error(msg || 'assertion failed');
}
async function showView(target, view) {
  await target.getByTestId(`view-tab-${view}`).click();
  await target.waitForFunction(
    (wanted) =>
      document
        .querySelector(`[data-testid="view-tab-${wanted}"]`)
        ?.getAttribute('aria-selected') === 'true',
    view,
  );
}

let browser;
try {
  const health = await waitHealth();
  assert(
    health.daemon && health.daemon.workspace === ws,
    'health reports daemon workspace: ' + JSON.stringify(health),
  );
  const daemonPid = health.daemon.pid;
  browser = await chromium.launch({
    headless: true,
    executablePath: process.env.CHROMIUM_PATH || chromium.executablePath(),
  });
  const context = await browser.newContext({ viewport: { width: 1280, height: 800 } });
  const page = await context.newPage();
  page.setDefaultTimeout(8000);
  const errors = [];
  page.on('console', (m) => {
    if (m.type() === 'error') errors.push(m.text());
  });
  page.on('pageerror', (e) => errors.push(e.message));
  await page.goto(base, { waitUntil: 'domcontentloaded' });
  await page.getByTestId('session-title').waitFor();

  await test('daemon-backed web opens with real automatad session', async () => {
    assert(await page.getByTestId('composer-input').isVisible(), 'composer visible');
    assert(await page.getByTestId('ui-document').isVisible(), 'shared document visible');
    assert(
      (await page.getByRole('tablist', { name: 'Session tabs' }).count()) === 1,
      'shared document tabs use daemon snapshot',
    );
    assert(
      (await page.getByTestId('ui-node-surface.scene').innerText()) ===
        'Embedded scene unavailable',
      'shared document fallback rendered',
    );
    assert(errors.length === 0, 'console errors: ' + errors.join('; '));
    await page.screenshot({ path: path.join(artifacts, 'daemon-showcase.png') });
  });

  const sessionId = await page.evaluate(
    async () => (await (await fetch('/api/state')).json()).session.id,
  );
  assert(sessionId.startsWith('sess_'), 'real daemon session id ' + sessionId);

  await test('prompt through Rust daemon runs kernel cell and projects final answer', async () => {
    await page.getByTestId('composer-input').fill('Compute through the real daemon');
    await page.getByTestId('composer-submit').click();
    await page.waitForFunction(
      () =>
        document
          .querySelector('[data-testid="status-pill"]')
          ?.textContent?.toLowerCase()
          .includes('complete'),
      null,
      { timeout: 15000 },
    );
    const text = await page.locator('.transcript').innerText();
    assert(text.includes('Compute through the real daemon'), 'user block');
    assert(text.includes('Fixture done'), 'final answer say projected');
    await showView(page, 'terminals');
    const terminalText = await page.getByTestId('terminals-view').innerText();
    assert(
      terminalText.includes('fixture ran'),
      'kernel stdout projected: ' + terminalText.slice(0, 400),
    );
    assert(terminalText.includes('42'), 'kernel result projected');
    const run = page.getByTestId('terminal-run-0');
    assert((await run.innerText()).toLowerCase().includes('ok'), 'terminal run done');
  });

  await test('rerun executes in real sandboxed kernel as new terminal run', async () => {
    await showView(page, 'terminals');
    await page.getByTestId('terminal-rerun-0').click();
    await page.waitForFunction(() => document.querySelectorAll('.terminal-run').length >= 2, null, {
      timeout: 15000,
    });
    await page.waitForFunction(
      () =>
        document
          .querySelector('[data-testid="status-pill"]')
          ?.textContent?.toLowerCase()
          .includes('complete'),
      null,
      { timeout: 15000 },
    );
    const run = page.getByTestId('terminal-run-1');
    assert((await run.innerText()).includes('rerun of cell 0'), 'rerun label');
    assert(
      (await run.innerText()).includes('fixture ran') || (await run.innerText()).includes('42'),
      'rerun output',
    );
  });

  await test('permission ask from real daemon can be approved in Web UI', async () => {
    await showView(page, 'conversation');
    await page.getByTestId('composer-input').fill('Write a file with permission');
    await page.getByTestId('composer-submit').click();
    await page.getByTestId('permission-approve-perm_1').waitFor({ timeout: 15000 });
    assert(
      (await page.locator('.transcript').innerText()).includes('fs.write'),
      'permission action visible',
    );
    await page.getByTestId('permission-approve-perm_1').click();
    await page.waitForFunction(
      () =>
        document
          .querySelector('[data-testid="status-pill"]')
          ?.textContent?.toLowerCase()
          .includes('complete'),
      null,
      { timeout: 15000 },
    );
    assert(
      fs.existsSync(path.join(ws, 'allowed.txt')),
      'approved daemon write created allowed.txt',
    );
    assert(
      (await page.locator('[data-testid="permission-perm_1"]').count()) === 0,
      'answered permission shows no result block',
    );
  });

  await test('daemon replay API reports identical folds for the session log', async () => {
    const result = await post({ type: 'replay' });
    assert(
      result.replay && result.replay.identical === true,
      'replay result: ' + JSON.stringify(result),
    );
    assert(result.replay.events >= 5, 'events recorded: ' + JSON.stringify(result.replay));
    const state = await (await fetch(base + '/api/state')).json();
    assert(state.style === 'loom', 'style still exposed');
    await page.screenshot({ path: path.join(artifacts, 'daemon-permission-complete.png') });
  });

  await test('daemon UI manages goal, attachments and session rename', async () => {
    await page.getByTestId('inspector-tab-goal').click();
    await page.getByTestId('goal-objective-input').fill('Parity on real daemon');
    await page.getByTestId('goal-set').click();
    await page.waitForFunction(() =>
      document
        .querySelector('[data-testid="goal-summary"]')
        ?.textContent?.includes('Parity on real daemon'),
    );
    assert(
      (await page.getByTestId('goal-status').innerText()).toLowerCase() === 'active',
      'daemon goal active',
    );
    await page.getByTestId('goal-pause').click();
    await page.waitForFunction(
      () =>
        document.querySelector('[data-testid="goal-status"]')?.textContent?.toLowerCase() ===
        'paused',
    );
    await page.getByTestId('goal-resume').click();
    await page.waitForFunction(
      () =>
        document.querySelector('[data-testid="goal-status"]')?.textContent?.toLowerCase() ===
        'active',
    );
    await page.getByTestId('goal-evidence-input').fill('daemon tests green');
    await page.getByTestId('goal-complete').click();
    await page.waitForFunction(
      () =>
        document.querySelector('[data-testid="goal-status"]')?.textContent?.toLowerCase() ===
        'complete',
    );
    await page.getByTestId('goal-clear').click();
    await page.waitForFunction(() => document.querySelector('[data-testid="goal-empty"]'));
    await page.getByTestId('attachment-file').setInputFiles({
      name: 'daemon-note.txt',
      mimeType: 'text/plain',
      buffer: Buffer.from('daemon attachment preview\n'),
    });
    await page.waitForFunction(() =>
      document.querySelector('[data-testid="composer-input"]')?.value.includes('@attachment:'),
    );
    await page.locator('[data-testid^="attachment-preview-"]').first().click();
    await page.getByTestId('attachment-preview').waitFor();
    assert(
      (await page.getByTestId('attachment-preview-content').innerText()).includes(
        'daemon attachment preview',
      ),
      'daemon attachment preview',
    );
    await page.getByTestId('attachment-preview-close').click();
    const activeTestId = await page
      .locator('.session-item.active')
      .first()
      .getAttribute('data-testid');
    const sessionId = activeTestId.replace('session-', '');
    await page.getByTestId(`session-rename-${sessionId}`).click();
    await page.getByTestId('rename-input').fill('Renamed on daemon');
    await page.getByTestId('rename-confirm').click();
    await page.waitForFunction(
      () =>
        document.querySelector('[data-testid="session-title"]')?.textContent ===
        'Renamed on daemon',
    );
    await page.locator('[data-testid^="attachment-remove-"]').first().click();
    await page.waitForFunction(
      () =>
        !document.querySelector('[data-testid="composer-input"]')?.value.includes('@attachment:'),
    );
  });

  await test('daemon UI queues while paused, rewinds and undoes', async () => {
    await page.getByTestId('topbar-pause').click();
    await page.waitForFunction(() =>
      document
        .querySelector('[data-testid="status-pill"]')
        ?.textContent?.toLowerCase()
        .includes('paused'),
    );
    await page.getByTestId('composer-input').fill('Queued on daemon');
    await page.getByTestId('composer-submit').click();
    await page.locator('.queue-item').waitFor();
    assert(
      (await page.locator('.queue-item').innerText()).includes('Queued on daemon'),
      'daemon queued prompt projected',
    );
    await page.screenshot({ path: path.join(artifacts, 'daemon-queue-paused.png') });
    await page.getByTestId('queue-clear').click();
    await page.waitForFunction(() => !document.querySelector('.queue-item'));
    await page.getByTestId('topbar-pause').click();
    await page.waitForFunction(
      () =>
        !(
          document.querySelector('[data-testid="status-pill"]')?.textContent?.toLowerCase() || ''
        ).includes('paused'),
    );
    await page.getByTestId('rewind-0').click();
    await page.getByTestId('rewind-dialog').waitFor();
    await page.getByTestId('rewind-confirm').click();
    await page.waitForFunction(() => document.querySelector('[data-testid="rewind-undo"]'));
    await page.getByTestId('rewind-undo').click();
    await page.waitForFunction(() => !document.querySelector('[data-testid="rewind-undo"]'));
    await page.screenshot({ path: path.join(artifacts, 'daemon-parity.png') });
  });

  await test('daemon E2E recorded no console or page errors', async () => {
    assert(errors.length === 0, 'console errors: ' + errors.join('; '));
  });

  await browser.close();
  browser = null;
  if (daemonPid) {
    try {
      process.kill(daemonPid);
    } catch {}
  }
  server.kill();
  fixture.server.close();
  fs.rmSync(ws, { recursive: true, force: true });
  fs.rmSync(stateDir, { recursive: true, force: true });
  fs.rmSync(homeDir, { recursive: true, force: true });
  console.log('\n' + passed + ' passed, ' + failures.length + ' failed');
  if (failures.length) {
    for (const f of failures) console.log('\n--- ' + f.name + ' ---\n' + f.error);
    process.exit(1);
  }
} catch (error) {
  if (browser) await browser.close().catch(() => {});
  server.kill();
  fixture.server.close();
  console.error(
    'daemon playwright setup failed:',
    error?.stack || error,
    '\nserver log:',
    serverLog,
  );
  process.exit(1);
}
