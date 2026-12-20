const THEME_ORDER = ["system", "light", "dark"];
const THEME_LABELS = {
  system: "Match system",
  light: "Light",
  dark: "Dark",
};
const MOTTO_TRIGGER = "semper";
const CHAT_STREAM_EVENT = "desktop://chat-stream";
const GATEWAY_STATUS_EVENT = "desktop://gateway-status";
const GATEWAY_CONNECTED_EVENT = "desktop://gateway-connected";
const SESSION_PAGE_SIZE = 50;
const MAX_BUFFERED_SESSIONS = 64;
const MAX_BUFFERED_EVENTS_PER_SESSION = 512;
const SAMPLE_MARKDOWN = [
  "# Reformed Agent Desktop",
  "",
  "Assistant output is **sanitised in Rust** with `strict CSP` and zero inline scripts.",
  "",
  "> Loopback gateway tokens remain in Rust memory.",
  "",
  "- Headings, *emphasis*, `inline code` and lists",
  "- Safe links like [Reformed Agent](https://github.com/yungSNAT/reformed-agent)",
  "- Blocked payloads like [blocked](javascript:alert(1))",
  "",
  "| Surface | Policy |",
  "| --- | --- |",
  "| WebView CSP | connect-src 'none' |",
  "| Gateway | 127.0.0.1 / [::1] / localhost |",
  "",
  "```rust",
  "fn main() {",
  "    println!(\"Reformed Agent Desktop\");",
  "}",
  "```",
].join("\n");

/**
 * @typedef {{
 *   id: string;
 *   title?: string;
 *   preview?: string;
 *   message_count: number;
 *   source?: string;
 * }} SessionSummary
 */

/**
 * @typedef {{
 *   id: string;
 *   role: string;
 *   content: string;
 *   blocks?: Array<Record<string, unknown>>;
 *   status?: string;
 * }} ChatMessage
 */

/**
 * @typedef {{
 *   targetSessionId: string | null;
 *   bufferedBySession: Map<string, Array<Record<string, unknown>>>;
 *   priorMessageIds: Set<string>;
 *   completed: boolean;
 * }} PendingSendContext
 */

/**
 * @typedef {{
 *   view: string;
 *   theme: string;
 *   motto: string;
 *   mottoBuffer: string;
 *   tauriAvailable: boolean;
 *   gatewayConnected: boolean;
 *   gatewayEventEpoch: number;
 *   onboardingEpoch: number;
 *   onboarding: { visible: boolean; blocking: boolean; reason: string; dismissed?: boolean };
 *   sessions: SessionSummary[];
 *   sessionsNextOffset: number | null;
 *   sessionsLoadingMore: boolean;
 *   sessionsRefreshing: boolean;
 *   sessionsGeneration: number;
 *   selectionGen: number;
 *   activeSessionId: string | null;
 *   messages: ChatMessage[];
 *   streaming: boolean;
 *   pendingSend: PendingSendContext | null;
 * }} AppState
 */

/** @type {AppState} */
const appState = {
  view: "workspace",
  theme: "system",
  motto: "",
  mottoBuffer: "",
  tauriAvailable: false,
  gatewayConnected: false,
  gatewayEventEpoch: 0,
  onboardingEpoch: 0,
  onboarding: { visible: false, blocking: false, reason: "ready" },
  sessions: [],
  sessionsNextOffset: null,
  sessionsLoadingMore: false,
  sessionsRefreshing: false,
  sessionsGeneration: 0,
  selectionGen: 0,
  activeSessionId: null,
  messages: [],
  streaming: false,
  pendingSend: null,
};
let pendingSendSeq = 0;

function hasTauriIpc() {
  return (
    typeof window !== "undefined" &&
    typeof window.__TAURI_INTERNALS__ === "object" &&
    window.__TAURI_INTERNALS__ !== null &&
    typeof window.__TAURI_INTERNALS__.invoke === "function"
  );
}

async function invokeCommand(command, args = {}) {
  if (!hasTauriIpc()) {
    throw new Error("Tauri IPC is unavailable outside the desktop shell.");
  }
  return window.__TAURI_INTERNALS__.invoke(command, args);
}

async function listenTauriEvent(eventName, onPayload) {
  if (
    !hasTauriIpc() ||
    typeof window.__TAURI_INTERNALS__.transformCallback !== "function"
  ) {
    return () => {};
  }
  const handlerId = window.__TAURI_INTERNALS__.transformCallback((event) => {
    if (event && typeof event === "object" && "payload" in event) {
      onPayload(event.payload);
    }
  }, false);
  const eventId = await window.__TAURI_INTERNALS__.invoke("plugin:event|listen", {
    event: eventName,
    target: { kind: "Any" },
    handler: handlerId,
  });
  return async () => {
    try {
      await window.__TAURI_INTERNALS__.invoke("plugin:event|unlisten", {
        event: eventName,
        eventId,
      });
    } finally {
      if (typeof window.__TAURI_INTERNALS__.unregisterCallback === "function") {
        window.__TAURI_INTERNALS__.unregisterCallback(handlerId);
      }
    }
  };
}

function announce(message) {
  const live = document.getElementById("sr-live");
  if (live) {
    live.textContent = message;
  }
}

function setBadge(el, text, variant) {
  if (!el) return;
  el.textContent = text;
  el.classList.remove("badge-neutral", "badge-ok", "badge-error", "badge-external");
  el.classList.add(variant);
}

function setTheme(theme) {
  const normalized = THEME_ORDER.includes(theme) ? theme : "system";
  appState.theme = normalized;
  document.documentElement.setAttribute("data-theme", normalized);
  const btn = document.getElementById("theme-toggle");
  if (btn) {
    btn.textContent = `Colour theme: ${THEME_LABELS[normalized]}`;
  }
}

