// KYO-1069: the shared drop-down (`Select`).
//
//  1. Closing a dialog before the drop-down's next animation frame must not
//     take the page down.
//  2. It works from the keyboard, on a dialog form and on a page form.
//  3. It still works with the mouse.
//  4. A click elsewhere in a dialog closes it, and leaves the dialog open.
//  5. Around a connection's Settings dialog the keyboard focus stays with what
//     the person was using, and Escape closes one thing at a time.
//
// Needs a running server and a workspace admin:
//     PORT=3269 E2E_ADMIN_EMAIL=... E2E_ADMIN_PASSWORD=... \
//         node scripts/e2e-regression/kyo-1069-select.cjs
// E2E_ONLY=crash|keyboard|mouse|outside|focus runs one part.

const assert = require('node:assert/strict');
const { chromium } = require('playwright');

const BASE_URL = process.env.E2E_BASE_URL || `http://localhost:${process.env.PORT || '3269'}`;
const EMAIL = process.env.E2E_ADMIN_EMAIL || 'e2e-admin@kyomi.dev';
const PASSWORD = process.env.E2E_ADMIN_PASSWORD || 'E2eAdminPass123!';

// Holds animation frames back while `__holdFrames` is set, as a browser does
// for a window that is covered, so that a test decides when they run.
function holdFrames() {
    const request = window.requestAnimationFrame.bind(window);
    const cancel = window.cancelAnimationFrame.bind(window);
    const held = new Map();
    let next = 1e9;
    window.__holdFrames = false;
    window.requestAnimationFrame = (callback) => {
        if (!window.__holdFrames) return request(callback);
        held.set(++next, callback);
        return next;
    };
    window.cancelAnimationFrame = (id) => {
        if (!held.delete(id)) cancel(id);
    };
    window.__releaseFrames = () => {
        window.__holdFrames = false;
        const callbacks = [...held.values()];
        held.clear();
        callbacks.forEach((callback) => callback(performance.now()));
    };
}

const listbox = (page) => page.getByRole('listbox');

async function addDialog(page) {
    await page.goto(`${BASE_URL}/settings/mcp`);
    await page.getByRole('button', { name: 'Add Connection' }).first().click();
    const form = page.locator('form');
    await form.getByText('Authentication').waitFor();
    return form.locator('button[aria-haspopup="listbox"]').first();
}

// The text of the option the focused list names to a screen reader.
const announced = (page) =>
    page.evaluate(() => {
        const id = document.activeElement?.getAttribute('aria-activedescendant');
        return id ? document.getElementById(id)?.textContent.trim() : null;
    });

const focused = (locator) => locator.evaluate((element) => element === document.activeElement);

async function until(check, message) {
    for (let attempt = 0; attempt < 50; attempt += 1) {
        if (await check()) return;
        await new Promise((resolve) => setTimeout(resolve, 100));
    }
    assert.fail(message);
}

async function crash(page, errors) {
    const trigger = await addDialog(page);
    await page.evaluate(() => { window.__holdFrames = true; });
    await trigger.click();
    await page.locator('[role="listbox"]').waitFor({ state: 'attached' });
    await page.getByRole('button', { name: 'Close' }).click();
    await page.locator('form').waitFor({ state: 'detached' });
    await page.evaluate(() => window.__releaseFrames());
    await page.waitForTimeout(500);
    const panics = errors.filter((error) => /panicked|disposed|unreachable/.test(error));
    assert.deepEqual(panics, [], 'closing the dialog before the next frame panicked');
    await page.getByRole('button', { name: 'Add Connection' }).first().click();
    await page.locator('form').waitFor();
    console.log('PASS crash: the dialog closed before the frame and the page still works');
}

