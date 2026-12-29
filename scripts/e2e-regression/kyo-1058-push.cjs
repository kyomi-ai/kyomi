// KYO-1058: the push notification setting matches what the server has stored.
//
// The script drives the Profile page and asserts, against the server's own list
// of devices and the browser's subscription:
//   * a refused permission and a failed save are shown, with nothing half
//     enabled;
//   * Enable, reload, removing another device, an expired subscription and
//     Disable;
//   * two people using one browser never hold each other's subscription, both
//     after Logout and after a session that simply ended.
// With MODE=nokeys, against a server without VAPID keys, it asserts instead
// that the card says push notifications are not set up and offers no button.
//
// It runs headless Firefox, which subscribes with Mozilla's real push service
// (network needed); headless Chromium has no push service. It needs the two
// users of seed-test-user.py and a server whose `crates/kyomi-ui/dist` is
// current, started with VAPID_PRIVATE_KEY and VAPID_CONTACT (throwaway ones):
//     NODE_PATH=<repo>/node_modules PORT=3000 node scripts/e2e-regression/kyo-1058-push.cjs
// SHOTS=<dir> also saves a screenshot of the card at each step.
const { firefox } = require('playwright');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');

const BASE = `http://localhost:${process.env.PORT || '3000'}`;
const SHOTS = process.env.SHOTS;
const USER = { email: 'e2e-test@kyomi.dev', password: 'E2eTestPass123!' };
const OTHER = { email: 'e2e-admin@kyomi.dev', password: 'E2eAdminPass123!' };

const profiles = [];

/** A browser with its own profile. `permission`: 1 allows notifications, 2 refuses. */
async function browser(permission = 1) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kyo-1058-'));
  const context = await firefox.launchPersistentContext(dir, {
    headless: true,
    viewport: { width: 1280, height: 900 },
    firefoxUserPrefs: {
      'dom.push.enabled': true,
      'dom.push.connection.enabled': true,
      'dom.push.serverURL': 'wss://push.services.mozilla.com/',
      'dom.push.testing.ignorePermission': true,
      'dom.serviceWorkers.enabled': true,
      'permissions.default.desktop-notification': permission,
    },
  });
  profiles.push({ context, dir });
  const page = context.pages()[0] || (await context.newPage());
  page.setDefaultTimeout(30000);
  return { context, page };
}

async function signIn(page, who) {
  await page.goto(`${BASE}/login`);
  // /login is server-rendered; input typed before hydration is lost.
  await page.locator('body:not([data-ssr])').waitFor({ state: 'attached' });
  await page.locator('input[name="email"]').first().fill(who.email);
  await page.locator('input[name="password"]').first().fill(who.password);
  await page.getByRole('button', { name: 'Sign In', exact: true }).click();
  await page.waitForURL((url) => url.pathname !== '/login');
  // The app is still navigating until its shell is up.
  await page.getByRole('button', { name: /E2E (Test|Admin) User/ }).waitFor();
}

const card = (page) =>
  page.locator('div.bg-card', { has: page.getByText('Push Notifications', { exact: true }) }).last();

async function openCard(page) {
  await page.goto(`${BASE}/settings/profile`);
  await card(page).waitFor();
  await card(page).scrollIntoViewIfNeeded();
}

async function shot(page, name) {
  if (SHOTS) await card(page).screenshot({ path: path.join(SHOTS, `${name}.png`) });
}

const enableButton = (page) => card(page).getByRole('button', { name: 'Enable', exact: true });
const disableButton = (page) => card(page).getByRole('button', { name: 'Disable', exact: true });
const thisDevice = (page) => card(page).getByText('(this device)');
// Shown once the browser has been compared with the server and found not enabled.
const notEnabled = (page) => card(page).getByText('Enable on this device').waitFor();

/** The signed-in person's devices, as the server has them. */
async function stored(page) {
  const response = await page.request.get(`${BASE}/api/v1/push/subscriptions`);
  assert.equal(response.status(), 200);
  return (await response.json()).subscriptions;
}

const subscribed = (page) =>
  page.evaluate(async () => {
    const registration = await navigator.serviceWorker.getRegistration('/');
    return Boolean(registration && (await registration.pushManager.getSubscription()));
  });