function switchView(targetView) {
  appState.view = targetView;
  appState.mottoBuffer = "";

  const views = ["workspace", "gateway", "about"];
  for (const name of views) {
    const panel = document.getElementById(`view-${name}`);
    if (panel) {
      panel.hidden = name !== targetView;
    }
  }

  const navButtons = document.querySelectorAll(".nav-btn");
  for (const btn of navButtons) {
    if (btn.dataset.view === targetView) {
      btn.setAttribute("aria-current", "page");
    } else {
      btn.removeAttribute("aria-current");
    }
  }

  const main = document.getElementById("main-content");
  if (main) {
    main.focus();
  }
}

function appendInlineNodes(parent, nodes) {
  for (const node of nodes) {
    switch (node.kind) {
      case "text":
        parent.appendChild(document.createTextNode(node.text));
        break;
      case "strong": {
        const el = document.createElement("strong");
        appendInlineNodes(el, node.children);
        parent.appendChild(el);
        break;
      }
      case "emphasis": {
        const el = document.createElement("em");
        appendInlineNodes(el, node.children);
        parent.appendChild(el);
        break;
      }
      case "code": {
        const el = document.createElement("code");
        el.textContent = node.text;
        parent.appendChild(el);
        break;
      }
      case "link": {
        const el = document.createElement("a");
        el.setAttribute("href", node.href);
        el.setAttribute("rel", "noopener noreferrer");
        el.setAttribute("target", "_blank");
        appendInlineNodes(el, node.children);
        parent.appendChild(el);
        break;
      }
      default:
        break;
    }
  }
}

function renderTableBlock(block) {
  const table = document.createElement("table");
  const thead = document.createElement("thead");
  const headRow = document.createElement("tr");
  for (const cell of block.headers) {
    const th = document.createElement("th");
    th.setAttribute("scope", "col");
    appendInlineNodes(th, cell);
    headRow.appendChild(th);
  }
  thead.appendChild(headRow);
  table.appendChild(thead);

  const tbody = document.createElement("tbody");
  for (const row of block.rows) {
    const tr = document.createElement("tr");
    for (const cell of row) {
      const td = document.createElement("td");
      appendInlineNodes(td, cell);
      tr.appendChild(td);
    }
    tbody.appendChild(tr);
  }
  table.appendChild(tbody);
  return table;
}

function renderBlock(block) {
  switch (block.kind) {
    case "heading": {
      const level = Math.min(6, Math.max(1, Number(block.level) || 2));
      const el = document.createElement(`h${level}`);
      appendInlineNodes(el, block.children);
      return el;
    }
    case "paragraph": {
      const el = document.createElement("p");
      appendInlineNodes(el, block.children);
      return el;
    }
    case "blockquote": {
      const el = document.createElement("blockquote");
      const p = document.createElement("p");
      appendInlineNodes(p, block.children);
      el.appendChild(p);
      return el;
    }
    case "code_block": {
      const pre = document.createElement("pre");
      const code = document.createElement("code");
      if (block.language) {
        code.setAttribute("data-language", block.language);
      }
      code.textContent = block.code;
      pre.appendChild(code);
      return pre;
    }
    case "list": {
      const list = document.createElement(block.ordered ? "ol" : "ul");
      for (const item of block.items) {
        const li = document.createElement("li");
        appendInlineNodes(li, item);
        list.appendChild(li);
      }
      return list;
    }
    case "table":
      return renderTableBlock(block);
    case "thematic_break":
      return document.createElement("hr");
    default:
      return null;
  }
}

function renderBlocksInto(container, blocks) {
  container.replaceChildren();
  const fragment = document.createDocumentFragment();
  for (const block of blocks) {
    const node = renderBlock(block);
    if (node) {
      fragment.appendChild(node);
    }
  }
  container.appendChild(fragment);
}

function formatOnboardingReason(reason) {
  switch (reason) {
    case "no_config":
      return "No provider configuration was found in your profile. Navigation, About, Gateway settings and saved sessions remain fully accessible.";
    case "no_key":
      return "A model is configured, but its provider key is missing. You can still browse About, Gateway settings and saved sessions.";
    case "key_removed":
      return "The configured provider key was removed. Update your provider or inspect Gateway and About without interruption.";
    case "no_model":
      return "Select or configure a default model before sending live prompts. Navigation remains unlocked.";
    default:
      return "Complete provider setup before starting a live chat. Navigation, About and saved sessions remain accessible.";
  }
}

function renderOnboardingBanner(status) {
  appState.onboardingEpoch += 1;
  appState.onboarding = status;
  const banner = document.getElementById("onboarding-banner");
  const reasonEl = document.getElementById("onboarding-reason");
  if (!banner) return;
  if (reasonEl) {
    reasonEl.textContent = formatOnboardingReason(status.reason);
  }
  banner.hidden = !status.visible;
}

async function dismissOnboardingBanner() {
  if (!appState.onboarding.visible) {
    return;
  }
  if (appState.tauriAvailable) {
    try {
      const updated = await invokeCommand("dismiss_onboarding", {});
      renderOnboardingBanner(updated);
      announce("Onboarding notice dismissed.");
      return;
    } catch (err) {
      announce(`Could not dismiss notice: ${String(err)}`);
    }
  }
  renderOnboardingBanner({ ...appState.onboarding, visible: false, dismissed: true });
}

function normalizeNextOffset(value) {
  return typeof value === "number" && Number.isInteger(value) && value >= 0 ? value : null;
}

