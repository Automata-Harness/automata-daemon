import { chromium } from 'playwright';
import { execFileSync, spawn } from 'node:child_process';
import net from 'node:net';
import { mkdirSync, writeFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import path from 'node:path';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');
const target = process.env.AUTOMATA_TARGET_DIR || path.join(root, 'target');
const artifacts = path.join(root, 'tests/web/artifacts');
mkdirSync(artifacts, { recursive: true });
const workdir = path.join(artifacts, 'workspace');
mkdirSync(workdir, { recursive: true });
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
  { stdio: ['ignore', 'pipe', 'pipe'], cwd: workdir },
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
let currentTest = '';
async function test(name, fn) {
  currentTest = name;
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
  if (msg.type() === 'error') consoleErrors.push(currentTest + ': ' + msg.text());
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
  await page.getByTestId('transcript-scroll').waitFor();
  assert(await page.getByTestId('say-math').isVisible(), 'math block visible');
  assert(await page.getByTestId('terminal-summary-card').isVisible(), 'terminal summary visible');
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
  await showView(page, 'terminals');
  await page.getByTestId('terminals-view').waitFor();
  await page.getByTestId('run-toggle-main-run-4').click();
  await page.getByTestId('run-body-main-run-4').waitFor();
  assert(await page.getByTestId('terminal-diff').isVisible(), 'diff semantic cell visible');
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
      plugin: 'automata-ui',
      action: { type: 'apply', style: 'pulse', theme: 'dracula' },
    }),
  });
  const applied = await apply.json();
  assert(apply.ok, `plugin_control apply failed: ${apply.status}`);
  assert(applied.plugin_control.applied.style === 'pulse', 'plugin document style patch');
  assert(applied.plugin_control.applied.theme === 'dracula', 'plugin document theme patch');
  assert(applied.ui_document.schema_version === 1, 'shared document remains in snapshot');
  const restore = await fetch(`${base}/api/action`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'X-Automata-UI': '1' },
    body: JSON.stringify({
      type: 'plugin_control',
      plugin: 'automata-ui',
      action: { type: 'apply', style: 'pulse', theme: 'signal' },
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
    (await page.getByTestId('notice-toast').innerText()).includes('automata-ui plugin active'),
    'slash command notify effect: ' + (await page.getByTestId('notice-toast').innerText()),
  );
  await page.getByTestId('topbar-palette').click();
  await page.getByTestId('command-palette').waitFor();
  await page.getByTestId('palette-input').fill('Show automata-ui status');
  const paletteCommand = page.getByTestId('palette-item-automata-ui.status');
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
        ?.textContent?.includes('automata-ui plugin active') === true,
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
  await page.waitForFunction(
    () => document.querySelector('[data-testid="permission-perm_demo"]') === null,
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

await test('terminal run disclosure toggles and error cells open by default', async () => {
  await fresh('showcase');
  await showView(page, 'terminals');
  await page.getByTestId('traceback-2').waitFor();
  assert(
    (await page.getByTestId('traceback-2').innerText()).includes('AssertionError'),
    'error traceback visible without expansion',
  );
  const toggle = page.getByTestId('run-toggle-main-run-1');
  assert((await toggle.getAttribute('aria-expanded')) === 'false', 'ok run starts collapsed');
  assert((await page.getByTestId('run-body-main-run-1').count()) === 0, 'run body hidden');
  await toggle.click();
  await page.getByTestId('run-body-main-run-1').waitFor();
  assert((await toggle.getAttribute('aria-expanded')) === 'true', 'run expanded');
  assert(
    (await page.getByTestId('run-body-main-run-1').innerText()).includes('commit_ready'),
    'expanded run shows code',
  );
  await page.getByTestId('cells-toggle-all').click();
  assert(
    (await toggle.getAttribute('aria-expanded')) === 'true',
    'expand all leaves open runs open',
  );
  await page.getByTestId('cells-toggle-all').click();
  assert(
    (await page.getByTestId('run-body-main-run-1').count()) === 0,
    'collapse all folds every run',
  );
});

await test('context show output renders automatically without a disclosure', async () => {
  await fresh('studio');
  const contextShow = page.getByTestId('show-context-show-markdown');
  await contextShow.waitFor();
  assert((await page.locator('details.show-context').count()) === 0, 'no closed show details');
  assert(
    (await page.getByTestId('show-show-markdown').innerText()).includes('Verification') ||
      (await contextShow.innerText()).includes('context'),
    'context show metadata rendered',
  );
  consoleErrors.splice(
    0,
    consoleErrors.length,
    ...consoleErrors.filter(
      (message) =>
        !(
          message.startsWith('context show output renders automatically without a disclosure:') &&
          message.includes('404 (Not Found)')
        ),
    ),
  );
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

await test('owner runs a live terminal command and sees output', async () => {
  await fresh('terminal');
  await showView(page, 'terminals');
  const before = await page.locator('.terminal-run').count();
  await page.getByTestId('terminal-input-main').fill("print('terminal web probe')");
  await page.getByTestId('terminal-run-main').click();
  await page.waitForFunction(
    (count) => document.querySelectorAll('.terminal-run').length > count,
    before,
    { timeout: 8000 },
  );
  await page.waitForFunction(
    () =>
      document.querySelector('[data-testid="terminal-main"]')?.textContent?.includes('live output'),
    null,
    { timeout: 8000 },
  );
  const text = await page.getByTestId('terminals-view').innerText();
  assert(text.includes('primary python'), 'terminal purpose visible');
  assert(text.includes('live output'), 'live terminal output visible');
});

await test('Pulse is the only built-in style and tinty themes repaint tokens and AST styles', async () => {
  await fresh('showcase');
  const styleOptions = await page.getByTestId('style-select').locator('option').allTextContents();
  assert(
    styleOptions.length === 1 && styleOptions[0] === 'Pulse',
    'Pulse is the only built-in style',
  );
  await page.getByTestId('theme-select').selectOption('dracula');
  await page.waitForFunction(() => document.documentElement.dataset.theme === 'dracula');
  assert(
    await page.evaluate(
      () =>
        getComputedStyle(document.documentElement).getPropertyValue('--bg').trim() === '#282a36',
    ),
    'dracula theme background applied',
  );
  assert(
    await page.evaluate(() => getComputedStyle(document.body).backgroundColor !== 'rgb(2, 2, 3)'),
    'background changed',
  );
  assert(
    await page.evaluate(() =>
      [...document.styleSheets].some((sheet) => {
        try {
          return [...sheet.cssRules].some((rule) =>
            (rule.cssText || '').includes('.tok-keyword_function'),
          );
        } catch {
          return false;
        }
      }),
    ),
    'AST syntax theme CSS present',
  );
  await page.screenshot({ path: path.join(artifacts, 'desktop-dracula.png') });
  await page.getByTestId('theme-select').selectOption('signal');
  await page.waitForFunction(() => document.documentElement.dataset.theme === 'signal');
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
    (await page.locator('.inspector-panel').innerText())
      .toLowerCase()
      .includes('automata ui plugins'),
    'plugins panel',
  );
  const pluginText = await page.getByTestId('plugin-pane').innerText();
  assert(
    pluginText.includes('Automata UI') && pluginText.includes('Plugin card block'),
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
  await page.getByTestId('palette-input').fill('pulse');
  await page.getByTestId('palette-item-style-pulse').waitFor();
  await page.keyboard.press('Enter');
  await page.waitForFunction(() => document.documentElement.dataset.style === 'pulse');
  await page.keyboard.press('Control+k');
  await page.getByTestId('command-palette').waitFor();
  await page.keyboard.press('Escape');
  assert((await page.getByTestId('command-palette').count()) === 0, 'palette closed');
  await fetch(`${base}/api/action`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'X-Automata-UI': '1' },
    body: JSON.stringify({ type: 'set_style', style: 'pulse' }),
  });
  await page.waitForFunction(() => document.documentElement.dataset.style === 'pulse');
  await page.evaluate(() => localStorage.removeItem('automata.style'));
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
  await page.waitForFunction(
    () => document.querySelector('[data-testid="permission-perm_review"]') === null,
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
  await page.waitForFunction(
    () => document.querySelector('[data-testid="permission-perm_demo"]') === null,
  );
  await showView(page, 'terminals');
  await page.getByTestId('traceback-0').waitFor();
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
  await showView(page, 'conversation');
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
  await showView(page, 'terminals');
  await page.getByTestId('run-toggle-main-run-1').click();
  await page.getByTestId('run-body-main-run-1').waitFor();
  const terminalText = await page.getByTestId('terminals-view').innerText();
  assert(terminalText.includes('computed 42'), 'cell output in terminal view');
  await page.getByTestId('composer-input').fill('Compute again');
  await page.getByTestId('composer-input').press('Enter');
  await page.waitForFunction(() => document.querySelectorAll('.terminal-run').length >= 2, null, {
    timeout: 8000,
  });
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
        .querySelector('[data-testid="terminal-run-2"]')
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
  assert(
    (await page.locator('.terminal-run[data-state="cancelled"]').count()) >= 1,
    'cancelled terminal run visible',
  );
});

await test('oversized prompt keeps draft and shows dismissible error banner', async () => {
  await fresh('empty');
  const errorsBeforeInvalidPrompt = consoleErrors.length;
  const long = 'a'.repeat(20005);
  await page.getByTestId('composer-input').fill(long);
  assert(
    (await page.getByTestId('composer-input').inputValue()).length === 20005,
    'long draft filled',
  );
  await page.getByTestId('composer-submit').click();
  await page.getByTestId('error-banner').waitFor({ timeout: 15000 });
  assert((await page.getByTestId('error-banner').innerText()).includes('exceed'), 'error message');
  assert(
    (await page.getByTestId('composer-input').inputValue()).length === 20005,
    'draft retained',
  );
  await page.getByTestId('error-dismiss').click();
  assert((await page.getByTestId('error-banner').count()) === 0, 'error dismissed');
  consoleErrors.splice(
    errorsBeforeInvalidPrompt,
    consoleErrors.length - errorsBeforeInvalidPrompt,
    ...consoleErrors
      .slice(errorsBeforeInvalidPrompt)
      .filter((message) => !message.includes('400 (Bad Request)')),
  );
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

await test('long 96-run terminal scenario stays navigable', async () => {
  await fresh('long', 1280, 800);
  await showView(page, 'terminals');
  await page.getByTestId('terminal-run-95').waitFor();
  const count = await page.locator('.terminal-run').count();
  assert(count === 96, 'expected 96 terminal runs, got ' + count);
  await page.locator('.view-wrap').evaluate((el) => {
    el.scrollTop = 0;
  });
  assert(
    await page.getByTestId('terminal-run-0').isVisible(),
    'first terminal run visible after scroll',
  );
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

await test('session management renames, deletes and closes tabs without losing sessions', async () => {
  await fresh('showcase');
  await page.getByTestId('session-rename-sess_parser').click();
  await page.getByTestId('rename-dialog').waitFor();
  assert(
    await page.getByTestId('rename-input').evaluate((el) => el === document.activeElement),
    'rename input focused',
  );
  await page.getByTestId('rename-input').fill('Parser renamed');
  await page.getByTestId('rename-confirm').click();
  await page.waitForFunction(
    () => document.querySelector('[data-testid="session-title"]')?.textContent === 'Parser renamed',
  );
  assert(
    (await page.getByTestId('session-sess_parser').innerText()).includes('Parser renamed'),
    'sidebar title updated',
  );
  await page.getByTestId('session-delete-sess_new').click();
  await page.getByTestId('delete-dialog').waitFor();
  await page.getByTestId('delete-cancel').click();
  assert((await page.locator('[data-testid="session-sess_new"]').count()) === 1, 'delete cancel');
  await page.getByTestId('session-delete-sess_new').click();
  await page.getByTestId('delete-confirm').click();
  await page.waitForFunction(() => !document.querySelector('[data-testid="session-sess_new"]'));
  assert((await page.locator('.session-item').count()) === 4, 'session deleted');
  await page.getByTestId('ui-tab-close-sess_audit').click();
  await page.waitForFunction(() => !document.querySelector('[data-testid="ui-tab-sess_audit"]'));
  assert((await page.locator('.session-item').count()) === 4, 'closing tab keeps session');
  await page.screenshot({ path: path.join(artifacts, 'sessions-renamed.png') });
  await reset('showcase');
});

await test('harness pause queues prompts with edit, clear, take and resume controls', async () => {
  await fresh('empty');
  await page.getByTestId('topbar-pause').click();
  await page.waitForFunction(() =>
    document
      .querySelector('[data-testid="status-pill"]')
      ?.textContent?.toLowerCase()
      .includes('paused'),
  );
  assert(
    (await page.getByTestId('composer-submit').innerText()).toLowerCase().includes('queue'),
    'busy submit becomes queue',
  );
  await page.getByTestId('composer-input').fill('Queued while paused');
  await page.getByTestId('composer-submit').click();
  await page.locator('.queue-item').waitFor();
  assert(
    (await page.locator('.queue-item').innerText()).includes('Queued while paused'),
    'queued text visible',
  );
  assert(
    (await page.getByTestId('queue-mode-toggle').innerText()).includes('Next round'),
    'queue mode defaults to next round',
  );
  await page.getByTestId('queue-mode-toggle').click();
  await page.waitForFunction(
    () =>
      document.querySelector('[data-testid="queue-mode-toggle"]')?.getAttribute('aria-pressed') ===
      'false',
  );
  assert(
    (await page.getByTestId('queue-mode-toggle').innerText()).includes('Next turn'),
    'queue mode toggled to next turn',
  );
  await page.getByTestId('queue-mode-toggle').click();
  await page.waitForFunction(
    () =>
      document.querySelector('[data-testid="queue-mode-toggle"]')?.getAttribute('aria-pressed') ===
      'true',
  );
  assert(
    (await page.getByTestId('queue-mode-toggle').innerText()).includes('Next round'),
    'queue mode toggled back to next round',
  );
  await page.screenshot({ path: path.join(artifacts, 'queue-paused.png') });
  const itemTestId = await page
    .locator('[data-testid^="queue-item-"]')
    .first()
    .getAttribute('data-testid');
  const queuedId = itemTestId.replace('queue-item-', '');
  await page.getByTestId(`queue-edit-${queuedId}`).click();
  await page.waitForFunction(
    () => document.querySelector('[data-testid="composer-input"]')?.value === 'Queued while paused',
  );
  assert((await page.locator('.queue-item').count()) === 0, 'edit removes queue item');
  await page.getByTestId('composer-submit').click();
  await page.locator('.queue-item').waitFor();
  await page.getByTestId('queue-clear').click();
  await page.waitForFunction(() => !document.querySelector('.queue-item'));
  await page.getByTestId('composer-input').fill('Take me');
  await page.getByTestId('composer-submit').click();
  await page.locator('.queue-item').waitFor();
  await page.getByTestId('queue-take').click();
  await page.waitForFunction(
    () => document.querySelector('[data-testid="composer-input"]')?.value === 'Take me',
  );
  await page.getByTestId('composer-submit').click();
  await page.locator('.queue-item').waitFor();
  await page.getByTestId('topbar-pause').click();
  await page.waitForFunction(() =>
    document.querySelector('.transcript')?.textContent?.includes('Take me'),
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
  await reset('showcase');
});

await test('rewind, undo rewind and fork use confirmed conversation boundaries', async () => {
  await fresh('showcase');
  await page.getByTestId('rewind-0').click();
  await page.getByTestId('rewind-dialog').waitFor();
  assert(
    (await page.getByTestId('rewind-dialog').innerText()).includes('The streamed parser'),
    'rewind preview names the message',
  );
  await page.screenshot({ path: path.join(artifacts, 'rewind-dialog.png') });
  await page.getByTestId('rewind-confirm').click();
  await page.getByTestId('rewind-undo').waitFor({ timeout: 10000 });
  await page.waitForFunction(() =>
    document
      .querySelector('[data-testid="block-note"]')
      ?.textContent?.includes('Conversation rewound to message 0'),
  );
  assert(await page.getByTestId('rewind-undo').isVisible(), 'undo rewind button shown');
  await showView(page, 'terminals');
  assert((await page.locator('.terminal-run').count()) === 0, 'later terminal runs hidden');
  await showView(page, 'conversation');
  await page.getByTestId('rewind-undo').click();
  await page.waitForFunction(() => !document.querySelector('[data-testid="rewind-undo"]'));
  await showView(page, 'terminals');
  await page.getByTestId('terminal-run-4').waitFor();
  assert((await page.locator('.terminal-run').count()) === 5, 'rewind undo restores terminal runs');
  await showView(page, 'conversation');
  await page.getByTestId('rewind-0').click();
  await page.getByTestId('rewind-dialog').waitFor();
  await page.getByTestId('rewind-fork-confirm').click();
  await page.waitForFunction(() =>
    document.querySelector('[data-testid="session-title"]')?.textContent?.includes('(fork)'),
  );
  assert((await page.locator('.session-item').count()) === 6, 'fork creates a session');
  await reset('showcase');
});

await test('goal panel sets, pauses, completes and clears the durable goal', async () => {
  await fresh('showcase');
  await page.getByTestId('inspector-tab-goal').click();
  await page.getByTestId('goal-panel').waitFor();
  await page.getByTestId('goal-empty').waitFor();
  await page.getByTestId('goal-objective-input').fill('Ship SW-04');
  await page.getByTestId('goal-tokens-input').fill('500');
  await page.getByTestId('goal-turns-input').fill('8');
  await page.getByTestId('goal-set').click();
  await page.getByTestId('goal-summary').waitFor();
  assert((await page.getByTestId('goal-summary').innerText()).includes('Ship SW-04'));
  assert(
    (await page.getByTestId('goal-status').innerText()).toLowerCase() === 'active',
    'goal active',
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
  await page.getByTestId('goal-evidence-input').fill('targeted tests green');
  await page.getByTestId('goal-complete').click();
  await page.waitForFunction(
    () =>
      document.querySelector('[data-testid="goal-status"]')?.textContent?.toLowerCase() ===
      'complete',
  );
  assert(
    (await page.getByTestId('goal-summary').innerText()).includes('targeted tests green'),
    'goal evidence visible',
  );
  await page.screenshot({ path: path.join(artifacts, 'goal-complete.png') });
  await page.getByTestId('goal-clear').click();
  await page.waitForFunction(() => document.querySelector('[data-testid="goal-empty"]'));
  await page.getByTestId('composer-input').fill('/goal --tokens 200 --turns 4 finish docs');
  await page.getByTestId('composer-submit').click();
  await page.waitForFunction(
    () =>
      document.querySelector('[data-testid="goal-status"]')?.textContent?.toLowerCase() ===
      'active',
  );
  assert(
    (await page.getByTestId('goal-summary').innerText()).includes('finish docs'),
    'slash goal sets goal',
  );
  await reset('showcase');
});

await test('attachments upload, preview, list and remove with daemon store actions', async () => {
  await fresh('showcase');
  await page.getByTestId('attachment-file').setInputFiles({
    name: 'note.txt',
    mimeType: 'text/plain',
    buffer: Buffer.from('hello attachment\nsecond line\n'),
  });
  await page.waitForFunction(() =>
    document.querySelector('[data-testid="composer-input"]')?.value.includes('@attachment:'),
  );
  assert(
    (await page.getByTestId('composer-input').inputValue()).includes('(note.txt)'),
    'attachment mention includes name',
  );
  const previewButton = page.locator('[data-testid^="attachment-preview-"]').first();
  const previewTestId = await previewButton.getAttribute('data-testid');
  const attachmentId = previewTestId.replace('attachment-preview-', '');
  await previewButton.click();
  await page.getByTestId('attachment-preview').waitFor();
  assert(
    (await page.getByTestId('attachment-preview-content').innerText()).includes('hello attachment'),
    'attachment preview content',
  );
  await page.screenshot({ path: path.join(artifacts, 'attachment-preview.png') });
  await page.getByTestId('attachment-preview-close').click();
  await page.getByTestId('composer-attachments').click();
  await page.getByTestId('attachments-dialog').waitFor();
  await page.getByTestId(`attachment-item-${attachmentId}`).waitFor();
  await page.screenshot({ path: path.join(artifacts, 'attachments-dialog.png') });
  await page.getByTestId('attachments-close').click();
  await page.getByTestId(`attachment-remove-${attachmentId}`).click();
  await page.waitForFunction(
    () => !document.querySelector('[data-testid="composer-input"]')?.value.includes('@attachment:'),
  );
  await reset('showcase');
});

await test('transcript search and inspector graph, instructions, symbols and subagents', async () => {
  await fresh('showcase');
  await page.getByTestId('topbar-search').click();
  await page.getByTestId('search-bar').waitFor();
  assert(
    await page.getByTestId('search-input').evaluate((el) => el === document.activeElement),
    'search input focused',
  );
  await page.getByTestId('search-input').fill('Root cause');
  await page.waitForFunction(
    () => document.querySelector('[data-testid="search-count"]')?.textContent?.trim() === '1 / 1',
  );
  assert((await page.locator('.transcript-item').count()) === 1, 'search filters transcript');
  await page.screenshot({ path: path.join(artifacts, 'search-filter.png') });
  await page.getByTestId('search-input').fill('zzzz-no-match');
  await page.getByTestId('search-empty').waitFor();
  await page.getByTestId('search-input').fill('parser');
  await page.waitForFunction(() => {
    const text = document.querySelector('[data-testid="search-count"]')?.textContent || '';
    const match = text.match(/\d+ \/ (\d+)/);
    return Boolean(match) && Number(match[1]) >= 2;
  });
  const beforeSelected = await page
    .locator('.search-selected')
    .getAttribute('data-transcript-index');
  await page.getByTestId('search-next').click();
  const afterSelected = await page
    .locator('.search-selected')
    .getAttribute('data-transcript-index');
  assert(beforeSelected !== afterSelected, 'search navigation moves selection');
  await page.keyboard.press('Escape');
  assert((await page.locator('[data-testid="search-bar"]').count()) === 0, 'search closed');
  assert((await page.locator('.transcript-item').count()) > 5, 'all transcript restored');
  await page.getByTestId('inspector-tab-graph').click();
  await page.getByTestId('graph-panel').waitFor();
  assert(
    (await page.getByTestId('graph-count').innerText()).includes('4 / 4 nodes'),
    'graph counts nodes',
  );
  assert(
    (await page.getByTestId('graph-node-symbol:parser:feed').innerText()).includes('feed'),
    'graph node visible',
  );
  await page.getByTestId('graph-filter').fill('src/stream');
  await page.waitForFunction(() =>
    document.querySelector('[data-testid="graph-count"]')?.textContent?.includes('3 / 4 nodes'),
  );
  await page.getByTestId('graph-filter').fill('zzzz');
  await page.getByTestId('graph-no-match').waitFor();
  await page.getByTestId('graph-filter').fill('');
  await page.screenshot({ path: path.join(artifacts, 'graph-inspector.png') });
  await page.getByTestId('inspector-tab-instructions').click();
  assert(
    (await page.getByTestId('instructions-panel').innerText()).includes('AGENTS.md'),
    'instructions panel',
  );
  await page.getByTestId('inspector-tab-symbols').click();
  assert(
    (await page.getByTestId('symbols-panel').innerText()).includes('commit_ready'),
    'symbols panel',
  );
  await page.getByTestId('inspector-tab-subagents').click();
  assert(
    (await page.getByTestId('subagents-panel').innerText()).includes('Inspect parser'),
    'subagents panel',
  );
  await reset('showcase');
});

await test('operator question scenario answers options and records the answer', async () => {
  await fresh('question');
  await page.getByTestId('question-ask_demo').waitFor();
  await page.getByTestId('question-option-ask_demo-0').click();
  await page.waitForFunction(() =>
    document
      .querySelector('[data-testid="question-ask_demo"]')
      ?.textContent?.includes('Question answered'),
  );
  assert(
    (await page.getByTestId('question-ask_demo').innerText()).includes('Answer: Ship it'),
    'selected answer recorded',
  );
  await page.screenshot({ path: path.join(artifacts, 'operator-question.png') });
  await reset('showcase');
});

await test('i18n override catalog and lang readiness apply to rendered labels', async () => {
  await fresh('showcase');
  await page.evaluate(() => {
    window.__automataI18n = { commands: 'Actions', send: 'Submit now' };
    window.__automataLocale = 'fr';
  });
  await fetch(`${base}/api/action`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'X-Automata-UI': '1' },
    body: JSON.stringify({ type: 'refresh' }),
  });
  await page.waitForFunction(() =>
    document.querySelector('[data-testid="topbar-palette"]')?.textContent?.includes('Actions'),
  );
  assert((await page.locator('html').getAttribute('lang')) === 'fr', 'locale lang attribute');
  assert(
    (await page.getByTestId('composer-submit').innerText()).includes('Submit now'),
    'translated composer label',
  );
  await page.evaluate(() => {
    window.__automataI18n = {};
    window.__automataLocale = 'en';
  });
  await fetch(`${base}/api/action`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'X-Automata-UI': '1' },
    body: JSON.stringify({ type: 'refresh' }),
  });
  await page.waitForFunction(() =>
    document.querySelector('[data-testid="topbar-palette"]')?.textContent?.includes('Commands'),
  );
});

await test('offline banner keeps cached state, reconnect and failed action retry recover', async () => {
  await fresh('showcase');
  const errorsBeforeOffline = consoleErrors.length;
  await page.waitForFunction(() => document.documentElement.dataset.stream === 'open');
  await page.evaluate(() => window.dispatchEvent(new Event('offline')));
  await page.getByTestId('connection-banner').waitFor();
  assert(await page.getByTestId('reconnect').isVisible(), 'reconnect visible');
  assert(
    await page.getByTestId('transcript-scroll').isVisible(),
    'cached transcript visible offline',
  );
  await page.screenshot({ path: path.join(artifacts, 'offline-banner.png') });
  await page.evaluate(() => window.dispatchEvent(new Event('online')));
  await page.waitForFunction(() => !document.querySelector('[data-testid="connection-banner"]'));
  await fresh('empty');
  await page.waitForFunction(() => document.documentElement.dataset.stream === 'open');
  await context.setOffline(true);
  try {
    await page.evaluate(() => window.dispatchEvent(new Event('offline')));
    await page.getByTestId('connection-banner').waitFor();
    await page.getByTestId('composer-input').fill('Retry after offline');
    await page.getByTestId('composer-submit').click();
    await page.getByTestId('error-banner').waitFor();
    assert(await page.getByTestId('error-retry').isVisible(), 'retry action visible');
    await page.screenshot({ path: path.join(artifacts, 'error-retry.png') });
  } finally {
    await context.setOffline(false);
  }
  await page.evaluate(() => window.dispatchEvent(new Event('online')));
  await page.waitForFunction(() => !document.querySelector('[data-testid="connection-banner"]'));
  await page.getByTestId('error-retry').click();
  await page.waitForFunction(() =>
    document.querySelector('.transcript')?.textContent?.includes('Retry after offline'),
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
  await reset('showcase');
  consoleErrors.splice(
    errorsBeforeOffline,
    consoleErrors.length - errorsBeforeOffline,
    ...consoleErrors
      .slice(errorsBeforeOffline)
      .filter((message) => !message.includes('ERR_INTERNET_DISCONNECTED')),
  );
});

await test('keyboard-only navigation, accessibility semantics, contrast and reduced motion', async () => {
  await fresh('showcase');
  await page.evaluate(() => document.body.focus());
  await page.keyboard.press('Tab');
  const firstFocus = await page.evaluate(() => ({
    testid: document.activeElement?.getAttribute('data-testid'),
    outline: getComputedStyle(document.activeElement).outlineStyle,
  }));
  assert(firstFocus.testid, 'Tab focuses a control');
  assert(firstFocus.outline !== 'none', 'focus-visible outline present');
  await page.keyboard.press('Control+k');
  await page.getByTestId('command-palette').waitFor();
  await page.keyboard.press('Escape');
  await page.keyboard.press('Control+f');
  await page.getByTestId('search-bar').waitFor();
  assert(
    await page.getByTestId('search-input').evaluate((el) => el === document.activeElement),
    'Ctrl+F focuses search',
  );
  await page.keyboard.type('parser');
  await page.keyboard.press('Enter');
  await page.keyboard.press('Escape');
  await page.keyboard.press('F1');
  await page.getByTestId('help-dialog').waitFor();
  await page.keyboard.press('Escape');
  await page.getByTestId('session-rename-sess_parser').focus();
  await page.keyboard.press('Enter');
  await page.getByTestId('rename-dialog').waitFor();
  await page.keyboard.press('Escape');
  const issues = await page.evaluate(() => {
    const problems = [];
    if (!document.documentElement.lang) problems.push('missing html lang');
    for (const role of ['banner', 'main', 'complementary', 'navigation']) {
      if (!document.querySelector(`[role="${role}"]`)) problems.push(`missing role ${role}`);
    }
    const ids = new Map();
    for (const el of document.querySelectorAll('[id]')) {
      if (ids.has(el.id)) problems.push(`duplicate id ${el.id}`);
      ids.set(el.id, true);
    }
    for (const button of document.querySelectorAll('button')) {
      const name = (button.getAttribute('aria-label') || button.textContent || '').trim();
      if (!name) problems.push(`button without name ${button.outerHTML.slice(0, 80)}`);
    }
    for (const input of document.querySelectorAll('input, select, textarea')) {
      const id = input.id;
      const labelled =
        (input.getAttribute('aria-label') || '').trim() ||
        (id && document.querySelector(`label[for="${id}"]`)) ||
        input.closest('label');
      if (!labelled) problems.push(`unlabelled control ${input.outerHTML.slice(0, 80)}`);
    }
    return problems;
  });
  assert(issues.length === 0, `accessibility audit: ${issues.join('; ')}`);
  const contrastFailures = await page.evaluate(() => {
    function parse(color) {
      const match = color.match(/rgba?\\((\\d+),\\s*(\\d+),\\s*(\\d+)(?:,\\s*([\\d.]+))?\\)/);
      if (!match) return null;
      return [
        Number(match[1]),
        Number(match[2]),
        Number(match[3]),
        match[4] === undefined ? 1 : Number(match[4]),
      ];
    }
    function luminance(rgb) {
      const channels = rgb.slice(0, 3).map((value) => {
        const scaled = value / 255;
        return scaled <= 0.03928 ? scaled / 12.92 : ((scaled + 0.055) / 1.055) ** 2.4;
      });
      return 0.2126 * channels[0] + 0.7152 * channels[1] + 0.0722 * channels[2];
    }
    function backgroundOf(el) {
      let node = el;
      while (node) {
        const colour = parse(getComputedStyle(node).backgroundColor);
        if (colour && colour[3] > 0.5) return colour;
        node = node.parentElement;
      }
      return [13, 16, 23, 1];
    }
    const selectors = [
      '.topbar-brand',
      '.session-name',
      '.status-pill',
      '.session-item-title',
      '.session-item-meta',
      '.block-user p',
      '.say-markdown .md p',
      '.composer-hint',
      '.inspector-tab',
      '.context-count',
      '.say-title',
      '.ui-tab',
      '.search-count',
    ];
    const failures = [];
    for (const selector of selectors) {
      for (const el of document.querySelectorAll(selector)) {
        const style = getComputedStyle(el);
        if (style.display === 'none' || style.visibility === 'hidden') continue;
        if (!el.textContent.trim() && el.tagName !== 'TEXTAREA') continue;
        const foreground = parse(style.color);
        if (!foreground) continue;
        const background = backgroundOf(el);
        const a = luminance(foreground);
        const b = luminance(background);
        const ratio = (Math.max(a, b) + 0.05) / (Math.min(a, b) + 0.05);
        if (ratio < 4.5) failures.push(`${selector} ratio ${ratio.toFixed(2)}`);
      }
    }
    return failures;
  });
  assert(
    contrastFailures.length === 0,
    `contrast audit: ${[...new Set(contrastFailures)].join('; ')}`,
  );
  await page.emulateMedia({ reducedMotion: 'reduce' });
  const reduced = await page.evaluate(() => ({
    matches: window.matchMedia('(prefers-reduced-motion: reduce)').matches,
    duration: getComputedStyle(document.querySelector('.send-button')).transitionDuration,
  }));
  assert(
    reduced.matches && parseFloat(reduced.duration) <= 0.001,
    `reduced motion ${JSON.stringify(reduced)}`,
  );
  await page.emulateMedia({ reducedMotion: 'no-preference' });
  await reset('showcase');
});

await test('mobile touch matrix keeps controls at 44px, overlays accessible and no overflow', async () => {
  await reset('showcase');
  const mobileContext = await browser.newContext({
    viewport: { width: 390, height: 844 },
    isMobile: true,
    hasTouch: true,
  });
  const mobilePage = await mobileContext.newPage();
  const mobileErrors = [];
  mobilePage.on('console', (msg) => {
    if (msg.type() === 'error') mobileErrors.push(msg.text());
  });
  mobilePage.on('pageerror', (error) => mobileErrors.push(error.message));
  await mobilePage.goto(base, { waitUntil: 'domcontentloaded' });
  await mobilePage.getByTestId('session-title').waitFor();
  assert(
    !(await mobilePage.getByTestId('session-sidebar').isVisible()),
    'sidebar collapsed on phone',
  );
  const smallTargets = await mobilePage.evaluate(() =>
    [
      ...document.querySelectorAll(
        'button, label.attach-button, select, input, textarea, .terminal-tab',
      ),
    ]
      .filter((el) => {
        const style = getComputedStyle(el);
        const rect = el.getBoundingClientRect();
        return (
          !el.classList.contains('file-input-hidden') &&
          style.display !== 'none' &&
          style.visibility !== 'hidden' &&
          style.opacity !== '0' &&
          rect.width > 0 &&
          rect.height > 0
        );
      })
      .map((el) => ({
        name: (
          el.getAttribute('data-testid') ||
          el.getAttribute('aria-label') ||
          el.textContent ||
          ''
        )
          .trim()
          .slice(0, 40),
        height: el.getBoundingClientRect().height,
      }))
      .filter((item) => item.height < 43),
  );
  assert(
    smallTargets.length === 0,
    `small touch targets ${JSON.stringify(smallTargets.slice(0, 12))}`,
  );
  await mobilePage.getByTestId('topbar-menu').click();
  assert(await mobilePage.getByTestId('session-sidebar').isVisible(), 'mobile sidebar opens');
  await mobilePage.screenshot({ path: path.join(artifacts, 'mobile-390-menu.png') });
  await mobilePage.keyboard.press('Escape');
  assert(!(await mobilePage.getByTestId('session-sidebar').isVisible()), 'mobile sidebar closes');
  await mobilePage.getByTestId('topbar-inspector').click();
  await mobilePage.getByTestId('inspector').waitFor();
  await mobilePage.screenshot({ path: path.join(artifacts, 'mobile-390-inspector.png') });
  await mobilePage.getByTestId('inspector-close').click();
  const metrics = await mobilePage.evaluate(() => ({
    scrollWidth: document.documentElement.scrollWidth,
    innerWidth,
  }));
  assert(metrics.scrollWidth <= metrics.innerWidth, `mobile overflow ${JSON.stringify(metrics)}`);
  await mobilePage.screenshot({ path: path.join(artifacts, 'mobile-390.png') });
  assert(mobileErrors.length === 0, `mobile console errors ${mobileErrors.join('; ')}`);
  await mobileContext.close();
  await reset('showcase');
});

await test('presence reports multiple connected clients and returns to one after close', async () => {
  await fresh('showcase');
  await page.waitForFunction(() => document.documentElement.dataset.stream === 'open');
  const second = await context.newPage();
  const secondErrors = [];
  second.on('console', (msg) => {
    if (msg.type() === 'error') secondErrors.push(msg.text());
  });
  second.on('pageerror', (error) => secondErrors.push(error.message));
  await second.goto(base, { waitUntil: 'domcontentloaded' });
  await second.getByTestId('session-title').waitFor();
  await second.waitForFunction(() => document.documentElement.dataset.stream === 'open');
  await fetch(`${base}/api/action`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'X-Automata-UI': '1' },
    body: JSON.stringify({ type: 'refresh' }),
  });
  await page.waitForFunction(() =>
    (document.querySelector('[data-testid="presence-count"]')?.textContent || '').includes(
      '2 connected',
    ),
  );
  await second.waitForFunction(() =>
    (document.querySelector('[data-testid="presence-count"]')?.textContent || '').includes(
      '2 connected',
    ),
  );
  assert(secondErrors.length === 0, 'second page console errors: ' + secondErrors.join('; '));
  await page.screenshot({ path: path.join(artifacts, 'presence-two-clients.png') });
  await second.close();
  await fetch(`${base}/api/action`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'X-Automata-UI': '1' },
    body: JSON.stringify({ type: 'refresh' }),
  });
  await page.waitForFunction(() =>
    (document.querySelector('[data-testid="presence-count"]')?.textContent || '').includes(
      '1 connected',
    ),
  );
  await reset('showcase');
});

await test('duplicate action ids replay one result and refuse conflicting payloads', async () => {
  await fresh('showcase');
  const before = await (await fetch(`${base}/api/state`)).json();
  const first = await fetch(`${base}/api/action`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'X-Automata-UI': '1' },
    body: JSON.stringify({
      type: 'new_session',
      title: 'Idempotent session',
      action_id: 'e2e-idem-1',
    }),
  });
  assert(first.ok, `first action_id failed ${first.status}`);
  const firstBody = await first.json();
  const replay = await fetch(`${base}/api/action`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'X-Automata-UI': '1' },
    body: JSON.stringify({
      type: 'new_session',
      title: 'Idempotent session',
      action_id: 'e2e-idem-1',
    }),
  });
  assert(replay.ok, `replay action_id failed ${replay.status}`);
  const replayBody = await replay.json();
  assert(replayBody.epoch === firstBody.epoch, 'replay epoch');
  assert(replayBody.revision === firstBody.revision, 'replay revision');
  const after = await (await fetch(`${base}/api/state`)).json();
  assert(
    after.sessions.length === before.sessions.length + 1,
    'duplicate action id must create only one session',
  );
  const conflict = await fetch(`${base}/api/action`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'X-Automata-UI': '1' },
    body: JSON.stringify({
      type: 'new_session',
      title: 'Different payload',
      action_id: 'e2e-idem-1',
    }),
  });
  assert(conflict.status === 409, `conflict status ${conflict.status}`);
  const conflictBody = await conflict.json();
  assert(conflictBody.code === 'action_id_conflict', JSON.stringify(conflictBody));
  await reset('showcase');
});

