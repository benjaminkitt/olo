// Exercise the extension's native messages without a browser profile or host.
import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { runInNewContext } from "node:vm";

const worker = readFileSync(new URL("../extension/background.js", import.meta.url), "utf8");
const slackRelay = readFileSync(new URL("../extension/slack.js", import.meta.url), "utf8");
const settle = () => new Promise((resolve) => setImmediate(resolve));
const copy = (value) => JSON.parse(JSON.stringify(value));
const destination = "https://destination.example/";

function event() {
  const listeners = [];
  return {
    addListener: (listener) => listeners.push(listener),
    emit: (...args) => Promise.all(listeners.map((listener) => listener(...args))),
  };
}

async function browser() {
  const tab = (id, windowId, title, incognito, active = true) => ({ id, windowId, incognito, title, active, url: `https://${title.toLowerCase()}.example/` });
  const regular = tab(11, 1, "Regular", false);
  const privateTab = tab(21, 2, "Private", true);
  const windows = [
    { id: 1, incognito: false, type: "normal", state: "normal", width: 800, height: 600, focused: false, tabs: [regular, tab(12, 1, "Other", false, false)] },
    { id: 2, incognito: true, type: "normal", state: "normal", width: 800, height: 600, focused: true, tabs: [privateTab, tab(22, 2, "Hidden", true, false)] },
    { id: 3, incognito: false, type: "normal", state: "minimized", width: 800, height: 600, focused: false, tabs: [tab(31, 3, "Minimized", false)] },
  ];
  const downloads = [];
  const messages = [];
  const pageReads = [];
  const tabActions = [];
  const pageMessages = [];
  const pause = {};
  const native = event();
  const tabs = () => windows.flatMap((window) => window.tabs);
  const port = {
    onMessage: native,
    onDisconnect: event(),
    postMessage(message) {
      messages.push(copy(message));
      const request = message.request;
      if (request?.type === "logins") {
        queueMicrotask(() => native.emit({ id: message.id, response: { type: "logins", logins: [{ vault: "fixture", id: "login", otp: true }] } }));
      } else if (request?.type === "code") {
        queueMicrotask(() => native.emit({ id: message.id, response: { type: "code", code: "123456" } }));
      }
    },
  };
  const chrome = {
    runtime: { connectNative: () => port, onMessage: event(), onInstalled: event(), onUpdateAvailable: event() },
    storage: { local: { get: async () => ({ profileToken: "test" }) } },
    contextMenus: { onClicked: event() },
    notifications: { onButtonClicked: event(), onClosed: event() },
    downloads: {
      onCreated: event(), onChanged: event(),
      search: async ({ id, state }) => downloads.filter((d) => id === undefined ? d.state === state : d.id === id),
    },
    windows: {
      WINDOW_ID_NONE: -1, onFocusChanged: event(),
      getAll: async ({ windowTypes } = {}) => {
        await pause.getAll?.();
        return windows.filter((w) => !windowTypes || windowTypes.includes(w.type));
      },
      getLastFocused: async () => windows.find((w) => w.focused),
      get: async (id) => {
        await pause.get?.();
        return windows.find((w) => w.id === id);
      },
      create: async (fields) => tabActions.push({ window: copy(fields) }),
      update: async (id, fields) => tabActions.push({ focus: id, ...fields }),
    },
    tabs: {
      onActivated: event(), onCreated: event(), onRemoved: event(), onUpdated: event(),
      get: async (id) => tabs().find((t) => t.id === id),
      query: async ({ active, windowId, url }) => tabs().filter((t) => (!active || t.active) && (windowId === undefined || t.windowId === windowId) && (!url || t.url.startsWith(url.slice(0, -1)))),
      create: async (fields) => tabActions.push({ tab: copy(fields) }),
      update: async (id, fields) => { tabActions.push({ update: id, ...fields }); return chrome.tabs.get(id); },
      remove: async (id) => tabActions.push({ remove: id }),
      getZoom: async () => 1,
      sendMessage: async (id, message) => {
        pageMessages.push({ id, ...copy(message) });
        return message.type === "slack-menus" ? { items: [tabs().find((t) => t.id === id).title] } : { outcome: "shown" };
      },
    },
    scripting: {
      executeScript: async ({ target, files }) => {
        if (files) {
          pageReads.push(target.tabId);
          return [{ frameId: 0, result: { height: 100, nodes: [] } }];
        }
        return [{ frameId: 0, result: { host: new URL(tabs().find((t) => t.id === target.tabId).url).host, focused: true, by_app: true } }];
      },
    },
  };
  const scope = { chrome, URL, console, crypto: { randomUUID }, setTimeout() {}, clearTimeout() {}, setInterval() { return 1; }, clearInterval() {} };
  runInNewContext(worker, scope, { filename: "background.js", timeout: 1000 });
  await settle();
  const ticketedPicks = messages.some((m) => m.can?.includes("pick_ticket"));
  messages.length = 0;
  return { chrome, native, regular, privateTab, windows, downloads, messages, pageReads, tabActions, pageMessages, pause, ticketedPicks, slack: () => runInNewContext('slack = { origin: "https://slack.example" };', scope) };
}