function mergeSessionsDeduplicated(existing, incoming) {
  const seen = new Set(existing.map((s) => s.id));
  const merged = existing.slice();
  for (const item of incoming) {
    if (item && typeof item.id === "string" && !seen.has(item.id)) {
      seen.add(item.id);
      merged.push(item);
    }
  }
  return merged;
}

function setSessionsLoading(loading) {
  const loadingEl = document.getElementById("sessions-loading");
  if (loadingEl) {
    loadingEl.hidden = !loading;
  }
}

function invalidateSessionRequests() {
  appState.sessionsGeneration += 1;
  appState.sessionsLoadingMore = false;
  appState.sessionsRefreshing = false;
  setSessionsLoading(false);
  renderSessionPagination();
}

function renderSessionPagination() {
  const paginationEl = document.getElementById("sessions-pagination");
  const loadMoreBtn = document.getElementById("sessions-load-more-btn");
  if (paginationEl) {
    paginationEl.hidden = !appState.gatewayConnected || appState.sessionsNextOffset === null;
  }
  if (loadMoreBtn) {
    loadMoreBtn.disabled = appState.sessionsLoadingMore || appState.sessionsRefreshing;
    loadMoreBtn.textContent = appState.sessionsLoadingMore
      ? "Loading more..."
      : "Load more sessions";
  }
}

function renderSessionSidebar() {
  const listEl = document.getElementById("session-list");
  const emptyEl = document.getElementById("sessions-empty");
  const countEl = document.getElementById("sessions-count");
  if (!listEl) return;

  if (countEl) {
    countEl.textContent =
      appState.sessionsNextOffset === null
        ? String(appState.sessions.length)
        : `${appState.sessions.length}+`;
  }

  listEl.replaceChildren();
  if (appState.sessions.length === 0) {
    if (emptyEl) emptyEl.hidden = false;
    renderSessionPagination();
    return;
  }
  if (emptyEl) emptyEl.hidden = true;

  const fragment = document.createDocumentFragment();
  for (const session of appState.sessions) {
    const li = document.createElement("li");
    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = "session-item";
    if (session.id === appState.activeSessionId) {
      btn.setAttribute("aria-current", "true");
    }

    const titleSpan = document.createElement("span");
    titleSpan.className = "session-item-title";
    titleSpan.textContent = session.title || session.preview || session.id;

    const metaSpan = document.createElement("span");
    metaSpan.className = "session-item-meta tabular";
    const countLabel = session.message_count === 1 ? "1 msg" : `${session.message_count} msgs`;
    metaSpan.textContent = session.source ? `${countLabel} | ${session.source}` : countLabel;

    btn.appendChild(titleSpan);
    btn.appendChild(metaSpan);
    btn.addEventListener("click", () => {
      void handleSelectSession(session.id);
    });
    li.appendChild(btn);
    fragment.appendChild(li);
  }
  listEl.appendChild(fragment);
  renderSessionPagination();
}

function updateStreamingControls(isStreaming) {
  appState.streaming = isStreaming;
  const badge = document.getElementById("chat-stream-badge");
  const stopBtn = document.getElementById("chat-stop-btn");
  if (stopBtn) {
    stopBtn.disabled = !isStreaming || !appState.activeSessionId;
  }
  if (isStreaming) {
    setBadge(badge, "Streaming", "badge-external");
  } else if (appState.gatewayConnected) {
    setBadge(badge, "Connected", "badge-ok");
  } else {
    setBadge(badge, "Idle", "badge-neutral");
  }
}

function renderTranscript() {
  const transcriptEl = document.getElementById("chat-transcript");
  const emptyEl = document.getElementById("chat-empty");
  const titleEl = document.getElementById("workspace-heading");
  if (!transcriptEl) return;

  if (titleEl) {
    const active = appState.sessions.find((s) => s.id === appState.activeSessionId);
    titleEl.textContent = active
      ? active.title || active.id
      : appState.activeSessionId
        ? `Session ${appState.activeSessionId}`
        : "Conversation";
  }

  transcriptEl.replaceChildren();
  if (appState.messages.length === 0) {
    transcriptEl.hidden = true;
    if (emptyEl) emptyEl.hidden = false;
    return;
  }

  if (emptyEl) emptyEl.hidden = true;
  transcriptEl.hidden = false;

  const fragment = document.createDocumentFragment();
  for (const msg of appState.messages) {
    const article = document.createElement("article");
    article.className =
      msg.status === "failed"
        ? `chat-message role-${msg.role} status-failed`
        : `chat-message role-${msg.role}`;

    const head = document.createElement("div");
    head.className = "chat-message-head";
    const roleLabel = document.createElement("span");
    roleLabel.textContent = msg.role.toUpperCase();
    const statusLabel = document.createElement("span");
    statusLabel.textContent = msg.status || "complete";
    head.appendChild(roleLabel);
    head.appendChild(statusLabel);

    const body = document.createElement("div");
    body.className = "prose";
    if (Array.isArray(msg.blocks) && msg.blocks.length > 0) {
      renderBlocksInto(body, msg.blocks);
    } else {
      const p = document.createElement("p");
      p.textContent = msg.content || "";
      body.appendChild(p);
    }

    article.appendChild(head);
    article.appendChild(body);
    fragment.appendChild(article);
  }
  transcriptEl.appendChild(fragment);
  transcriptEl.scrollTop = transcriptEl.scrollHeight;
}

function applySessionHistory(history) {
  appState.pendingSend = null;
  const sendBtn = document.getElementById("chat-send-btn");
  if (sendBtn) sendBtn.disabled = false;
  if (!history) {
    appState.activeSessionId = null;
    appState.messages = [];
    updateStreamingControls(false);
    renderSessionSidebar();
    renderTranscript();
    return;
  }
  appState.activeSessionId = history.session_id;
  appState.messages = Array.isArray(history.messages) ? history.messages : [];
  updateStreamingControls(Boolean(history.running));
  renderSessionSidebar();
  renderTranscript();
}