await test('read-only share redacts, expires/revokes and exposes no approval controls', async () => {
  await fresh('showcase');
  await page.getByTestId('composer-input').fill('remember sk-canary-share-secret for review');
  await page.getByTestId('composer-submit').click();
  await page.waitForFunction(() => document.body.textContent?.includes('sk-canary-share-secret'));
  await page.waitForFunction(
    () =>
      document
        .querySelector('[data-testid="status-pill"]')
        ?.textContent?.toLowerCase()
        .includes('complete'),
    null,
    { timeout: 8000 },
  );
  const create = await fetch(`${base}/api/action`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'X-Automata-UI': '1' },
    body: JSON.stringify({ type: 'share_create', ttl_seconds: 60, redact: true }),
  });
  assert(create.ok, `share_create failed ${create.status}`);
  const created = await create.json();
  const share = created.share;
  assert(share.read_only === true, 'share is read-only');
  assert(share.redacted === true, 'share redacted by default');
  assert(share.redacted_fields >= 1, 'share redacted fields count');
  assert(share.url.startsWith('/share/'), 'share url');
  const htmlResponse = await fetch(`${base}${share.url}`);
  assert(htmlResponse.status === 200, `share html status ${htmlResponse.status}`);
  assert(
    (htmlResponse.headers.get('content-security-policy') || '').includes("default-src 'none'"),
    'share CSP default-src none',
  );
  assert(htmlResponse.headers.get('cache-control') === 'no-store', 'share no-store');
  assert(htmlResponse.headers.get('x-frame-options') === 'DENY', 'share frame deny');
  const html = await htmlResponse.text();
  assert(!html.includes('sk-canary-share-secret'), 'share html leaks secret');
  assert(!html.toLowerCase().includes('<button'), 'share html has no buttons');
  assert(!html.toLowerCase().includes('<form'), 'share html has no forms');
  assert(!html.toLowerCase().includes('<script'), 'share html has no scripts');
  assert(!html.includes('data-act'), 'share html has no action handlers');
  assert(html.includes('read-only snapshot'), 'share html read-only notice');
  await page.screenshot({ path: path.join(artifacts, 'showcase-after-share.png') });
  const stateResponse = await fetch(`${base}${share.state_url}`);
  assert(stateResponse.status === 200, 'share state status');
  const state = await stateResponse.json();
  assert(state.share.read_only === true, 'share state read-only');
  assert(!JSON.stringify(state).includes('sk-canary-share-secret'), 'share state leaks secret');
  const list = await fetch(`${base}/api/action`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'X-Automata-UI': '1' },
    body: JSON.stringify({ type: 'share_list' }),
  });
  const listed = await list.json();
  const entry = listed.shares.find((item) => item.id === share.id);
  assert(entry && entry.views >= 1, 'share view count audited: ' + JSON.stringify(listed));
  assert(
    entry.audit.some((item) => item.action === 'create'),
    'share create audited',
  );
  assert(
    entry.audit.some((item) => item.action === 'view' && item.outcome === 'ok'),
    'share view audited',
  );
  const revoke = await fetch(`${base}/api/action`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'X-Automata-UI': '1' },
    body: JSON.stringify({ type: 'share_revoke', id: share.id }),
  });
  assert(revoke.ok, 'share_revoke status');
  const revoked = await fetch(`${base}${share.url}`);
  assert(revoked.status === 410, `revoked share status ${revoked.status}`);
  const revokedState = await fetch(`${base}${share.state_url}`);
  assert(revokedState.status === 410, `revoked share state status ${revokedState.status}`);
  const listedAfter = await (
    await fetch(`${base}/api/action`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', 'X-Automata-UI': '1' },
      body: JSON.stringify({ type: 'share_list' }),
    })
  ).json();
  const revokedEntry = listedAfter.shares.find((item) => item.id === share.id);
  assert(revokedEntry.revoked === true, 'share revoked in list');
  assert(
    revokedEntry.audit.some(
      (item) => item.action === 'view' && item.outcome === 'refused' && item.reason === 'revoked',
    ),
    'revoked view audited',
  );
  await fresh('permission');
  const permShare = await (
    await fetch(`${base}/api/action`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', 'X-Automata-UI': '1' },
      body: JSON.stringify({ type: 'share_create', ttl_seconds: 60 }),
    })
  ).json();
  const permHtml = await (await fetch(`${base}${permShare.share.url}`)).text();
  assert(!permHtml.toLowerCase().includes('approve once'), 'share exposes no approval control');
  assert(!permHtml.toLowerCase().includes('deny'), 'share exposes no deny control');
  assert(permHtml.includes('Permission: pending'), 'share shows read-only permission state');
  const unknown = await fetch(`${base}/share/not-a-real-token`);
  assert(unknown.status === 404, `unknown share status ${unknown.status}`);
  await reset('showcase');
});

