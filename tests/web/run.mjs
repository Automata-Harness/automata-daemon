import { chromium } from 'playwright';
import { spawn } from 'node:child_process';
import net from 'node:net';
import { mkdirSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import path from 'node:path';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');
const target = process.env.AUTOMATA_TARGET_DIR || path.join(root, 'target');
const artifacts = path.join(root, 'tests/web/artifacts');
mkdirSync(artifacts, { recursive: true });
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
const port = await freePort();
const base = `http://127.0.0.1:${port}`;
const server = spawn(
  path.join(target, 'debug/automata-web'),
  ['--port', String(port), '--step-ms', '150'],
  { stdio: ['ignore', 'pipe', 'pipe'] },
);
let serverLog = '';
let serverExited = false;
server.on('exit', () => {
  serverExited = true;
});
process.on('exit', () => {
  if (!serverExited) server.kill();
});
server.stdout.on('data', (d) => {
  serverLog += d;
});
server.stderr.on('data', (d) => {
  serverLog += d;
});

async function waitHealth() {
  for (let i = 0; i < 100; i++) {
    try {
      if (serverExited) throw new Error(`server exited: ${serverLog}`);
      const response = await fetch(`${base}/api/health`);
      if (response.ok) return;
    } catch {}
    await new Promise((r) => setTimeout(r, 50));
  }
  throw new Error(`server did not start: ${serverLog}`);
}

let passed = 0;
const failures = [];
async function test(name, fn) {
  try {
    await fn();
    passed += 1;
    console.log(`ok ${passed} - ${name}`);
  } catch (error) {
    failures.push({ name, error: error?.stack || String(error) });
    console.log(`not ok - ${name}: ${error?.message || error}`);
  }
}
function assert(condition, message) {
  if (!condition) throw new Error(message || 'assertion failed');
}

async function reset(scenario = 'showcase') {
  const response = await fetch(`${base}/api/action`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'X-Automata-UI': '1' },
    body: JSON.stringify({ type: 'reset', scenario }),
  });
  const body = await response.text();
  assert(response.ok, `reset ${scenario} failed: ${response.status}: ${body}`);
}

async function fresh(scenario = 'showcase', width = 1280, height = 800) {
  await reset(scenario);
  await page.setViewportSize({ width, height });
  await page.reload({ waitUntil: 'domcontentloaded' });
  await page.getByTestId('session-title').waitFor();
}

await waitHealth();
const browser = await chromium.launch({
  headless: true,
  executablePath: process.env.CHROMIUM_PATH || chromium.executablePath(),
});
const context = await browser.newContext({ viewport: { width: 1280, height: 800 } });
const page = await context.newPage();
page.setDefaultTimeout(6000);
const consoleErrors = [];
page.on('console', (msg) => {
  if (msg.type() === 'error') consoleErrors.push(msg.text());
});
page.on('pageerror', (error) => consoleErrors.push(error.message));
await page.goto(base, { waitUntil: 'domcontentloaded' });

await test('showcase opens with title, sessions, transcript and inspector', async () => {
  await fresh('showcase');
  await page.getByTestId('session-title').waitFor();
  assert((await page.title()) === 'Automata', 'document title');
  assert(
    (await page.getByTestId('session-title').innerText()) === 'Fix streamed parser',
    'session title',
  );
  await page.getByTestId('cell-4').waitFor();
  assert(await page.getByTestId('say-math').isVisible(), 'math block visible');
  assert(
    (await page.getByTestId('status-pill').innerText()).toLowerCase().includes('complete'),
    'status complete',
  );
  assert((await page.locator('.session-item').count()) === 5, 'five sessions');
  assert(await page.getByTestId('inspector').isVisible(), 'inspector visible');
  assert(
    (await page.locator('.topbar-brand').innerText()).toLowerCase().includes('automata'),
    'brand',
  );
  assert(consoleErrors.length === 0, `console errors: ${consoleErrors.join('; ')}`);
  await page.screenshot({ path: path.join(artifacts, 'desktop-showcase.png') });
});