function bufferPendingStreamEvent(event) {
  const pending = appState.pendingSend;
  if (!pending || pending.targetSessionId !== null) {
    return;
  }
  const sid = typeof event.session_id === "string" ? event.session_id : "";
  if (!sid) {
    return;
  }
  let queue = pending.bufferedBySession.get(sid);
  if (!queue) {
    if (pending.bufferedBySession.size >= MAX_BUFFERED_SESSIONS) {
      return;
    }
    queue = [];
    pending.bufferedBySession.set(sid, queue);
  }
  if (queue.length < MAX_BUFFERED_EVENTS_PER_SESSION) {
    queue.push(event);
  }
}

function canApplyStreamEvent(event) {
  const sid = typeof event.session_id === "string" ? event.session_id : "";
  if (appState.activeSessionId !== null) {
    return !sid || appState.activeSessionId === sid;
  }
  bufferPendingStreamEvent(event);
  return false;
}

function getOrCreateAssistantMessage(messageId, initialStatus) {
  const existing = appState.messages.find((m) => m.id === messageId);
  if (existing) {
    return existing;
  }
  const created = {
    id: messageId,
    role: "assistant",
    content: "",
    blocks: [],
    status: initialStatus,
  };
  appState.messages.push(created);
  return created;
}

function claimPendingSend(sendContext) {
  if (appState.pendingSend !== sendContext) {
    return false;
  }
  appState.pendingSend = null;
  return true;
}

function applyMessageStreamEvent(event, options = {}) {
  switch (event.kind) {
    case "message_start": {
      const existing = appState.messages.find((m) => m.id === event.message_id);
      if (!existing) {
        appState.messages.push({
          id: event.message_id,
          role: "assistant",
          content: "",
          blocks: [],
          status: "streaming",
        });
      }
      updateStreamingControls(true);
      renderTranscript();
      break;
    }
    case "message_delta": {
      const target = getOrCreateAssistantMessage(event.message_id, "streaming");
      target.content += event.delta || "";
      target.blocks = Array.isArray(event.blocks) ? event.blocks : [];
      target.status = "streaming";
      updateStreamingControls(true);
      renderTranscript();
      break;
    }
    case "message_complete": {
      const target = getOrCreateAssistantMessage(
        event.message_id,
        event.status || "complete"
      );
      target.content = event.content || target.content;
      target.blocks = Array.isArray(event.blocks) ? event.blocks : target.blocks;
      target.status = event.status || "complete";
      if (
        appState.pendingSend &&
        (!event.session_id || event.session_id === appState.pendingSend.targetSessionId) &&
        !appState.pendingSend.priorMessageIds.has(event.message_id)
      ) {
        appState.pendingSend.completed = true;
      }
      if (event.error) {
        appState.messages.push({
          id: `err-${event.message_id}`,
          role: "error",
          content: event.error,
          blocks: [],
          status: "failed",
        });
      }
      const persistenceWarning =
        event.warning ||
        (event.reply_saved === false
          ? "The reply is visible, but could not be saved to session history."
          : "");
      if (persistenceWarning) {
        appState.messages.push({
          id: `warn-${event.message_id}`,
          role: "system",
          content: persistenceWarning,
          blocks: [],
          status: "warning",
        });
        announce(persistenceWarning);
      }
      updateStreamingControls(false);
      renderTranscript();
      if (!options.skipRefresh) {
        void refreshSessions();
      }
      break;
    }
    default:
      break;
  }
}

function handleStreamEvent(event) {
  if (!event || typeof event !== "object") {
    return;
  }
  switch (event.kind) {
    case "message_start":
    case "message_delta":
    case "message_complete": {
      if (!canApplyStreamEvent(event)) {
        return;
      }
      applyMessageStreamEvent(event);
      break;
    }
    case "gateway_disconnected": {
      appState.gatewayEventEpoch += 1;
      appState.gatewayConnected = false;
      appState.pendingSend = null;
      const sendBtn = document.getElementById("chat-send-btn");
      if (sendBtn) sendBtn.disabled = false;
      appState.selectionGen += 1;
      invalidateSessionRequests();
      updateStreamingControls(false);
      renderSessionSidebar();
      const stateEl = document.getElementById("gw-state");
      if (stateEl) stateEl.textContent = "disconnected";
      const headerStatus = document.getElementById("header-status");
      setBadge(headerStatus, "Disconnected", "badge-error");
      announce(`Gateway disconnected: ${event.reason || "connection closed"}`);
      break;
    }
    default:
      break;
  }
}

async function refreshSessions() {
  if (!appState.tauriAvailable || !appState.gatewayConnected) {
    return;
  }
  const requestGen = ++appState.sessionsGeneration;
  appState.sessionsLoadingMore = false;
  appState.sessionsRefreshing = true;
  const targetCount = Math.max(SESSION_PAGE_SIZE, appState.sessions.length);
  const errorEl = document.getElementById("sessions-error");
  if (errorEl) {
    errorEl.hidden = true;
    errorEl.textContent = "";
  }
  setSessionsLoading(true);
  renderSessionPagination();

  try {
    /** @type {SessionSummary[]} */
    let collected = [];
    /** @type {number | null} */
    let offset = 0;
    /** @type {number | null} */
    let nextOffset = null;

    while (offset !== null && collected.length < targetCount) {
      const page = await invokeCommand("list_sessions", {
        limit: SESSION_PAGE_SIZE,
        offset,
      });
      if (requestGen !== appState.sessionsGeneration) {
        return;
      }
      const rows = Array.isArray(page.sessions) ? page.sessions : [];
      collected = mergeSessionsDeduplicated(collected, rows);
      const candidate = normalizeNextOffset(page.next_offset);
      nextOffset = candidate !== null && candidate > offset ? candidate : null;
      offset = nextOffset;
    }

    if (requestGen !== appState.sessionsGeneration) {
      return;
    }
    appState.sessions = collected;
    appState.sessionsNextOffset = nextOffset;
    appState.sessionsLoadingMore = false;
    renderSessionSidebar();
  } catch (err) {
    if (requestGen === appState.sessionsGeneration && errorEl) {
      errorEl.textContent = String(err);
      errorEl.hidden = false;
    }
  } finally {
    if (requestGen === appState.sessionsGeneration) {
      appState.sessionsRefreshing = false;
      setSessionsLoading(false);
      renderSessionPagination();
    }
  }
}