await test('notification settings are opt-in, persistent and deep link selects session', async () => {
  await fresh('showcase');
  await page.getByTestId('inspector-tab-notifications').click();
  await page.getByTestId('notifications-panel').waitFor();
  const initialStatus = (await page.getByTestId('notification-status').innerText()).toLowerCase();
  assert(
    initialStatus.includes('disabled'),
    'notifications start disabled (opt-in): ' + initialStatus,
  );
  await page.getByTestId('notification-toggle').click();
  await page.waitForFunction(() =>
    (document.querySelector('[data-testid="notification-status"]')?.textContent || '').includes(
      'enabled',
    ),
  );
  const state = await (await fetch(`${base}/api/state`)).json();
  assert(state.notifications.enabled === true, 'notification settings persisted in backend');
  const testResponse = await fetch(`${base}/api/action`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'X-Automata-UI': '1' },
    body: JSON.stringify({
      type: 'notification_test',
      event: 'test',
      title: 'Playwright notification smoke',
    }),
  });
  assert(testResponse.ok, `notification_test failed ${testResponse.status}`);
  const tested = await testResponse.json();
  assert(tested.notification_report.enabled === true, 'test report enabled');
  assert(tested.notification_report.deliveries.length === 0, 'no rule configured yet');
  await page.reload({ waitUntil: 'domcontentloaded' });
  await page.getByTestId('session-title').waitFor();
  await page.getByTestId('inspector-tab-notifications').click();
  await page.waitForFunction(() =>
    (document.querySelector('[data-testid="notification-status"]')?.textContent || '').includes(
      'enabled',
    ),
  );
  const target = state.sessions.find((session) => !session.active) || state.sessions[0];
  await page.goto(`${base}/?session=${encodeURIComponent(target.id)}`, {
    waitUntil: 'domcontentloaded',
  });
  await page.waitForFunction(
    (title) =>
      (document.querySelector('[data-testid="session-title"]')?.textContent || '').includes(title),
    target.title,
  );
  await page.getByTestId('inspector-tab-notifications').click();
  await page.getByTestId('notification-toggle').click();
  await page.waitForFunction(() =>
    (document.querySelector('[data-testid="notification-status"]')?.textContent || '').includes(
      'disabled',
    ),
  );
  await page.screenshot({ path: path.join(artifacts, 'notifications-settings.png') });
  await reset('showcase');
});
await test('background task panel starts work, shows status and reviews then cleans diff', async () => {
  const git = (...args) => execFileSync('git', ['-C', workdir, ...args], { stdio: 'ignore' });
  try {
    git('rev-parse', '--verify', 'HEAD');
  } catch {
    git('init', '-q');
    git('config', 'user.email', 'web-test@example.com');
    git('config', 'user.name', 'Web Test');
    writeFileSync(path.join(workdir, 'README.md'), 'web background fixture\n');
    git('add', 'README.md');
    git('commit', '-q', '-m', 'init');
  }
  await fresh('showcase');
  await page.getByTestId('inspector-tab-background').click();
  await page.getByTestId('background-panel').waitFor();
  await page.getByTestId('background-start').click();
  await page.waitForFunction(
    () => document.querySelectorAll('[data-testid^="background-task-"]').length > 0,
  );
  let task = null;
  for (let i = 0; i < 100 && !task; i++) {
    const state = await (await fetch(`${base}/api/state`)).json();
    const tasks = state.background.tasks || [];
    task = tasks.find((item) => item.title === 'Web background demo' && !item.cleaned) || null;
    if (!task) await new Promise((resolve) => setTimeout(resolve, 10));
  }
  assert(task, 'started background task is listed');
  let finished = task;
  for (let i = 0; i < 100 && !['completed', 'failed'].includes(finished.status); i++) {
    await new Promise((resolve) => setTimeout(resolve, 10));
    const state = await (await fetch(`${base}/api/state`)).json();
    finished = (state.background.tasks || []).find((item) => item.id === task.id) || finished;
  }
  assert(finished.status === 'completed', `background task finished: ${finished.status}`);
  await page.getByTestId('background-refresh').click();
  await page.waitForFunction(
    (id) =>
      (document.querySelector(`[data-testid="background-status-${id}"]`)?.textContent || '')
        .toLowerCase()
        .includes('completed'),
    task.id,
  );
  await page.locator(`[data-testid="background-diff-${task.id}"]`).click();
  await page.getByTestId('background-diff').waitFor();
  assert(
    (await page.getByTestId('background-diff').innerText()).includes('background-demo.txt'),
    'diff review lists the worker file',
  );
  await page.locator(`[data-testid="background-cleanup-${task.id}"]`).click();
  await page.waitForFunction(
    (id) =>
      (document.querySelector(`[data-testid="background-task-${id}"]`)?.textContent || '')
        .toLowerCase()
        .includes('cleaned'),
    task.id,
  );
  await page.screenshot({ path: path.join(artifacts, 'background-panel.png') });
  await reset('showcase');
});
await test('subagent trace, cross-session messaging and workflow artifact show in UI and API', async () => {
  await fresh('showcase');
  const start = await fetch(`${base}/api/action`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'X-Automata-UI': '1' },
    body: JSON.stringify({
      type: 'delegation_start',
      task: 'web trace child',
      title: 'web trace child',
      role: 'reviewer',
      model: 'deepseek-flash',
      effort: 'low',
      parent_session: 'sess_parser',
      program: '/bin/sh',
      args: [
        '-c',
        'printf "web child sk-canary-shared-0123456789" > "$AUTOMATA_SUBAGENT_SUMMARY"; printf 77 > "$AUTOMATA_SUBAGENT_TOKENS"',
      ],
      max_tokens: 1000,
    }),
  });
  assert(start.ok, `delegation_start failed ${start.status}`);
  const started = await start.json();
  const runId = started.delegation_run.id;
  let state = null;
  for (let i = 0; i < 100; i++) {
    state = await (await fetch(`${base}/api/state`)).json();
    const run = (state.delegation?.runs || []).find((item) => item.id === runId);
    if (run && run.status === 'done') break;
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
  assert(
    state.delegation.runs.some((item) => item.id === runId && item.status === 'done'),
    'subagent completed',
  );
  const run = state.delegation.runs.find((item) => item.id === runId);
  assert(run.permissions.join(',') === 'read,message', 'reviewer permissions narrowed');
  assert(!run.summary.includes('canary'), 'subagent summary redacted');
  const refreshed = await fetch(`${base}/api/action`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'X-Automata-UI': '1' },
    body: JSON.stringify({ type: 'delegation_list' }),
  });
  assert(refreshed.ok, 'delegation refresh');
  await page.getByTestId('inspector-tab-subagents').click();
  await page.locator(`[data-testid="subagent-row-${runId}"]`).waitFor();
  const rowText = await page.locator(`[data-testid="subagent-row-${runId}"]`).innerText();
  assert(rowText.includes('web trace child') && rowText.includes('done'), rowText);
  const traceText = await page.locator(`[data-testid="subagent-trace-${runId}"]`).innerText();
  assert(traceText.includes('spawned') && traceText.includes('completed'), traceText);

  const sessionSuffix = Date.now();
  const senderSession = `sess_a_${sessionSuffix}`;
  const recipientSession = `sess_b_${sessionSuffix}`;
  await fetch(`${base}/api/action`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'X-Automata-UI': '1' },
    body: JSON.stringify({
      type: 'message_policy',
      allow_cross_session: false,
      allowed_sessions: [],
      max_messages_per_minute: 5,
      max_body_chars: 200,
    }),
  });
  const denied = await fetch(`${base}/api/action`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'X-Automata-UI': '1' },
    body: JSON.stringify({
      type: 'message_send',
      from: senderSession,
      to: recipientSession,
      body: 'hello',
    }),
  });
  assert(!denied.ok, 'cross-session messaging defaults to opt-in refusal');
  const policy = await fetch(`${base}/api/action`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'X-Automata-UI': '1' },
    body: JSON.stringify({
      type: 'message_policy',
      allow_cross_session: true,
      allowed_sessions: [senderSession, recipientSession],
      max_messages_per_minute: 5,
      max_body_chars: 200,
    }),
  });
  assert(policy.ok, 'message policy update');
  const sent = await (
    await fetch(`${base}/api/action`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', 'X-Automata-UI': '1' },
      body: JSON.stringify({
        type: 'message_send',
        from: senderSession,
        to: recipientSession,
        body: 'review sk-canary-0123456789 now',
      }),
    })
  ).json();
  assert(!sent.message.body.includes('canary'), 'message body redacted');
  const inbox = await (
    await fetch(`${base}/api/action`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', 'X-Automata-UI': '1' },
      body: JSON.stringify({ type: 'message_inbox', session: recipientSession }),
    })
  ).json();
  assert(inbox.messages.length === 1, 'message inbox delivery');
  const audit = await (await fetch(`${base}/api/state`)).json();
  assert(
    JSON.stringify(audit.delegation.message_audit).includes('cross_session_disabled'),
    'message refusal audited',
  );
  assert(
    !JSON.stringify(audit.delegation.message_audit).includes('sk-canary-0123456789'),
    'message audit excludes body',
  );

  const workflow = await fetch(`${base}/api/action`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'X-Automata-UI': '1' },
    body: JSON.stringify({
      type: 'workflow_run',
      template: {
        schema_version: 1,
        name: 'ui-artifact-check',
        phases: [
          {
            id: 'build',
            title: 'Build',
            program: '/bin/sh',
            args: ['-c', 'printf "ui workflow artifact\\n" > artifact.txt'],
            artifact: 'artifact.txt',
          },
          {
            id: 'review',
            title: 'Review',
            program: '/bin/sh',
            args: ['-c', 'test -s artifact.txt'],
            review: true,
          },
          {
            id: 'verify',
            title: 'Verify',
            program: '/bin/sh',
            args: ['-c', 'grep -q "ui workflow artifact" artifact.txt'],
            verify: true,
            artifact: 'artifact.txt',
          },
        ],
      },
    }),
  });
  assert(workflow.ok, `workflow_run failed ${workflow.status}`);
  const workflowBody = await workflow.json();
  const workflowId = workflowBody.workflow_run.id;
  assert(workflowBody.workflow_run.verified === true, 'workflow verified');
  await page.locator(`[data-testid="workflow-run-${workflowId}"]`).waitFor();
  const workflowText = await page.locator(`[data-testid="workflow-run-${workflowId}"]`).innerText();
  assert(
    workflowText.includes('verified yes') && workflowText.includes('artifact.txt'),
    workflowText,
  );
  await page.screenshot({ path: path.join(artifacts, 'subagents-workflow.png') });
  await reset('showcase');
});