async function resolvePick(b, n, picked, fields = {}) {
  const request = { must_match: true, focused: true, picked, ...fields };
  if (b.ticketedPicks) await b.native.emit({ resolve_pick: request, n });
  else await b.native.emit({ open_picked: { ...request, url: destination }, n });
  await settle();
  return b.ticketedPicks ? b.messages.find((m) => m.resolved_pick === n)?.ticket : b.messages.find((m) => m.opened_in_front === n)?.ok;
}

async function commitPick(b, n, ticket) {
  await b.native.emit({ open_picked: { ticket, url: destination }, n });
  await settle();
  return b.messages.find((m) => m.opened_in_front === n)?.ok;
}

function holdApi(b, method) {
  const entered = Promise.withResolvers();
  const release = Promise.withResolvers();
  b.pause[method] = () => {
    entered.resolve();
    return release.promise;
  };
  return { entered: entered.promise, release: release.resolve };
}

test("native window listings omit private windows and tree reads", async () => {
  const b = await browser();
  await b.native.emit({ tree: 1 });
  await b.native.emit({ windows: 2 });
  await settle();
  const tree = b.messages.find((m) => m.tree === 1).windows;
  assert.deepEqual(tree.map((w) => w.title), ["Regular"]);
  assert.deepEqual(tree[0].nodes.filter((n) => n.role === "Tab").map((n) => n.value), [b.regular.url, "https://other.example/"]);
  assert.deepEqual(b.pageReads, [b.regular.id]);
  assert.deepEqual(b.messages.find((m) => m.windows_info === 2).windows.map((w) => w.title), ["Regular", "Minimized"]);
});

test("native open and tree commands stay in regular windows", async () => {
  const b = await browser();
  const url = "https://destination.example/";
  await b.native.emit({ open_in_front: { title: "Private", url, must_match: true }, n: 1 });
  await b.native.emit({ open_in_front: { title: "Regular", url, must_match: true }, n: 2 });
  await b.native.emit({ open_in_front: { url }, n: 3 });
  await b.native.emit({ activate_tab: b.privateTab.id });
  await b.native.emit({ activate_tab: b.regular.id });
  await settle();
  assert.deepEqual(b.messages.filter((m) => m.opened_in_front).map((m) => m.ok), [false, true, true]);
  assert.ok(b.tabActions.some((a) => a.tab?.windowId === b.regular.windowId));
  assert.ok(b.tabActions.some((a) => a.update === b.regular.id));
  assert.deepEqual(b.tabActions.flatMap((a) => a.window || []), [{ url, focused: true, incognito: false }]);
  assert.ok(b.tabActions.every((a) => a.tab?.windowId !== b.privateTab.windowId && a.update !== b.privateTab.id && a.focus !== b.privateTab.windowId));
});