await test('shared UI document renders tabs, hover, fallback and capability report', async () => {
  await fresh('showcase');
  const region = page.getByTestId('ui-document');
  await region.waitFor();
  assert(await region.isVisible(), 'shared document region visible');
  assert((await region.getAttribute('data-surface')) === 'web', 'web surface');
  assert((await region.getAttribute('data-schema-version')) === '1', 'schema version');
  assert((await region.getAttribute('data-fallback-count')) === '1', 'one fallback');
  const tablist = page.getByRole('tablist', { name: 'Session tabs' });
  assert(await tablist.isVisible(), 'accessible tablist');
  assert((await region.getByRole('tab').count()) === 5, 'five session tabs');
  const activeTab = page.getByTestId('ui-tab-sess_parser');
  assert((await activeTab.getAttribute('aria-selected')) === 'true', 'active tab selected');
  assert((await activeTab.innerText()) === 'Fix streamed parser', 'active tab label');
  const hover = page.getByTestId('ui-node-session_tab_hover');
  assert((await hover.getAttribute('role')) === 'tooltip', 'hover role');
  assert(
    (await hover.innerText()).includes('Fix streamed parser - complete'),
    'hover bound to active session: ' + (await hover.innerText()),
  );
  const fallback = page.getByTestId('ui-node-surface.scene');
  assert(
    (await fallback.innerText()) === 'Embedded scene unavailable',
    'unsupported scene fallback',
  );
  const caps = await page.getByTestId('ui-document-capabilities').textContent();
  assert(caps.includes('"surface":"web"'), 'capability surface: ' + caps);
  assert(caps.includes('"unsupported":["scene-ref"]'), 'capability unsupported: ' + caps);
  await page.screenshot({ path: path.join(artifacts, 'ui-document.png') });
});

await test('shared UI document tabs and actions work by keyboard', async () => {
  await fresh('showcase');
  const newButton = page.getByTestId('ui-node-session_tabs.new');
  assert((await newButton.getAttribute('aria-label')) === 'New session', 'new session label');
  await newButton.focus();
  assert(await newButton.evaluate((el) => el === document.activeElement), 'new session focused');
  await page.keyboard.press('Enter');
  await page.waitForFunction(() => document.querySelectorAll('.ui-tab').length === 6);
  assert(
    (await page.getByTestId('ui-document').getByRole('tab').count()) === 6,
    'keyboard created tab',
  );
  await page.getByTestId('ui-tab-sess_review').focus();
  await page.keyboard.press('Enter');
  await page.waitForFunction(
    () =>
      document
        .querySelector('[data-testid="ui-tab-sess_review"]')
        ?.getAttribute('aria-selected') === 'true',
  );
  assert(
    (await page.getByTestId('session-title').innerText()) === 'Review parser patch',
    'keyboard selected session',
  );
});

await test('document_override scenario patches the shared UI document output', async () => {
  await fresh('document_override');
  assert(
    (await page.getByTestId('ui-node-override.banner').innerText()) === 'Document override active',
    'override banner rendered',
  );
  assert(
    (await page.getByTestId('ui-node-session_tabs.new').innerText()) === 'New override session',
    'override button text',
  );
  assert(
    (await page.getByTestId('ui-document').getByRole('tab').count()) === 2,
    'override take limit',
  );
  assert(
    (await page.getByTestId('ui-node-surface.scene').innerText()) === 'Scene override fallback',
    'override fallback text',
  );
  await page.screenshot({ path: path.join(artifacts, 'ui-document-override.png') });
  await fresh('showcase');
});

await test('plugin control document patches appear in the shared snapshot', async () => {
  await fresh('showcase');
  const apply = await fetch(`${base}/api/action`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'X-Automata-UI': '1' },
    body: JSON.stringify({
      type: 'plugin_control',
      plugin: 'ui-panels',
      action: { type: 'apply', style: 'folio', theme: 'ayu-light' },
    }),
  });
  const applied = await apply.json();
  assert(apply.ok, `plugin_control apply failed: ${apply.status}`);
  assert(applied.plugin_control.applied.style === 'folio', 'plugin document style patch');
  assert(applied.plugin_control.applied.theme === 'ayu-light', 'plugin document theme patch');
  assert(applied.ui_document.schema_version === 1, 'shared document remains in snapshot');
  const restore = await fetch(`${base}/api/action`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'X-Automata-UI': '1' },
    body: JSON.stringify({
      type: 'plugin_control',
      plugin: 'ui-panels',
      action: { type: 'apply', style: 'loom', theme: 'ayu-dark' },
    }),
  });
  assert(restore.ok, 'restore plugin document state');
});