async function keys(page, trigger, labels) {
    const last = labels.length - 1;
    await trigger.focus();
    await page.keyboard.press('ArrowDown');
    await until(async () => (await announced(page)) !== null, 'ArrowDown did not open the list');
    const press = async (key, label) => {
        await page.keyboard.press(key);
        await until(async () => (await announced(page)) === label,
            `${key} should highlight ${label}, got ${await announced(page)}`);
    };
    await press('End', labels[last]);
    await press('Home', labels[0]);
    await press('ArrowDown', labels[1]);
    await press('ArrowUp', labels[0]);
    await page.keyboard.press('Escape');
    await until(async () => (await listbox(page).count()) === 0, 'Escape did not close the list');
    assert.ok(await focused(trigger), 'Escape did not return the focus to the drop-down');
    await page.keyboard.press('ArrowUp');
    await until(async () => (await announced(page)) !== null, 'ArrowUp did not open the list');
    await page.keyboard.press('Escape');
    await until(async () => (await listbox(page).count()) === 0, 'Escape did not close the list');
}

async function keyboard(page) {
    let trigger = await addDialog(page);
    const before = (await trigger.textContent()).trim();
    await keys(page, trigger, ['None', 'Token', 'Sign in']);
    assert.equal((await trigger.textContent()).trim(), before, 'Escape changed the value');
    assert.equal(await page.locator('form').count(), 1, 'Escape closed the dialog too');
    await page.keyboard.press('ArrowDown');
    await until(async () => (await announced(page)) !== null, 'the list did not reopen');
    await page.keyboard.press('End');
    await page.keyboard.press('Enter');
    await until(async () => (await listbox(page).count()) === 0, 'Enter did not close the list');
    assert.equal((await trigger.textContent()).trim(), 'Sign in');
    assert.ok(await focused(trigger), 'Enter did not return the focus to the drop-down');
    console.log('PASS keyboard: dialog form');

    await page.goto(`${BASE_URL}/settings/profile`);
    trigger = page.locator('button[aria-haspopup="listbox"]').first();
    await trigger.waitFor();
    await trigger.click();
    await listbox(page).waitFor();
    const labels = (await page.getByRole('option').allTextContents()).map((text) => text.trim());
    await page.keyboard.press('Escape');
    await keys(page, trigger, labels);
    console.log(`PASS keyboard: page form (${labels.join(', ')})`);
}

async function mouse(page) {
    const trigger = await addDialog(page);
    await trigger.click();
    await page.getByRole('option', { name: 'Token' }).click();
    await until(async () => (await listbox(page).count()) === 0, 'a picked option left the list open');
    assert.equal((await trigger.textContent()).trim(), 'Token');
    // A second click on the drop-down closes it.
    await trigger.click();
    await listbox(page).waitFor();
    await trigger.click();
    await until(async () => (await listbox(page).count()) === 0, 'a second click left the list open');

    await page.goto(`${BASE_URL}/settings/profile`);
    await page.locator('button[aria-haspopup="listbox"]').first().click();
    await listbox(page).waitFor();
    await page.getByRole('heading').first().click();
    await until(async () => (await listbox(page).count()) === 0, 'a click outside left the list open');
    console.log('PASS mouse');
}

async function outside(page) {
    const trigger = await addDialog(page);
    await trigger.click();
    await listbox(page).waitFor();
    await page.getByRole('heading', { name: /connection/i }).last().click();
    await until(async () => (await listbox(page).count()) === 0,
        'a click elsewhere in the dialog left the list open');
    assert.equal(await page.locator('form').count(), 1, 'the click closed the dialog too');
    await trigger.click();
    await listbox(page).waitFor();
    const name = page.locator('form input').first();
    await name.click();
    await until(async () => (await listbox(page).count()) === 0,
        'a click on another field left the list open');
    assert.ok(await focused(name), 'the clicked field did not take the focus');
    assert.equal(await page.locator('form').count(), 1, 'the click closed the dialog too');
    console.log('PASS outside: a click in the dialog closes the list only');
}

const dialogs = (page) => page.locator('form');

const focusInDialog = (page) =>
    page.evaluate(() => Boolean(document.activeElement?.closest('form')));

const onSettings = (row) => focused(row.getByRole('button', { name: 'Settings' }));