await test('terminal view renders semantic cells, safe text and owner controls', async () => {
  await fresh('terminal');
  await showView(page, 'terminals');
  const view = page.getByTestId('terminals-view');
  await view.waitFor();
  const terminals = [
    { id: 'main', state: 'idle', tools: ['automata.terminal.run', 'automata.fs.edit'] },
    { id: 'worker', state: 'running', tools: ['automata.knowledge.search'] },
    { id: 'build', state: 'exited', tools: ['automata.terminal.start'] },
    { id: 'retired', state: 'terminated', tools: ['automata.terminal.run'] },
  ];
  for (const terminal of terminals) {
    await page.getByTestId('terminal-tab-' + terminal.id).click();
    await page.getByTestId('terminal-' + terminal.id).waitFor();
    assert(
      (await page.getByTestId('terminal-state-' + terminal.id).innerText()) === terminal.state,
      terminal.id + ' ' + terminal.state,
    );
    const tools = await page.getByTestId('terminal-tools-' + terminal.id).innerText();
    for (const tool of terminal.tools) {
      assert(tools.includes(tool), terminal.id + ' REPL-Tools ' + tools);
    }
  }
  await page.getByTestId('terminal-tab-main').click();
  await page.getByTestId('terminal-main').waitFor();
  assert((await page.getByTestId('run-body-main-run-2').count()) === 0, 'ok run starts collapsed');
  await page.getByTestId('run-toggle-main-run-1').click();
  await page.getByTestId('run-toggle-main-run-2').click();
  await page.getByTestId('run-body-main-run-2').waitFor();
  assert(await page.getByTestId('terminal-diff').isVisible(), 'diff semantic cell visible');
  assert(await page.getByTestId('terminal-table').isVisible(), 'table semantic cell visible');
  assert(await page.getByTestId('terminal-markdown').isVisible(), 'markdown semantic cell visible');
  assert(
    (await page.getByTestId('terminal-unknown').innerText()).includes('unknown event fallback'),
    'unknown fallback',
  );
  const text = await view.innerText();
  assert(text.includes('primary python') && text.includes('worker build'), 'terminal purposes');
  assert(text.includes('main ready'), 'output rendered');
  assert(!text.includes('\u001b'), 'ANSI escape stripped from terminal view');
  assert(!text.includes('javascript:'), 'javascript link stripped');
  assert(!text.includes('http://evil'), 'remote image stripped');
  assert(
    (await page.locator('.terminals-workspace script').count()) === 0,
    'no injected script elements',
  );
  assert((await page.locator('article.cell').count()) === 0, 'no REPL cell cards');
  assert(await page.getByTestId('terminal-input-main').isVisible(), 'owner input visible');
  assert(await page.getByTestId('terminal-run-main').isVisible(), 'owner run visible');
  assert(await page.getByTestId('terminal-interrupt-main').isVisible(), 'owner interrupt visible');
  assert(await page.getByTestId('terminal-terminate-main').isVisible(), 'owner terminate visible');
  const before = await page.locator('.terminal-run').count();
  await page.getByTestId('terminal-input-main').fill("print('terminal live output')");
  await page.getByTestId('terminal-run-main').click();
  await page.waitForFunction(
    (count) => document.querySelectorAll('.terminal-run').length > count,
    before,
    { timeout: 8000 },
  );
  await page.waitForFunction(
    () =>
      document.querySelector('[data-testid="terminal-main"]')?.textContent?.includes('live output'),
    null,
    { timeout: 8000 },
  );
  await page.screenshot({ path: path.join(artifacts, 'terminal-owner.png') });
});