async function loadMoreSessions() {
  if (
    !appState.tauriAvailable ||
    !appState.gatewayConnected ||
    appState.sessionsLoadingMore ||
    appState.sessionsRefreshing ||
    appState.sessionsNextOffset === null
  ) {
    return;
  }
  const requestGen = appState.sessionsGeneration;
  const offset = appState.sessionsNextOffset;
  const errorEl = document.getElementById("sessions-error");
  if (errorEl) {
    errorEl.hidden = true;
    errorEl.textContent = "";
  }
  appState.sessionsLoadingMore = true;
  renderSessionSidebar();

  try {
    const page = await invokeCommand("list_sessions", {
      limit: SESSION_PAGE_SIZE,
      offset,
    });
    if (requestGen !== appState.sessionsGeneration) {
      return;
    }
    const rows = Array.isArray(page.sessions) ? page.sessions : [];
    appState.sessions = mergeSessionsDeduplicated(appState.sessions, rows);
    const candidate = normalizeNextOffset(page.next_offset);
    appState.sessionsNextOffset = candidate !== null && candidate > offset ? candidate : null;
    announce(`Loaded ${appState.sessions.length} session(s).`);
  } catch (err) {
    if (requestGen === appState.sessionsGeneration && errorEl) {
      errorEl.textContent = String(err);
      errorEl.hidden = false;
    }
  } finally {
    if (requestGen === appState.sessionsGeneration) {
      appState.sessionsLoadingMore = false;
      renderSessionSidebar();
    }
  }
}

async function handleSelectSession(sessionId) {
  const requestGen = ++appState.selectionGen;
  const errorEl = document.getElementById("chat-error");
  if (errorEl) {
    errorEl.hidden = true;
    errorEl.textContent = "";
  }
  try {
    const history = await invokeCommand("load_session_history", { sessionId });
    if (requestGen !== appState.selectionGen) {
      return;
    }
    applySessionHistory(history);
    announce(`Loaded session ${history.session_id}.`);
  } catch (err) {
    if (requestGen !== appState.selectionGen) {
      return;
    }
    if (errorEl) {
      errorEl.textContent = String(err);
      errorEl.hidden = false;
    }
  }
}

async function handleSendMessage(event) {
  event.preventDefault();
  if (appState.pendingSend) {
    return;
  }
  const inputEl = document.getElementById("chat-input");
  const errorEl = document.getElementById("chat-error");
  const sendBtn = document.getElementById("chat-send-btn");
  const text = inputEl ? inputEl.value.trim() : "";

  if (errorEl) {
    errorEl.hidden = true;
    errorEl.textContent = "";
  }
  if (!text) {
    if (errorEl) {
      errorEl.textContent = "Enter a message before sending.";
      errorEl.hidden = false;
    }
    return;
  }

  const targetSessionId = appState.activeSessionId;
  appState.selectionGen += 1;
  const priorMessageIds = new Set(appState.messages.map((m) => m.id));
  const optimisticMsg = {
    id: `pending-user-${++pendingSendSeq}`,
    role: "user",
    content: text,
    blocks: [],
    status: "complete",
  };
  const sendContext = {
    targetSessionId,
    bufferedBySession: new Map(),
    priorMessageIds,
    completed: false,
  };
  appState.pendingSend = sendContext;
  appState.messages.push(optimisticMsg);
  if (inputEl) inputEl.value = "";
  renderTranscript();

  if (sendBtn) sendBtn.disabled = true;
  try {
    const ack = await invokeCommand("send_message", {
      sessionId: targetSessionId,
      text,
    });
    optimisticMsg.id = `user-${ack.submission_id}`;
    if (claimPendingSend(sendContext)) {
      appState.activeSessionId = ack.session_id;
      const buffered = sendContext.bufferedBySession.get(ack.session_id) || [];
      for (const bufferedEvent of buffered) {
        if (
          bufferedEvent.kind === "message_complete" &&
          !sendContext.priorMessageIds.has(bufferedEvent.message_id)
        ) {
          sendContext.completed = true;
        }
        applyMessageStreamEvent(bufferedEvent, { skipRefresh: true });
      }
      const ackedReply = ack.admission_id
        ? appState.messages.find((m) => m.id === ack.admission_id)
        : null;
      const alreadyDone =
        sendContext.completed ||
        Boolean(ackedReply && ackedReply.status && ackedReply.status !== "streaming");
      if (!alreadyDone) {
        updateStreamingControls(true);
      }
      renderSessionSidebar();
      renderTranscript();
    }
    void refreshSessions();
  } catch (err) {
    const ownsSend = claimPendingSend(sendContext);
    if (ownsSend) {
      if (inputEl && !inputEl.value) {
        const idx = appState.messages.indexOf(optimisticMsg);
        if (idx !== -1) {
          appState.messages.splice(idx, 1);
        }
        inputEl.value = text;
      } else if (appState.messages.includes(optimisticMsg)) {
        optimisticMsg.status = "failed";
      }
      renderTranscript();
      if (errorEl) {
        errorEl.textContent = String(err);
        errorEl.hidden = false;
      }
    }
  } finally {
    if (sendBtn) sendBtn.disabled = Boolean(appState.pendingSend);
  }
}

