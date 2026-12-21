// Kyomi desktop shell page (mode choice and startup status). Uses the
// Tauri global API exposed by `app.withGlobalTauri`; all privileged work is
// in the Rust commands.

const { invoke } = window.__TAURI__.core;

const app = document.getElementById("app");

function el(tag, attrs = {}, children = []) {
  const node = document.createElement(tag);
  for (const [key, value] of Object.entries(attrs)) {
    if (value == null || value === false) continue;
    if (key === "class") node.className = value;
    else if (key === "text") node.textContent = value;
    else if (key.startsWith("on")) node.addEventListener(key.slice(2), value);
    else node.setAttribute(key, String(value));
  }
  for (const child of children) {
    if (child == null) continue;
    node.append(child instanceof Node ? child : document.createTextNode(String(child)));
  }
  return node;
}

let submitting = false;
let connectError = "";
let serverFormVisible = false;
let serverUrl = "https://app.kyomi.ai";
let lastState = null;

async function chooseLocal() {
  if (submitting) return;
  submitting = true;
  try {
    await invoke("choose_local");
  } catch (e) {
    submitting = false;
    render();
  }
}

async function connectRemote() {
  if (submitting) return;
  submitting = true;
  connectError = "";
  render();
  try {
    await invoke("connect_remote", { url: serverUrl });
  } catch (e) {
    submitting = false;
    connectError = typeof e === "string" ? e : (e && e.message) || String(e);
    render();
  }
}

function renderModeChoice(state) {
  serverFormVisible = serverFormVisible || !!state.server_form;
  const cards = el("div", { class: "cards" }, [
    el("button", { class: "card", type: "button", onclick: chooseLocal, disabled: submitting ? "" : null }, [
      el("h2", { text: "Use Kyomi on this Mac" }),
      el("p", { text: "Run everything locally on this Mac. Connect your database and use your own coding agent." }),
    ]),
    el("button", { class: "card", type: "button", onclick: () => { serverFormVisible = true; render(); }, disabled: submitting ? "" : null }, [
      el("h2", { text: "Connect to Kyomi Cloud or a team server" }),
      el("p", { text: "Use a Kyomi server or your team's self-hosted server." }),
    ]),
  ]);
  const input = el("input", { id: "server-url", type: "url", value: serverUrl, placeholder: "https://app.kyomi.ai" });
  input.addEventListener("input", () => { serverUrl = input.value; });
  input.addEventListener("keydown", (e) => { if (e.key === "Enter") connectRemote(); });
  const errorBox = el("div", { class: `error${connectError ? " show" : ""}`, text: connectError });
  const form = el("div", { class: `form${serverFormVisible ? " show" : ""}` }, [
    el("label", { for: "server-url", text: "Server URL" }),
    input,
    el("div", { class: "actions" }, [
      el("button", { class: "primary", type: "button", onclick: connectRemote, disabled: submitting ? "" : null, text: submitting ? "Checking…" : "Connect" }),
    ]),
    errorBox,
  ]);
  return el("div", { class: "panel" }, [cards, form]);
}

function renderStarting(state) {
  const message = state.message && state.message !== "Starting Kyomi…"
    ? state.message
    : "Starting the local server.";
  return el("div", { class: "status" }, [
    el("div", { class: "spinner" }),
    el("h2", { text: "Starting Kyomi…" }),
    el("p", { text: message }),
  ]);
}

function renderServerError(state) {
  const error = el("div", { class: "error" });
  return el("div", { class: "status" }, [
    el("h2", { text: "Kyomi couldn't start" }),
    el("p", { text: "The embedded server failed to start." }),
    el("pre", { text: state.message || "Unknown error" }),
    el("div", { class: "actions" }, [
      el("button", { class: "primary", type: "button", text: "Retry", onclick: async () => {
        try { await invoke("retry_start"); } catch (e) { error.textContent = String(e); error.classList.add("show"); }
      } }),
      el("button", { class: "secondary", type: "button", text: "Open logs", onclick: async () => {
        try { await invoke("open_logs"); } catch (e) { error.textContent = String(e); error.classList.add("show"); }
      } }),
    ]),
    error,
  ]);
}

function renderRemoteUnreachable(state) {
  const error = el("div", { class: "error" });
  return el("div", { class: "status" }, [
    el("h2", { text: "Couldn't reach your Kyomi server" }),
    el("p", { text: state.server_url || "" }),
    el("pre", { text: state.message || "The server did not respond." }),
    el("div", { class: "actions" }, [
      el("button", { class: "primary", type: "button", text: "Retry", onclick: async () => {
        try { await invoke("retry_start"); } catch (e) { error.textContent = String(e); error.classList.add("show"); }
      } }),
      el("button", { class: "secondary", type: "button", text: "Change server", onclick: async () => {
        try { await invoke("change_server"); } catch (e) { error.textContent = String(e); error.classList.add("show"); }
      } }),
      el("button", { class: "secondary", type: "button", text: "Use Kyomi on this Mac", onclick: chooseLocal }),
    ]),
    error,
  ]);
}

function render() {
  if (!lastState) return;
  const state = lastState;
  let panel;
  if (state.kind === "mode_choice") panel = renderModeChoice(state);
  else if (state.kind === "server_error") panel = renderServerError(state);
  else if (state.kind === "remote_unreachable") panel = renderRemoteUnreachable(state);
  else panel = renderStarting(state);
  app.replaceChildren(
    el("div", { class: "brand" }, [
      el("h1", { text: "Kyomi" }),
      el("p", { text: "The Data Intelligence Platform" }),
    ]),
    panel,
  );
}

async function poll() {
  try {
    const next = await invoke("get_shell_state");
    if (JSON.stringify(next) !== JSON.stringify(lastState)) {
      lastState = next;
      if (next.kind === "mode_choice") {
        submitting = false;
        connectError = "";
        serverFormVisible = !!next.server_form;
        if (next.server_url) serverUrl = next.server_url;
      }
      if (next.kind === "mode_choice" || next.kind === "server_error" || next.kind === "remote_unreachable" || next.kind === "starting") {
        render();
      }
    }
  } catch (_) {
    // The shell page is also loaded before the runtime is ready; keep polling.
  }
  window.setTimeout(poll, 250);
}

poll();
