import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';

const [phase, executable, expected, output] = process.argv.slice(2);
assert(process.env.GITHUB_ACTIONS === 'true', 'Use the isolated Windows release QA runner');
assert(['clean', 'upgrade'].includes(phase) && existsSync(executable) && /^\d+\.\d+\.\d+$/.test(expected));
mkdirSync(output, { recursive: true });

const port = 9469;
const url = 'http://127.0.0.1:' + port + '/json/list';
const profile = mkdtempSync(join(tmpdir(), 'veliora-release-'));
let child;
let ws;
let sequence = 0;
const pending = new Map();

async function poll(action, deadline, label) {
  const end = Date.now() + deadline;
  while (Date.now() < end) {
    const value = await action();
    if (value) return value;
    await delay(65);
  }
  throw new Error('Timed out: ' + label);
}
function command(method, args = {}) {
  const id = ++sequence;
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      pending.delete(id);
      reject(new Error('WebView2 command expired: ' + method));
    }, 3500);
    pending.set(id, { resolve, reject, timer });
    ws.send(JSON.stringify({ id, method, params: args }));
  });
}
async function evaluate(expression) {
  const { result, exceptionDetails } = await command('Runtime.evaluate', {
    expression, awaitPromise: true, returnByValue: true,
  });
  if (exceptionDetails) throw new Error(exceptionDetails.exception?.value ?? exceptionDetails.text);
  return result.value;
}
const invoke = (name, args = {}) => evaluate(
  'window.__TAURI_INTERNALS__.invoke(' + JSON.stringify(name) + ',' + JSON.stringify(args) + ')',
);
async function start() {
  child = spawn(resolve(executable), ['--no-elevate'], {
    cwd: dirname(resolve(executable)),
    env: { ...process.env, WEBVIEW2_USER_DATA_FOLDER: profile,
      WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: '--remote-debugging-port=' + port },
  });
  child.once('error', (error) => console.error('VELIORA spawn failed:', error.message));
  await attach();
}
async function attach(timeoutMs = 45000) {
  let observed = [];
  let page;
  try {
    page = await poll(async () => {
    try {
      const pages = await fetch(url, { signal: AbortSignal.timeout(1000) }).then(r => r.json());
      observed = pages.filter(p => p.type === 'page').map(p => p.url);
      return pages.find(p => p.type === 'page' && /^https?:\/\/tauri\.localhost\//.test(p.url));
    } catch { return undefined; }
  }, timeoutMs, 'VELIORA WebView2');
  } catch (error) {
    console.error('Observed WebView pages:', JSON.stringify(observed));
    console.error('Windows child state:', JSON.stringify({ pid: child?.pid, exit: child?.exitCode, signal: child?.signalCode }));
    throw error;
  }
  ws = new WebSocket(page.webSocketDebuggerUrl);
  await new Promise((resolve, reject) => {
    ws.addEventListener('open', resolve, { once: true });
    ws.addEventListener('error', reject, { once: true });
  });
  ws.addEventListener('message', ({ data }) => {
    const item = JSON.parse(data);
    const waiter = pending.get(item.id);
    if (!waiter) return;
    clearTimeout(waiter.timer);
    pending.delete(item.id);
    if (item.error) waiter.reject(new Error(item.error.message));
    else waiter.resolve(item.result);
  });
  await poll(() => evaluate('Boolean(window.__TAURI_INTERNALS__ && document.querySelector("main h1"))'), 15000, 'VELIORA home');
}
async function click(label) {
  const script = '(label=>{const b=[...document.querySelectorAll("button")].find(b=>!b.disabled&&b.textContent.trim()===label);if(!b)return false;b.click();return true;})(' + JSON.stringify(label) + ')';
  assert(await evaluate(script), 'Button unavailable: ' + label);
}
async function screenshot(name) {
  const { data } = await command('Page.captureScreenshot', { format: 'png' });
  writeFileSync(join(output, name + '.png'), Buffer.from(data, 'base64'));
}
async function stop() {
  if (ws?.readyState === WebSocket.OPEN) {
    await evaluate('void window.__TAURI_INTERNALS__.invoke("quit_app")').catch(() => {});
    ws.close();
  }
  if (child?.exitCode === null && child.signalCode === null) {
    try { await poll(() => child.exitCode !== null || child.signalCode !== null, 12000, 'exit of VELIORA'); }
    catch (error) {
      child.kill();
      throw error;
    }
  }
}
async function settings() {
  await evaluate('document.querySelector("[data-route=settings]").click()');
  await poll(() => evaluate('document.querySelector("main h1")?.textContent === "Настройки"'), 8000, 'Settings');
}
const installedPath = resolve(executable).replaceAll("'", "''");
function powershell(script) {
  return execFileSync('powershell.exe', ['-NoProfile', '-NonInteractive', '-Command', script], {
    encoding: 'utf8', windowsHide: true,
  }).trim();
}
function fileVersion() {
  try { return powershell("(Get-Item -LiteralPath '" + installedPath + "').VersionInfo.ProductVersion"); }
  catch { return ''; }
}
function installedProcesses() {
  const script = "$matching=@(Get-Process -Name VELIORA -ErrorAction SilentlyContinue | Where-Object Path -IEQ '"
    + installedPath + "'); ConvertTo-Json -Compress -InputObject @($matching | Select-Object Id,@{Name='MainWindowHandle';Expression={$_.MainWindowHandle.ToInt64()}})";
  return JSON.parse(powershell(script));
}
function closeStartedWindow(pid) {
  assert(Number.isInteger(pid) && pid > 0);
  const statement = "$p=Get-Process -Id " + pid + "; if($p.Path -ine '" + installedPath
    + "') { throw 'Unexpected updater process path' }; $p.CloseMainWindow()";
  assert.equal(powershell(statement), 'True', 'Updated VELIORA refused its normal close request');
}

let failed = false;
try {
  await start();
  const installed = (await invoke('app_info')).version;
  const started = Date.now();
  if (phase === 'clean') {
    assert.equal(installed, expected);
    const pages = { catalog: 'Каталог обходов', zapret: 'Zapret', telegram: 'Telegram',
      appearance: 'Оформление', logs: 'Журнал', settings: 'Настройки' };
    for (const [route, heading] of Object.entries(pages)) {
      const selector = JSON.stringify('[data-route=' + route + ']');
      assert(await evaluate('Boolean(document.querySelector(' + selector + '))'), 'Missing route: ' + route);
      await evaluate('document.querySelector(' + selector + ').click()');
      await poll(() => evaluate('document.querySelector("main h1")?.textContent?.trim().startsWith('
        + JSON.stringify(heading) + ')'), 15000, 'page: ' + route);
    }
    const check = await invoke('managed_target_diagnostics', { input: 'example.com', service: null });
    assert(check.checks.some(c => c.stage === 'Функции сервиса' && c.result === 'manual'));
    const added = await invoke('managed_site_add', { input: 'https://example.net' });
    assert.equal(added.domain, 'example.net');
    const config = await invoke('config_get');
    assert(config.zapret.managedSites.some(site => site.domain === 'example.net'));
    await screenshot('clean-installed-' + expected);
    console.log(JSON.stringify({ cleanInstallation: installed, navigation: 'six routes checked', elapsedMs: Date.now() - started }));
  } else {
    assert.notEqual(installed, expected);
    const config = await invoke('config_get');
    config.app.reduceTransparency = true;
    config.app.tray = false;
    config.app.showSplash = false;
    config.app.closeToTray = false;
    config.tgws.port = 32144;
    await invoke('config_set', { config });
    await invoke('managed_site_add', { input: 'https://example.net' });
    await poll(() => evaluate('document.querySelector("[role=dialog] h2")?.textContent === ' + JSON.stringify('VELIORA ' + expected)), 29000, 'automatic update notification from GitHub');
    await delay(450);
    await screenshot('old-' + installed + '-offer');
    console.log('Original ' + installed + ' displayed the automatic update offer.');
    await click('Напомнить позже');
    await settings();
    await click('Проверить обновления');
    await poll(() => evaluate('document.querySelector("[role=dialog] h2")?.textContent === ' + JSON.stringify('VELIORA ' + expected)), 29000, 'manual update notification');
    await delay(450);
    await click('Обновить сейчас');
    const capture = await poll(async () => {
      try { return await evaluate('document.querySelector(".app-update-progress")?.textContent'); }
      catch { return child.exitCode !== null ? 'handoff' : undefined; }
    }, 25000, 'download progress');
    if (capture !== 'handoff') await screenshot('old-' + installed + '-download').catch(() => {});
    await poll(() => child.exitCode !== null, 105000, 'old process hands off to NSIS');
    ws.close();
    ws = undefined;
    child = undefined;
    await poll(() => fileVersion().startsWith(expected), 90000, 'installed executable version');
    console.log('Signed installation completed from ' + installed + ' to ' + fileVersion());
    let automaticallyRelaunched = true;
    try {
      await attach(4500);
    } catch {
      const autoStart = await poll(() => {
        const windows = installedProcesses().filter(process => process.MainWindowHandle !== 0);
        return windows.length === 1 ? windows[0] : null;
      }, 12000, 'visible application launched by the installer').catch(() => undefined);
      automaticallyRelaunched = Boolean(autoStart);
      if (autoStart) {
        console.log('Installer relaunched VELIORA with a visible window; its debugger environment was not inherited.');
        closeStartedWindow(autoStart.Id);
        await poll(() => !installedProcesses().some(process => process.Id === autoStart.Id), 15000, 'normal exit after automatic relaunch');
      } else {
        assert.equal(installedProcesses().length, 0, 'Updated executable exists without an observable window');
      }
      await start();
    }
    assert.equal((await invoke('app_info')).version, expected);
    const after = await invoke('config_get');
    assert.equal(after.app.reduceTransparency, true);
    assert.equal(after.app.tray, false);
    assert.equal(after.app.showSplash, false);
    assert.equal(after.tgws.port, 32144);
    assert(after.zapret.managedSites.some(site => site.domain === 'example.net'));
    const upToDate = await invoke('app_update_check');
    assert.equal(upToDate.latest, expected);
    assert.equal(upToDate.offer, null);
    await settings();
    await poll(() => evaluate('[...document.querySelectorAll("button")].some(b=>!b.disabled&&b.textContent.trim()==="Проверить обновления")'), 25000, 'ready to check again');
    await click('Проверить обновления');
    await poll(() => evaluate('(()=>{const versions=[...document.querySelectorAll(".app-update-details dd")];return versions[0]?.textContent===' + JSON.stringify(expected) + ' && versions[1]?.textContent===' + JSON.stringify(expected) + '})()'), 25000, 'installed and latest version visible in Settings');
    await evaluate('document.querySelector(".app-update-details").closest("section").scrollIntoView({block:"center",behavior:"instant"})');
    await delay(450);
    await screenshot('updated-' + installed + '-to-' + expected);
    console.log(JSON.stringify({ from: installed, to: expected, automaticallyRelaunched, showedProgress: capture !== 'handoff', settingsPreserved: true }));
  }
} catch (error) {
  failed = true;
  throw error;
} finally {
  try { await stop(); }
  catch (error) {
    if (!failed) throw error;
    console.error('Cleanup:', error.message);
  }
}