test("explicit picks open a tab in the focused private window, including after a title change", async () => {
  const b = await browser();
  const pick = async (n, picked, fields = {}) => {
    const resolved = await resolvePick(b, n, picked, fields);
    return b.ticketedPicks ? !!resolved && await commitPick(b, n + 10, resolved) : resolved;
  };
  const exact = await pick(1, "match", { title: "Private", width: 800, height: 600 });
  b.privateTab.title = "Changed";
  const stale = await pick(2, "match", { title: "Private", width: 800, height: 600 });
  const focus = await pick(3, "focused");
  b.windows[1].focused = false;
  const lostFocus = await pick(4, "focused");

  assert.deepEqual([exact, stale, focus, lostFocus], [true, false, true, false]);
  assert.deepEqual(b.tabActions, [{ tab: { windowId: b.privateTab.windowId, url: destination, active: true } }, { tab: { windowId: b.privateTab.windowId, url: destination, active: true } }]);
});

test("resolving a picked window does not open a tab if focus changes", { timeout: 2000 }, async () => {
  const b = await browser();
  b.regular.title = b.privateTab.title;
  const held = holdApi(b, "getAll");
  const pending = resolvePick(b, 1, "match", { title: "Private", width: 800, height: 600 });
  await held.entered;
  b.windows[1].focused = false;
  b.windows[0].focused = true;
  held.release();
  await pending;
  assert.deepEqual(b.tabActions, []);
});

test("a picker ticket cannot open in a different window or be used twice", { timeout: 2000 }, async () => {
  const b = await browser();
  const ticket = b.ticketedPicks ? await resolvePick(b, 1, "focused") : null;
  const held = holdApi(b, b.ticketedPicks ? "get" : "getAll");
  const pending = b.ticketedPicks ? commitPick(b, 2, ticket) : resolvePick(b, 2, "focused");
  await held.entered;
  b.windows[1].focused = false;
  b.windows[0].focused = true;
  held.release();
  assert.equal(await pending, false);
  b.windows[0].focused = false;
  b.windows[1].focused = true;
  assert.equal(await commitPick(b, 3, ticket), false);
  assert.deepEqual(b.tabActions, []);
  const fresh = await resolvePick(b, 4, "focused");
  assert.equal(await commitPick(b, 5, fresh), true);
  assert.equal(await commitPick(b, 6, fresh), false);
  assert.equal(b.tabActions.length, 1);
});

test("private Slack link gestures remain Chrome's own actions", () => {
  const run = (incognito) => {
    const messages = [];
    const handlers = new Map();
    const window = {};
    window.top = window;
    class Anchor {
      constructor(target) { this.target = target; this.href = "https://outside.example/"; }
    }
    const chrome = {
      extension: { inIncognitoContext: incognito },
      runtime: { onMessage: event(), sendMessage: async (m) => messages.push(copy(m)) },
    };
    runInNewContext(slackRelay, {
      window, URL, chrome, HTMLAnchorElement: Anchor, document: { readyState: "loading" }, location: new URL("https://slack.example/"),
      addEventListener: (name, fn) => handlers.set(name, fn),
    }, { filename: "slack.js", timeout: 1000 });
    const outcomes = [];
    for (const [type, button, target, ctrlKey] of [["click", 0, "_blank", false], ["auxclick", 1, "", false], ["click", 0, "", true]]) {
      let prevented = false;
      let stopped = false;
      handlers.get(type)({ type, button, ctrlKey, composedPath: () => [new Anchor(target)], preventDefault: () => { prevented = true; }, stopImmediatePropagation: () => { stopped = true; } });
      outcomes.push([prevented, stopped]);
    }
    return [outcomes, messages.filter((m) => m.type === "slack-open").length];
  };
  assert.deepEqual(run(true), [[[false, false], [false, false], [false, false]], 0]);
  assert.deepEqual(run(false), [[[true, true], [true, true], [true, true]], 3]);
});

test("only regular site visits are sent to Notifications", async () => {
  const b = await browser();
  await b.chrome.windows.onFocusChanged.emit();
  b.windows[1].focused = false;
  b.windows[0].focused = true;
  await b.chrome.windows.onFocusChanged.emit();
  assert.deepEqual(b.messages.map((m) => m.shown), ["regular.example"]);
});