await test('plugin commands run from slash, palette and keybinding with validated effects', async () => {
  await fresh('showcase');
  const input = page.getByTestId('composer-input');
  await input.fill('/status');
  await input.press('Enter');
  await page.getByTestId('notice-toast').waitFor();
  assert(
    (await page.getByTestId('notice-toast').innerText()).includes('Go ui-panels plugin active'),
    'slash command notify effect: ' + (await page.getByTestId('notice-toast').innerText()),
  );
  await page.getByTestId('topbar-palette').click();
  await page.getByTestId('command-palette').waitFor();
  await page.getByTestId('palette-input').fill('Show Go plugin status');
  const paletteCommand = page.getByTestId('palette-item-ui-panels.status');
  await paletteCommand.waitFor();
  await paletteCommand.click();
  await page.getByTestId('notice-toast').waitFor();
  await page.evaluate(() => {
    const input = document.querySelector('[data-testid="composer-input"]');
    input?.focus();
  });
  await page.keyboard.press('Alt+y');
  await page.waitForFunction(
    () =>
      document
        .querySelector('[data-testid="notice-toast"]')
        ?.textContent?.includes('Go ui-panels plugin active') === true,
  );
});

await test('automation inspector manages durable automation rows', async () => {
  const created = await fetch(`${base}/api/action`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'X-Automata-UI': '1' },
    body: JSON.stringify({
      type: 'automation_create',
      now_ms: 5000,
      automation: {
        id: 'ui-auto',
        name: 'UI automation',
        trigger: { type: 'manual' },
        action: { type: 'host_effect', effect: { type: 'notify', text: 'ui automation ran' } },
        created_ms: 5000,
      },
    }),
  });
  assert(created.ok, `automation create failed: ${created.status}`);
  await fresh('showcase');
  await page.getByTestId('inspector-tab-automations').click();
  await page.getByTestId('automation-ui-auto').waitFor();
  await page.getByTestId('automation-run-ui-auto').click();
  await page.waitForFunction(
    () =>
      document
        .querySelector('[data-testid="automation-ui-auto"]')
        ?.textContent?.includes('last=succeeded') === true,
  );
  await page.getByTestId('automation-toggle-ui-auto').click();
  await page.waitForFunction(
    () =>
      document
        .querySelector('[data-testid="automation-ui-auto"]')
        ?.textContent?.includes('disabled') === true,
  );
  await page.getByTestId('automation-toggle-ui-auto').click();
  await page.waitForFunction(
    () =>
      document
        .querySelector('[data-testid="automation-ui-auto"]')
        ?.textContent?.includes('enabled') === true,
  );
  await fetch(`${base}/api/action`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'X-Automata-UI': '1' },
    body: JSON.stringify({ type: 'automation_delete', id: 'ui-auto' }),
  });
});

await test('hostile plugin document fails closed while host permission controls stay operable', async () => {
  await fresh('hostile_document');
  const error = page.getByTestId('ui-document-error');
  await error.waitFor();
  assert(
    (await error.getAttribute('data-error-code')) === 'document.protected_region',
    'protected region diagnostic: ' + (await error.innerText()),
  );
  await page.getByTestId('permission-approve-perm_demo').click();
  await page.waitForFunction(() =>
    document
      .querySelector('[data-testid="permission-perm_demo"]')
      ?.textContent?.includes('Permission approved'),
  );
  assert(
    (await page.getByTestId('status-pill').innerText()).toLowerCase().includes('complete'),
    'host permission approval applied under hostile document',
  );
});

