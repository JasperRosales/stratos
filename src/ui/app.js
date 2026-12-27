// Stratos dashboard. No framework and no build step: this file is served as is.
// Everything that comes from the server is inserted as text, never as HTML.

const $ = (selector, root = document) => root.querySelector(selector);

/** h("a", { class: "x", href, onclick }, child, ...) */
function h(tag, props = {}, ...children) {
  const el = document.createElement(tag);
  for (const [name, value] of Object.entries(props)) {
    if (name.startsWith("on")) el.addEventListener(name.slice(2), value);
    else if (value === true) el.setAttribute(name, "");
    else if (value !== false && value != null) el.setAttribute(name, value);
  }
  el.append(...children.flat().filter((c) => c != null && c !== false));
  return el;
}

function svg(tag, attrs = {}, ...children) {
  const el = document.createElementNS("http://www.w3.org/2000/svg", tag);
  for (const [name, value] of Object.entries(attrs)) el.setAttribute(name, value);
  el.append(...children);
  return el;
}

// ---- server ----

const KEY = "stratos.key";

class ApiError extends Error {
  constructor(status, message) {
    super(message);
    this.status = status;
  }
}

async function request(path, { method = "GET", body, headers = {}, signal } = {}) {
  const key = localStorage.getItem(KEY);
  if (key) headers["X-API-Key"] = key;
  if (body !== undefined) headers["Content-Type"] = "application/json";
  const res = await fetch(`/api${path}`, { method, headers, signal, body: body && JSON.stringify(body) });
  if (res.ok) return res;
  const { error } = await res.json().catch(() => ({}));
  throw new ApiError(res.status, error ?? `The server answered ${res.status}.`);
}

async function api(path, options) {
  const res = await request(path, options);
  return res.status === 204 ? null : res.json();
}

/**
 * Follow a Server-Sent Events endpoint until `signal` aborts, reconnecting and
 * resuming after the last event seen. (EventSource can't send the API key.)
 */
async function follow(path, { signal, onEvent, onState = () => {} }) {
  let lastId;
  for (let wait = 500; !signal.aborted; wait = Math.min(wait * 2, 8000)) {
    try {
      const res = await request(path, { signal, headers: lastId ? { "Last-Event-ID": lastId } : {} });
      onState(true);
      wait = 250;
      const reader = res.body.pipeThrough(new TextDecoderStream()).getReader();
      for (let buffer = ""; ; ) {
        const { done, value } = await reader.read();
        if (done) break;
        const events = (buffer + value).split("\n\n");
        buffer = events.pop();
        for (const event of events) {
          let data;
          for (const line of event.split("\n")) {
            if (line.startsWith("id: ")) lastId = line.slice(4);
            if (line.startsWith("data: ")) data = line.slice(6);
          }
          if (data) onEvent(JSON.parse(data));
        }
      }
    } catch (e) {
      if (signal.aborted) return;
      if (e.status === 401 || e.status === 404) return;
    }
    onState(false);
    await new Promise((resolve) => setTimeout(resolve, wait));
  }
}

// ---- formatting ----

const oneDecimal = new Intl.NumberFormat("en", { maximumFractionDigits: 1 });
const compact = new Intl.NumberFormat("en", { notation: "compact", maximumFractionDigits: 1 });
const clock = new Intl.DateTimeFormat("en-GB", { hour: "2-digit", minute: "2-digit", second: "2-digit" });
const shortClock = new Intl.DateTimeFormat("en-GB", { hour: "2-digit", minute: "2-digit" });

const percent = (v) => `${oneDecimal.format(v)}%`;
const megabytes = (v) => (v >= 1024 ? `${oneDecimal.format(v / 1024)} GB` : `${v < 10 ? oneDecimal.format(v) : Math.round(v)} MB`);
const rate = (v) => `${v >= 1000 ? compact.format(v) : oneDecimal.format(v)}/s`;
const millis = (v) => (v == null ? "–" : v >= 1000 ? `${oneDecimal.format(v / 1000)} s` : `${v < 10 ? oneDecimal.format(v) : Math.round(v)} ms`);
const shortId = (id) => id.slice(0, 8);

function ago(ts) {
  const s = Math.max(0, (Date.now() - Date.parse(ts)) / 1000);
  if (s < 45) return "just now";
  if (s < 5400) return `${Math.max(1, Math.round(s / 60))} min ago`;
  if (s < 129600) return `${Math.round(s / 3600)} h ago`;
  return `${Math.round(s / 86400)} days ago`;
}

