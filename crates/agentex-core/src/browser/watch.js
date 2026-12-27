// Shows a chat's page to agentex: runs in ego's Node next to the agent's own
// scripts and sends what the page looks like over a private socket (see
// watch.rs). It only looks.
//
// It must not use `page.cdp()` or anything else of the Page API: each call
// brings the page to the front and drops the refs of the agent's last
// snapshot. A CDP session of its own does neither. Nor `useTaskSpace(name)`,
// `claimTaskSpace` or `takeOverTaskSpace`: `ego.useTaskSpace(id)` only says
// which space the commands are for.
//
// Every script shares one process in ego: keep this light.
const { socket, space, view: opened } = AGENTEX_WATCH;
const { connect } = await import("node:net");
const { cdp, drainEvents } = ego.helpers;

const TICK = 66; // About 15 frames per second.
const LOOK = 500; // How often the space's pages are read.
const QUIET = 150; // A page that sent nothing for this long is still.
const HIDDEN = 1000; // How often a page in the background is captured.
const TIMEOUT = 5000;
const MAX_FAILURES = 5;
const MAX_TEXT = 500; // Of an address: a `data:` one can take megabytes.

const out = connect(socket);
await new Promise((ok, no) => {
  out.once("connect", ok);
  out.once("error", no);
});

let view = opened; // { pick, width, height }
let session = null; // The CDP session, and the page (`target`) it is on.
let target = null;
let castSize = "";
let done = false;

const send = (head, body = Buffer.alloc(0)) => {
  const json = Buffer.from(JSON.stringify(head));
  const sizes = Buffer.alloc(8);
  sizes.writeUInt32BE(json.length, 0);
  sizes.writeUInt32BE(body.length, 4);
  out.write(Buffer.concat([sizes, json, body]));
};
const quit = () => {
  if (done) return;
  done = true;
  const bye = session ? cdp("Target.detachFromTarget", { sessionId: session }) : null;
  Promise.race([bye, new Promise((r) => setTimeout(r, 300))])
    .catch(() => {})
    .finally(() => process.exit(0));
};
out.on("close", quit);
out.on("error", quit);

let typed = "";
out.on("data", (data) => {
  typed += data;
  const lines = typed.split("\n");
  typed = lines.pop();
  for (const line of lines) view = JSON.parse(line);
  nextLook = 0;
});

let nextLook = 0;
let told = "";
let active = false; // The page shown is its space's front one.
let visible = true;
let changedAt = 0; // When the page last changed, until it is captured still.
let capturing = null;
let capturedAt = 0;
let last = ""; // The last capture, to send only what changed.
let lastCast = ""; // The last frame: a capture makes ego send it again.

const tell = (state) => {
  const text = JSON.stringify(state);
  if (text !== told) send(state);
  told = text;
};

const leave = async () => {
  const old = session;
  session = target = capturing = null;
  castSize = "";
  if (old) await cdp("Target.detachFromTarget", { sessionId: old }, undefined, TIMEOUT).catch(() => {});
};

const look = async () => {
  const named = (await listTaskSpaces()).filter((s) => s.name === space);
  const mine = named.find((s) => s.ownership === "agent");
  if (!mine) {
    await leave();
    const user = named.some((s) => s.ownership === "agentDelegatedToUser");
    return tell({ state: user ? "user" : "none" });
  }
  const { tabs = [] } = await ego.listTabs(mine.id);
  const pages = tabs.filter((t) => t.url && t.url !== "about:blank");
  const shown = pages.find((t) => t.targetId === view.pick) ?? pages.find((t) => t.active) ?? pages[0];
  if (!shown) {
    await leave();
    return tell({ state: "none" });
  }
  active = shown.active;
  if (shown.targetId !== target) {
    await leave();
    await ego.useTaskSpace(mine.id);
    const attached = await cdp("Target.attachToTarget", { targetId: shown.targetId, flatten: true }, undefined, TIMEOUT);
    session = attached.sessionId;
    target = shown.targetId;
    visible = true;
    last = lastCast = "";
    capturedAt = 0;
    changedAt = 1;
  }
  tell({
    state: "live",
    shown: shown.targetId,
    pages: pages.map((t) => ({
      id: t.targetId,
      title: (t.title ?? "").slice(0, MAX_TEXT),
      url: t.url.slice(0, MAX_TEXT),
    })),
  });
  const size = `${view.width}x${view.height}`;
  if (size !== castSize) {
    if (castSize) await cdp("Page.stopScreencast", {}, session, TIMEOUT);
    const cast = { format: "jpeg", quality: 60, maxWidth: view.width, maxHeight: view.height };
    await cdp("Page.startScreencast", cast, session, TIMEOUT);
    castSize = size;
  }
};

// Whether it was sent.
const frame = (page, data) => {
  // The reader is behind: this one is late, and the page is captured later.
  if (out.writableLength > 0) {
    changedAt ||= Date.now();
    return false;
  }
  send({ frame: page }, Buffer.from(data, "base64"));
  return true;
};

// Not awaited: a page with a dialog open doesn't answer until it closes.
const capture = () => {
  const [on, page] = [session, target];
  capturedAt = Date.now();
  changedAt = 0;
  const shot = cdp("Page.captureScreenshot", { format: "jpeg", quality: 60, optimizeForSpeed: true }, on, TIMEOUT)
    .then(({ data }) => {
      if (on !== session || data === last) return;
      if (frame(page, data)) last = data;
    })
    .catch(() => {})
    .finally(() => {
      if (capturing === shot) capturing = null;
    });
  capturing = shot;
};

const pump = async () => {
  let newest = null;
  for (const { method, params } of await drainEvents(session)) {
    if (method === "Page.screencastVisibilityChanged") visible = params.visible;
    if (method !== "Page.screencastFrame") continue;
    newest = params.data;
    cdp("Page.screencastFrameAck", { sessionId: params.sessionId }, session, TIMEOUT).catch(() => {});
  }
  const now = Date.now();
  if (newest && newest !== lastCast) {
    changedAt = now;
    lastCast = newest;
    last = "";
    frame(target, newest);
  }
  if (capturing) return;
  // The last change can fall between two frames, and a still page sends
  // none; one in the background never does.
  const settled = changedAt && now - changedAt >= QUIET;
  const hidden = (!active || !visible) && now - capturedAt >= HIDDEN;
  if (settled || hidden) capture();
};

let failures = 0;
while (!done) {
  try {
    if (Date.now() >= nextLook) {
      nextLook = Date.now() + LOOK;
      await look();
    }
    if (session) await pump();
    failures = 0;
  } catch (error) {
    // The page or its space went, or the user took over: look again.
    await leave();
    if (++failures >= MAX_FAILURES) {
      send({ error: String(error?.message ?? error).split("\n")[0].slice(0, 200) });
      out.end();
      break;
    }
    nextLook = Date.now() + LOOK;
  }
  await new Promise((r) => setTimeout(r, session ? TICK : LOOK));
}