await test('no page overflow and math fits at desktop/tablet/narrow widths', async () => {
  for (const width of [1440, 1280, 1024, 768, 500, 390]) {
    await page.setViewportSize({ width, height: width <= 500 ? 844 : 800 });
    await page.reload({ waitUntil: 'domcontentloaded' });
    await page.getByTestId('session-title').waitFor();
    const metrics = await page.evaluate(() => {
      const math = document.querySelector('.math-block');
      return {
        innerWidth,
        scrollWidth: document.documentElement.scrollWidth,
        mathScroll: math ? math.scrollWidth : 0,
        mathClient: math ? math.clientWidth : 0,
      };
    });
    assert(
      metrics.scrollWidth <= metrics.innerWidth,
      `page overflow at ${width}: ${JSON.stringify(metrics)}`,
    );
    assert(
      metrics.mathScroll <= metrics.mathClient + 1,
      `math overflow at ${width}: ${JSON.stringify(metrics)}`,
    );
  }
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.reload({ waitUntil: 'domcontentloaded' });
  await page.getByTestId('session-title').waitFor();
});

await test('thought disclosure expands and collapses', async () => {
  await fresh('showcase');
  const thought = page.getByTestId('thought-thought-1');
  await thought.click();
  await page.locator('.thought-body').waitFor();
  assert(
    (await page.locator('.thought-body').innerText()).includes('finished block'),
    'thought body',
  );
  assert(await page.locator('.thought-warning').isVisible(), 'warning visible');
  await thought.click();
  assert((await page.locator('.thought-body').count()) === 0, 'thought body closed');
});

await test('traceback disclosure toggles', async () => {
  await fresh('showcase');
  await page.getByTestId('traceback-toggle-2').click();
  await page.getByTestId('traceback-2').waitFor();
  assert(
    (await page.getByTestId('traceback-2').innerText()).includes('AssertionError'),
    'traceback text',
  );
  await page.getByTestId('traceback-toggle-2').click();
  assert((await page.getByTestId('traceback-2').count()) === 0, 'traceback collapsed');
});

await test('artifact drawer opens for first and second artifact and closes by button/Escape', async () => {
  await fresh('showcase');
  await page.getByTestId('artifact-0').click();
  await page.getByTestId('artifact-dialog').waitFor();
  assert(
    (await page.getByTestId('artifact-dialog').innerText()).includes('patch.diff'),
    'artifact title',
  );
  assert(
    (await page.getByTestId('artifact-content').innerText()).includes('src/stream/parser.py'),
    'artifact content',
  );
  await page.getByTestId('artifact-close').click();
  assert((await page.getByTestId('artifact-dialog').count()) === 0, 'artifact closed');
  await page.getByTestId('artifact-1').click();
  await page.getByTestId('artifact-dialog').waitFor();
  assert(
    (await page.getByTestId('artifact-content').innerText()).includes('14 passed'),
    'second artifact',
  );
  await page.keyboard.press('Escape');
  assert((await page.getByTestId('artifact-dialog').count()) === 0, 'artifact closed by Escape');
});

await test('rerun appends a new cell with rerun label', async () => {
  await fresh('showcase');
  await page.getByTestId('cell-rerun-0').click();
  await page.getByTestId('cell-5').waitFor();
  assert((await page.getByTestId('cell-5').innerText()).includes('rerun of cell 0'), 'rerun label');
  assert((await page.getByTestId('cell-5').innerText()).includes('cell 5'), 'cell number');
});

await test('style switch updates root style, theme and layout', async () => {
  await fresh('showcase');
  await page.getByTestId('style-select').selectOption('folio');
  await page.waitForFunction(() => document.documentElement.dataset.style === 'folio');
  assert(
    (await page.evaluate(() => document.documentElement.dataset.theme)) === 'paper',
    'folio theme',
  );
  assert(
    await page.evaluate(
      () => getComputedStyle(document.body).backgroundColor !== 'rgb(13, 16, 23)',
    ),
    'background changed',
  );
  await page.screenshot({ path: path.join(artifacts, 'desktop-folio.png') });
  await page.getByTestId('style-select').selectOption('signal');
  await page.waitForFunction(() => document.documentElement.dataset.style === 'signal');
  assert(
    (await page.evaluate(() => document.documentElement.dataset.theme)) === 'signal',
    'signal theme',
  );
  await page.getByTestId('style-select').selectOption('loom');
  await page.waitForFunction(() => document.documentElement.dataset.style === 'loom');
});