async function handleCancelTurn() {
  if (!appState.activeSessionId) return;
  const errorEl = document.getElementById("chat-error");
  try {
    await invokeCommand("cancel_turn", { sessionId: appState.activeSessionId });
    announce("Requested turn stop.");
  } catch (err) {
    if (errorEl) {
      errorEl.textContent = String(err);
      errorEl.hidden = false;
    }
  }
}

function gatewayBadgeForState(state, version) {
  switch (state) {
    case "connected":
      return { text: "Connected", variant: "badge-ok" };
    case "starting":
      return { text: "Starting engine", variant: "badge-neutral" };
    case "connecting":
      return { text: "Connecting", variant: "badge-neutral" };
    case "restarting":
      return { text: "Restarting", variant: "badge-external" };
    case "stopped":
      return { text: "Stopped", variant: "badge-error" };
    case "disconnected":
      return { text: "Disconnected", variant: "badge-error" };
    default:
      return {
        text: typeof version === "string" && version ? `Ready v${version}` : "Standby",
        variant: "badge-neutral",
      };
  }
}

function applyConnectOutcome(outcome) {
  if (!outcome || typeof outcome !== "object") {
    return;
  }
  appState.gatewayEventEpoch += 1;
  appState.gatewayConnected = true;
  appState.selectionGen += 1;
  invalidateSessionRequests();
  if (outcome.status && typeof outcome.status === "object") {
    updateGatewayCard(outcome.status);
  }
  if (outcome.onboarding && typeof outcome.onboarding === "object") {
    renderOnboardingBanner(outcome.onboarding);
  }
  appState.sessions = Array.isArray(outcome.sessions) ? outcome.sessions : [];
  appState.sessionsNextOffset = normalizeNextOffset(outcome.next_offset);
  applySessionHistory(outcome.active_session || null);
  const statusBadge = document.getElementById("header-status");
  setBadge(statusBadge, "Connected", "badge-ok");
}

function handleGatewayStatusEvent(status) {
  if (!status || typeof status !== "object") {
    return;
  }
  appState.gatewayEventEpoch += 1;
  const isConnected = status.state === "connected";
  appState.gatewayConnected = isConnected;
  updateGatewayCard(status);
  const statusBadge = document.getElementById("header-status");
  const badge = gatewayBadgeForState(status.state, null);
  setBadge(statusBadge, badge.text, badge.variant);
  if (!isConnected) {
    appState.selectionGen += 1;
    invalidateSessionRequests();
    updateStreamingControls(false);
    renderSessionSidebar();
  }
  if (typeof status.detail === "string" && status.detail) {
    announce(status.detail);
  }
}

function handleGatewayConnectedEvent(outcome) {
  if (!outcome || typeof outcome !== "object") {
    return;
  }
  applyConnectOutcome(outcome);
  announce("Connected to managed local gateway.");
}

async function reconcileGatewayStatus() {
  const statusBadge = document.getElementById("header-status");
  if (!appState.tauriAvailable) {
    appState.gatewayConnected = false;
    appState.selectionGen += 1;
    invalidateSessionRequests();
    updateStreamingControls(false);
    renderSessionSidebar();
    return;
  }
  const epochBeforeStatus = appState.gatewayEventEpoch;
  try {
    const liveStatus = await invokeCommand("gateway_status", {});
    if (appState.gatewayEventEpoch !== epochBeforeStatus) {
      return;
    }
    const isConnected = liveStatus.state === "connected";
    appState.gatewayConnected = isConnected;
    updateGatewayCard(liveStatus);
    if (isConnected) {
      setBadge(statusBadge, "Connected", "badge-ok");
      updateStreamingControls(appState.streaming);
    } else {
      appState.selectionGen += 1;
      invalidateSessionRequests();
      updateStreamingControls(false);
      const badge = gatewayBadgeForState(liveStatus.state, null);
      setBadge(statusBadge, badge.text, badge.variant);
    }
    renderSessionSidebar();
  } catch {
    if (appState.gatewayEventEpoch !== epochBeforeStatus) {
      return;
    }
    appState.gatewayConnected = false;
    appState.selectionGen += 1;
    invalidateSessionRequests();
    updateStreamingControls(false);
    setBadge(statusBadge, "Disconnected", "badge-error");
    renderSessionSidebar();
  }
}

async function handleConnectGateway(explicitUrl) {
  const inputEl = document.getElementById("gateway-url-input");
  const resultEl = document.getElementById("gateway-url-result");
  const connectBtn = document.getElementById("gateway-connect-btn");
  const url = typeof explicitUrl === "string" ? explicitUrl : inputEl ? inputEl.value.trim() : "";

  if (connectBtn) connectBtn.disabled = true;
  try {
    const outcome = await invokeCommand("connect_gateway", {
      url: url || null,
    });
    applyConnectOutcome(outcome);
    if (resultEl && explicitUrl === undefined) {
      resultEl.hidden = false;
      resultEl.classList.remove("is-invalid");
      resultEl.classList.add("is-valid");
      resultEl.textContent = `Connected to ${outcome.status.endpoint} (${appState.sessions.length} session(s)).`;
    }
    announce("Connected to loopback gateway.");
  } catch (err) {
    await reconcileGatewayStatus();
    if (resultEl) {
      resultEl.hidden = false;
      resultEl.classList.remove("is-valid");
      resultEl.classList.add("is-invalid");
      resultEl.textContent = `Connection failed: ${String(err)}`;
    }
  } finally {
    if (connectBtn) connectBtn.disabled = false;
  }
}