test("Slack menus, new tabs and page notifications omit incognito", async () => {
  const b = await browser();
  b.slack();
  b.privateTab.url = "https://slack.example/private";
  b.regular.url = "https://slack.example/regular";
  b.windows[1].type = "app";
  await b.native.emit({ slack: { menus: 1 } });
  await settle();
  b.privateTab.url = "https://private.example/";
  b.regular.url = "https://regular.example/";
  await b.chrome.tabs.onCreated.emit(b.privateTab);
  await b.chrome.tabs.onCreated.emit(b.regular);
  const note = { type: "slack-note", n: 1, title: "Private notification" };
  await b.chrome.runtime.onMessage.emit(note, { tab: b.privateTab, url: "https://slack.example/private" });
  await b.chrome.runtime.onMessage.emit({ type: "slack-open", url: "https://outside.example/" }, { tab: b.privateTab, url: "https://slack.example/private" });
  await settle();
  assert.deepEqual(b.messages.map((m) => m.slack), [{ menus: 1, items: ["Regular"] }, { open: b.regular.url }]);
  assert.deepEqual(b.tabActions, [{ remove: b.regular.id }]);
});

test("Phone's automatic roster omits private tabs while Passwords offers its code there", async () => {
  const b = await browser();
  await b.native.emit({ code: { any: 1 } });
  for (const tab of [b.privateTab, b.regular]) {
    await b.chrome.runtime.onMessage.emit({ type: "code-field" }, { tab, url: tab.url, frameId: 0 });
  }
  await settle();
  const codeWaiting = b.messages.flatMap((m) => m.code_waiting || []);
  assert.ok(codeWaiting.find((w) => w.id === 1).tabs.some((t) => t.tab === b.regular.id));
  assert.deepEqual(codeWaiting.filter((w) => w.id === null).flatMap((w) => w.tabs.map((t) => t.tab)), [b.regular.id]);
  assert.ok(codeWaiting.every((w) => w.tabs.every((t) => t.tab !== 21 && t.tab !== 22)));
  assert.ok(b.pageMessages.some((m) => m.id?.startsWith("passwords:") && m.host === "private.example" && m.code === "123456"));
});

test("explicit Check for Codes uses only Passwords in a private tab", async () => {
  const b = await browser();
  for (const tab of [b.privateTab, b.regular]) {
    await b.chrome.contextMenus.onClicked.emit({ menuItemId: "check-codes", pageUrl: tab.url, frameId: 0 }, tab);
  }
  await settle();
  const manual = b.messages.flatMap((m) => m.code_waiting?.now ? m.code_waiting.tabs.map((t) => t.tab) : []);
  assert.deepEqual(manual, [b.regular.id]);
  assert.ok(b.pageMessages.some((m) => m.id?.startsWith("passwords:") && m.host === "private.example" && m.code === "123456"));
});

test("progress, held, finished and interrupted download messages omit incognito", async () => {
  const b = await browser();
  b.slack();
  for (const [id, incognito] of [[1, false], [2, true]]) {
    b.downloads.push({ id, incognito, state: "in_progress", filename: `/downloads/${id}`, url: `https://download.example/${id}`, danger: "dangerous" });
  }
  for (const download of b.downloads) await b.chrome.downloads.onCreated.emit(download);
  for (const state of ["complete", "interrupted"]) {
    for (const download of b.downloads) {
      download.state = state;
      await b.chrome.downloads.onChanged.emit({ id: download.id, state: { current: state } });
    }
  }
  await settle();
  assert.deepEqual(b.messages.flatMap((m) => m.held ? [m.held.id] : []), [1]);
  assert.deepEqual(b.messages.flatMap((m) => m.downloaded ? [[m.downloaded.id, m.downloaded.error]] : []), [[1, null], [1, "FAILED"]]);
  const progress = b.messages.flatMap((m) => m.downloads || []);
  assert.ok(progress.length > 0 && progress.every((d) => d.id === 1));
});