function duration(s) {
  if (s < 3600) return `${Math.floor(s / 60)} min`;
  if (s < 172800) return `${Math.floor(s / 3600)} h ${Math.floor((s % 3600) / 60)} min`;
  return `${Math.floor(s / 86400)} days`;
}

const IN_PROGRESS = ["queued", "building", "starting"];
/** Its release is still there, or can be built again from the same commit. */
const canRun = (d) => d.built || (d.commit_sha != null && isLink(d.repo));
const isLive = (d) => ["running", "unhealthy", ...IN_PROGRESS].includes(d.status);

function statusMark(status) {
  const shape =
    status === "unhealthy" ? svg("path", { d: "M6 1 11.5 11h-11z" })
    : status === "failed" || status === "crashed" ? svg("path", { d: "M2 2l8 8M10 2l-8 8" })
    : svg("circle", { cx: 6, cy: 6, r: status === "running" ? 5 : 4 });
  return h("span", { class: "status", "data-status": status }, svg("svg", { viewBox: "0 0 12 12", "aria-hidden": "true" }, shape), status);
}

/** Best address for a service from where this page was loaded (see src/gateway.rs). */
function urlOf(address) {
  const { protocol, hostname, port } = location;
  const { domain } = overview.platform;
  const loopback = domain === "localhost" && ["127.0.0.1", "localhost", "[::1]"].includes(hostname);
  if (hostname === domain || loopback) return `${protocol}//${address.host}${port && `:${port}`}/`;
  return new URL(address.path, location.origin).href;
}

// ---- feedback ----

function toast(message) {
  const el = h("p", {}, message);
  $("#toasts").append(el);
  setTimeout(() => el.remove(), 6000);
}

/** Run an action from a button: disabled meanwhile, failures shown. */
async function act(button, action) {
  button.disabled = true;
  try {
    await action();
  } catch (e) {
    toast(e.message);
  } finally {
    button.disabled = false;
    refresh();
  }
}

/** Open a dialog whose form runs `submit(data)`; it stays open while that fails. */
function openDialog(dialog, submit) {
  const form = $("form", dialog);
  const error = $(".form-error", dialog);
  if (error) error.textContent = "";
  form.onsubmit = async (event) => {
    event.preventDefault();
    const button = event.submitter ?? $("footer button:last-child", form);
    button.disabled = true;
    try {
      await submit(new FormData(form));
      dialog.close();
    } catch (e) {
      if (error) error.textContent = e.message;
      else toast(e.message);
    } finally {
      button.disabled = false;
    }
  };
  $("[data-close]", dialog).onclick = () => dialog.close();
  dialog.showModal();
}

function confirmThen(title, text, verb, action) {
  const dialog = $("#confirm-dialog");
  $("#confirm-title").textContent = title;
  $("#confirm-text").textContent = text;
  $(".danger", dialog).textContent = verb;
  openDialog(dialog, action);
}

/** `preset` fills in fields, e.g. to deploy the service on screen again with other options. */
function openDeploy(preset = {}) {
  const dialog = $("#deploy-dialog");
  const form = $("form", dialog);
  form.reset();
  for (const [name, value] of Object.entries(preset)) form.elements[name].value = value ?? "";
  $("details", form).open = Boolean(preset.build_command || preset.start_command);
  openDialog(dialog, async (data) => {
    const field = (name) => data.get(name).trim() || null;
    const { deployment } = await api("/deployments", {
      method: "POST",
      body: {
        repo: field("repo"),
        branch: field("branch"),
        subdir: field("subdir"),
        app: field("app"),
        env: field("env"),
        driver: field("driver"),
        build_command: field("build_command"),
        start_command: field("start_command"),
      },
    });
    overview = await api("/overview"); // the service may be new, and its page looks it up
    location.hash = `#/service/${deployment.env_id}`;
    refresh();
  });
}

function openKey() {
  $("#key-dialog form").reset();
  openDialog($("#key-dialog"), async (data) => {
    const before = localStorage.getItem(KEY);
    localStorage.setItem(KEY, data.get("key"));
    const checked = await api("/overview").catch((e) => e);
    if (!checked.can_write) {
      if (before) localStorage.setItem(KEY, before);
      else localStorage.removeItem(KEY);
      throw checked.status === 401 || checked.platform ? new Error("That key was not accepted.") : checked;
    }
    start();
  });
}

// ---- state ----

let overview = null; // last GET /api/overview
let page = null; // { update() , close() } of what is on screen
let session = new AbortController(); // the live event stream

