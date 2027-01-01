// SPDX-License-Identifier: AGPL-3.0-or-later
// Browser data is kept per person and workspace, and cleared at sign-out.
//
// Run against a self-hosted test server with its UI built:
//   PSQL="psql postgresql://kyomi:password@localhost:5433/kyomi_kyo1071" \
//   E2E_REDIS_URL=redis://127.0.0.1:6379 \
//   NODE_PATH=<repo>/node_modules KYOMI_BASE_URL=http://127.0.0.1:3271 \
//     node scripts/e2e-regression/kyo-1071-browser-data.cjs
//
// The server also needs a Google OAuth client id/secret configured so the
// Google sign-in button is rendered. E2E_REDIS_URL points at the server's
// throwaway Redis; the rate-limit buckets are emptied between scenarios so
// the many sign-ins stay under the login rate limit.
const { chromium } = require('playwright');
const assert = require('node:assert/strict');
const { execFileSync } = require('node:child_process');
const net = require('node:net');

const BASE = (process.env.KYOMI_BASE_URL || `http://localhost:${process.env.PORT || '3271'}`).replace(/\/$/, '');
const SHOTS = process.env.SHOTS;
const [PSQL, ...PSQL_ARGS] = (process.env.PSQL || '').split(' ').filter(Boolean);
if (!PSQL) {
  throw new Error('set PSQL to the throwaway database command, e.g. PSQL="psql postgresql://..."');
}
const PG = {
  host: process.env.E2E_PG_HOST || 'localhost',
  port: Number(process.env.E2E_PG_PORT || 5433),
  database: process.env.E2E_PG_DATABASE || 'kyomi_kyo1071',
  user: process.env.E2E_PG_USER || 'kyomi',
  password: process.env.E2E_PG_PASSWORD || 'password',
};
const REDIS_URL = process.env.E2E_REDIS_URL || '';
if (!REDIS_URL) {
  throw new Error('set E2E_REDIS_URL to the throwaway Redis URL, e.g. E2E_REDIS_URL=redis://127.0.0.1:6379');
}
const REDIS = new URL(REDIS_URL);

const WORKSPACE = 'ws_kyo1071_browser';
const WORKSPACE_2 = 'ws_kyo1071_browser_2';
// bcrypt hashes for Pass1071!A and Pass1071!B.
const PERSON_A = {
  id: 'usr_kyo1071_browser_a',
  name: 'KYO1071 Person A',
  email: 'kyo1071-a@example.com',
  password: 'AlicePass1071!',
};
const PERSON_B = {
  id: 'usr_kyo1071_browser_b',
  name: 'KYO1071 Person B',
  email: 'kyo1071-b@example.com',
  password: 'BobPass1071!',
};
const HASH_A = '$2b$10$brD1oe27IvQn/pIUa8ioxe2WMuMjRQ5CTEQLINwNAxvzT3MdVL31i';
const HASH_B = '$2b$10$Gg7C4pEjlvcSmpujRRUPS.phy0hJf9xBZpAvs2ocbUxbzhpL3RbkW';
const CHAT_A = 'ses_kyo1071_browser_a';
const CHAT_B = 'ses_kyo1071_browser_b';
const CHAT_A_TITLE = 'KYO1071 chat A';
const CHAT_B_TITLE = 'KYO1071 chat B';

const sql = (query) =>
  execFileSync(PSQL, [...PSQL_ARGS, '-v', 'ON_ERROR_STOP=1', '-qtAc', query]).toString().trim();

function resetDatabase() {
  sql(`
    DELETE FROM sql_query_history WHERE user_id IN ('${PERSON_A.id}', '${PERSON_B.id}');
    DELETE FROM refresh_tokens WHERE user_id IN ('${PERSON_A.id}', '${PERSON_B.id}');
    DELETE FROM user_datasource_preferences WHERE user_id IN ('${PERSON_A.id}', '${PERSON_B.id}');
    DELETE FROM user_datasource_credentials WHERE workspace_id IN ('${WORKSPACE}', '${WORKSPACE_2}');
    DELETE FROM datasource_configs WHERE workspace_id IN ('${WORKSPACE}', '${WORKSPACE_2}');
    DELETE FROM chat_messages WHERE session_id IN ('${CHAT_A}', '${CHAT_B}');
    DELETE FROM chat_sessions WHERE workspace_id IN ('${WORKSPACE}', '${WORKSPACE_2}');
    DELETE FROM sync_log WHERE workspace_id IN ('${WORKSPACE}', '${WORKSPACE_2}');
    DELETE FROM dashboard_views WHERE workspace_id IN ('${WORKSPACE}', '${WORKSPACE_2}');
    DELETE FROM dashboards WHERE workspace_id IN ('${WORKSPACE}', '${WORKSPACE_2}');
    DELETE FROM workspace_users WHERE workspace_id IN ('${WORKSPACE}', '${WORKSPACE_2}');
    DELETE FROM workspaces WHERE workspace_id IN ('${WORKSPACE}', '${WORKSPACE_2}');
    DELETE FROM user_auth_methods WHERE user_id IN ('${PERSON_A.id}', '${PERSON_B.id}');
    DELETE FROM users WHERE user_id IN ('${PERSON_A.id}', '${PERSON_B.id}');
  `);
  sql(`
    INSERT INTO users (user_id, email, name, active, verified, terms_accepted_at, terms_accepted_version, created_at, updated_at, last_workspace_id)
    VALUES
      ('${PERSON_A.id}', '${PERSON_A.email}', 'KYO1071 Person A', true, true, now(), '1.0', now(), now(), '${WORKSPACE}'),
      ('${PERSON_B.id}', '${PERSON_B.email}', 'KYO1071 Person B', true, true, now(), '1.0', now(), now(), '${WORKSPACE}');
    INSERT INTO user_auth_methods (user_id, auth_type, auth_data, active, created_at)
    VALUES
      ('${PERSON_A.id}', 'password', '{"hash":"${HASH_A}"}'::json, true, now()),
      ('${PERSON_B.id}', 'password', '{"hash":"${HASH_B}"}'::json, true, now());
    INSERT INTO workspaces (workspace_id, name, admin_email, owner_user_id, status, subscription_tier, subscription_status, trial_ends_at, user_limit, ai_bundle_balance_usd, settings, created_at, updated_at)
    VALUES
      ('${WORKSPACE}', 'KYO1071 Browser', '${PERSON_A.email}', '${PERSON_A.id}', 'active', 'cloud', 'active', NULL, NULL, 5.0, '{}'::json, now(), now()),
      ('${WORKSPACE_2}', 'KYO1071 Browser 2', '${PERSON_A.email}', '${PERSON_A.id}', 'active', 'cloud', 'active', NULL, NULL, 5.0, '{}'::json, now(), now());
    INSERT INTO workspace_users (workspace_id, user_id, role, active, created_at)
    VALUES
      ('${WORKSPACE}', '${PERSON_A.id}', 'workspace_admin', true, now()),
      ('${WORKSPACE}', '${PERSON_B.id}', 'workspace_admin', true, now()),
      ('${WORKSPACE_2}', '${PERSON_A.id}', 'workspace_admin', true, now());
    INSERT INTO chat_sessions (session_id, user_id, workspace_id, title, model, session_type, created_at, updated_at, shared)
    VALUES
      ('${CHAT_A}', '${PERSON_A.id}', '${WORKSPACE}', '${CHAT_A_TITLE}', 'claude-haiku-4-5', 'chat', now(), now(), false),
      ('${CHAT_B}', '${PERSON_B.id}', '${WORKSPACE}', '${CHAT_B_TITLE}', 'claude-haiku-4-5', 'chat', now(), now(), false);
  `);
}