await test('inspector tabs switch content', async () => {
  await fresh('showcase');
  await page.getByTestId('inspector-tab-repl').click();
  assert(
    (await page.locator('.inspector-panel').innerText()).toLowerCase().includes('executions'),
    'repl panel',
  );
  await page.getByTestId('inspector-tab-run').click();
  assert(
    (await page.locator('.inspector-panel').innerText())
      .toLowerCase()
      .includes('run · deepseek-flash'),
    'run panel',
  );
  await page.getByTestId('inspector-tab-plugins').click();
  assert(
    (await page.locator('.inspector-panel').innerText()).toLowerCase().includes('go ui plugins'),
    'plugins panel',
  );
  const pluginText = await page.getByTestId('plugin-pane').innerText();
  assert(
    pluginText.includes('Go UI plugin') && pluginText.includes('Plugin card block'),
    'Go plugin pane consumed: ' + pluginText,
  );
  await page.getByTestId('inspector-tab-context').click();
  assert(
    (await page.locator('.inspector-panel').innerText()).toLowerCase().includes('context window'),
    'context panel',
  );
  await page.getByTestId('inspector-close').click();
  assert(!(await page.getByTestId('inspector').isVisible()), 'inspector closed');
  await page.getByTestId('topbar-inspector').click();
  assert(await page.getByTestId('inspector').isVisible(), 'inspector reopened');
});

await test('command palette opens, filters, runs and closes with keyboard', async () => {
  await fresh('showcase');
  await page.getByTestId('topbar-palette').click();
  await page.getByTestId('command-palette').waitFor();
  assert(
    await page.getByTestId('palette-input').evaluate((el) => el === document.activeElement),
    'palette input focused',
  );
  await page.getByTestId('palette-input').fill('folio');
  await page.getByTestId('palette-item-style:folio').waitFor();
  await page.keyboard.press('Enter');
  await page.waitForFunction(() => document.documentElement.dataset.style === 'folio');
  await page.keyboard.press('Control+k');
  await page.getByTestId('command-palette').waitFor();
  await page.keyboard.press('Escape');
  assert((await page.getByTestId('command-palette').count()) === 0, 'palette closed');
  await fetch(`${base}/api/action`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'X-Automata-UI': '1' },
    body: JSON.stringify({ type: 'set_style', style: 'loom' }),
  });
  await page.waitForFunction(() => document.documentElement.dataset.style === 'loom');
});

await test('help dialog opens from button, close button and Escape/F1', async () => {
  await fresh('showcase');
  await page.getByTestId('topbar-help').click();
  await page.getByTestId('help-dialog').waitFor();
  assert(
    (await page.getByTestId('help-dialog').innerText()).includes('Keyboard shortcuts'),
    'help content',
  );
  await page.getByTestId('help-close').click();
  assert((await page.getByTestId('help-dialog').count()) === 0, 'help closed button');
  await page.keyboard.press('F1');
  await page.getByTestId('help-dialog').waitFor();
  await page.keyboard.press('Escape');
  assert((await page.getByTestId('help-dialog').count()) === 0, 'help closed Escape');
});

await test('session select/new session and permission approve', async () => {
  await fresh('showcase');
  await page.getByTestId('session-sess_review').click();
  await page.waitForFunction(
    () =>
      document.querySelector('[data-testid="session-title"]')?.textContent ===
      'Review parser patch',
  );
  await page.getByTestId('permission-perm_review').waitFor();
  await page.getByTestId('permission-approve-perm_review').click();
  await page.waitForFunction(() =>
    document
      .querySelector('[data-testid="permission-perm_review"]')
      ?.textContent?.includes('Permission approved'),
  );
  assert(
    (await page.getByTestId('status-pill').innerText()).toLowerCase().includes('complete'),
    'complete after approve',
  );
  await page.getByTestId('new-session').click();
  await page.waitForFunction(() =>
    (document.querySelector('[data-testid="session-title"]')?.textContent || '').includes(
      'New session',
    ),
  );
  assert(await page.getByTestId('composer-input').isEnabled(), 'composer enabled in new session');
});

