// KYO-1058: what `/sw.js` does in a browser.
//
// The script asserts that:
//   * a browser still running an older Kyomi's caching worker gets the current
//     app, and the old worker's stored pages are deleted;
//   * a push message shows one notification per alert, with the watch name and
//     summary;
//   * clicking it focuses a tab already showing that alert, and otherwise opens
//     one.
// Headless Chromium has no push service, so messages are injected through the
// DevTools protocol; kyo-1058-push.cjs covers subscribing. A headless browser
// cannot open windows for a synthetic click, so `openWindow` and `focus` are
// recorded instead of performed.
//
// It overwrites `crates/kyomi-ui/dist/public/sw.js` with a stand-in for the old
// worker and restores it, so run it against a dev-server build only:
//     NODE_PATH=<repo>/node_modules PORT=3000 node scripts/e2e-regression/kyo-1058-service-worker.cjs
const { chromium } = require('playwright');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');

const BASE = `http://localhost:${process.env.PORT || '3000'}`;
const SERVED = path.join(__dirname, '../../crates/kyomi-ui/dist/public/sw.js');

// Answers every page load with its stored copy, as a precaching worker does.
const OLD_WORKER = `
const CACHE = 'workbox-precache-v2-' + self.location.origin + '/'
self.addEventListener('install', (event) => {
  event.waitUntil(caches.open(CACHE).then((cache) => cache.put('/index.html',
    new Response('<!doctype html><body>OLD KYOMI</body>', { headers: { 'content-type': 'text/html' } }))))
})
self.addEventListener('activate', (event) => event.waitUntil(self.clients.claim()))
self.addEventListener('fetch', (event) => {
  if (event.request.mode === 'navigate') {
    event.respondWith(caches.match('/index.html', { cacheName: CACHE }))
  }
})
`;

async function eventually(check, what) {
  for (let i = 0; i < 100; i += 1) {
    if (await check().catch(() => false)) return;
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  assert.fail(what);
}

(async () => {
  const current = fs.readFileSync(SERVED);
  const browser = await chromium.launch({
    channel: 'chromium',
    headless: true,
    args: ['--use-mock-keychain', '--password-store=basic'],
  });
  try {
    const context = await browser.newContext();
    await context.grantPermissions(['notifications'], { origin: BASE });
    const page = await context.newPage();

    fs.writeFileSync(SERVED, OLD_WORKER);
    await page.goto(`${BASE}/login`);
    await page.evaluate(async () => {
      await navigator.serviceWorker.register('/sw.js');
      await navigator.serviceWorker.ready;
    });
    await page.reload();
    await page.getByText('OLD KYOMI').waitFor();

    // Deploy: the browser re-checks /sw.js on this navigation.
    fs.writeFileSync(SERVED, current);
    await page.goto(`${BASE}/login`);
    await eventually(
      async () => (await page.locator('input[name="email"]').count()) > 0,
      'the tab still shows the old app',
    );
    assert.equal(await page.getByText('OLD KYOMI').count(), 0);
    assert.deepEqual(await page.evaluate(() => caches.keys()), []);
    console.log('old caching worker replaced');

    const session = await context.newCDPSession(page);
    let registrationId;
    session.on('ServiceWorker.workerRegistrationUpdated', ({ registrations }) => {
      registrationId = registrations.find((r) => !r.isDeleted)?.registrationId ?? registrationId;
    });
    await session.send('ServiceWorker.enable');
    await eventually(async () => Boolean(registrationId), 'no service worker registration');

    const alert = {
      type: 'watch_alert',
      execution_id: 7,
      title: 'Revenue watch',
      body: 'Revenue dropped 20%',
      url: '/inbox?alert=7&workspace=ws-1',
    };
    const deliver = () =>
      session.send('ServiceWorker.deliverPushMessage', {
        origin: BASE,
        registrationId,
        data: JSON.stringify(alert),
      });
    const shown = () =>
      page.evaluate(async () =>
        (await (await navigator.serviceWorker.ready).getNotifications()).map((n) => ({
          title: n.title,
          body: n.body,
          url: n.data.url,
        })),
      );
    await deliver();
    await eventually(async () => (await shown()).length === 1, 'no notification was shown');
    await deliver();
    await page.waitForTimeout(500);
    assert.deepEqual(await shown(), [{ title: alert.title, body: alert.body, url: alert.url }]);
    console.log('one notification per alert');

    const worker = context.serviceWorkers()[0];
    const click = () =>
      worker.evaluate(async () => {
        const opened = [];
        const focused = [];
        const matchAll = self.clients.matchAll.bind(self.clients);
        const openWindow = self.clients.openWindow;
        self.clients.openWindow = async (url) => opened.push(url);
        self.clients.matchAll = async (options) =>
          (await matchAll(options)).map((tab) => ({
            url: tab.url,
            postMessage: (message, ports) => tab.postMessage(message, ports),
            focus: async () => focused.push(tab.url),
          }));
        const [notification] = await self.registration.getNotifications();
        try {
          self.dispatchEvent(new NotificationEvent('notificationclick', { notification }));
          await new Promise((resolve) => setTimeout(resolve, 800));
        } finally {
          self.clients.matchAll = matchAll;
          self.clients.openWindow = openWindow;
        }
        return { opened, focused };
      });

    assert.deepEqual(await click(), { opened: [BASE + alert.url], focused: [] });
    // The click closed the notification; show it again with a tab on the alert.
    await deliver();
    await eventually(async () => (await shown()).length === 1, 'no notification was shown again');
    await page.evaluate((url) => history.pushState({}, '', url), alert.url);
    // `focused` records the address the tab was loaded at.
    assert.deepEqual(await click(), { opened: [], focused: [`${BASE}/login`] });
    // A tab loaded on the alert that has since moved elsewhere in Kyomi, and
    // one that cannot answer where it is.
    const silent = await context.newPage();
    await silent.goto(`${BASE}/manifest.json`);
    await page.goto(BASE + alert.url);
    await page.evaluate(() => history.pushState({}, '', '/chats'));
    await deliver();
    await eventually(async () => (await shown()).length === 1, 'no notification was shown a third time');
    assert.deepEqual(await click(), { opened: [BASE + alert.url], focused: [] });
    console.log('a click opens the alert, or focuses the tab showing it');
    console.log('PASS');
  } catch (error) {
    console.error('FAIL', error);
    process.exitCode = 1;
  } finally {
    fs.writeFileSync(SERVED, current);
    await browser.close();
  }
})();