/** Refetch soon; calls in quick succession are merged into one. */
const refresh = (() => {
  let timer = null;
  let running = false;
  let again = false;
  const run = async () => {
    timer = null;
    if (running) {
      again = true;
      return;
    }
    running = true;
    try {
      overview = await api("/overview");
      renderTop();
      if (page) await page.update();
      else openPage();
    } catch (e) {
      if (e.status === 401) lock();
    } finally {
      running = false;
      if (again) {
        again = false;
        refresh();
      }
    }
  };
  return () => (timer ??= setTimeout(run, 120));
})();

function renderTop() {
  const { can_write: canWrite, platform } = overview;
  $("#deploy-button").hidden = !canWrite;
  const key = $("#key-button");
  key.hidden = !platform.auth_required;
  key.textContent = canWrite ? "Forget key" : "Read-only demo · Unlock";
  key.onclick = canWrite ? () => (localStorage.removeItem(KEY), start()) : openKey;
}

function show(view) {
  $("#view").replaceChildren(...[view].flat());
}

function lock() {
  session.abort();
  page?.close();
  page = null;
  $("#connection").textContent = "";
  $("#deploy-button").hidden = $("#key-button").hidden = true;
  show(
    h("div", { class: "empty" },
      h("h1", {}, "This server needs an API key"),
      h("p", {}, "Enter the key it was started with to see and manage its deployments. It is kept in this browser only."),
      h("button", { class: "primary", onclick: openKey }, "Enter key")),
  );
}