await test('permission deny scenario records refusal and keeps server honest', async () => {
  await reset('permission');
  await page.waitForFunction(
    () =>
      document.querySelector('[data-testid="session-title"]')?.textContent ===
      'Review parser patch',
  );
  await page.getByTestId('permission-deny-perm_demo').click();
  await page.waitForFunction(() =>
    document
      .querySelector('[data-testid="permission-perm_demo"]')
      ?.textContent?.includes('Permission denied'),
  );
  await page.getByTestId('traceback-toggle-0').click();
  assert(
    (await page.getByTestId('traceback-0').innerText()).includes('permission.denied'),
    'denied cell',
  );
  assert(
    (await page.getByTestId('status-pill').innerText()).toLowerCase().includes('complete'),
    'complete after deny',
  );
});

await test('prompt streams thought, cell and answer; Enter submits; stop cancels', async () => {
  await reset('empty');
  await page.waitForFunction(
    () => document.querySelector('[data-testid="session-title"]')?.textContent === 'New session',
  );
  await page.getByTestId('composer-input').fill('Compute a cell now');
  await page.getByTestId('composer-submit').click();
  await page.waitForFunction(
    () =>
      document
        .querySelector('[data-testid="status-pill"]')
        ?.textContent?.toLowerCase()
        .includes('complete'),
    null,
    { timeout: 8000 },
  );
  const text = await page.locator('.transcript').innerText();
  assert(text.includes('Compute a cell now'), 'user block');
  assert(text.includes('computed 42'), 'cell output');
  assert(text.includes('Live check'), 'final answer');
  await page.getByTestId('composer-input').fill('Compute again');
  await page.getByTestId('composer-input').press('Enter');
  await page.waitForFunction(
    () => document.querySelectorAll('[data-testid^="cell-"]').length >= 2,
    null,
    { timeout: 8000 },
  );
  await page.waitForFunction(
    () =>
      document
        .querySelector('[data-testid="status-pill"]')
        ?.textContent?.toLowerCase()
        .includes('complete'),
    null,
    { timeout: 8000 },
  );
  await page.evaluate(() => new Promise((resolve) => requestAnimationFrame(() => resolve())));
  await page.getByTestId('composer-input').fill('Another probe');
  await page.getByTestId('composer-submit').click();
  await page.getByTestId('topbar-stop').waitFor({ state: 'visible', timeout: 12000 });
  await page.waitForFunction(
    () =>
      document
        .querySelector('[data-testid="cell-2"]')
        ?.textContent?.toLowerCase()
        .includes('running'),
    null,
    { timeout: 5000 },
  );
  await page.getByTestId('topbar-stop').click({ force: true });
  await page.waitForFunction(
    () =>
      document
        .querySelector('[data-testid="status-pill"]')
        ?.textContent?.toLowerCase()
        .includes('stopped'),
    null,
    { timeout: 5000 },
  );
  assert((await page.locator('.cell-cancelled').count()) >= 1, 'cancelled cell visible');
});

await test('oversized prompt keeps draft and shows dismissible error banner', async () => {
  await reset('empty');
  await page.waitForFunction(
    () => document.querySelector('[data-testid="session-title"]')?.textContent === 'New session',
  );
  const long = 'a'.repeat(20005);
  await page.getByTestId('composer-input').fill(long);
  await page.getByTestId('composer-submit').click();
  await page.getByTestId('error-banner').waitFor();
  assert((await page.getByTestId('error-banner').innerText()).includes('exceed'), 'error message');
  assert(
    (await page.getByTestId('composer-input').inputValue()).length === 20005,
    'draft retained',
  );
  await page.getByTestId('error-dismiss').click();
  assert((await page.getByTestId('error-banner').count()) === 0, 'error dismissed');
});

await test('effort selector updates backend state', async () => {
  await reset('empty');
  await page.waitForFunction(
    () => document.querySelector('[data-testid="session-title"]')?.textContent === 'New session',
  );
  await page.getByTestId('effort-select').selectOption('high');
  await page.waitForFunction(
    () => document.querySelector('[data-testid="effort-select"]')?.value === 'high',
  );
  const state = await (await fetch(`${base}/api/state`)).json();
  assert(state.effort.level === 'high', 'effort persisted');
});