async function handleRenderMarkdown() {
  const inputEl = document.getElementById("md-input");
  const errorEl = document.getElementById("md-error");
  const emptyEl = document.getElementById("md-empty");
  const loadingEl = document.getElementById("md-loading");
  const renderedEl = document.getElementById("md-rendered");
  const renderBtn = document.getElementById("md-render-btn");

  const text = inputEl ? inputEl.value : "";
  errorEl.hidden = true;
  errorEl.textContent = "";

  if (!text.trim()) {
    renderedEl.hidden = true;
    renderedEl.replaceChildren();
    emptyEl.hidden = false;
    return;
  }

  emptyEl.hidden = true;
  loadingEl.hidden = false;
  renderBtn.disabled = true;

  try {
    const result = await invokeCommand("render_markdown", { input: text });
    renderBlocksInto(renderedEl, result.blocks || []);
    renderedEl.hidden = false;
    announce("Markdown rendered safely.");
  } catch (err) {
    renderedEl.hidden = true;
    errorEl.textContent = String(err);
    errorEl.hidden = false;
  } finally {
    loadingEl.hidden = true;
    renderBtn.disabled = false;
  }
}

async function handleGatewayValidate(event) {
  event.preventDefault();
  const inputEl = document.getElementById("gateway-url-input");
  const resultEl = document.getElementById("gateway-url-result");
  const url = inputEl ? inputEl.value.trim() : "";

  resultEl.hidden = false;
  resultEl.classList.remove("is-valid", "is-invalid");

  if (!url) {
    resultEl.classList.add("is-invalid");
    resultEl.textContent = "Enter a loopback gateway URL to validate.";
    return;
  }

  try {
    const validated = await invokeCommand("validate_gateway_url", { url });
    resultEl.classList.add("is-valid");
    resultEl.textContent = `Valid loopback endpoint: ${validated.normalized_url} (host ${validated.host}, port ${validated.port}).`;
  } catch (err) {
    resultEl.classList.add("is-invalid");
    resultEl.textContent = `Rejected: ${String(err)}`;
  }
}

function updateGatewayCard(status) {
  const modeEl = document.getElementById("gw-mode");
  const stateEl = document.getElementById("gw-state");
  const protoEl = document.getElementById("gw-protocol");
  const boundaryEl = document.getElementById("gw-boundary");
  const endpointEl = document.getElementById("gw-endpoint");
  const inputEl = document.getElementById("gateway-url-input");

  if (modeEl) modeEl.textContent = status.mode;
  if (stateEl) stateEl.textContent = status.state;
  if (protoEl) protoEl.textContent = status.protocol;
  if (boundaryEl) {
    boundaryEl.textContent = status.loopback_only ? "Loopback only" : "Unrestricted";
  }
  if (endpointEl) {
    endpointEl.textContent = status.endpoint || "None configured";
  }
  if (inputEl && status.endpoint && !inputEl.value) {
    inputEl.value = status.endpoint;
  }
}

function updateAboutCard(info) {
  const verEl = document.getElementById("about-version");
  const licEl = document.getElementById("about-license");
  const repoEl = document.getElementById("about-repo");

  if (verEl) verEl.textContent = info.version;
  if (licEl) licEl.textContent = info.license;
  if (repoEl) repoEl.textContent = info.repository;
  appState.motto = info.motto || "";
}

function handleGlobalKeydown(event) {
  if (event.key === "Escape") {
    if (appState.onboarding.visible) {
      void dismissOnboardingBanner();
      return;
    }
    if (appState.view === "about") {
      switchView("workspace");
      return;
    }
  }
  if (
    appState.view === "about" &&
    event.key.length === 1 &&
    !event.ctrlKey &&
    !event.metaKey &&
    !event.altKey
  ) {
    appState.mottoBuffer = (appState.mottoBuffer + event.key.toLowerCase()).slice(
      -MOTTO_TRIGGER.length
    );
    if (appState.mottoBuffer === MOTTO_TRIGGER && appState.motto) {
      const mottoEl = document.getElementById("about-motto");
      if (mottoEl) {
        mottoEl.textContent = appState.motto;
        mottoEl.hidden = false;
      }
    }
  }
}

