// SPDX-License-Identifier: AGPL-3.0-or-later

// This browser's end of watch alert push notifications: the service worker
// (`/sw.js`), the browser's push subscription, and the server's record of it
// (`/api/v1/push`). "Enabled" means all three agree.

const API = '/api/v1/push'

// Before opening an alert, the service worker asks each tab where it is.
navigator.serviceWorker?.addEventListener('message', (event) => {
  if (event.data === 'kyomi:address') event.ports[0].postMessage(location.href)
})
navigator.serviceWorker?.startMessages()

/** Whether this browser can receive push notifications, and if not, why. */
export function pushSupport() {
  if (!window.isSecureContext) return 'insecure'
  const ios = /iPad|iPhone|iPod/.test(navigator.userAgent)
  if (ios && !window.matchMedia('(display-mode: standalone)').matches) return 'ios-needs-install'
  const supported =
    'serviceWorker' in navigator && 'PushManager' in window && 'Notification' in window
  return supported ? 'ok' : 'unsupported'
}

async function request(method, path, body) {
  const send = () =>
    fetch(API + path, {
      method,
      credentials: 'same-origin',
      headers: body ? { 'Content-Type': 'application/json' } : {},
      body: body ? JSON.stringify(body) : undefined,
    })
  let response = await send()
  // Access tokens last minutes; renew once, as the rest of the app does.
  if (response.status === 401) {
    await fetch('/api/v1/auth/refresh', { method: 'POST', credentials: 'same-origin' })
    response = await send()
  }
  if (!response.ok) {
    const error = await response.json().catch(() => null)
    throw new Error(error?.detail || error?.error || `the server answered ${response.status}`)
  }
  return response.json()
}

async function currentSubscription() {
  const registration = await navigator.serviceWorker.getRegistration('/')
  return registration ? registration.pushManager.getSubscription() : null
}

const toBytes = (base64url) => {
  const base64 = base64url.replace(/-/g, '+').replace(/_/g, '/')
  return Uint8Array.from(atob(base64), (c) => c.charCodeAt(0))
}