await test('terminal tabs and replay journal browser support review and fork affordances', async () => {
  await fresh('terminal');
  await showView(page, 'terminals');
  const tabs = page.getByTestId('terminal-tabs');
  await tabs.waitFor();
  for (const id of ['main', 'worker', 'build', 'retired']) {
    const tab = page.getByTestId('terminal-tab-' + id);
    await tab.waitFor();
    assert((await tab.getAttribute('role')) === 'tab', 'terminal tab role ' + id);
    assert((await tab.innerText()).includes(id), 'terminal tab label ' + id);
    await tab.click();
    await page.getByTestId('terminal-' + id).waitFor();
  }
  await page.getByTestId('terminal-tab-main').click();
  await page.getByTestId('terminal-main').waitFor();
  const journal = page.getByTestId('replay-journal');
  await journal.waitFor();
  assert((await page.locator('.replay-run').count()) >= 2, 'replay runs listed');
  assert(
    (await page.getByTestId('replay-note').innerText()).includes('live re-execution can diverge'),
    'replay divergence note',
  );
  const review = page.locator('[data-testid^="replay-review-"]').first();
  const reviewId = await review.getAttribute('data-testid');
  await review.click();
  const detail = page.locator('[data-testid^="replay-detail-"]').first();
  await detail.waitFor();
  assert((await review.getAttribute('aria-expanded')) === 'true', 'review expanded ' + reviewId);
  assert((await detail.locator('li').count()) >= 1, 'review journal events visible');
  await page.screenshot({ path: path.join(artifacts, 'terminal-replay-journal.png') });
  const fork = page.locator('[data-testid^="replay-fork-"]').first();
  await fork.click();
  await page.getByTestId('rewind-dialog').waitFor();
  assert(await page.getByTestId('rewind-fork-confirm').isVisible(), 'fork confirmation visible');
  await page.getByTestId('rewind-cancel').click();
  const live = page.locator('#live-announcer');
  assert((await live.getAttribute('aria-live')) === 'polite', 'live announcer polite');
  assert((await live.getAttribute('role')) === 'status', 'live announcer status');
  assert((await live.innerText()).includes('Session'), 'live announcer session text');
});