function wireEvents() {
  for (const btn of document.querySelectorAll(".nav-btn")) {
    btn.addEventListener("click", () => switchView(btn.dataset.view));
  }

  const themeBtn = document.getElementById("theme-toggle");
  if (themeBtn) {
    themeBtn.addEventListener("click", async () => {
      const idx = THEME_ORDER.indexOf(appState.theme);
      const next = THEME_ORDER[(idx + 1) % THEME_ORDER.length];
      setTheme(next);
      if (appState.tauriAvailable) {
        try {
          await invokeCommand("set_theme", { theme: next });
        } catch (err) {
          announce(`Theme update failed: ${String(err)}`);
        }
      }
    });
  }

  const obGatewayBtn = document.getElementById("onboarding-gateway-btn");
  if (obGatewayBtn) {
    obGatewayBtn.addEventListener("click", () => switchView("gateway"));
  }
  const obAboutBtn = document.getElementById("onboarding-about-btn");
  if (obAboutBtn) {
    obAboutBtn.addEventListener("click", () => switchView("about"));
  }
  const obDismissBtn = document.getElementById("onboarding-dismiss-btn");
  if (obDismissBtn) {
    obDismissBtn.addEventListener("click", () => {
      void dismissOnboardingBanner();
    });
  }

  const newChatBtn = document.getElementById("new-chat-btn");
  if (newChatBtn) {
    newChatBtn.addEventListener("click", () => {
      appState.selectionGen += 1;
      applySessionHistory(null);
      const chatInput = document.getElementById("chat-input");
      if (chatInput) chatInput.focus();
      announce("Started new conversation draft.");
    });
  }
  const refreshBtn = document.getElementById("sessions-refresh-btn");
  if (refreshBtn) {
    refreshBtn.addEventListener("click", () => {
      void refreshSessions();
    });
  }
  const loadMoreBtn = document.getElementById("sessions-load-more-btn");
  if (loadMoreBtn) {
    loadMoreBtn.addEventListener("click", () => {
      void loadMoreSessions();
    });
  }

  const chatForm = document.getElementById("chat-form");
  if (chatForm) {
    chatForm.addEventListener("submit", (event) => {
      void handleSendMessage(event);
    });
  }
  const chatInput = document.getElementById("chat-input");
  if (chatInput) {
    chatInput.addEventListener("keydown", (event) => {
      if (event.key === "Enter" && (event.ctrlKey || event.metaKey)) {
        event.preventDefault();
        void handleSendMessage(event);
      }
    });
  }
  const stopBtn = document.getElementById("chat-stop-btn");
  if (stopBtn) {
    stopBtn.addEventListener("click", () => {
      void handleCancelTurn();
    });
  }

  const renderBtn = document.getElementById("md-render-btn");
  if (renderBtn) {
    renderBtn.addEventListener("click", () => {
      void handleRenderMarkdown();
    });
  }
  const sampleBtn = document.getElementById("md-sample-btn");
  if (sampleBtn) {
    sampleBtn.addEventListener("click", () => {
      const inputEl = document.getElementById("md-input");
      if (inputEl) inputEl.value = SAMPLE_MARKDOWN;
      void handleRenderMarkdown();
    });
  }
  const clearBtn = document.getElementById("md-clear-btn");
  if (clearBtn) {
    clearBtn.addEventListener("click", () => {
      const inputEl = document.getElementById("md-input");
      if (inputEl) inputEl.value = "";
      void handleRenderMarkdown();
    });
  }

  const gatewayForm = document.getElementById("gateway-form");
  if (gatewayForm) {
    gatewayForm.addEventListener("submit", (event) => {
      void handleGatewayValidate(event);
    });
  }
  const connectBtn = document.getElementById("gateway-connect-btn");
  if (connectBtn) {
    connectBtn.addEventListener("click", () => {
      void handleConnectGateway();
    });
  }

  const backBtn = document.getElementById("about-back-btn");
  if (backBtn) {
    backBtn.addEventListener("click", () => switchView("workspace"));
  }

  document.addEventListener("keydown", handleGlobalKeydown);
}

function signalFirstFrame() {
  if (!appState.tauriAvailable) {
    return;
  }
  window.requestAnimationFrame(() => {
    window.requestAnimationFrame(() => {
      void invokeCommand("first_frame_ready", {}).catch(() => {});
    });
  });
}

async function bootstrap() {
  wireEvents();
  const statusBadge = document.getElementById("header-status");
  const banner = document.getElementById("runtime-banner");

  appState.tauriAvailable = hasTauriIpc();
  if (!appState.tauriAvailable) {
    if (statusBadge) statusBadge.textContent = "Preview mode";
    if (banner) {
      banner.textContent = "Opened outside Tauri; native Rust IPC commands are inactive.";
      banner.hidden = false;
    }
    return;
  }

  try {
    await Promise.all([
      listenTauriEvent(CHAT_STREAM_EVENT, handleStreamEvent),
      listenTauriEvent(GATEWAY_STATUS_EVENT, handleGatewayStatusEvent),
      listenTauriEvent(GATEWAY_CONNECTED_EVENT, handleGatewayConnectedEvent),
    ]);
    const preBootstrapGatewayEpoch = appState.gatewayEventEpoch;
    const preBootstrapOnboardingEpoch = appState.onboardingEpoch;
    const [info, gwStatus, obStatus] = await Promise.all([
      invokeCommand("app_info", {}),
      invokeCommand("gateway_status", {}),
      invokeCommand("onboarding_status", {}),
    ]);
    setTheme(info.theme);
    updateAboutCard(info);
    if (appState.onboardingEpoch === preBootstrapOnboardingEpoch) {
      renderOnboardingBanner(obStatus);
    }
    if (appState.gatewayEventEpoch === preBootstrapGatewayEpoch) {
      updateGatewayCard(gwStatus);
      const initialBadge =
        gwStatus.state === "standby"
          ? { text: `Ready v${info.version}`, variant: "badge-ok" }
          : gatewayBadgeForState(gwStatus.state, info.version);
      setBadge(statusBadge, initialBadge.text, initialBadge.variant);

      if (gwStatus.state === "connected") {
        appState.gatewayConnected = true;
        updateStreamingControls(false);
        await refreshSessions();
        if (
          appState.gatewayConnected &&
          appState.gatewayEventEpoch === preBootstrapGatewayEpoch &&
          appState.sessions.length > 0 &&
          appState.activeSessionId === null
        ) {
          await handleSelectSession(appState.sessions[0].id);
        }
      } else if (gwStatus.endpoint && gwStatus.state === "standby") {
        await handleConnectGateway(gwStatus.endpoint);
      }
    }
  } catch (err) {
    setBadge(statusBadge, "IPC error", "badge-error");
    if (banner) {
      banner.textContent = `Failed to load desktop state: ${String(err)}`;
      banner.hidden = false;
    }
  } finally {
    signalFirstFrame();
  }
}

document.addEventListener("DOMContentLoaded", () => {
  void bootstrap();
});
