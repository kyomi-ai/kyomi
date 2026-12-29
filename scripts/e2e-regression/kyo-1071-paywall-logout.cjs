// SPDX-License-Identifier: AGPL-3.0-or-later
// The billing paywall sign-out clears browser data and keeps the sign-in
// cleanup warning visible above the paywall.
//
// Run against a SaaS-mode test server with its UI built:
//   PSQL="psql postgresql://kyomi:password@localhost:5433/kyomi_kyo1071" \
//   NODE_PATH=<repo>/node_modules KYOMI_BASE_URL=http://127.0.0.1:3273 \
//     node scripts/e2e-regression/kyo-1071-paywall-logout.cjs
const { chromium } = require('playwright');
const assert = require('node:assert/strict');
const { execFileSync } = require('node:child_process');

const BASE = (process.env.KYOMI_BASE_URL || `http://localhost:${process.env.PORT || '3273'}`).replace(/\/$/, '');
const SHOTS = process.env.SHOTS;
const [PSQL, ...PSQL_ARGS] = (process.env.PSQL || '').split(' ').filter(Boolean);
if (!PSQL) {
  throw new Error('set PSQL to the throwaway database command, e.g. PSQL="psql postgresql://..."');
}

const WORKSPACE = 'ws_kyo1071_paywall';
const PERSON_A = {
  id: 'usr_kyo1071_paywall_a',
  name: 'KYO1071 Paywall A',
  email: 'kyo1071-paywall-a@example.com',
  password: 'AlicePass1071!',
};
const PERSON_B = {
  id: 'usr_kyo1071_paywall_b',
  name: 'KYO1071 Paywall B',
  email: 'kyo1071-paywall-b@example.com',
  password: 'BobPass1071!',
};
// bcrypt hashes for AlicePass1071! and BobPass1071!.
const HASH_A = '$2b$10$brD1oe27IvQn/pIUa8ioxe2WMuMjRQ5CTEQLINwNAxvzT3MdVL31i';
const HASH_B = '$2b$10$Gg7C4pEjlvcSmpujRRUPS.phy0hJf9xBZpAvs2ocbUxbzhpL3RbkW';

const sql = (query) =>
  execFileSync(PSQL, [...PSQL_ARGS, '-v', 'ON_ERROR_STOP=1', '-qtAc', query]).toString().trim();

function resetDatabase() {
  sql(`
    DELETE FROM refresh_tokens WHERE user_id IN ('${PERSON_A.id}', '${PERSON_B.id}');
    DELETE FROM user_datasource_preferences WHERE user_id IN ('${PERSON_A.id}', '${PERSON_B.id}');
    DELETE FROM user_datasource_credentials WHERE workspace_id = '${WORKSPACE}';
    DELETE FROM datasource_configs WHERE workspace_id = '${WORKSPACE}';
    DELETE FROM chat_messages WHERE session_id IN (SELECT session_id FROM chat_sessions WHERE workspace_id = '${WORKSPACE}');
    DELETE FROM chat_sessions WHERE workspace_id = '${WORKSPACE}';
    DELETE FROM sync_log WHERE workspace_id = '${WORKSPACE}';
    DELETE FROM dashboard_views WHERE workspace_id = '${WORKSPACE}';
    DELETE FROM dashboards WHERE workspace_id = '${WORKSPACE}';
    DELETE FROM workspace_users WHERE workspace_id = '${WORKSPACE}';
    DELETE FROM workspaces WHERE workspace_id = '${WORKSPACE}';
    DELETE FROM user_auth_methods WHERE user_id IN ('${PERSON_A.id}', '${PERSON_B.id}');
    DELETE FROM users WHERE user_id IN ('${PERSON_A.id}', '${PERSON_B.id}');
  `);
  sql(`
    INSERT INTO users (user_id, email, name, active, verified, terms_accepted_at, terms_accepted_version, created_at, updated_at, last_workspace_id)
    VALUES
      ('${PERSON_A.id}', '${PERSON_A.email}', 'KYO1071 Paywall A', true, true, now(), '1.0', now(), now(), '${WORKSPACE}'),
      ('${PERSON_B.id}', '${PERSON_B.email}', 'KYO1071 Paywall B', true, true, now(), '1.0', now(), now(), '${WORKSPACE}');
    INSERT INTO user_auth_methods (user_id, auth_type, auth_data, active, created_at)
    VALUES
      ('${PERSON_A.id}', 'password', '{"hash":"${HASH_A}"}'::json, true, now()),
      ('${PERSON_B.id}', 'password', '{"hash":"${HASH_B}"}'::json, true, now());
    INSERT INTO workspaces (workspace_id, name, admin_email, owner_user_id, status, subscription_tier, subscription_status, trial_ends_at, user_limit, ai_bundle_balance_usd, settings, created_at, updated_at)
    VALUES
      ('${WORKSPACE}', 'KYO1071 Paywall', '${PERSON_A.email}', '${PERSON_A.id}', 'active', 'cloud', 'active', NULL, NULL, 5.0, '{}'::json, now(), now());
    INSERT INTO workspace_users (workspace_id, user_id, role, active, created_at)
    VALUES
      ('${WORKSPACE}', '${PERSON_A.id}', 'workspace_admin', true, now()),
      ('${WORKSPACE}', '${PERSON_B.id}', 'workspace_admin', true, now());
  `);
}