await test('observer terminal view is read-only, receives live output and refuses mutations after reload', async () => {
  await fresh('terminal');
  await showView(page, 'terminals');
  const observerPage = await context.newPage();
  observerPage.setDefaultTimeout(8000);
  const observerErrors = [];
  observerPage.on('console', (message) => {
    if (message.type() === 'error') observerErrors.push(message.text());
  });
  observerPage.on('pageerror', (error) => observerErrors.push(error.message));
  try {
    await observerPage.goto(base + '/?observer=1', { waitUntil: 'domcontentloaded' });
    await observerPage.getByTestId('session-title').waitFor();
    await showView(observerPage, 'terminals');
    await observerPage.getByTestId('terminals-view').waitFor();
    await observerPage.getByTestId('observer-badge').waitFor();
    assert(
      (await observerPage.getByTestId('observer-badge').innerText())
        .toLowerCase()
        .includes('read-only'),
      'observer badge',
    );
    assert(
      (await observerPage.getByTestId('terminal-readonly').count()) >= 1,
      'terminal read-only badge',
    );
    assert(
      (await observerPage.getByTestId('terminal-input-main').count()) === 0,
      'no observer input',
    );
    assert((await observerPage.getByTestId('terminal-run-main').count()) === 0, 'no observer run');
    assert(
      (await observerPage.getByTestId('terminal-interrupt-main').count()) === 0,
      'no observer interrupt',
    );
    assert(
      (await observerPage.getByTestId('terminal-terminate-main').count()) === 0,
      'no observer terminate',
    );
    assert(
      (await observerPage.getByTestId('composer-input').count()) === 0,
      'no observer composer',
    );
    assert(
      await observerPage.getByTestId('observer-readonly').isVisible(),
      'observer read-only notice',
    );
    assert(await observerPage.getByTestId('terminal-tabs').isVisible(), 'observer terminal tabs');
    assert(await observerPage.getByTestId('replay-journal').isVisible(), 'observer replay journal');
    assert(
      (await observerPage.locator('[data-testid^="replay-review-"]').count()) >= 1,
      'observer can review recorded runs',
    );
    assert(
      (await observerPage.locator('[data-testid^="replay-fork-"]').count()) === 0,
      'observer has no fork affordance',
    );
    const observerLive = observerPage.locator('#live-announcer');
    assert((await observerLive.getAttribute('aria-live')) === 'polite', 'observer live region');

    await page.getByTestId('terminal-input-main').fill("print('observer live output')");
    await page.getByTestId('terminal-run-main').click();
    await observerPage.waitForFunction(
      () =>
        document
          .querySelector('[data-testid="terminal-main"]')
          ?.textContent?.includes('live output'),
      null,
      { timeout: 8000 },
    );
    const state = await (await fetch(base + '/api/state?observer=1')).json();
    assert(state.read_only === true && state.observer === true, 'observer state read-only');
    for (const action of [
      { type: 'terminal_run', terminal_id: 'main', code: "print('forbidden')" },
      { type: 'terminal_interrupt', terminal_id: 'worker' },
      { type: 'terminal_terminate', terminal_id: 'main' },
    ]) {
      const response = await fetch(base + '/api/action?observer=1', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json', 'X-Automata-UI': '1' },
        body: JSON.stringify(action),
      });
      const body = await response.json();
      assert(response.status === 403, action.type + ' must be refused: ' + response.status);
      assert(body.code === 'terminal.read_only', action.type + ' code: ' + JSON.stringify(body));
    }
    await observerPage.reload({ waitUntil: 'domcontentloaded' });
    await observerPage.getByTestId('session-title').waitFor();
    await showView(observerPage, 'terminals');
    await observerPage.getByTestId('observer-badge').waitFor();
    assert(
      (await observerPage.getByTestId('terminal-input-main').count()) === 0,
      'no input after reload',
    );
    assert(
      await observerPage.getByTestId('observer-readonly').isVisible(),
      'read-only state after reload',
    );
    await observerPage.screenshot({ path: path.join(artifacts, 'terminal-observer.png') });
    assert(observerErrors.length === 0, 'observer console errors: ' + observerErrors.join('; '));
  } finally {
    await observerPage.close();
  }
});

