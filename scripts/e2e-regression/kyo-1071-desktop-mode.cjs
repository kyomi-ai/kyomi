// SPDX-License-Identifier: AGPL-3.0-or-later
// Desktop (personal mode) keeps SQL editor tabs and the sync cache across
// reloads, using the existing SQL editor keys.
//
// Run against a personal-mode test server with its UI built:
//   NODE_PATH=<repo>/node_modules KYOMI_BASE_URL=http://127.0.0.1:3272 \
//     node scripts/e2e-regression/kyo-1071-desktop-mode.cjs
const { chromium } = require('playwright');
const assert = require('node:assert/strict');

const BASE = (process.env.KYOMI_BASE_URL || `http://localhost:${process.env.PORT || '3272'}`).replace(/\/$/, '');
const PG = {
  host: process.env.E2E_PG_HOST || 'localhost',
  port: Number(process.env.E2E_PG_PORT || 5433),
  database: process.env.E2E_PG_DATABASE || 'kyomi_kyo1071_src',
  user: process.env.E2E_PG_USER || 'kyomi',
  password: process.env.E2E_PG_PASSWORD || 'password',
};

let wasmText = null;
async function postServerFn(page, name, options) {
  if (wasmText === null) {
    const html = await (await page.request.get(`${BASE}/`)).text();
    const wasmPath = html.match(/\/kyomi-ui-[0-9a-f]+_bg\.wasm/)[0];
    wasmText = (await (await page.request.get(BASE + wasmPath)).body()).toString('latin1');
  }
  const match = wasmText.match(new RegExp(`/leptos-api/${name}(\\d{19,20})`));
  if (!match) throw new Error(`server fn ${name} not found in the served wasm`);
  let last;
  for (const path of [match[0], match[0].slice(0, -1)]) {
    const response = await page.request.post(BASE + path, options);
    const text = await response.text();
    if (response.status() === 400 && /Could not find a server function/.test(text)) {
      last = { response, text };
      continue;
    }
    if (response.status() !== 200) {
      throw new Error(`${name} failed: ${response.status()} ${text}`);
    }
    return text ? JSON.parse(text) : null;
  }
  throw new Error(`${name} failed: ${last?.response.status()} ${last?.text}`);
}

async function eventually(check, what, timeout = 10000) {
  const deadline = Date.now() + timeout;
  while (Date.now() < deadline) {
    if (await check()) return;
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  throw new Error(`timed out waiting for ${what}`);
}

async function storageState(page) {
  return await page.evaluate(async () => {
    const ls = {};
    for (let i = 0; i < localStorage.length; i++) {
      const key = localStorage.key(i);
      ls[key] = localStorage.getItem(key);
    }
    const keys = {};
    for (const info of await indexedDB.databases()) {
      const db = await new Promise((resolve, reject) => {
        const request = indexedDB.open(info.name);
        request.onsuccess = () => resolve(request.result);
        request.onerror = () => reject(request.error);
      });
      keys[info.name] = {};
      for (const storeName of db.objectStoreNames) {
        keys[info.name][storeName] = await new Promise((resolve, reject) => {
          const request = db.transaction(storeName, 'readonly').objectStore(storeName).getAllKeys();
          request.onsuccess = () => resolve(request.result);
          request.onerror = () => reject(request.error);
        });
      }
      db.close();
    }
    return { ls, keys };
  });
}

async function runSql(page, sqlText, marker) {
  await page.goto(`${BASE}/sql-editor`);
  await page.getByRole('heading', { name: 'SQL Editor' }).waitFor();
  await page.locator('textarea.kode-hidden-textarea').waitFor();
  await page.waitForTimeout(1500);
  const editor = page.locator('textarea.kode-hidden-textarea');
  await editor.focus();
  await page.keyboard.press(process.platform === 'darwin' ? 'Meta+A' : 'Control+A');
  await page.keyboard.press('Backspace');
  await page.keyboard.insertText(sqlText);
  await page.waitForTimeout(250);
  await page.getByRole('button', { name: 'Run Query' }).click();
  await page.getByText(marker).first().waitFor({ timeout: 30000 });
  await eventually(
    async () => {
      const state = await storageState(page);
      return Object.values(state.ls).some((value) => value && value.includes(marker));
    },
    `SQL state containing ${marker}`,
  );
}

(async () => {
  const browser = await chromium.launch({
    headless: true,
    args: ['--use-mock-keychain', '--password-store=basic'],
  });
  try {
    const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
    const page = await context.newPage();
    page.setDefaultTimeout(30000);
    const slug = `kyo1071-desktop-${Date.now()}`;
    await page.goto(`${BASE}/`);
    await page.locator('body:not([data-ssr])').waitFor({ state: 'attached' });
    await page.waitForTimeout(1500);
    await postServerFn(page, 'create_datasource_modal', {
      data: {
        name: `KYO1071 ${slug}`,
        slug,
        datasource_type: 'postgres',
        connection_config: {
          host: PG.host,
          port: PG.port,
          database: PG.database,
          ssl_mode: 'disable',
        },
        credentials: { username: PG.user, password: PG.password },
      },
    });
    await runSql(page, `SELECT 'DESKTOP_MARKER' AS secret`, 'DESKTOP_MARKER');
    const before = await storageState(page);
    assert(String(before.ls['sql-editor-storage'] || '').includes('DESKTOP_MARKER'), 'legacy SQL key is not used');
    assert.equal(
      Object.keys(before.ls).some((key) => key.startsWith('kyomi:sql-editor:')),
      false,
      'personal mode used per-person SQL keys',
    );
    assert.equal(before.ls['kyomi:sqlEditor:lastDatasourceSlug'], slug);
    assert(
      before.keys['kyomi-sync']?.entity_cache?.some((key) => String(key).startsWith('user-local\u0000')),
      'sync cache is not kept for the desktop local user',
    );

    await page.evaluate(() => {
      localStorage.setItem(
        'kyomi:data:fence',
        'signout-begin:1700000000000-1~',
      );
    });
    await page.reload();
    await page.getByText('DESKTOP_MARKER').first().waitFor({ timeout: 30000 });
    const after = await storageState(page);
    assert(String(after.ls['sql-editor-storage'] || '').includes('DESKTOP_MARKER'), 'SQL state lost on reload');
    assert.equal(after.ls['kyomi:sqlEditor:lastDatasourceSlug'], slug);
    assert(
      !String(after.ls['kyomi:data:fence'] || '').startsWith('signout'),
      'personal mode left a non-writable sign-out fence',
    );
    assert(
      after.keys['kyomi-sync']?.entity_cache?.some((key) => String(key).startsWith('user-local\u0000')),
      'sync cache lost on reload',
    );
    console.log('PASS');
  } catch (error) {
    console.error('FAIL', error);
    process.exitCode = 1;
  } finally {
    await browser.close();
  }
})();