async function dumpStorage(page) {
  return await page.evaluate(() => {
    const ls = {};
    for (let i = 0; i < localStorage.length; i++) {
      const key = localStorage.key(i);
      ls[key] = localStorage.getItem(key);
    }
    return ls;
  });
}

function personalStorageKeys(storage) {
  return Object.keys(storage).filter(
    (key) =>
      key === 'sql-editor-storage' ||
      key === 'kyomi:sqlEditor:lastDatasourceSlug' ||
      key === 'kyomi:data:owner' ||
      key.startsWith('kyomi:sql-editor:'),
  );
}

(async () => {
  resetDatabase();
  const browser = await chromium.launch({
    headless: true,
    args: ['--use-mock-keychain', '--password-store=basic'],
  });
  try {
    const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
    const page = await context.newPage();
    page.setDefaultTimeout(30000);

    // Leave browser data from another person behind, then make removing their
    // SQL entry fail so the sign-in cleanup warning is shown while the
    // workspace is locked behind the billing paywall.
    await page.goto(`${BASE}/login`);
    await page.locator('body:not([data-ssr])').waitFor({ state: 'attached' });
    await page.evaluate(
      ({ owner, sqlKey }) => {
        localStorage.setItem('kyomi:data:owner', owner);
        localStorage.setItem(sqlKey, 'PAYWALL_STALE_MARKER');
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
      },
      {
        owner: PERSON_A.id,
        sqlKey: `kyomi:sql-editor:state:${WORKSPACE}|${PERSON_A.id}`,
      },
    );
    sql(`UPDATE workspaces SET subscription_status = 'past_due' WHERE workspace_id = '${WORKSPACE}';`);

    await page.locator('input[name="email"]').first().fill(PERSON_B.email);
    await page.locator('input[name="password"]').first().fill(PERSON_B.password);
    await page.getByRole('button', { name: 'Sign In', exact: true }).click();
    await page.getByRole('button', { name: 'Log out', exact: true }).waitFor({ timeout: 30000 });
    await page.getByText('Some browser data not cleared').waitFor({ timeout: 30000 });
    if (SHOTS) await page.screenshot({ path: `${SHOTS}/kyo-1071-paywall-warning.png`, fullPage: true });

    // Set a key for the person signing out, then let the paywall's own log out
    // run and clear it.
    await page.evaluate(
      ({ sqlKey }) => localStorage.setItem(sqlKey, 'PAYWALL_B_MARKER'),
      { sqlKey: `kyomi:sql-editor:state:${WORKSPACE}|${PERSON_B.id}` },
    );
    await page.evaluate(() => window.__restoreStorageRemove && window.__restoreStorageRemove());
    await page.getByRole('button', { name: 'Log out', exact: true }).click();
    await page.waitForURL((url) => url.pathname === '/login', { timeout: 30000 });
    const storage = await dumpStorage(page);
    assert.deepEqual(personalStorageKeys(storage), [], 'paywall log out left browser data');
    assert(
      String(storage['kyomi:data:fence'] || '').startsWith('signout-done:'),
      'paywall log out did not notify other tabs after the session ended',
    );

    // Sign in again and verify the paywall log out still warns when clearing
    // fails, while still landing on the sign-in page.
    await page.locator('body:not([data-ssr])').waitFor({ state: 'attached' });
    await page.locator('input[name="email"]').first().fill(PERSON_B.email);
    await page.locator('input[name="password"]').first().fill(PERSON_B.password);
    await page.getByRole('button', { name: 'Sign In', exact: true }).click();
    await page.getByRole('button', { name: 'Log out', exact: true }).waitFor({ timeout: 30000 });
    const bSqlKey = `kyomi:sql-editor:state:${WORKSPACE}|${PERSON_B.id}`;
    await page.evaluate(
      ({ sqlKey }) => {
        localStorage.setItem(sqlKey, 'PAYWALL_FAIL_MARKER');
        const original = Storage.prototype.removeItem;
        window.__restoreStorageRemove2 = () => {
          Storage.prototype.removeItem = original;
        };
        Storage.prototype.removeItem = function (key) {
          if (String(key).startsWith('kyomi:sql-editor:')) {
            throw new DOMException('storage blocked', 'SecurityError');
          }
          return original.call(this, key);
        };
      },
      { sqlKey: bSqlKey },
    );
    await page.getByRole('button', { name: 'Log out', exact: true }).click();
    await page.waitForURL(
      (url) => url.pathname === '/login' && url.searchParams.get('clear_failed') === '1',
      { timeout: 30000 },
    );
    await page.getByText('Browser data may remain').waitFor({ timeout: 30000 });
    const failedStorage = await dumpStorage(page);
    assert.equal(
      failedStorage[bSqlKey],
      'PAYWALL_FAIL_MARKER',
      'paywall log out failure did not leave the blocked key for the warning',
    );
    await page.evaluate(() => window.__restoreStorageRemove2 && window.__restoreStorageRemove2());
    console.log('PASS');
    await context.close();
  } catch (error) {
    console.error('FAIL', error);
    process.exitCode = 1;
  } finally {
    await browser.close();
    try {
      resetDatabase();
    } catch (cleanupError) {
      console.error('cleanup failed:', cleanupError.message);
      process.exitCode = 1;
    }
  }
})();