// Minimal RESP client for the throwaway Redis — enough for SCAN and DEL, no
// dependency. Replies: +simple, -error, :integer, $bulk, *array.
function parseReply(buf, offset) {
  if (offset >= buf.length) return null;
  const type = String.fromCharCode(buf[offset]);
  const eol = buf.indexOf('\r\n', offset + 1);
  if (eol === -1) return null;
  const line = buf.subarray(offset + 1, eol).toString();
  if (type === '+') return { value: line, offset: eol + 2 };
  if (type === '-') throw new Error(`redis error: ${line}`);
  if (type === ':') return { value: Number(line), offset: eol + 2 };
  if (type === '$') {
    const length = Number(line);
    if (length === -1) return { value: null, offset: eol + 2 };
    const start = eol + 2;
    if (buf.length < start + length + 2) return null;
    return { value: buf.subarray(start, start + length).toString(), offset: start + length + 2 };
  }
  if (type === '*') {
    const count = Number(line);
    if (count === -1) return { value: null, offset: eol + 2 };
    const value = [];
    let pos = eol + 2;
    for (let i = 0; i < count; i++) {
      const item = parseReply(buf, pos);
      if (!item) return null;
      value.push(item.value);
      pos = item.offset;
    }
    return { value, offset: pos };
  }
  throw new Error(`unexpected redis reply type ${type}`);
}

function redisSend(args) {
  return new Promise((resolve, reject) => {
    const socket = net.connect({ host: REDIS.hostname, port: Number(REDIS.port || 6379) });
    socket.setTimeout(10000, () => socket.destroy(new Error(`redis timed out talking to ${REDIS.host}`)));
    socket.on('error', reject);
    let reply = Buffer.alloc(0);
    socket.on('data', (chunk) => {
      reply = Buffer.concat([reply, chunk]);
      let parsed;
      try {
        parsed = parseReply(reply, 0);
      } catch (error) {
        socket.destroy();
        reject(error);
        return;
      }
      if (!parsed) return;
      socket.end();
      resolve(parsed.value);
    });
    let payload = `*${args.length}\r\n`;
    for (const arg of args) {
      const text = String(arg);
      payload += `$${Buffer.byteLength(text)}\r\n${text}\r\n`;
    }
    socket.write(payload);
  });
}

// The login rate limiter allows a fixed number of sign-ins per window per
// address; this suite signs in far more often than the production limit, so
// between scenarios the rate-limit buckets are emptied — an environment
// reset like resetDatabase(), not a weakened check.
async function resetRateLimits() {
  const keys = [];
  let cursor = '0';
  do {
    const [next, batch] = await redisSend(['SCAN', cursor, 'MATCH', 'ratelimit:*', 'COUNT', '500']);
    cursor = next;
    keys.push(...batch);
  } while (cursor !== '0');
  if (keys.length) await redisSend(['DEL', ...keys]);
}

let wasmText = null;
async function serverFnPathCandidates(page, name) {
  if (wasmText === null) {
    const html = await (await page.request.get(`${BASE}/`)).text();
    const wasmPath = html.match(/\/kyomi-ui-[0-9a-f]+_bg\.wasm/)[0];
    wasmText = (await (await page.request.get(BASE + wasmPath)).body()).toString('latin1');
  }
  const match = wasmText.match(new RegExp(`/leptos-api/${name}(\\d{19,20})`));
  if (!match) throw new Error(`server fn ${name} not found in the served wasm`);
  return [match[0], match[0].slice(0, -1)];
}