// Creates its own connection and deletes it again. Nothing answers at the
// address, which is all these checks need.
async function focus(page) {
    const name = `Focus check ${Date.now()}`;
    const trigger = await addDialog(page);
    const fields = page.locator('form input');
    await fields.nth(0).fill(name);
    await fields.nth(1).fill('http://localhost:9/mcp');
    await trigger.click();
    await page.getByRole('option', { name: 'Token' }).click();
    // Only a private connection offers Sign out.
    await page.locator('form button[aria-haspopup="listbox"]').nth(1).click();
    await page.getByRole('option', { name: /^Private/ }).click();
    await page.getByRole('button', { name: 'Save' }).click();
    await dialogs(page).waitFor({ state: 'detached' });
    const row = page.locator('[id^="mcp-connection-focus-check"]');
    await row.waitFor();
    try {
        const enterToken = row.getByRole('button', { name: 'Enter token' });
        await enterToken.focus();
        await page.keyboard.press('Enter');
        await page.locator('input[type="password"]').fill('invented-token');
        await page.keyboard.press('Enter');
        await enterToken.waitFor({ state: 'detached' });
        await until(() => onSettings(row), 'saving a token from the row lost the focus');

        await page.keyboard.press('Enter');
        await dialogs(page).waitFor();
        await page.locator('form input').first().fill(`${name} renamed`);
        await page.keyboard.press('Enter');
        await dialogs(page).waitFor({ state: 'detached' });
        await row.getByText(`${name} renamed`).waitFor();
        await until(() => onSettings(row), 'saving a new name lost the focus');

        await page.keyboard.press('Enter');
        await dialogs(page).waitFor();
        const test = page.getByRole('button', { name: 'Test connection' });
        await test.focus();
        await page.keyboard.press('Enter');
        await page.locator('[role="status"] p').filter({ hasText: /./ }).first().waitFor();
        await until(() => focusInDialog(page), 'testing left the focus outside the dialog');

        const signOut = page.getByRole('button', { name: 'Sign out' });
        await signOut.focus();
        await page.keyboard.press('Enter');
        await signOut.waitFor({ state: 'detached' });
        await until(() => focusInDialog(page), 'signing out left the focus outside the dialog');
        await page.keyboard.press('Escape');
        await dialogs(page).waitFor({ state: 'detached' });

        await row.getByRole('button', { name: 'Settings' }).click();
        await page.locator('form input').nth(1).fill('http://localhost:9/other');
        await page.keyboard.press('Enter');
        const warning = page.getByRole('alertdialog');
        await warning.waitFor();
        await page.keyboard.press('Escape');
        await until(async () => (await warning.count()) === 0, 'Escape did not close the warning');
        assert.equal(await dialogs(page).count(), 1, 'Escape closed the dialog under the warning');
        await until(() => focusInDialog(page), 'the warning left the focus outside the dialog');
        await page.keyboard.press('Escape');
        await dialogs(page).waitFor({ state: 'detached' });
        console.log('PASS focus');
    } finally {
        await page.goto(`${BASE_URL}/settings/mcp`);
        await row.getByRole('button', { name: /^Delete / }).click();
        await page.getByRole('alertdialog').getByRole('button', { name: 'Delete' }).click();
        await row.waitFor({ state: 'detached' });
    }
}

(async () => {
    const browser = await chromium.launch({
        headless: true,
        args: ['--use-mock-keychain', '--password-store=basic'],
    });
    try {
        const parts = { crash, keyboard, mouse, outside, focus };
        const wanted = process.env.E2E_ONLY ? [process.env.E2E_ONLY] : Object.keys(parts);
        for (const name of wanted) {
            const context = await browser.newContext({ viewport: { width: 1280, height: 900 } });
            const page = await context.newPage();
            const errors = [];
            page.on('console', (message) => {
                if (message.type() === 'error') errors.push(message.text());
            });
            page.on('pageerror', (error) => errors.push(error.message));
            await page.addInitScript(holdFrames);
            // The form reads what is typed only once the page has hydrated.
            await page.goto(`${BASE_URL}/login`, { waitUntil: 'networkidle' });
            await page.locator('input[type="email"]').fill(EMAIL);
            await page.locator('input[type="password"]').fill(PASSWORD);
            await page.locator('button[type="submit"]').click();
            await page.waitForURL((url) => !url.pathname.startsWith('/login'));
            await parts[name](page, errors);
            await context.close();
        }
    } finally {
        await browser.close();
    }
})().catch((error) => {
    console.error(error);
    process.exit(1);
});
