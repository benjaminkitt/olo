// Exercise the extension's native messages without a browser profile or host.
import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { runInNewContext } from "node:vm";

const worker = readFileSync(new URL("../extension/background.js", import.meta.url), "utf8");
const treeScript = readFileSync(new URL("../extension/tree.js", import.meta.url), "utf8");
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
  const scope = { chrome, URL, TextEncoder, console, crypto: { randomUUID }, setTimeout() {}, clearTimeout() {}, setInterval() { return 1; }, clearInterval() {} };
  scope.importScripts = (file) => {
    assert.equal(file, "tree.js");
    runInNewContext(treeScript, scope, { filename: file, timeout: 1000 });
  };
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

async function treeReply(b, inject) {
  b.chrome.scripting.executeScript = async ({ target }) => inject(target);
  const tree = b.messages.length + 1;
  await b.native.emit({ tree });
  await settle();
  return b.messages.find((m) => m.tree === tree);
}

function row(id, name, y, more = {}) {
  return { id, name, role: "Link", x: 0, y, width: 60, height: 20, enabled: true, clickable: true, ...more };
}

test("a denied frame leaves the active document readable and never redirects the read", async () => {
  const b = await browser();
  const targets = [];
  const reply = await treeReply(b, (target) => {
    targets.push(copy(target));
    if (target.allFrames) throw new Error("a subframe went away");
    return [{ frameId: 0, result: { height: 480, width: 800, nodes: [row(1, "Search", 12)] } }];
  });
  const nodes = reply.windows[0].nodes;
  assert.equal(nodes.find((n) => n.role === "Document").height, 480);
  assert.equal(nodes.find((n) => n.name === "Search").y, 132);
  assert.deepEqual(targets, [{ tabId: 11, allFrames: true }, { tabId: 11 }]);

  const changed = await treeReply(b, () => {
    b.regular.url = "chrome://settings/";
    throw new Error("tab navigated");
  });
  assert.equal(changed.windows[0].nodes.find((n) => n.role === "Document").height, 0);
  assert.ok(!changed.windows[0].nodes.some((n) => n.name === "Search"));
});

test("failed and clipped frames keep their siblings and stay below Chrome's toolbar", async () => {
  const b = await browser();
  b.chrome.tabs.getZoom = async () => 1.25;
  const frame = (id, token, y) => row(id, token, y, {
    role: "Iframe", frame: token, inner: { x: 0, y, width: 60, height: 20 },
  });
  const reply = await treeReply(b, () => [
    { frameId: 0, result: { height: 400, width: 640, nodes: [
      row(1, "Above", -25), row(2, "Part", -8), frame(3, "broken", 48), frame(4, "working", -10), row(5, "Next", 120),
    ] } },
    { frameId: 1, result: { frame: "broken" } },
    { frameId: 2, result: { frame: "working", nodes: [row(1, "Nested", 2)] } },
  ]);
  const nodes = reply.windows[0].nodes;
  const named = (name) => nodes.find((n) => n.name === name);
  assert.equal(named("Next")?.y, 250);
  assert.equal(named("Above").offscreen, true);
  assert.ok(named("Above").height > 0, "still searchable for scrolling");
  assert.deepEqual([named("Part").y, named("Part").height], [100, 15]);
  assert.deepEqual([named("Nested").y, named("Nested").height], [100, 12.5]);
  assert.equal(named("Nested").parent, named("working").id);
});

function pageWith(children) {
  const document = { elementFromPoint: () => null };
  const element = (localName, innerText, attrs = {}) => ({
    localName, innerText, baseURI: "https://page.example/guide/", children: [], childNodes: [],
    getAttribute: (key) => attrs[key] ?? null, hasAttribute: (key) => Object.hasOwn(attrs, key), getRootNode: () => document,
    getBoundingClientRect: () => ({ left: 1, top: 2, width: 80, height: 12 }),
  });
  document.body = element("body", "");
  document.body.children = children(element);
  const window = {};
  window.top = window;
  return runInNewContext(treeScript, {
    window, document, URL, location: { href: "https://page.example/" }, innerWidth: 600, innerHeight: 300,
    getComputedStyle: () => ({ display: "block" }),
  }, { timeout: 1000 });
}

test("the page walker resolves safe links and keeps reading past an unusable element", async () => {
  const page = await pageWith((element) => [
    element("a", "Topic", { href: "a%23b#one" }),
    { getBoundingClientRect() { throw new Error("detached element"); } },
    element("a", "Topic", { href: "/else?q=two" }),
    element("a", "Private", { href: "https://user:pass@page.example/" }),
    element("a", "Internal", { href: "chrome://settings/" }),
    element("a", "Handler", { href: "javascript:void(0)" }),
    element("a", "Huge", { href: "https://page.example/" + "x".repeat(4096) }),
  ]);
  assert.deepEqual(copy(page.nodes).map((n) => n.value), [
    "https://page.example/guide/a%23b#one", "https://page.example/else?q=two", undefined, undefined, undefined, undefined,
  ]);
});