await test('pulse style exposes statusline, session pin/filter and Agent Hub', async () => {
  await fresh('studio');
  await page.getByTestId('style-select').selectOption('pulse');
  await page.waitForFunction(() => document.documentElement.getAttribute('data-style') === 'pulse');
  assert(
    (await page.evaluate(() => document.documentElement.getAttribute('data-theme'))) === 'signal',
    'pulse pairs with signal theme',
  );
  await page.getByTestId('pulse-statusline').waitFor();
  const statusText = (await page.getByTestId('pulse-statusline').innerText()).toLowerCase();
  assert(
    /\d+ subagents/.test(statusText) && statusText.includes('live'),
    'statusline lists subagents: ' + statusText,
  );
  await page.getByTestId('session-filter').fill('parser');
  await page.waitForFunction(() => document.querySelectorAll('.session-item').length === 2);
  await page.getByTestId('session-filter').fill('');
  await page.waitForFunction(() => document.querySelectorAll('.session-item').length === 5);
  await page.getByTestId('session-pin-sess_parser').click();
  await page.getByTestId('pinned-heading').waitFor();
  await page.getByTestId('session-pin-sess_parser').click();
  await page.getByTestId('view-tab-subagents').click();
  await page.getByTestId('agent-hub').waitFor();
  assert((await page.locator('.agent-roster .agent-row').count()) >= 2, 'roster rows');
  await page.getByTestId('subagent-row-sub_2').waitFor();
  await page.getByTestId('subagent-row-sub_2').click();
  await page.waitForFunction(() =>
    document
      .querySelector('[data-testid="subagent-inspector"]')
      ?.textContent?.includes('Run focused parser tests'),
  );
  await page.getByTestId('subagent-filter').fill('inspect');
  await page.waitForFunction(
    () => document.querySelectorAll('.agent-roster .agent-row').length === 1,
  );
  await page.getByTestId('subagent-filter').fill('');
  await page.getByTestId('statusline-debug').click();
  await page.waitForFunction(
    () =>
      document.querySelector('[data-testid="view-tab-debug"]')?.getAttribute('aria-selected') ===
      'true',
  );
  await fresh('empty');
  await page.getByTestId('style-select').selectOption('pulse');
  await page.waitForFunction(() => document.documentElement.getAttribute('data-style') === 'pulse');
  await page.getByTestId('welcome-banner').waitFor();
  assert(
    (await page.getByTestId('welcome-banner').innerText()).includes('automata'),
    'welcome banner',
  );
  await page.evaluate(() => localStorage.removeItem('automata.style'));
  await fresh('showcase');
  consoleErrors.splice(
    0,
    consoleErrors.length,
    ...consoleErrors.filter(
      (message) =>
        !(
          message.startsWith('pulse style exposes statusline, session pin/filter and Agent Hub:') &&
          message.includes('404 (Not Found)')
        ),
    ),
  );
});

await test('web E2E matrix recorded no unexpected console or page errors', async () => {
  const unexpectedErrors = consoleErrors.filter(
    (message) =>
      !(
        message.startsWith('pulse style exposes statusline, session pin/filter and Agent Hub:') &&
        message.includes('404 (Not Found)')
      ),
  );
  assert(unexpectedErrors.length === 0, 'console errors: ' + unexpectedErrors.join('; '));
});

await browser.close();
server.kill();
console.log(`\n${passed} passed, ${failures.length} failed`);
if (failures.length) {
  for (const failure of failures) console.log(`\n--- ${failure.name} ---\n${failure.error}`);
  process.exit(1);
}