const toBase64url = (buffer) =>
  btoa(String.fromCharCode(...new Uint8Array(buffer)))
    .replace(/\+/g, '-')
    .replace(/\//g, '_')
    .replace(/=+$/, '')

/** Whether `subscription` was made with the server's current key. */
const usesKey = (subscription, publicKey) =>
  toBase64url(subscription.options.applicationServerKey) === publicKey

/** A name a person can tell their devices apart by, e.g. "Chrome on macOS". */
function deviceLabel() {
  const ua = navigator.userAgent
  const browser = /Edg\//.test(ua)
    ? 'Edge'
    : /Firefox\/|FxiOS\//.test(ua)
      ? 'Firefox'
      : /Chrome\/|CriOS\//.test(ua)
        ? 'Chrome'
        : /Safari\//.test(ua)
          ? 'Safari'
          : 'Browser'
  const system = /iPhone|iPod/.test(ua)
    ? 'iPhone'
    : /iPad/.test(ua)
      ? 'iPad'
      : /Android/.test(ua)
        ? 'Android'
        : /Mac OS X/.test(ua)
          ? 'macOS'
          : /Windows/.test(ua)
            ? 'Windows'
            : /Linux/.test(ua)
              ? 'Linux'
              : null
  return system ? `${browser} on ${system}` : browser
}

// Records this page removed because the server's key changed. The settings card
// may have listed them a moment before, and says so in their rows.
const droppedForOldKey = new Set()

// One comparison at a time: the app's load and the settings card both ask.
let reconciling = Promise.resolve()
function reconcile(publicKey) {
  const next = reconciling.then(() => reconcileNow(publicKey))
  reconciling = next.catch(() => {})
  return next
}

/**
 * Bring this browser's subscription into line with the server, and return the
 * id of the server's record of it, or null if this browser has none.
 *
 * A subscription the server does not hold for the signed-in person is dropped:
 * it belongs to whoever used this browser before, or was removed, signed out or
 * expired. So is one made with a key the server no longer uses. A request that
 * fails leaves it alone and reports the failure.
 */
async function reconcileNow(publicKey) {
  const subscription = await currentSubscription()
  if (!subscription) return null
  if (!usesKey(subscription, publicKey)) {
    const { id } = await request('POST', '/device', { endpoint: subscription.endpoint })
    await request('POST', '/unsubscribe', { endpoint: subscription.endpoint })
    await subscription.unsubscribe()
    if (id !== null) droppedForOldKey.add(id)
    return null
  }
  const { id } = await request('POST', '/device', { endpoint: subscription.endpoint })
  if (id === null) await subscription.unsubscribe()
  return id
}

/** Run on every signed-in load of the app. */
export async function syncThisDevice() {
  if (pushSupport() !== 'ok' || !(await currentSubscription())) return
  const { public_key: publicKey } = await request('GET', '/vapid-key')
  if (publicKey) await reconcile(publicKey)
}

/** The browser's answer to whether Kyomi may show notifications. */
export function permission() {
  return 'Notification' in window ? Notification.permission : 'default'
}

/**
 * As JSON: `current`, the id of the server's record of this browser's
 * subscription, or null if alerts are not reaching this browser; and
 * `dropped`, the records removed because the server's key changed.
 */
export async function thisDevice(publicKey) {
  const id = pushSupport() === 'ok' ? await reconcile(publicKey) : null
  return JSON.stringify({
    current: permission() === 'granted' ? id : null,
    dropped: [...droppedForOldKey],
  })
}

/** Everything the settings card shows, as JSON. */
export async function loadState() {
  const { public_key: publicKey } = await request('GET', '/vapid-key')
  if (!publicKey) return JSON.stringify({ public_key: null })

  const supported = pushSupport() === 'ok'
  const permission = supported ? Notification.permission : 'default'
  const current = supported ? await reconcile(publicKey) : null
  const { subscriptions } = await request('GET', '/subscriptions')
  return JSON.stringify({
    public_key: publicKey,
    permission,
    current_id: permission === 'granted' ? current : null,
    devices: subscriptions,
  })
}

/** Subscribe this browser. Resolves only once the server has saved it. */
export async function enable(publicKey) {
  // First, while this is still the click that asked for it.
  const permission = await Notification.requestPermission()
  if (permission !== 'granted') throw new Error('Notification permission was not granted.')

  await navigator.serviceWorker.register('/sw.js')
  const registration = await navigator.serviceWorker.ready
  const existing = await registration.pushManager.getSubscription()
  if (existing && !usesKey(existing, publicKey)) await existing.unsubscribe()
  const subscription = await registration.pushManager.subscribe({
    userVisibleOnly: true,
    applicationServerKey: toBytes(publicKey),
  })

  try {
    await request('POST', '/subscribe', {
      endpoint: subscription.endpoint,
      p256dh: toBase64url(subscription.getKey('p256dh')),
      auth: toBase64url(subscription.getKey('auth')),
      user_agent: navigator.userAgent,
      device_label: deviceLabel(),
    })
  } catch (error) {
    await subscription.unsubscribe()
    throw error
  }
}

/** Stop alerts to this browser, on the server and then in the browser. */
export async function disable() {
  const subscription = await currentSubscription()
  if (!subscription) return
  await request('POST', '/unsubscribe', { endpoint: subscription.endpoint })
  await subscription.unsubscribe()
}

/** Remove one of the person's devices; `thisDevice` when it is this browser. */
export async function removeDevice(id, thisDevice) {
  await request('DELETE', `/subscriptions/${id}`)
  if (thisDevice) await (await currentSubscription())?.unsubscribe()
}

/**
 * Part of signing out. The browser is unsubscribed whether or not the server can
 * be reached; ending the session removes the server's record.
 */
export async function forgetThisDevice() {
  if (pushSupport() !== 'ok') return
  const subscription = await currentSubscription()
  await subscription?.unsubscribe()
}