test("a control's ARIA role cannot unmask a password or hidden input", async () => {
  const page = await pageWith((element) => ["password", "hidden"].map((type) => ({
    ...element("input", "", { role: "textbox", onclick: "" }), type, value: "synthetic-only",
  })));
  assert.deepEqual(copy(page.nodes).map(({ role, value }) => [role, value]), [["PasswordInput", "••••••••"]]);
  assert.ok(!JSON.stringify(page).includes("synthetic-only"));
});

test("a page of long links fits the native host and keeps ordinary link names", async () => {
  const b = await browser();
  const value = "https://page.example/" + "x".repeat(1100);
  const page = await pageWith((element) => Array.from({ length: 1100 }, (_, i) => ({
    ...element("a", "Résumé " + i, { href: value }),
    getBoundingClientRect: () => ({ left: 0, top: (i - 1099) * 24, width: 80, height: 18 }),
  })));
  const reply = await treeReply(b, () => [{ frameId: 0, result: page }]);
  assert.ok(Buffer.byteLength(JSON.stringify(reply)) <= 1 << 20, "host closes its pipe above 1 MiB");
  const posted = reply.windows[0].nodes.filter((n) => n.role === "Link");
  assert.equal(posted.length, 1100);
  assert.equal(posted.at(-1).value, value, "the link in view keeps its address");
  assert.ok(posted.every((n) => n.value === undefined || n.value === value), "never send a shortened destination");
  assert.ok(posted.some((n) => n.offscreen && !n.value));
  const next = await treeReply(b, () => [{ frameId: 0, result: { ...page, nodes: [page.nodes.at(-1)] } }]);
  assert.equal(next.windows[0].nodes.at(-1).value, value);
});

test("a focus-only reply follows the active iframe and shadow root without scanning the page", async () => {
  const b = await browser();
  b.windows[0].focused = true;
  b.windows[1].focused = false;
  b.chrome.tabs.getZoom = async () => 1.25;
  const requests = [];
  let visited = 0, restricted = false, hidden = false, shadowed = false;
  b.chrome.scripting.executeScript = async ({ target, files, func, args }) => {
    requests.push(target.tabId);
    let token;
    const read = async (localName, x, y) => {
      const main = localName === "iframe";
      const document = { hasFocus: () => true, elementFromPoint: () => null };
      const window = { __oloFrame: token };
      window.top = main ? window : {};
      const element = {
        localName, getRootNode: () => document, childNodes: [], children: [],
        getBoundingClientRect: () => ({ left: x, top: y, width: 120, height: 32 }),
        getAttribute: (key) => key === "aria-label" ? (main ? "Sign in" : "Password") : key === "role" ? "textbox" : null,
        hasAttribute: () => false,
      };
      if (main) {
        document.activeElement = element;
        element.contentWindow = { postMessage: (message) => { token = message.__oloFrame; } };
      } else {
        element.type = "password";
        element.value = "synthetic-only";
        if (hidden) element.parentElement = { getAttribute: (key) => key === "aria-hidden" ? "true" : null };
        // A named form control can shadow the form's parentElement.
        if (shadowed) element.parentElement = { getAttribute: () => null, parentElement: element };
        document.activeElement = { shadowRoot: { activeElement: element } };
      }
      document.body = { getBoundingClientRect() { visited++; throw new Error("ordinary page walk"); } };
      // Chrome serializes the injection into a fresh isolated world.
      const src = files ? treeScript : "(" + func.toString() + ")(...args)";
      return runInNewContext(src, {
        document, window, args, URL, location: { href: b.regular.url }, innerWidth: 640, innerHeight: 400,
        getComputedStyle: () => ({ display: "block" }),
      }, { timeout: 1000 });
    };
    const top = await read("iframe", 40, 20);
    const frames = [{ frameId: 0, result: top }];
    if (!restricted) frames.push({ frameId: 2, result: await read("input", 8, 4) });
    return frames;
  };
  async function focus(id) {
    await b.native.emit({ tree: id, focus_only: true });
    await settle();
    const windows = b.messages.find((m) => m.tree === id).windows;
    assert.deepEqual(windows.map((w) => w.title), ["Regular"]);
    assert.ok(!JSON.stringify(windows).includes("synthetic-only"));
    return windows[0].nodes.filter((n) => !["Window", "Tab", "Document"].includes(n.role));
  }
  const nodes = await focus(81);
  assert.equal(visited, 0, "no page walk");
  assert.equal(nodes.length, 1);
  const field = nodes[0];
  assert.deepEqual([field.role, field.name, field.value, field.focused], ["PasswordInput", "Password", "••••••••", true]);
  assert.deepEqual([field.x, field.y, field.width, field.height], [60, 130, 140, 35]);
  hidden = true;
  assert.deepEqual(await focus(82), [], "an ancestor can hide a field");
  hidden = false;
  shadowed = true;
  assert.deepEqual(await focus(83), [], "an invalid chain of ancestors has no verified control");
  restricted = true;
  assert.deepEqual(await focus(84), [], "no focused control behind an inaccessible frame");
  b.windows[0].focused = false;
  assert.deepEqual(await focus(85), []);
  assert.deepEqual(requests, [11, 11, 11, 11], "no private or background page read");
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
