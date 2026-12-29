// KYO-1058: an alert link opens its alert however old it is.
//
// A notification stays until dismissed, so it can be clicked after many newer
// alerts have arrived. The script gives the e2e user one old alert, 25 newer
// ones (the inbox shows 20 a page) and asserts that the old alert's link shows
// it expanded and on screen, and that a link to an alert that is gone, deleted
// or someone else's says it is not available.
//
// It needs the users of seed-test-user.py and writes alert rows directly, so
// PSQL is a psql command for the server's database, e.g.
//     PSQL="psql postgresql://..." NODE_PATH=<repo>/node_modules PORT=3000 \
//       node scripts/e2e-regression/kyo-1058-alert-link.cjs
const { firefox } = require('playwright');
const assert = require('node:assert/strict');
const { execFileSync } = require('node:child_process');

const BASE = `http://localhost:${process.env.PORT || '3000'}`;
const [PSQL, ...PSQL_ARGS] = process.env.PSQL.split(' ');
const WORKSPACE = 'e2e-test-workspace-0001';
const USER = { email: 'e2e-test@kyomi.dev', password: 'E2eTestPass123!' };
const MARK = 'kyo-1058-alert-link';

const sql = (query) =>
  execFileSync(PSQL, [...PSQL_ARGS, '-v', 'ON_ERROR_STOP=1', '-qtAc', query]).toString().trim();

/** One alert of `email`'s, `age` old; returns its id. */
const alert = (email, text, age, extra = '') =>
  Number(
    sql(`INSERT INTO watch_executions
           (watch_name, workspace_id, created_by, started_at, status, alert_triggered, agent_response, mode, notification_id, deleted_at)
         SELECT '${MARK}', '${WORKSPACE}', user_id, now() - interval '${age}', 'success', true,
                '${text}', 'alert', NULL, ${extra || 'NULL'}
         FROM users WHERE email = '${email}' RETURNING id`),
  );

(async () => {
  const cleanup = () => sql(`DELETE FROM watch_executions WHERE watch_name = '${MARK}'`);
  cleanup();
  const old = alert(USER.email, 'The old alert body.', '30 days');
  for (let i = 0; i < 25; i += 1) alert(USER.email, `Newer alert ${i}.`, `${i} minutes`);
  const deleted = alert(USER.email, 'A deleted alert.', '31 days', 'now()');
  const others = alert('e2e-admin@kyomi.dev', 'Someone else.', '1 day');

  const browser = await firefox.launch({ headless: true });
  try {
    const page = await browser.newPage({ viewport: { width: 1280, height: 800 } });
    page.setDefaultTimeout(20000);
    await page.goto(`${BASE}/login`);
    // /login is server-rendered; input typed before hydration is lost.
    await page.locator('body:not([data-ssr])').waitFor({ state: 'attached' });
    await page.locator('input[name="email"]').fill(USER.email);
    await page.locator('input[name="password"]').fill(USER.password);
    await page.getByRole('button', { name: 'Sign In', exact: true }).click();
    await page.getByRole('button', { name: /E2E Test User/ }).waitFor();

    const link = (id) => `${BASE}/inbox?alert=${id}&workspace=${WORKSPACE}`;
    await page.goto(link(old));
    // The body is only on the page once the alert is expanded.
    const body = page.getByText('The old alert body.');
    await body.first().waitFor();
    await page.waitForTimeout(1000);
    const box = await body.first().boundingBox();
    assert.ok(box && box.y >= 0 && box.y < 800, `the alert is off screen: ${JSON.stringify(box)}`);
    if (process.env.SHOTS) await page.screenshot({ path: `${process.env.SHOTS}/old-alert.png` });
    console.log('an alert older than a page of newer ones opens');

    for (const [id, what] of [[2000000000, 'missing'], [deleted, 'deleted'], [others, "another person's"]]) {
      await page.goto(link(id));
      await page.getByText('That alert is not available.').first().waitFor();
      assert.equal(await page.getByText('Someone else.').count(), 0);
      console.log(`a link to a ${what} alert says so`);
    }
    if (process.env.SHOTS) await page.screenshot({ path: `${process.env.SHOTS}/alert-missing.png` });
    console.log('PASS');
  } catch (error) {
    console.error('FAIL', error.message);
    process.exitCode = 1;
  } finally {
    cleanup();
    await browser.close();
  }
})();