async function postServerFn(page, name, options) {
  let last;
  for (const path of await serverFnPathCandidates(page, name)) {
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

async function postJson(page, name, data) {
  return await postServerFn(page, name, { data });
}

async function postForm(page, name, form) {
  return await postServerFn(page, name, { form });
}

async function submitLogin(page, person) {
  await page.locator('body:not([data-ssr])').waitFor({ state: 'attached' });
  await page.locator('input[name="email"]').first().fill(person.email);
  await page.locator('input[name="password"]').first().fill(person.password);
  await page.getByRole('button', { name: 'Sign In', exact: true }).click();
  await page.waitForURL((url) => !url.pathname.startsWith('/login'), { timeout: 30000 });
  await page.getByRole('button', { name: new RegExp(person.name) }).waitFor({ timeout: 30000 });
}

async function signIn(page, person) {
  await page.goto(`${BASE}/login`);
  await submitLogin(page, person);
}

async function signOutFromMenu(page) {
  await page.getByRole('button', { name: /KYO1071 Person/ }).click();
  await page.getByRole('button', { name: 'Logout', exact: true }).click();
  await page.waitForURL((url) => url.pathname === '/login', { timeout: 30000 });
}

async function shot(page, name) {
  if (SHOTS) await page.screenshot({ path: `${SHOTS}/${name}.png`, fullPage: true });
}

async function dumpStorage(page) {
  return await page.evaluate(async () => {
    const ls = {};
    for (let i = 0; i < localStorage.length; i++) {
      const key = localStorage.key(i);
      ls[key] = localStorage.getItem(key);
    }
    const ss = {};
    for (let i = 0; i < sessionStorage.length; i++) {
      const key = sessionStorage.key(i);
      ss[key] = sessionStorage.getItem(key);
    }
    const dbs = [];
    for (const info of await indexedDB.databases()) {
      const db = await new Promise((resolve, reject) => {
        const request = indexedDB.open(info.name);
        request.onsuccess = () => resolve(request.result);
        request.onerror = () => reject(request.error);
      });
      const stores = {};
      for (const storeName of db.objectStoreNames) {
        stores[storeName] = await new Promise((resolve, reject) => {
          const request = db.transaction(storeName, 'readonly').objectStore(storeName).getAll();
          request.onsuccess = () => resolve(request.result);
          request.onerror = () => reject(request.error);
        });
      }
      db.close();
      dbs.push({ name: info.name, version: info.version, stores });
    }
    return { ls, ss, dbs };
  });
}

function personalStorageKeys(storage) {
  return Object.keys(storage.ls).filter(
    (key) =>
      key === 'sql-editor-storage' ||
      key === 'kyomi:sqlEditor:lastDatasourceSlug' ||
      key.startsWith('kyomi:sql-editor:'),
  );
}

function syncRows(storage) {
  const db = storage.dbs.find((entry) => entry.name === 'kyomi-sync');
  if (!db) return [];
  return [...(db.stores.entity_cache || []), ...(db.stores.sync_cursors || [])];
}

function chartRows(storage) {
  const db = storage.dbs.find((entry) => entry.name === 'kyomi-chartml-cache');
  if (!db) return [];
  return db.stores.entries || [];
}

function textOfStorage(storage) {
  return JSON.stringify(storage);
}

async function eventually(check, what, timeout = 10000) {
  const deadline = Date.now() + timeout;
  while (Date.now() < deadline) {
    if (await check()) return;
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  throw new Error(`timed out waiting for ${what}`);
}

async function createDatasource(page, slug) {
  const result = await postJson(page, 'create_datasource_modal', {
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
  });
  return result.id;
}

async function createChartDashboard(page, slug, marker) {
  return await postForm(page, 'create_dashboard', {
    title: `KYO1071 chart ${marker}`,
    content: `# KYO1071 chart

\`\`\`chartml
type: chart
version: 1
title: "KYO1071 chart ${marker}"
data:
  datasource: ${slug}
  query: SELECT '${marker}' AS label, 1 AS value
visualize:
  type: metric
  value: value
\`\`\`
`,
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
  await page.waitForTimeout(400);
  await eventually(
    async () => {
      const storage = await dumpStorage(page);
      return Object.values(storage.ls).some((value) => value && value.includes(marker));
    },
    `SQL state containing ${marker} to be saved`,
  );
}

async function freezePage(page) {
  const session = await page.context().newCDPSession(page);
  await session.send('Page.setWebLifecycleState', { state: 'frozen' });
  return session;
}

async function thawPage(session) {
  await session.send('Page.setWebLifecycleState', { state: 'active' });
}

async function main() {
  resetDatabase();
  const browser = await chromium.launch({
    headless: true,
    args: ['--use-mock-keychain', '--password-store=basic'],
  });
  const failures = [];
  const scenario = async (name, run) => {
    await resetRateLimits();
    try {
      await run();
      console.log(`PASS ${name}`);
    } catch (error) {
      failures.push(`${name}: ${error.message}`);
      console.error(`FAIL ${name}`, error);
    }
  };
  try {
    // Each scenario uses its own browser context (profile), so state does not
    // carry from one scenario into the next.
    // ── A: sign-out clears everything, in this tab and another open tab ────
    await scenario('A: sign-out clears everything, in this tab and another open tab', async () => {
      const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
      const page = await context.newPage();
      page.setDefaultTimeout(30000);
      await signIn(page, PERSON_A);
      const slug = `kyo1071-a-${Date.now()}`;
      await createDatasource(page, slug);
      await runSql(page, `SELECT 'SQL_MARKER_A' AS secret`, 'SQL_MARKER_A');
      const dashboardId = await createChartDashboard(page, slug, 'CHART_MARKER_A');
      await page.goto(`${BASE}/dashboard/${dashboardId}`);
      await page.getByText('KYO1071 chart CHART_MARKER_A').first().waitFor({ timeout: 30000 });
      await eventually(async () => chartRows(await dumpStorage(page)).length > 0, 'chart cache to be populated');
      await shot(page, 'kyo-1071-a-dashboard');

      await page.goto(`${BASE}/chats`);
      await page.getByText(CHAT_A_TITLE).first().waitFor({ timeout: 30000 });
      await eventually(
        async () => textOfStorage(await dumpStorage(page)).includes(CHAT_A_TITLE),
        'sync cache to contain the signed-in person chat',
      );
      await shot(page, 'kyo-1071-a-chats');

      // A third tab stays awake while the first signs out.
      const tab3 = await context.newPage();
      tab3.setDefaultTimeout(30000);
      await tab3.goto(`${BASE}/chats`);
      await tab3.getByText(CHAT_A_TITLE).first().waitFor({ timeout: 30000 });

      // A second tab keeps a pending SQL editor save while the first signs out.
      const tab2 = await context.newPage();
      tab2.setDefaultTimeout(30000);
      await tab2.goto(`${BASE}/sql-editor`);
      await tab2.getByRole('heading', { name: 'SQL Editor' }).waitFor();
      await tab2.locator('textarea.kode-hidden-textarea').waitFor();
      await tab2.waitForTimeout(1500);
      await tab2.locator('textarea.kode-hidden-textarea').focus();
      await tab2.keyboard.insertText('SELECT \'PENDING_TAB2_MARKER\'');
      const savedBeforeFreeze = await tab2.evaluate(() =>
        Object.values(localStorage).some((value) => value && value.includes('PENDING_TAB2_MARKER')),
      );
      assert.equal(savedBeforeFreeze, false, 'SQL editor save was not debounced before freezing');
      const tab2Session = await freezePage(tab2);

      await signOutFromMenu(page);
      await shot(page, 'kyo-1071-after-sign-out');
      const afterOut = await dumpStorage(page);
      assert.deepEqual(personalStorageKeys(afterOut), [], 'personal SQL storage remains after sign-out');
      assert.equal(syncRows(afterOut).length, 0, 'sync cache data remains after sign-out');
      assert.equal(chartRows(afterOut).length, 0, 'chart cache remains after sign-out');
      assert.equal(afterOut.ss['kyomi.return_to'], undefined, 'return path remains after sign-out');
      assert.equal(afterOut.ls['kyomi-theme'], 'system', 'plain preferences may stay');
      assert(!textOfStorage(afterOut).includes('SQL_MARKER_A'), 'personal SQL data remains after sign-out');
      assert(!textOfStorage(afterOut).includes('CHART_MARKER_A'), 'A chart data remains after sign-out');

      // The awake tab must show sign-in and must not bounce back into the app
      // while the sign-out request is in flight.
      await tab3.waitForURL((url) => url.pathname === '/login', { timeout: 30000 });
      await tab3.waitForTimeout(500);
      assert.equal(new URL(tab3.url()).pathname, '/login', 'awake tab bounced back into the app');

      // Wake the sleeping tab; its pending save must not write and it must clear.
      await thawPage(tab2Session);
      await tab2.waitForURL((url) => url.pathname === '/login', { timeout: 30000 });
      await tab2.waitForTimeout(500);
      assert.equal(new URL(tab2.url()).pathname, '/login', 'sleeping tab bounced back into the app');
      const afterWake = await dumpStorage(tab2);
      assert.deepEqual(personalStorageKeys(afterWake), [], 'sleeping tab wrote data back after sign-out');
      assert.equal(syncRows(afterWake).length, 0, 'sleeping tab left sync data');
      assert.equal(chartRows(afterWake).length, 0, 'sleeping tab left chart data');
      assert(!textOfStorage(afterWake).includes('PENDING_TAB2_MARKER'), 'pending editor state was written back');

      // A different person signs in next on the same sign-in page; browser
      // data stays per person.
      await submitLogin(page, PERSON_B);
      await eventually(
        async () => {
          const current = await dumpStorage(page);
          return (
            current.ls['kyomi:data:owner'] === PERSON_B.id &&
            current.ls['sql-editor-storage'] === undefined &&
            current.ls['kyomi:sqlEditor:lastDatasourceSlug'] === undefined
          );
        },
        'legacy storage to be removed and the signed-in person recorded',
      );
      await page.goto(`${BASE}/sql-editor`);
      await page.getByRole('heading', { name: 'SQL Editor' }).waitFor();
      await page.waitForTimeout(1500);
      assert.equal(await page.getByText('SQL_MARKER_A').count(), 0, 'SQL editor result was not kept per person');
      const sqlText = await page.locator('textarea.kode-hidden-textarea').inputValue();
      assert(!sqlText.includes('SQL_MARKER_A'), 'SQL editor text was not kept per person');
      await page.goto(`${BASE}/chats`);
      await page.getByText(CHAT_B_TITLE).first().waitFor({ timeout: 30000 });
      assert.equal(await page.getByText(CHAT_A_TITLE).count(), 0, 'chat cache was not kept per person');
      const bStorage = await dumpStorage(page);
      assert(!textOfStorage(bStorage).includes('SQL_MARKER_A'), 'browser storage was not kept per person');
      assert(!textOfStorage(bStorage).includes(CHAT_A_TITLE), 'browser storage chat data was not kept per person');
      await context.close();
    });

    // ── B: browser data is kept per person after an expired session
    await scenario('B: browser data is kept per person after an expired session', async () => {
      const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
      const page = await context.newPage();
      page.setDefaultTimeout(30000);
      await signIn(page, PERSON_A);
      const slug = `kyo1071-b-${Date.now()}`;
      await createDatasource(page, slug);
      await runSql(page, `SELECT 'EXPIRED_SQL_MARKER' AS secret`, 'EXPIRED_SQL_MARKER');
      const dashboardId = await createChartDashboard(page, slug, 'EXPIRED_CHART_MARKER');
      await page.goto(`${BASE}/dashboard/${dashboardId}`);
      await page.getByText('KYO1071 chart EXPIRED_CHART_MARKER').first().waitFor({ timeout: 30000 });
      await eventually(
        async () => chartRows(await dumpStorage(page)).length > 0,
        'chart cache to be populated before expiry',
      );
      await page.goto(`${BASE}/chats`);
      await page.getByText(CHAT_A_TITLE).first().waitFor({ timeout: 30000 });
      await eventually(
        async () => textOfStorage(await dumpStorage(page)).includes(CHAT_A_TITLE),
        'sync cache to contain the signed-in person chat before expiry',
      );

      // One awake old tab and one stale tab stay open as A; the stale tab has
      // a pending SQL editor save.
      const awakeStaleTab = await context.newPage();
      awakeStaleTab.setDefaultTimeout(30000);
      await awakeStaleTab.goto(`${BASE}/chats`);
      await awakeStaleTab.getByText(CHAT_A_TITLE).first().waitFor({ timeout: 30000 });
      const staleTab = await context.newPage();
      staleTab.setDefaultTimeout(30000);
      await staleTab.goto(`${BASE}/sql-editor`);
      await staleTab.getByRole('heading', { name: 'SQL Editor' }).waitFor();
      await staleTab.locator('textarea.kode-hidden-textarea').waitFor();
      await staleTab.waitForTimeout(1500);
      await staleTab.locator('textarea.kode-hidden-textarea').focus();
      await staleTab.keyboard.insertText('SELECT \'PENDING_A_TAB_MARKER\'');
      const staleSavedBeforeFreeze = await staleTab.evaluate(() =>
        Object.values(localStorage).some((value) => value && value.includes('PENDING_A_TAB_MARKER')),
      );
      assert.equal(staleSavedBeforeFreeze, false, 'stale tab SQL save was not debounced before freezing');
      const staleTabSession = await freezePage(staleTab);

      // The session ends without a sign-out. Seed legacy keys right before B
      // signs in.
      await context.clearCookies();
      await page.goto(`${BASE}/login?redirect=%2Fchats`);
      await page.evaluate(() => {
        localStorage.setItem('sql-editor-storage', 'LEGACY_SQL_MARKER');
        localStorage.setItem('kyomi:sqlEditor:lastDatasourceSlug', 'LEGACY_SQL_SLUG');
      });
      await page.evaluate(
        (markers) => {
          window.__kyoSeenMarkers = false;
          const check = () => {
            const text = document.body ? document.body.innerText : '';
            if (markers.some((marker) => text.includes(marker))) window.__kyoSeenMarkers = true;
          };
          new MutationObserver(check).observe(document.documentElement, {
            subtree: true,
            childList: true,
            characterData: true,
          });
          setInterval(check, 20);
        },
        [
          'SQL_MARKER_A',
          'EXPIRED_SQL_MARKER',
          'LEGACY_SQL_MARKER',
          'LEGACY_SQL_SLUG',
          CHAT_A_TITLE,
        ],
      );
      await submitLogin(page, PERSON_B);
      await page.waitForURL((url) => url.pathname === '/chats', { timeout: 30000 });
      await page.getByText(CHAT_B_TITLE).first().waitFor({ timeout: 30000 });
      await eventually(
        async () => {
          const current = await dumpStorage(page);
          return !textOfStorage(current).includes('EXPIRED_SQL_MARKER')
            && chartRows(current).length === 0
            && !textOfStorage(current).includes('LEGACY_SQL_MARKER');
        },
        "person A's browser entries and legacy keys to be removed after B signs in",
      );
      const storage = await dumpStorage(page);
      assert(!textOfStorage(storage).includes(CHAT_A_TITLE), 'browser storage was not kept per person after sign-in');
      assert.equal(storage.ls['sql-editor-storage'], undefined, 'legacy SQL state key remains after sign-in');
      assert.equal(
        storage.ls['kyomi:sqlEditor:lastDatasourceSlug'],
        undefined,
        'legacy SQL datasource key remains after sign-in',
      );
      assert.equal(chartRows(storage).length, 0, 'person A chart cache remains after B signs in');
      assert.equal(await page.evaluate(() => window.__kyoSeenMarkers), false, 'browser data was not kept per person while loading');
      assert.equal(await page.getByText(CHAT_A_TITLE).count(), 0);

      // The awake old tab leaves A's chat page.
      await awakeStaleTab.waitForURL((url) => url.pathname !== '/chats', { timeout: 30000 });
      await awakeStaleTab.waitForTimeout(300);

      // Wake A's stale tab; it must leave the SQL editor and must not write
      // its pending save back under B's session.
      await thawPage(staleTabSession);
      await staleTab.waitForURL((url) => url.pathname !== '/sql-editor', { timeout: 30000 });
      await staleTab.waitForTimeout(500);
      const afterThaw = await dumpStorage(page);
      assert(!textOfStorage(afterThaw).includes('PENDING_A_TAB_MARKER'), 'stale tab wrote its pending SQL save back');
      assert.equal(
        Object.keys(afterThaw.ls).some((key) => key.includes(`|${PERSON_A.id}`)),
        false,
        'stale tab re-created person A SQL storage',
      );
      assert.equal(chartRows(afterThaw).length, 0, 'stale tab re-created chart cache');
      await context.close();
    });

    // ── I: standalone authenticated routes clear another person's data ─────
    await scenario('I: standalone route clears another person\'s browser data', async () => {
      const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
      const page = await context.newPage();
      page.setDefaultTimeout(30000);
      await signIn(page, PERSON_B);
      await page.evaluate(
        ({ owner, sqlKey }) => {
          localStorage.setItem('kyomi:data:owner', owner);
          localStorage.setItem(sqlKey, 'STANDALONE_A_MARKER');
        },
        {
          owner: PERSON_A.id,
          sqlKey: `kyomi:sql-editor:state:${WORKSPACE}|${PERSON_A.id}`,
        },
      );
      await page.goto(`${BASE}/oauth-complete`);
      await page.getByText('Authentication Complete').waitFor({ timeout: 30000 });
      await eventually(
        async () => {
          const storage = await dumpStorage(page);
          return (
            storage.ls['kyomi:data:owner'] === PERSON_B.id &&
            !textOfStorage(storage).includes('STANDALONE_A_MARKER')
          );
        },
        "person A's entries to be removed on a standalone route",
      );
      await context.close();
    });

    // ── C: same person signing in after an expired session keeps their data
    await scenario('C: same person signing in after an expired session keeps their data', async () => {
      const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
      const page = await context.newPage();
      page.setDefaultTimeout(30000);
      await signIn(page, PERSON_A);
      await runSql(page, `SELECT 'SAME_PERSON_MARKER' AS secret`, 'SAME_PERSON_MARKER');
      await context.clearCookies();
      await signIn(page, PERSON_A);
      await page.goto(`${BASE}/sql-editor`);
      await page.getByRole('heading', { name: 'SQL Editor' }).waitFor();
      await page.getByText('SAME_PERSON_MARKER').first().waitFor({ timeout: 30000 });
      await context.close();
    });

    // ── D: workspace switch keeps SQL editor state separate ────────────────
    await scenario('D: workspace switch keeps SQL editor state separate', async () => {
      const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
      const page = await context.newPage();
      page.setDefaultTimeout(30000);
      await signIn(page, PERSON_A);
      const slug = `kyo1071-d-${Date.now()}`;
      await createDatasource(page, slug);
      await runSql(page, `SELECT 'WORKSPACE_ONE_MARKER' AS secret`, 'WORKSPACE_ONE_MARKER');
      await postForm(page, 'switch_workspace', { workspace_id: WORKSPACE_2 });
      await page.reload();
      await page.goto(`${BASE}/sql-editor`);
      await page.getByRole('heading', { name: 'SQL Editor' }).waitFor();
      await page.waitForTimeout(1500);
      assert.equal(await page.getByText('WORKSPACE_ONE_MARKER').count(), 0, 'workspace 2 shows workspace 1 SQL result');
      // The rendered editor content, not the hidden textarea: in kode-leptos
      // the textarea is the IME/input buffer and on_input clears it, so its
      // value is always '' after input and cannot show what was restored.
      assert(
        !(await page.locator('pre.kode-content').textContent()).includes('WORKSPACE_ONE_MARKER'),
        'workspace 2 shows workspace 1 SQL text',
      );
      const editor = page.locator('textarea.kode-hidden-textarea');
      await editor.focus();
      await page.keyboard.insertText('SELECT \'WORKSPACE_TWO_MARKER\'');
      const stateWs1 = `kyomi:sql-editor:state:${WORKSPACE}|${PERSON_A.id}`;
      const datasourceWs1 = `kyomi:sql-editor:datasource:${WORKSPACE}|${PERSON_A.id}`;
      const stateWs2 = `kyomi:sql-editor:state:${WORKSPACE_2}|${PERSON_A.id}`;
      await eventually(
        async () => {
          const storage = await dumpStorage(page);
          const keys = Object.keys(storage.ls)
            .filter((key) => key.startsWith('kyomi:sql-editor:'))
            .sort();
          return (
            keys.length === 3 &&
            keys.includes(stateWs1) &&
            keys.includes(datasourceWs1) &&
            keys.includes(stateWs2) &&
            String(storage.ls[stateWs2] || '').includes('WORKSPACE_TWO_MARKER')
          );
        },
        'per-workspace SQL keys to exist',
      );
      await postForm(page, 'switch_workspace', { workspace_id: WORKSPACE });
      await page.reload();
      await page.goto(`${BASE}/sql-editor`);
      await page.getByText('WORKSPACE_ONE_MARKER').first().waitFor({ timeout: 30000 });
      assert.equal(await page.getByText('WORKSPACE_TWO_MARKER').count(), 0, 'workspace 1 shows workspace 2 SQL result');
      // Rendered editor content — see the workspace 2 check above for why the
      // hidden textarea cannot be read here.
      const restoredText = await page.locator('pre.kode-content').textContent();
      assert(restoredText.includes('WORKSPACE_ONE_MARKER'), 'workspace 1 did not restore its SQL text');
      assert(!restoredText.includes('WORKSPACE_TWO_MARKER'), 'workspace 1 shows workspace 2 SQL text');
      const afterSwitch = await dumpStorage(page);
      assert(
        Object.keys(afterSwitch.ls).includes(stateWs2),
        "same person's other-workspace SQL key was removed",
      );
      assert(
        String(afterSwitch.ls[stateWs2] || '').includes('WORKSPACE_TWO_MARKER'),
        "same person's other-workspace SQL text was removed",
      );
      await context.close();
    });

    // ── E: log out from all devices clears browser data ────────────────────
    await scenario('E: log out from all devices clears browser data', async () => {
      const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
      const page = await context.newPage();
      page.setDefaultTimeout(30000);
      await signIn(page, PERSON_A);
      const otherContext = await browser.newContext();
      const otherPage = await otherContext.newPage();
      await signIn(otherPage, PERSON_A);
      const sameBrowserTab = await context.newPage();
      sameBrowserTab.setDefaultTimeout(30000);
      await sameBrowserTab.goto(`${BASE}/chats`);
      await sameBrowserTab.getByText(CHAT_A_TITLE).first().waitFor({ timeout: 30000 });
      const slug = `kyo1071-e-${Date.now()}`;
      await createDatasource(page, slug);
      const dashboardId = await createChartDashboard(page, slug, 'ALL_DEVICES_CHART');
      await page.goto(`${BASE}/dashboard/${dashboardId}`);
      await page.getByText('KYO1071 chart ALL_DEVICES_CHART').first().waitFor({ timeout: 30000 });
      await eventually(
        async () => chartRows(await dumpStorage(page)).length > 0,
        'chart cache to be populated before logout all',
      );
      await runSql(page, `SELECT 'ALL_DEVICES_MARKER' AS secret`, 'ALL_DEVICES_MARKER');
      await page.goto(`${BASE}/settings/security`);
      await page.getByRole('button', { name: 'Log Out from All Devices' }).waitFor({ timeout: 30000 });
      await page.getByRole('button', { name: 'Log Out from All Devices' }).click();
      await page.getByRole('button', { name: 'Log Out All' }).click();
      await page.waitForURL((url) => url.pathname === '/login', { timeout: 30000 });
      await sameBrowserTab.waitForURL((url) => url.pathname === '/login', { timeout: 30000 });
      const storage = await dumpStorage(page);
      assert.deepEqual(personalStorageKeys(storage), [], 'log out all left SQL storage');
      assert.equal(syncRows(storage).length, 0, 'log out all left sync cache');
      assert.equal(chartRows(storage).length, 0, 'log out all left chart cache');
      await otherContext.close();
      await context.close();
    });

    // ── F: sign-out still completes and warns when clearing fails ──────────
    await scenario('F: sign-out still completes and warns when clearing fails', async () => {
      const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
      const page = await context.newPage();
      page.setDefaultTimeout(30000);
      await signIn(page, PERSON_A);
      const otherTab = await context.newPage();
      otherTab.setDefaultTimeout(30000);
      await otherTab.goto(`${BASE}/chats`);
      await otherTab.getByText(CHAT_A_TITLE).first().waitFor({ timeout: 30000 });
      await createDatasource(page, `kyo1071-f-${Date.now()}`);
      await runSql(page, `SELECT 'CLEAR_FAIL_MARKER' AS secret`, 'CLEAR_FAIL_MARKER');
      await page.evaluate(() => {
        const original = Storage.prototype.removeItem;
        window.__restoreStorageRemove = () => {
          Storage.prototype.removeItem = original;
        };
        Storage.prototype.removeItem = function (key) {
          if (String(key).startsWith('kyomi:sql-editor:')) {
            throw new DOMException('storage blocked', 'SecurityError');
          }
          return original.call(this, key);
        };
      });
      await signOutFromMenu(page);
      assert.equal(new URL(page.url()).searchParams.get('clear_failed'), '1', 'no warning shown after failed clear');
      await page.getByText('Browser data may remain').waitFor({ timeout: 30000 });
      await otherTab.waitForURL(
        (url) => url.pathname === '/login' && url.searchParams.get('clear_failed') === '1',
        { timeout: 30000 },
      );
      await otherTab.getByText('Browser data may remain').waitFor({ timeout: 30000 });
      const afterFailedClear = await dumpStorage(page);
      assert.equal(
        syncRows(afterFailedClear).length,
        0,
        'sign-out stopped clearing sync cache after a local-storage error',
      );
      assert.equal(
        chartRows(afterFailedClear).length,
        0,
        'sign-out stopped clearing chart cache after a local-storage error',
      );
      await page.evaluate(() => window.__restoreStorageRemove && window.__restoreStorageRemove());
      await context.close();
    });

    // ── F2: log out all warns when browser clearing fails ───────────────────
    await scenario('F2: log out all warns when browser clearing fails', async () => {
      const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
      const page = await context.newPage();
      page.setDefaultTimeout(30000);
      await signIn(page, PERSON_A);
      // "Log Out from All Devices" only renders when the person has more than
      // one active session, so this scenario needs a second signed-in session
      // alongside the one under test.
      const secondContext = await browser.newContext();
      const secondPage = await secondContext.newPage();
      secondPage.setDefaultTimeout(30000);
      await signIn(secondPage, PERSON_A);
      await createDatasource(page, `kyo1071-f2-${Date.now()}`);
      await runSql(page, `SELECT 'ALL_CLEAR_FAIL_MARKER' AS secret`, 'ALL_CLEAR_FAIL_MARKER');
      await page.goto(`${BASE}/settings/security`);
      await page.getByRole('button', { name: 'Log Out from All Devices' }).waitFor({ timeout: 30000 });
      await page.evaluate(() => {
        const original = Storage.prototype.removeItem;
        window.__restoreStorageRemove = () => {
          Storage.prototype.removeItem = original;
        };
        Storage.prototype.removeItem = function (key) {
          if (String(key).startsWith('kyomi:sql-editor:')) {
            throw new DOMException('storage blocked', 'SecurityError');
          }
          return original.call(this, key);
        };
      });
      await page.getByRole('button', { name: 'Log Out from All Devices' }).click();
      await page.getByRole('button', { name: 'Log Out All' }).click();
      await page.waitForURL((url) => url.pathname === '/login', { timeout: 30000 });
      assert.equal(new URL(page.url()).searchParams.get('clear_failed'), '1', 'no warning shown after failed clear');
      await page.getByText('Browser data may remain').waitFor({ timeout: 30000 });
      await page.evaluate(() => window.__restoreStorageRemove && window.__restoreStorageRemove());
      await secondContext.close();
      await context.close();
    });

    // ── G: Google sign-in remembers the requested page ─────────────────────
    await scenario('G: Google sign-in remembers the requested page', async () => {
      const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
      const page = await context.newPage();
      page.setDefaultTimeout(30000);
      await page.route('https://accounts.google.com/**', async (route) => {
        // Never let the tab leave Kyomi for the real round trip: stand in for
        // Google with a redirect back to the login page. Aborting the
        // navigation instead would park the tab on a browser error page and
        // destroy the document the checks below run on.
        await route.fulfill({ status: 302, headers: { location: `${BASE}/login` } });
      });
      await page.goto(`${BASE}/chats`);
      await page.waitForURL((url) => url.pathname === '/login');
      assert.equal(
        new URL(page.url()).searchParams.get('redirect'),
        '/chats',
        'sign-in page did not receive the requested page',
      );
      await page.locator('body:not([data-ssr])').waitFor({ state: 'attached' });
      const googleButton = page.getByRole('button', { name: /Google/i });
      await googleButton.waitFor({ timeout: 30000 });
      const googleRequest = page.waitForRequest(
        (request) => request.url().startsWith('https://accounts.google.com/'),
        { timeout: 30000 },
      );
      await googleButton.click({ noWaitAfter: true });
      const request = await googleRequest;
      const authorizationUrl = new URL(request.url());
      assert(authorizationUrl.searchParams.get('redirect_uri').endsWith('/auth/google/callback'));
      // The stand-in redirect commits a fresh /login document (the original
      // one carried ?redirect=/chats); wait for it so the page is stable.
      await page.waitForURL((url) => url.href === `${BASE}/login`, { timeout: 30000 });
      const remembered = await page.evaluate(() => sessionStorage.getItem('kyomi.return_to'));
      assert.equal(remembered, '/chats', 'Google sign-in did not remember the requested page');
      // The callback round trip through real Google needs real OAuth
      // credentials; the choice of return page is unit-tested in auth_refresh.
      await context.close();
    });

    // ── J: an interrupted sign-out fence is recovered on the next sign-in ───
    await scenario('J: an interrupted sign-out fence is recovered on the next sign-in', async () => {
      const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
      const page = await context.newPage();
      page.setDefaultTimeout(30000);
      await signIn(page, PERSON_A);
      await runSql(page, `SELECT 'ORPHAN_A_MARKER' AS secret`, 'ORPHAN_A_MARKER');
      await context.clearCookies();
      await page.goto(`${BASE}/login?redirect=%2Fsql-editor`);
      await page.locator('body:not([data-ssr])').waitFor({ state: 'attached' });
      await page.evaluate(() => {
        localStorage.setItem(
          'kyomi:data:fence',
          `signout-begin:${Date.now() - 30000}-1`,
        );
      });
      await page.locator('input[name="email"]').first().fill(PERSON_B.email);
      await page.locator('input[name="password"]').first().fill(PERSON_B.password);
      await page.getByRole('button', { name: 'Sign In', exact: true }).click();
      await page.waitForURL((url) => url.pathname === '/sql-editor', { timeout: 30000 });
      await page.getByRole('heading', { name: 'SQL Editor' }).waitFor();
      await eventually(
        async () => {
          const storage = await dumpStorage(page);
          return (
            storage.ls['kyomi:data:owner'] === PERSON_B.id &&
            !textOfStorage(storage).includes('ORPHAN_A_MARKER') &&
            String(storage.ls['kyomi:data:fence'] || '').startsWith('signin:')
          );
        },
        'the interrupted sign-out fence to be recovered and A data removed',
      );
      await page.locator('textarea.kode-hidden-textarea').waitFor();
      await page.waitForTimeout(1500);
      await page.locator('textarea.kode-hidden-textarea').focus();
      await page.keyboard.insertText('SELECT \'ORPHAN_B_MARKER\' AS secret');
      await eventually(
        async () => {
          const storage = await dumpStorage(page);
          return textOfStorage(storage).includes('ORPHAN_B_MARKER');
        },
        'the recovered session to save SQL editor state',
      );
      await context.close();
    });

    // ── K: failed logout-all revocation keeps the page usable ───────────────
    await scenario('K: failed logout-all revocation restores a writable session', async () => {
      const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
      const page = await context.newPage();
      page.setDefaultTimeout(30000);
      await signIn(page, PERSON_A);
      const slug = `kyo1071-k-${Date.now()}`;
      await createDatasource(page, slug);
      await runSql(page, `SELECT 'REVOKE_FAIL_MARKER' AS secret`, 'REVOKE_FAIL_MARKER');
      await page.goto(`${BASE}/settings/security`);
      await page.getByRole('button', { name: 'Log Out from All Devices' }).waitFor({ timeout: 30000 });
      await page.route('**/leptos-api/logout_all_sessions*', async (route) => {
        await route.fulfill({ status: 500, contentType: 'text/plain', body: 'revocation unavailable' });
      });
      await page.getByRole('button', { name: 'Log Out from All Devices' }).click();
      await page.getByRole('button', { name: 'Log Out All' }).click();
      await page.getByText(/Failed to logout from all devices/).first().waitFor({ timeout: 30000 });
      assert.equal(new URL(page.url()).pathname, '/settings/security', 'failed logout-all left the page');
      const afterFailure = await dumpStorage(page);
      assert(
        !textOfStorage(afterFailure).includes('REVOKE_FAIL_MARKER'),
        'logout-all cleared browser data only after the failed revocation',
      );
      assert(
        !String(afterFailure.ls['kyomi:data:fence'] || '').startsWith('signout'),
        'failed logout-all left a sign-out fence behind',
      );
      await page.goto(`${BASE}/sql-editor`);
      await page.getByRole('heading', { name: 'SQL Editor' }).waitFor();
      await page.locator('textarea.kode-hidden-textarea').waitFor();
      await page.waitForTimeout(1500);
      await page.locator('textarea.kode-hidden-textarea').focus();
      await page.keyboard.insertText('SELECT \'AFTER_FAILED_REVOKE\' AS secret');
      await eventually(
        async () => textOfStorage(await dumpStorage(page)).includes('AFTER_FAILED_REVOKE'),
        'SQL editor state to save after a failed logout-all revocation',
      );
      await context.close();
    });

    // ── H: two people taking turns removes each other's browser data ───────
    await scenario('H: two people taking turns removes each other\'s browser data', async () => {
      const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
      const page = await context.newPage();
      page.setDefaultTimeout(30000);
      await signIn(page, PERSON_A);
      // These are personal-auth datasources: the SQL editor only auto-selects
      // datasources the signed-in person has credentials for, so each person
      // needs their own. Creating them here also keeps this scenario
      // independent of datasources left over from earlier ones.
      await createDatasource(page, `kyo1071-h-a-${Date.now()}`);
      await runSql(page, `SELECT 'TURN_A_FIRST' AS secret`, 'TURN_A_FIRST');
      await context.clearCookies();
      await signIn(page, PERSON_B);
      await createDatasource(page, `kyo1071-h-b-${Date.now()}`);
      await runSql(page, `SELECT 'TURN_B_MARKER' AS secret`, 'TURN_B_MARKER');
      await eventually(
        async () => {
          const storage = await dumpStorage(page);
          return !textOfStorage(storage).includes('TURN_A_FIRST')
            && textOfStorage(storage).includes('TURN_B_MARKER');
        },
        "person A's entries to be removed when B signs in",
      );
      await context.clearCookies();
      await signIn(page, PERSON_A);
      await runSql(page, `SELECT 'TURN_A_SECOND' AS secret`, 'TURN_A_SECOND');
      await eventually(
        async () => {
          const storage = await dumpStorage(page);
          return !textOfStorage(storage).includes('TURN_B_MARKER')
            && textOfStorage(storage).includes('TURN_A_SECOND');
        },
        "person B's entries to be removed when A signs back in",
      );
      const finalStorage = await dumpStorage(page);
      assert(
        !textOfStorage(finalStorage).includes('TURN_B_MARKER'),
        "person B's SQL text remains after A signs in",
      );
      assert(
        !textOfStorage(finalStorage).includes('TURN_A_FIRST'),
        "person A's old SQL text reappeared",
      );
      await context.close();
    });

    // ── L: a slow sign-out still stops other tabs writing ───────────────────
    await scenario('L: a sign-out slower than ten seconds keeps other tabs from writing', async () => {
      const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
      const page = await context.newPage();
      page.setDefaultTimeout(30000);
      await signIn(page, PERSON_A);
      await createDatasource(page, `kyo1071-l-${Date.now()}`);
      await runSql(page, `SELECT 'SLOW_FIRST' AS secret`, 'SLOW_FIRST');
      const other = await context.newPage();
      other.setDefaultTimeout(30000);
      await other.goto(`${BASE}/sql-editor`);
      await other.locator('textarea.kode-hidden-textarea').waitFor();
      await other.waitForTimeout(1500);
      await page.route('**/leptos-api/logout*', async (route) => {
        await new Promise((resolve) => setTimeout(resolve, 18000));
        await route.continue();
      });
      await page.getByRole('button', { name: /KYO1071 Person/ }).click();
      await page.getByRole('button', { name: 'Logout', exact: true }).click();
      await other.waitForTimeout(13000);
      assert.equal(new URL(page.url()).pathname !== '/login', true, 'sign-out was not slow');
      await other.locator('textarea.kode-hidden-textarea').focus();
      await other.keyboard.insertText('SELECT \'SLOW_TAB_MARKER\'');
      await other.waitForTimeout(1500);
      assert(!textOfStorage(await dumpStorage(other)).includes('SLOW_TAB_MARKER'), 'another tab wrote during a slow sign-out');
      await page.waitForURL((url) => url.pathname === '/login', { timeout: 30000 });
      await other.waitForURL((url) => url.pathname === '/login', { timeout: 30000 });
      const storage = await dumpStorage(page);
      assert.deepEqual(personalStorageKeys(storage), [], 'personal SQL storage remains after a slow sign-out');
      assert.equal(syncRows(storage).length, 0, 'sync data remains after a slow sign-out');
      await context.close();
    });

    // ── M: the signing-out tab closes after the server signed the person out ─
    await scenario('M: closing the tab after the server signed out does not reopen writes', async () => {
      const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
      const page = await context.newPage();
      page.setDefaultTimeout(30000);
      await signIn(page, PERSON_A);
      await createDatasource(page, `kyo1071-m-${Date.now()}`);
      await runSql(page, `SELECT 'CLOSED_FIRST' AS secret`, 'CLOSED_FIRST');
      const other = await context.newPage();
      other.setDefaultTimeout(30000);
      await other.goto(`${BASE}/sql-editor`);
      await other.locator('textarea.kode-hidden-textarea').waitFor();
      await other.waitForTimeout(1500);
      let revoked;
      const serverSignedOut = new Promise((resolve) => { revoked = resolve; });
      await page.route('**/leptos-api/logout*', async (route) => {
        const response = await route.fetch();
        // Apply the server's cookie removal, then never let the page see the answer.
        await context.clearCookies();
        revoked(response.status());
      });
      await page.getByRole('button', { name: /KYO1071 Person/ }).click();
      await page.getByRole('button', { name: 'Logout', exact: true }).click();
      assert.equal(await serverSignedOut, 200, 'server did not sign out');
      await page.close();
      await other.waitForURL((url) => url.pathname === '/login', { timeout: 30000 });
      const storage = await dumpStorage(other);
      assert.deepEqual(personalStorageKeys(storage), [], 'personal SQL storage was written back');
      assert.equal(syncRows(storage).length, 0, 'sync data was written back');
      await context.close();
    });

    // ── N: failed sign-out everywhere, then somebody else signs in ──────────
    await scenario('N: after a failed sign-out, another person signing in closes old tabs', async () => {
      const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
      const page = await context.newPage();
      page.setDefaultTimeout(30000);
      await signIn(page, PERSON_A);
      await createDatasource(page, `kyo1071-n-${Date.now()}`);
      await runSql(page, `SELECT 'FAILED_OUT_FIRST' AS secret`, 'FAILED_OUT_FIRST');
      const old = await context.newPage();
      old.setDefaultTimeout(30000);
      await old.goto(`${BASE}/sql-editor`);
      await old.locator('textarea.kode-hidden-textarea').waitFor();
      await old.waitForTimeout(1500);
      await page.goto(`${BASE}/settings/security`);
      await page.route('**/leptos-api/logout_all_sessions*', async (route) => {
        await route.fulfill({ status: 500, contentType: 'text/plain', body: 'revocation unavailable' });
      });
      await page.getByRole('button', { name: 'Log Out from All Devices' }).click();
      await page.getByRole('button', { name: 'Log Out All' }).click();
      await page.getByText(/Failed to logout from all devices/).first().waitFor({ timeout: 30000 });
      await context.clearCookies();
      const next = await context.newPage();
      next.setDefaultTimeout(30000);
      await signIn(next, PERSON_B);
      await old.waitForURL((url) => url.pathname === '/login', { timeout: 15000 });
      assert(!textOfStorage(await dumpStorage(next)).includes('FAILED_OUT_FIRST'), "A's SQL remains after B signed in");
      await context.close();
    });

    // ── O: a tab still loading when the sign-out is abandoned ───────────────
    await scenario('O: a loading tab waits for the server before writing again', async () => {
      const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
      const page = await context.newPage();
      page.setDefaultTimeout(30000);
      await signIn(page, PERSON_A);
      await createDatasource(page, `kyo1071-o-${Date.now()}`);
      await runSql(page, `SELECT 'LOADING_FIRST' AS secret`, 'LOADING_FIRST');
      let asked;
      const logoutAsked = new Promise((resolve) => { asked = resolve; });
      let release;
      const released = new Promise((resolve) => { release = resolve; });
      let revoked;
      const serverSignedOut = new Promise((resolve) => { revoked = resolve; });
      await page.route('**/leptos-api/logout*', async (route) => {
        asked();
        await released;
        const response = await route.fetch();
        await context.clearCookies();
        revoked(response.status());
      });
      await page.getByRole('button', { name: /KYO1071 Person/ }).click();
      await page.getByRole('button', { name: 'Logout', exact: true }).click();
      await logoutAsked;
      // Opened while the server still accepts the session.
      const loading = await context.newPage();
      loading.setDefaultTimeout(30000);
      // Its first identity request is answered at once; the later one, which
      // settles the abandoned sign-out, is slow. That fixes the order of the
      // two things that could notice the sign-out has gone quiet.
      let identityRequests = 0;
      await loading.route('**/leptos-api/get_sidebar_user*', async (route) => {
        identityRequests += 1;
        if (identityRequests > 1) await new Promise((resolve) => setTimeout(resolve, 3000));
        await route.continue();
      });
      await loading.goto(`${BASE}/sql-editor`);
      await eventually(() => identityRequests === 1, 'the loading tab to ask who is signed in', 30000);
      await loading.waitForTimeout(1000);
      release();
      assert.equal(await serverSignedOut, 200, 'server did not sign out');
      await page.close();
      await loading.waitForURL((url) => url.pathname === '/login', { timeout: 30000 });
      const storage = await dumpStorage(loading);
      assert.deepEqual(personalStorageKeys(storage), [], 'a loading tab wrote SQL storage back');
      assert.equal(syncRows(storage).length, 0, 'a loading tab wrote sync data back');
      await context.close();
    });

    // ── P: settling an abandoned sign-out leaves a public page alone ────────
    await scenario('P: an abandoned sign-out does not take a public page to sign-in', async () => {
      const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
      const page = await context.newPage();
      page.setDefaultTimeout(30000);
      await signIn(page, PERSON_A);
      let revoked;
      const serverSignedOut = new Promise((resolve) => { revoked = resolve; });
      await page.route('**/leptos-api/logout*', async (route) => {
        const response = await route.fetch();
        await context.clearCookies();
        revoked(response.status());
      });
      await page.getByRole('button', { name: /KYO1071 Person/ }).click();
      await page.getByRole('button', { name: 'Logout', exact: true }).click();
      assert.equal(await serverSignedOut, 200, 'server did not sign out');
      await page.close();
      const visitor = await context.newPage();
      visitor.setDefaultTimeout(30000);
      await visitor.goto(`${BASE}/signup`);
      await eventually(
        async () => String((await dumpStorage(visitor)).ls['kyomi:data:fence'] || '').startsWith('signout-done'),
        'the abandoned sign-out to be finished',
        30000,
      );
      await visitor.waitForTimeout(1000);
      assert.equal(new URL(visitor.url()).pathname, '/signup', 'the public page was taken to sign-in');
      await context.close();
    });

  } finally {
    await browser.close();
    try {
      resetDatabase();
    } catch (cleanupError) {
      console.error('cleanup failed:', cleanupError.message);
      failures.push(`cleanup: ${cleanupError.message}`);
    }
  }
  if (failures.length) throw new Error(failures.join('\n'));
  console.log('PASS');
}

main().catch((error) => {
  console.error('FAIL', error);
  process.exitCode = 1;
});