/** Every signed-in load settles the device in the background. */
async function eventually(check, what) {
  for (let i = 0; i < 100; i += 1) {
    if (await check()) return;
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  assert.fail(what);
}

async function removeAll(page) {
  for (const device of await stored(page)) {
    await page.request.delete(`${BASE}/api/v1/push/subscriptions/${device.id}`);
  }
}

async function enable(page) {
  await enableButton(page).click();
  await card(page).getByText('Enabled on this device').waitFor();
  await thisDevice(page).waitFor();
}

async function noKeys() {
  const { page } = await browser();
  await signIn(page, USER);
  await openCard(page);
  await card(page).getByText('Push notifications are not set up on this server.').waitFor();
  assert.equal(await enableButton(page).count(), 0);
  await shot(page, 'no-keys');
}

async function withKeys() {
  const refused = await browser(2);
  await signIn(refused.page, USER);
  await removeAll(refused.page);
  await openCard(refused.page);
  // Already refused in the browser's settings, so the card says so at once.
  await card(refused.page).getByText('Notification permission was denied.').waitFor();
  assert.equal(await enableButton(refused.page).count(), 0);
  assert.equal(await subscribed(refused.page), false);
  assert.equal((await stored(refused.page)).length, 0);
  await shot(refused.page, 'permission-refused');
  await refused.context.close();

  const { context, page } = await browser();
  await signIn(page, USER);
  await openCard(page);

  await page.route('**/api/v1/push/subscribe', (route) =>
    route.fulfill({ status: 500, contentType: 'application/json', body: '{"error":"save failed"}' }),
  );
  await enableButton(page).click();
  await card(page).getByText('save failed').waitFor();
  await notEnabled(page);
  assert.equal(await thisDevice(page).count(), 0);
  assert.equal(await subscribed(page), false, 'a failed save left the browser subscribed');
  assert.equal((await stored(page)).length, 0);
  await shot(page, 'failed-save');
  await page.unroute('**/api/v1/push/subscribe');

  await openCard(page);
  await enable(page);
  assert.equal((await stored(page)).length, 1);
  assert.equal(await subscribed(page), true);
  await shot(page, 'enabled');

  await page.reload();
  await card(page).getByText('Enabled on this device').waitFor();
  await thisDevice(page).waitFor();

  // Another device of the same person, removed from this one.
  const second = await browser();
  await signIn(second.page, USER);
  await openCard(second.page);
  await enable(second.page);
  const ids = (await stored(page)).map((device) => device.id);
  assert.equal(ids.length, 2);
  await openCard(page);
  await thisDevice(page).waitFor();
  await shot(page, 'two-devices');
  await card(page)
    .locator('div.rounded-lg')
    .filter({ hasText: 'Added' })
    .filter({ hasNotText: '(this device)' })
    .getByRole('button', { name: /^Remove / })
    .click();
  await eventually(async () => (await stored(page)).length === 1, 'the other device is still stored');
  await openCard(second.page);
  await notEnabled(second.page);
  await eventually(async () => !(await subscribed(second.page)), 'the removed device kept its subscription');
  assert.equal((await stored(page)).length, 1);
  await second.context.close();

  // Expired: the push service reports it gone and the server drops its record
  // (the Rust delivery tests cover that step); the browser must then agree.
  await removeAll(page);
  await openCard(page);
  await notEnabled(page);
  assert.equal(await subscribed(page), false, 'an expired device kept its subscription');

  await enable(page);
  await disableButton(page).click();
  await notEnabled(page);
  assert.equal((await stored(page)).length, 0);
  assert.equal(await subscribed(page), false);
  await shot(page, 'disabled');

  // Two people, one browser: Logout.
  await enable(page);
  await page.getByRole('button', { name: /E2E Test User/ }).click();
  await page.getByRole('button', { name: 'Logout' }).click();
  await page.waitForURL((url) => url.pathname === '/login');
  assert.equal(await subscribed(page), false, 'Logout left the browser subscribed');
  await signIn(page, OTHER);
  await removeAll(page);
  await openCard(page);
  await notEnabled(page);
  assert.equal((await stored(page)).length, 0);

  // Two people, one browser: the first person's session just ends.
  await enable(page);
  await context.clearCookies();
  const watcher = await browser();
  await signIn(watcher.page, OTHER);
  assert.equal((await stored(watcher.page)).length, 1);
  await signIn(page, USER);
  await eventually(async () => !(await subscribed(page)), 'the next person kept the subscription');
  await eventually(
    async () => (await stored(watcher.page)).length === 0,
    "the previous person's alerts still go to this browser",
  );
  assert.equal((await stored(page)).length, 0);
}

(async () => {
  try {
    await (process.env.MODE === 'nokeys' ? noKeys() : withKeys());
    console.log('PASS');
  } catch (error) {
    console.error('FAIL', error);
    process.exitCode = 1;
  } finally {
    for (const { context, dir } of profiles) {
      await context.close().catch(() => {});
      fs.rmSync(dir, { recursive: true, force: true });
    }
  }
})();