function openPage() {
  if (!overview) return;
  page?.close();
  const envId = location.hash.match(/^#\/service\/([\w-]+)/)?.[1];
  page = envId ? servicePage(envId) : overviewPage();
  page.update();
  window.scrollTo(0, 0);
}

function start() {
  session.abort();
  session = new AbortController();
  page?.close();
  page = null;
  refresh();
  follow("/events", {
    signal: session.signal,
    onEvent: refresh,
    onState(up) {
      $("#connection").textContent = up ? "" : "Reconnecting…";
      if (up) refresh(); // catch up on whatever was missed
    },
  });
}

// ---- overview ----

function overviewPage() {
  document.title = "Stratos";
  const update = () => {
    const { services, platform } = overview;
    const backupProblem = platform.backup?.error
      ? [h("p", { class: "notice" }, `The settings are not being backed up: ${platform.backup.error}.`)]
      : [];
    if (!services.length) {
      show([
        ...backupProblem,
        h("div", { class: "empty" },
          h("h1", {}, "Nothing deployed yet"),
          h("p", {}, "Give Stratos a link to a git repository with a Node, Rust, Python or static project. It builds it, runs it, and gives it an address."),
          h("pre", {}, "stratos deploy https://github.com/you/app")),
      ]);
      return;
    }
    const sum = (f) => services.reduce((total, s) => total + f(s), 0);
    const last = (s) => s.metrics.at(-1);
    const up = services.filter((s) => s.serving?.status === "running").length;
    const requests = sum((s) => s.metrics.reduce((n, m) => n + m.requests, 0));
    const total = (label, value, note) => h("div", {}, h("dt", {}, label), h("dd", {}, value, " ", h("small", {}, note)));
    show([
      h("h1", {}, "Services"),
      h("dl", { class: "totals" },
        total("Up", up, `of ${services.length}`),
        total("Requests", compact.format(requests), "last 5 min"),
        total("CPU", percent(sum((s) => last(s)?.cpu_percent ?? 0)), "of one core"),
        total("Memory", megabytes(sum((s) => last(s)?.mem_mb ?? 0)), "")),
      h("div", { class: "services" },
        h("table", {},
          h("thead", {},
            h("tr", {},
              h("th", {}, "Service"),
              h("th", {}, "Status"),
              h("th", { class: "wide" }, "Requests, 5 min"),
              h("th", { class: "number medium" }, "p95"),
              h("th", { class: "number medium" }, "CPU"),
              h("th", { class: "number medium" }, "Memory"),
              h("th", { class: "number wide" }, "Deployed"))),
          h("tbody", {}, services.map(serviceRow)))),
      ...backupProblem,
      h("p", { class: "hint" }, [
        `Stratos ${platform.version}, up ${duration(platform.uptime_seconds)}`,
        { none: "apps are not isolated from each other", partial: "apps are only partly isolated from each other" }[platform.isolation],
        platform.backup?.saved_at && "settings backed up to GitHub",
      ].filter(Boolean).join(" · ")),
    ]);
  };
  return { update, close() {} };
}

function serviceRow(s) {
  const shown = s.serving ?? s.latest;
  const last = s.metrics.at(-1);
  const href = `#/service/${s.env_id}`;
  const newer = s.serving && s.latest.id !== s.serving.id && (IN_PROGRESS.includes(s.latest.status) || ["failed", "crashed"].includes(s.latest.status));
  return h("tr", { onclick: (e) => e.target.closest("a") || (location.hash = href) },
    h("td", { class: "name" }, h("a", { href }, s.app_name), h("span", { class: "muted" }, ` / ${s.env_name}`)),
    h("td", {},
      shown ? statusMark(shown.status) : h("span", { class: "muted" }, "empty"),
      newer && h("span", { class: "note" }, `newest deploy: ${s.latest.status}`)),
    h("td", { class: "wide" }, sparkline(s.metrics)),
    h("td", { class: "number medium" }, millis(s.metrics.findLast((m) => m.p95_ms != null)?.p95_ms)),
    h("td", { class: "number medium" }, last ? percent(last.cpu_percent) : "–"),
    h("td", { class: "number medium" }, last ? megabytes(last.mem_mb) : "–"),
    h("td", { class: "number wide" }, shown ? ago(shown.created_at) : "–"));
}

function sparkline(metrics) {
  if (metrics.length < 2) return h("span", { class: "muted" }, "–");
  const [w, height, span] = [120, 28, 300_000];
  const max = Math.max(1, ...metrics.map((m) => m.requests));
  const points = metrics.map((m) => [w - ((Date.now() - Date.parse(m.ts)) / span) * w, height - 3 - (m.requests / max) * (height - 6)]);
  const total = metrics.reduce((n, m) => n + m.requests, 0);
  const [x, y] = points.at(-1);
  return svg("svg", { class: "spark", viewBox: `0 0 ${w} ${height}`, role: "img", "aria-label": `${total} requests in 5 minutes` },
    svg("path", { d: `M${points.map((p) => p.map((v) => v.toFixed(1)).join(",")).join("L")}` }),
    svg("circle", { cx: x, cy: y, r: 2.5 }));
}

// ---- one service ----

const RANGES = [["15 min", 900], ["1 h", 3600], ["6 h", 21600], ["24 h", 86400]];

function servicePage(envId) {
  const find = () => overview.services.find((s) => s.env_id === envId);
  if (!find()) {
    return { close() {}, update: () => find() ? openPage() : show(h("div", { class: "empty" }, h("h1", {}, "No such service"), h("p", {}, h("a", { href: "#/" }, "All services")))) };
  }
  const { app_name: app, env_name: env } = find();
  document.title = `${app} / ${env} · Stratos`;

  const head = h("div");
  const history = h("ol", { class: "panel history" });
  const vars = h("div");
  const charts = metricCharts(envId);
  const logs = logView();
  let picked = null; // deployment whose log is shown, if chosen by hand

  show([
    h("a", { class: "crumb", href: "#/" }, "← All services"),
    head,
    charts.el,
    h("div", { class: "columns" },
      logs.el,
      h("div", {},
        h("div", { class: "section-head" }, h("h2", {}, "Deployments")),
        history,
        vars)),
  ]);

  const path = (id, action) => `/deployments/${id}${action}`;
  const post = (url) => () => api(url, { method: "POST" });

  function renderHead(s, deployments) {
    const { serving, latest } = s;
    const shown = serving ?? latest;
    const canWrite = overview.can_write;
    const pending = latest && latest.id !== serving?.id && isLive(latest) ? latest : null;
    const canRollBack = deployments.some((d) => canRun(d) && d.started_at && d.released_at < shown?.released_at);
    const url = urlOf(s.address);
    head.replaceChildren(
      h("div", { class: "head" },
        h("h1", {}, app, h("span", { class: "env" }, ` / ${env}`)),
        shown && statusMark(shown.status),
        h("div", { class: "actions" },
          canWrite && latest && h("button", {
            title: "Fetch and deploy the newest commit",
            onclick: (e) => isLink(latest.repo)
              ? act(e.target, () => api("/deployments", { method: "POST", body: { app, env, ...sourceOf(latest) } }))
              : openDeploy({ app, env }), // from a folder, by an older version
          }, "Redeploy"),
          canWrite && canRollBack && h("button", { onclick: (e) => act(e.target, post(`/environments/${envId}/rollback`)) }, "Roll back"),
          canWrite && pending && h("button", { onclick: (e) => act(e.target, post(path(pending.id, "/stop"))) }, "Cancel deploy"),
          canWrite && serving && h("button", {
            onclick: () => confirmThen(`Stop ${app} / ${env}?`, "Its address stops answering until you start or deploy it again.", "Stop", async () => {
              await api(path(serving.id, "/stop"), { method: "POST" });
              refresh();
            }),
          }, "Stop"),
          canWrite && !serving && !pending && latest && h("button", { class: "primary", onclick: (e) => act(e.target, post(path(latest.id, "/start"))) }, "Start"))),
      h("div", { class: "facts" },
        serving ? h("a", { href: url, target: "_blank", rel: "noopener" }, url.replace(/^https?:\/\//, "")) : h("span", {}, "Not serving"),
        shown && h("span", {}, shown.driver === "docker" ? "Docker container" : "Local process"),
        shown && h("span", {}, "from ", repoLink(shown), shown.branch && [" at ", h("code", {}, shown.branch)]),
        shown?.restarts > 0 && h("span", {}, `restarted ${shown.restarts}×`)),
      ...(serving && ["failed", "crashed"].includes(latest.status)
        ? [h("p", { class: "notice" }, `The newest deploy ${latest.status}. The one before it is still serving.`)]
        : []),
    );
  }

  function renderHistory(s, deployments, logId) {
    history.replaceChildren(...deployments.slice(0, 30).map((d) =>
      h("li", { "aria-current": String(d.id === logId) },
        h("button", { class: "pick", title: "Show its log", onclick: () => ((picked = d.id), refresh()) },
          statusMark(d.status),
          d.commit_sha && h("span", { class: "commit" }, h("span", { class: "id" }, d.commit_sha.slice(0, 7)), ` ${d.commit_message}`),
          h("span", { class: "when" }, h("span", { class: "id" }, shortId(d.id)), ` · ${ago(d.created_at)}`,
            d.release_id && d.release_id !== d.id && ` · release ${shortId(d.release_id)}`)),
        overview.can_write && !isLive(d) && canRun(d) && d.id !== s.serving?.id
          && h("button", { class: "quiet", title: d.built ? "Run this release again, without rebuilding" : "Build this commit again and run it", onclick: (e) => act(e.target, post(path(d.id, "/start"))) }, "Run again"))));
  }

  let varsSeen = "";
  async function renderVars() {
    if (!overview.can_write) return vars.replaceChildren();
    const list = await api(`/environments/${envId}/vars`);
    const now = JSON.stringify(list);
    if (now === varsSeen) return; // don't wipe what is being typed
    varsSeen = now;
    const input = (name, label) => h("input", { name, "aria-label": label, placeholder: label, required: name === "key", spellcheck: "false", autocomplete: "off" });
    vars.replaceChildren(
      h("div", { class: "section-head" }, h("h2", {}, "Variables")),
      h("ul", { class: "panel vars" },
        list.map((v) => h("li", {},
          h("span", {}, h("code", {}, v.key), " ", h("span", { class: "muted" }, v.value)),
          h("button", { class: "quiet", "aria-label": `Remove ${v.key}`, onclick: (e) => act(e.target, () => api(`/environments/${envId}/vars/${encodeURIComponent(v.key)}`, { method: "DELETE" })) }, "Remove"))),
        h("li", {}, h("form", {
          onsubmit: (e) => {
            e.preventDefault();
            const data = new FormData(e.target);
            varsSeen = "";
            act($("button", e.target), () => api(`/environments/${envId}/vars`, { method: "PUT", body: { key: data.get("key"), value: data.get("value") } }));
          },
        }, input("key", "Name"), input("value", "Value"), h("button", {}, "Set")))),
      h("p", { class: "hint" }, "Redeploy to apply changes."));
  }

  return {
    preset() {
      const latest = find()?.latest;
      return { app, env, ...(isLink(latest?.repo) && sourceOf(latest)) };
    },
    async update() {
      const s = find();
      if (!s) return openPage();
      const deployments = await api(`/deployments?app=${encodeURIComponent(app)}&env=${encodeURIComponent(env)}`);
      if (!deployments.some((d) => d.id === picked)) picked = null;
      const logId = picked ?? s.latest?.id;
      renderHead(s, deployments);
      renderHistory(s, deployments, logId);
      logs.watch(logId);
      await Promise.all([charts.update(), renderVars()]);
    },
    close() {
      logs.close();
      charts.close();
    },
  };
}

const isLink = (repo) => /^https:\/\//.test(repo ?? "");

/** What was asked for when `d` was deployed; what it left open is decided afresh. */
const sourceOf = (d) => ({
  repo: d.repo,
  branch: d.branch,
  subdir: d.subdir,
  driver: d.driver,
  build_command: d.build_override,
  start_command: d.start_override,
});

function repoLink({ repo, subdir }) {
  const name = repo.replace(/^https:\/\/|\.git$/g, "") + (subdir ? `/${subdir}` : "");
  return isLink(repo) ? h("a", { href: repo, target: "_blank", rel: "noopener" }, name) : h("code", {}, name);
}

// ---- metrics ----

function metricCharts(envId) {
  let seconds = RANGES[0][1];
  let rows = [];
  let asTable = false;

  const perSecond = (key) => (m) => m[key] / Math.max(5, Math.floor(seconds / 180)); // bucket size: src/api/deployments.rs
  const all = [
    lineChart("CPU", percent, [{ name: "CPU", value: (m) => m.cpu_percent }]),
    lineChart("Memory", megabytes, [{ name: "Memory", value: (m) => m.mem_mb }]),
    lineChart("Requests", rate, [
      { name: "all", value: perSecond("requests") },
      { name: "5xx errors", value: perSecond("errors"), kind: "errors" },
    ]),
    lineChart("Response time, p95", millis, [{ name: "p95", value: (m) => m.p95_ms }]),
  ];
  // Pointing at one chart marks the same moment on all of them.
  for (const chart of all) chart.onPoint = (row) => all.forEach((c) => c.point(row, c === chart));

  const grid = h("div", { class: "charts" }, all.map((c) => c.el));
  const table = h("div", { class: "metrics-table", hidden: true, tabindex: "0" });
  const ranges = RANGES.map(([label, value]) => h("button", { onclick: () => ((seconds = value), press(), grid.classList.add("loading"), update()) }, label));
  const press = () => ranges.forEach((b, i) => b.setAttribute("aria-pressed", String(RANGES[i][1] === seconds)));
  press();
  const toggle = h("button", { class: "quiet", onclick: () => {
    asTable = !asTable;
    toggle.textContent = asTable ? "Show charts" : "Show as table";
    render();
  } }, "Show as table");

  function render() {
    grid.hidden = asTable;
    table.hidden = !asTable;
    if (!asTable) return all.forEach((c) => c.draw(rows, seconds));
    const cell = (text) => h("td", { class: "number" }, text);
    table.replaceChildren(h("table", {},
      h("thead", {}, h("tr", {}, h("th", {}, "Time"), ["CPU", "Memory", "Requests", "5xx errors", "p95"].map((t) => h("th", { class: "number" }, t)))),
      h("tbody", {}, rows.toReversed().map((m) => h("tr", {},
        h("td", {}, clock.format(new Date(m.ts))),
        cell(percent(m.cpu_percent)), cell(megabytes(m.mem_mb)), cell(rate(perSecond("requests")(m))), cell(rate(perSecond("errors")(m))), cell(millis(m.p95_ms)))))));
  }

  async function update() {
    const wanted = seconds;
    const fetched = await api(`/environments/${envId}/metrics?seconds=${wanted}`);
    if (wanted !== seconds) return; // the range was changed meanwhile
    rows = fetched;
    grid.classList.remove("loading");
    render();
  }

  const resize = new ResizeObserver(() => asTable || render());
  resize.observe(grid);
  return {
    el: h("section", {},
      h("div", { class: "section-head" }, h("div", { class: "segments", role: "group", "aria-label": "Time range" }, ranges), h("span", { class: "spacer" }), toggle),
      grid, table),
    update,
    close: () => resize.disconnect(),
  };
}

/** Largest "nice" step that puts at most four intervals under `max`. */
function niceStep(max) {
  const base = 10 ** Math.floor(Math.log10(max / 4));
  return [1, 2, 2.5, 5, 10].map((m) => m * base).find((step) => step * 4 >= max);
}

function lineChart(title, format, series) {
  const height = 150;
  const pad = { top: 8, right: 8, bottom: 20, left: 52 };
  const readout = h("strong");
  const plot = svg("svg", { tabindex: "0", role: "img" });
  const tip = h("div", { class: "tip", hidden: true });
  const legend = series.length > 1 && h("span", { class: "legend" }, series.map((s) => h("span", {}, h("span", { class: `key ${s.kind ?? ""}` }), s.name)));
  const el = h("figure", { class: "chart" }, h("figcaption", {}, h("span", {}, title), legend, readout), plot, tip);
  const marks = svg("g");
  let rows = [];
  let x = () => 0;
  let y = () => 0;
  let width = 0;
  let current = -1; // index under the crosshair

  const chart = {
    el,
    onPoint: () => {},

    draw(data, seconds) {
      rows = data;
      width = el.clientWidth - 32;
      if (width <= 0) return;
      const now = Date.now();
      // Zoom in on a service younger than the range, instead of squeezing it into a corner.
      const first = rows.length ? Date.parse(rows[0].ts) : now;
      const from = Math.max(now - seconds * 1000, Math.min(first, now - 120_000));
      const time = now - from < 600_000 ? clock : shortClock;
      const step = niceStep(Math.max(...rows.flatMap((r) => series.map((s) => s.value(r) ?? 0)), 0.4));
      const top = step * Math.ceil(Math.max(...rows.flatMap((r) => series.map((s) => s.value(r) ?? 0)), step) / step);
      x = (row) => pad.left + ((Date.parse(row.ts) - from) / (now - from)) * (width - pad.left - pad.right);
      y = (value) => height - pad.bottom - (value / top) * (height - pad.top - pad.bottom);

      plot.setAttribute("viewBox", `0 0 ${width} ${height}`);
      plot.replaceChildren();
      for (let v = 0; v <= top + step / 2; v += step) {
        const at = Math.round(y(v)) + 0.5;
        plot.append(
          svg("line", { class: v ? "grid" : "axis", x1: pad.left, x2: width - pad.right, y1: at, y2: at }),
          svg("text", { x: pad.left - 8, y: at + 3.5, "text-anchor": "end" }, format(v)));
      }
      for (const part of [0, 0.5, 1]) {
        const label = part === 1 ? "now" : time.format(new Date(from + part * (now - from)));
        plot.append(svg("text", { x: pad.left + part * (width - pad.left - pad.right), y: height - 5, "text-anchor": ["start", "middle", "end"][part * 2] }, label));
      }

      // A pause in the samples (stopped, restarting) is a gap, not a line across it.
      const gap = Math.max(5, seconds / 180) * 3000;
      for (const s of series) {
        // No errors at all: a red line along the axis would only look like some.
        if (s.kind === "errors" && !rows.some((row) => s.value(row))) continue;
        const runs = [];
        let previous = -Infinity;
        for (const row of rows) {
          const value = s.value(row);
          if (value == null) continue;
          const t = Date.parse(row.ts);
          if (t - previous > gap) runs.push([]);
          runs.at(-1).push(`${x(row).toFixed(1)},${y(value).toFixed(1)}`);
          previous = t;
        }
        for (const run of runs) {
          const line = `M${run.join("L")}`;
          if (!s.kind) {
            const [x0, x1] = [run[0], run.at(-1)].map((p) => p.split(",")[0]);
            plot.append(svg("path", { class: "area", d: `${line}L${x1},${y(0)}L${x0},${y(0)}Z` }));
          }
          // A zero-length segment still shows as a dot, thanks to the round caps.
          plot.append(svg("path", { class: `series ${s.kind ?? ""}`, d: run.length > 1 ? line : `${line}h0.01` }));
        }
      }
      plot.append(marks);
      const latest = rows.at(-1);
      plot.setAttribute("aria-label", `${title}, ${latest ? `now ${format(series[0].value(latest))}` : "no data yet"}. Arrow keys read earlier values.`);
      chart.point(rows[current], false);
    },

    /** Put the crosshair on a row, or take it away. */
    point(row, withTip) {
      marks.replaceChildren();
      tip.hidden = true;
      const latest = rows.at(-1);
      readout.textContent = row ?? latest ? format(series[0].value(row ?? latest)) : "–";
      if (!row) return;
      const at = x(row);
      marks.append(svg("line", { class: "hair", x1: at, x2: at, y1: pad.top, y2: height - pad.bottom }));
      for (const s of series) {
        const value = s.value(row);
        if (value != null) marks.append(svg("circle", { class: `dot ${s.kind ?? ""}`, cx: at, cy: y(value), r: 4.5 }));
      }
      if (!withTip) return;
      tip.replaceChildren(
        h("div", { class: "muted" }, clock.format(new Date(row.ts))),
        ...series.map((s) => h("div", {}, h("span", { class: `key ${s.kind ?? ""}` }), h("strong", {}, format(s.value(row))), series.length > 1 && ` ${s.name}`)));
      tip.hidden = false;
      const left = at + 28 + tip.offsetWidth > width + 32 ? at + 4 - tip.offsetWidth : at + 28;
      tip.style.left = `${Math.max(4, left)}px`;
    },
  };

  const select = (index) => {
    current = index;
    chart.onPoint(rows[index]);
  };
  plot.addEventListener("pointermove", (e) => {
    const at = e.clientX - plot.getBoundingClientRect().left;
    let best = -1;
    rows.forEach((row, i) => (best < 0 || Math.abs(x(row) - at) < Math.abs(x(rows[best]) - at)) && (best = i));
    select(best);
  });
  plot.addEventListener("pointerleave", () => select(-1));
  plot.addEventListener("blur", () => select(-1));
  plot.addEventListener("keydown", (e) => {
    const move = { ArrowLeft: -1, ArrowRight: 1 }[e.key];
    if (!move || !rows.length) return;
    e.preventDefault();
    select(Math.min(rows.length - 1, Math.max(0, (current < 0 ? rows.length : current) + move)));
  });
  return chart;
}

// ---- logs ----

const MAX_LINES = 2000;
const STREAMS = [["All", null], ["App", ["stdout", "stderr"]], ["Build", ["build"]], ["Events", ["system"]]];
const ANSI = /\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07]*\x07|[@-_])/g;

function logView() {
  let watching = null;
  let stream = new AbortController();
  let streams = null;
  let query = "";
  let waiting = []; // received, not yet on screen
  let atBottom = true;

  const list = h("ol", { class: "log", tabindex: "0", "aria-label": "Log lines" });
  const empty = h("p", { class: "log-empty" }, "No lines yet.");
  const jump = h("button", { class: "jump", hidden: true, onclick: () => (list.scrollTop = list.scrollHeight) }, "Jump to latest");
  const which = h("span", { class: "id muted" });
  const filter = h("input", { type: "search", placeholder: "Filter", "aria-label": "Filter log lines", oninput: () => ((query = filter.value.toLowerCase()), refilter()) });
  const chips = STREAMS.map(([label, names]) => h("button", { onclick: () => ((streams = names), press(), refilter()) }, label));
  const press = () => chips.forEach((b, i) => b.setAttribute("aria-pressed", String(STREAMS[i][1] === streams)));
  press();

  const matches = (li) => (!streams || streams.includes(li.dataset.stream)) && (!query || li.lastChild.textContent.toLowerCase().includes(query));
  function refilter() {
    for (const li of list.children) if (li !== empty) li.hidden = !matches(li);
    list.scrollTop = list.scrollHeight;
  }

  list.addEventListener("scroll", () => {
    atBottom = list.scrollHeight - list.scrollTop - list.clientHeight < 40;
    jump.hidden = atBottom;
  });

  // Paint at most once per frame, however fast lines arrive.
  function paint() {
    const lines = waiting.slice(-MAX_LINES);
    waiting = [];
    if (!lines.length) return;
    empty.remove();
    const items = lines.map((row) => {
      const li = h("li", { "data-stream": row.stream },
        h("time", { datetime: row.ts }, clock.format(new Date(row.ts))),
        h("span", { class: "stream" }, { system: "stratos", stdout: "", stderr: "err" }[row.stream] ?? row.stream),
        h("span", { class: "text" }, row.message.replace(ANSI, "")));
      li.hidden = !matches(li);
      return li;
    });
    list.append(...items);
    while (list.childElementCount > MAX_LINES) list.firstElementChild.remove();
    if (atBottom) list.scrollTop = list.scrollHeight;
  }

  return {
    el: h("section", {},
      h("div", { class: "section-head" }, h("h2", {}, "Log"), which,
        h("div", { class: "log-tools" }, h("div", { class: "segments", role: "group", "aria-label": "Show" }, chips), filter)),
      h("div", { class: "log-box" }, list, jump)),
    watch(id) {
      if (!id || id === watching) return;
      watching = id;
      stream.abort();
      stream = new AbortController();
      waiting = [];
      atBottom = true;
      which.textContent = shortId(id);
      list.replaceChildren(empty);
      const { signal } = stream;
      follow(`/deployments/${id}/logs/stream?tail=500`, {
        signal,
        onEvent(row) {
          if (signal.aborted) return;
          if (!waiting.length) requestAnimationFrame(paint);
          waiting.push(row);
          if (waiting.length > MAX_LINES * 2) waiting = waiting.slice(-MAX_LINES);
        },
      });
    },
    close: () => stream.abort(),
  };
}

// ---- go ----

$("#deploy-button").onclick = () => openDeploy(page?.preset?.());
addEventListener("hashchange", openPage);
start();