await test('mobile 390 overlays: sidebar and inspector open/close with backdrop/Escape', async () => {
  await fresh('showcase', 390, 844);
  assert(
    !(await page.getByTestId('session-sidebar').isVisible()),
    'sidebar closed by default on phone',
  );
  await page.getByTestId('topbar-menu').click();
  assert(await page.getByTestId('session-sidebar').isVisible(), 'sidebar opens');
  await page.locator('.side-backdrop').click({ position: { x: 360, y: 200 } });
  assert(!(await page.getByTestId('session-sidebar').isVisible()), 'sidebar closes with backdrop');
  await page.getByTestId('topbar-menu').click();
  await page.keyboard.press('Escape');
  assert(!(await page.getByTestId('session-sidebar').isVisible()), 'sidebar closes with Escape');
  await page.getByTestId('topbar-inspector').click();
  assert(await page.getByTestId('inspector').isVisible(), 'inspector opens');
  await page.getByTestId('inspector-close').click();
  assert(!(await page.getByTestId('inspector').isVisible()), 'inspector closes');
  const metrics = await page.evaluate(() => ({
    sw: document.documentElement.scrollWidth,
    iw: innerWidth,
    math: (() => {
      const m = document.querySelector('.math-block');
      return m ? { sw: m.scrollWidth, cw: m.clientWidth } : { sw: 0, cw: 0 };
    })(),
  }));
  assert(metrics.sw <= metrics.iw, `phone page overflow ${JSON.stringify(metrics)}`);
  assert(metrics.math.sw <= metrics.math.cw + 1, `phone math overflow ${JSON.stringify(metrics)}`);
  await page.screenshot({ path: path.join(artifacts, 'phone-390.png') });
});

await test('long 96-cell scenario stays navigable', async () => {
  await fresh('long', 1280, 800);
  await page.getByTestId('cell-95').waitFor();
  const count = await page.locator('article.cell').count();
  assert(count === 96, `expected 96 cells, got ${count}`);
  await page.getByTestId('transcript-scroll').evaluate((el) => {
    el.scrollTop = 0;
  });
  assert(await page.getByTestId('cell-0').isVisible(), 'first cell visible after scroll');
  await page.screenshot({ path: path.join(artifacts, 'long-session.png') });
  await reset('showcase');
});

await test('security headers, marker and origin guards', async () => {
  const health = await fetch(`${base}/api/health`);
  assert(health.headers.get('cache-control') === 'no-store', 'health no-store');
  assert(health.headers.get('x-content-type-options') === 'nosniff', 'nosniff');
  assert(health.headers.get('access-control-allow-origin') === null, 'no CORS');
  const index = await fetch(`${base}/`);
  assert(
    (index.headers.get('content-security-policy') || '').includes("default-src 'self'"),
    'CSP',
  );
  const missing = await fetch(`${base}/api/action`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ type: 'refresh' }),
  });
  assert(missing.status === 403, `missing marker status ${missing.status}`);
  const foreign = await fetch(`${base}/api/action`, {
    method: 'POST',
    headers: {
      'Content-Type': 'application/json',
      'X-Automata-UI': '1',
      Origin: 'https://evil.example',
    },
    body: JSON.stringify({ type: 'refresh' }),
  });
  assert(foreign.status === 403, `foreign origin status ${foreign.status}`);
  const crossSite = await fetch(`${base}/api/action`, {
    method: 'POST',
    headers: {
      'Content-Type': 'application/json',
      'X-Automata-UI': '1',
      'Sec-Fetch-Site': 'cross-site',
    },
    body: JSON.stringify({ type: 'refresh' }),
  });
  assert(crossSite.status === 403, `cross-site status ${crossSite.status}`);
});

await browser.close();
server.kill();
console.log(`\n${passed} passed, ${failures.length} failed`);
if (failures.length) {
  for (const failure of failures) console.log(`\n--- ${failure.name} ---\n${failure.error}`);
  process.exit(1);
}
