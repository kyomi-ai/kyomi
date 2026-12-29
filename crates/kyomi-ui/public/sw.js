// SPDX-License-Identifier: AGPL-3.0-or-later
/// <reference lib="webworker" />
/**
 * Kyomi's service worker: watch alert push notifications, and nothing else.
 *
 * It deliberately has no `fetch` handler and stores nothing in the Cache API.
 * The app does its own caching (see the sync engine), so a second cache here
 * could show people an old version of Kyomi.
 *
 * It is registered when someone enables push notifications in their profile.
 * It also replaces the caching worker an earlier Kyomi installed at this same
 * address: the browser re-checks this file when such a browser next opens
 * Kyomi, and `activate` below removes what the old worker stored.
 */

/** Caches written by the earlier caching worker. */
const isOldWorkerCache = (name) =>
  name.startsWith('workbox-') ||
  ['google-fonts-cache', 'gstatic-fonts-cache', 'api-cache'].includes(name)

self.addEventListener('install', (event) => {
  event.waitUntil(self.skipWaiting())
})

self.addEventListener('activate', (event) => {
  event.waitUntil(replaceOldWorker())
})

async function replaceOldWorker() {
  const oldCaches = (await caches.keys()).filter(isOldWorkerCache)
  await Promise.all(oldCaches.map((name) => caches.delete(name)))
  await self.clients.claim()
  if (oldCaches.length === 0) return

  // Tabs the old worker answered are showing its stored copy of an old Kyomi.
  const tabs = await self.clients.matchAll({ type: 'window' })
  // Not awaited: these page loads wait for this activation to finish, so
  // waiting for them here would hang the tab.
  tabs.forEach((tab) => tab.navigate(tab.url))
}

self.addEventListener('push', (event) => {
  const data = event.data.json()

  event.waitUntil(
    self.registration.showNotification(data.title, {
      body: data.body,
      icon: '/kyomi_icon_192.png',
      badge: '/kyomi_icon_192.png',
      // One notification per alert, however many times it is delivered.
      tag: `kyomi-watch-${data.execution_id}`,
      // Alerts stay until dismissed; scheduled reports fade on their own.
      requireInteraction: data.type !== 'watch_report',
      data: { url: data.url },
    }),
  )
})

self.addEventListener('notificationclick', (event) => {
  event.notification.close()
  event.waitUntil(openAlert(event.notification.data.url))
})

/**
 * Focus a tab already showing this alert, otherwise open one. An open tab is
 * never navigated elsewhere, so unsaved work in it is left alone.
 */
async function openAlert(path) {
  const target = new URL(path, self.location.origin)
  const tabs = await self.clients.matchAll({ type: 'window', includeUncontrolled: true })
  const addresses = await Promise.all(tabs.map(addressShownBy))
  const showing = tabs[addresses.indexOf(target.href)]
  if (showing) return showing.focus()
  return self.clients.openWindow(target.href)
}

/**
 * Where `tab` is now. `tab.url` is only the address it was loaded at, which
 * moving around Kyomi does not change, so the page is asked (see push.js). A
 * tab that does not answer counts as showing something else. The wait is short
 * because a browser only allows opening a window for a moment after the click.
 */
function addressShownBy(tab) {
  return new Promise((resolve) => {
    const channel = new MessageChannel()
    const unanswered = setTimeout(() => resolve(null), 300)
    channel.port1.onmessage = (event) => {
      clearTimeout(unanswered)
      resolve(event.data)
    }
    tab.postMessage('kyomi:address', [channel.port2])
  })
}

// The browser replaced this device's subscription: save the new one, so alerts
// keep arriving.
self.addEventListener('pushsubscriptionchange', (event) => {
  event.waitUntil(saveReplacement(event.oldSubscription, event.newSubscription))
})

const base64url = (buffer) =>
  btoa(String.fromCharCode(...new Uint8Array(buffer)))
    .replace(/\+/g, '-')
    .replace(/\//g, '_')
    .replace(/=+$/, '')

const post = (path, body) =>
  fetch(path, {
    method: 'POST',
    credentials: 'same-origin',
    headers: { 'Content-Type': 'application/json' },
    body: body && JSON.stringify(body),
  })

// The server saves the new one only in place of an old one it holds for the
// person signed in here; anything else (removed, someone else's, signed out,
// offline) leaves this browser unsubscribed rather than half enabled.
async function saveReplacement(oldSubscription, newSubscription) {
  if (!oldSubscription) return newSubscription?.unsubscribe()
  const subscription =
    newSubscription ||
    (await self.registration.pushManager.subscribe(oldSubscription.options))

  try {
    // Access tokens last minutes; this can fire days after the last visit.
    await post('/api/v1/auth/refresh')
    const saved = await post('/api/v1/push/subscribe', {
      endpoint: subscription.endpoint,
      p256dh: base64url(subscription.getKey('p256dh')),
      auth: base64url(subscription.getKey('auth')),
      user_agent: self.navigator.userAgent,
      replaces: oldSubscription.endpoint,
    })
    if (!saved.ok) throw new Error(`the server answered ${saved.status}`)
  } catch (error) {
    await subscription.unsubscribe()
    throw error
  }
}
