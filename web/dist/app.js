"use strict";
var Glue = (() => {
  var __defProp = Object.defineProperty;
  var __getOwnPropDesc = Object.getOwnPropertyDescriptor;
  var __getOwnPropNames = Object.getOwnPropertyNames;
  var __hasOwnProp = Object.prototype.hasOwnProperty;
  var __export = (target, all) => {
    for (var name in all)
      __defProp(target, name, { get: all[name], enumerable: true });
  };
  var __copyProps = (to, from, except, desc) => {
    if (from && typeof from === "object" || typeof from === "function") {
      for (let key of __getOwnPropNames(from))
        if (!__hasOwnProp.call(to, key) && key !== except)
          __defProp(to, key, { get: () => from[key], enumerable: !(desc = __getOwnPropDesc(from, key)) || desc.enumerable });
    }
    return to;
  };
  var __toCommonJS = (mod) => __copyProps(__defProp({}, "__esModule", { value: true }), mod);

  // src/main.ts
  var main_exports = {};
  __export(main_exports, {
    MAX_SA3_CONDITION_ROWS: () => MAX_SA3_CONDITION_ROWS,
    MIN_SA3_CONDITION_ROWS: () => MIN_SA3_CONDITION_ROWS,
    SA3_FILTER_FIELDS: () => SA3_FILTER_FIELDS,
    applyTdocSelectAll: () => applyTdocSelectAll,
    buildSa3StructuredFilter: () => buildSa3StructuredFilter,
    confirmMessage: () => confirmMessage,
    createPoller: () => createPoller,
    createSseClient: () => createSseClient,
    formatLocalTimestamp: () => formatLocalTimestamp,
    formatRelativeAge: () => formatRelativeAge,
    initConfirmForms: () => initConfirmForms,
    initLivePolling: () => initLivePolling,
    initSa3: () => initSa3,
    initSse: () => initSse,
    isSafeSseUrl: () => isSafeSseUrl,
    parseSa3FilterKeywords: () => parseSa3FilterKeywords,
    parseSsePayload: () => parseSsePayload,
    parseTimestampMs: () => parseTimestampMs,
    quoteSa3Keyword: () => quoteSa3Keyword,
    readJsonPath: () => readJsonPath,
    renderSa3BooleanFilter: () => renderSa3BooleanFilter,
    renderSa3Condition: () => renderSa3Condition,
    renderSa3ConditionToken: () => renderSa3ConditionToken,
    shellQuoteSa3: () => shellQuoteSa3,
    summarizeTdocSelection: () => summarizeTdocSelection,
    updateTargets: () => updateTargets,
    usesSa3BooleanPath: () => usesSa3BooleanPath
  });

  // src/helpers.ts
  var DATE_ONLY_RE = /^(\d{4})-(\d{2})-(\d{2})$/;
  var LOCAL_DATETIME_RE = /^(\d{4})-(\d{2})-(\d{2})[T ](\d{2}):(\d{2})(?::(\d{2})(?:\.(\d{1,9}))?)?$/;
  var ZONED_DATETIME_RE = /^\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}(?::\d{2}(?:\.\d{1,9})?)?(?:[Zz]|[+-]\d{2}:?\d{2})$/;
  function pad2(value) {
    return String(value).padStart(2, "0");
  }
  function pad4(value) {
    return String(value).padStart(4, "0");
  }
  function isValidCalendarDate(year, month, day) {
    if (month < 1 || month > 12 || day < 1 || day > 31) return false;
    const date = /* @__PURE__ */ new Date(0);
    date.setUTCFullYear(year, month - 1, day);
    return date.getUTCFullYear() === year && date.getUTCMonth() === month - 1 && date.getUTCDate() === day;
  }
  function isValidTime(hour, minute, second) {
    return hour >= 0 && hour <= 23 && minute >= 0 && minute <= 59 && second >= 0 && second <= 59;
  }
  function formatParts(year, month, day, hour, minute) {
    return `${pad4(year)}-${pad2(month)}-${pad2(day)} ${pad2(hour)}:${pad2(minute)}`;
  }
  function formatEpochMs(ms, timeZone) {
    if (!Number.isFinite(ms)) return "";
    const date = new Date(ms);
    if (Number.isNaN(date.getTime())) return "";
    if (!timeZone) {
      return formatParts(
        date.getFullYear(),
        date.getMonth() + 1,
        date.getDate(),
        date.getHours(),
        date.getMinutes()
      );
    }
    let parts;
    try {
      parts = new Intl.DateTimeFormat("en-GB", {
        timeZone,
        year: "numeric",
        month: "2-digit",
        day: "2-digit",
        hour: "2-digit",
        minute: "2-digit",
        hourCycle: "h23"
      }).formatToParts(date);
    } catch {
      return "";
    }
    const get = (type) => parts.find((part) => part.type === type)?.value ?? "";
    const year = Number(get("year"));
    const month = Number(get("month"));
    const day = Number(get("day"));
    const rawHour = Number(get("hour"));
    const minute = Number(get("minute"));
    if (![year, month, day, rawHour, minute].every(Number.isFinite)) return "";
    const hour = rawHour === 24 ? 0 : rawHour;
    return formatParts(year, month, day, hour, minute);
  }
  function formatLocalTimestamp(value, options = {}) {
    if (value === null || value === void 0) return "";
    if (value instanceof Date) return formatEpochMs(value.getTime(), options.timeZone);
    if (typeof value === "number") return formatEpochMs(value, options.timeZone);
    const text = value.trim();
    if (!text) return "";
    const dateOnly = DATE_ONLY_RE.exec(text);
    if (dateOnly) {
      const year = Number(dateOnly[1]);
      const month = Number(dateOnly[2]);
      const day = Number(dateOnly[3]);
      if (!isValidCalendarDate(year, month, day)) return "";
      return formatParts(year, month, day, 0, 0);
    }
    const zoned = ZONED_DATETIME_RE.test(text);
    if (zoned) {
      const normalized = text.replace(" ", "T");
      const ms = Date.parse(normalized);
      if (Number.isNaN(ms)) return "";
      return formatEpochMs(ms, options.timeZone);
    }
    const local = LOCAL_DATETIME_RE.exec(text);
    if (local) {
      const year = Number(local[1]);
      const month = Number(local[2]);
      const day = Number(local[3]);
      const hour = Number(local[4]);
      const minute = Number(local[5]);
      const second = local[6] ? Number(local[6]) : 0;
      if (!isValidCalendarDate(year, month, day) || !isValidTime(hour, minute, second)) {
        return "";
      }
      return formatParts(year, month, day, hour, minute);
    }
    return "";
  }
  function parseTimestampMs(value) {
    if (value === null || value === void 0) return null;
    if (value instanceof Date) {
      const ms = value.getTime();
      return Number.isNaN(ms) ? null : ms;
    }
    if (typeof value === "number") return Number.isFinite(value) ? value : null;
    const text = value.trim();
    if (!text) return null;
    const dateOnly = DATE_ONLY_RE.exec(text);
    if (dateOnly) {
      const year = Number(dateOnly[1]);
      const month = Number(dateOnly[2]);
      const day = Number(dateOnly[3]);
      if (!isValidCalendarDate(year, month, day)) return null;
      const date = /* @__PURE__ */ new Date(0);
      date.setFullYear(year, month - 1, day);
      date.setHours(0, 0, 0, 0);
      return date.getTime();
    }
    if (ZONED_DATETIME_RE.test(text)) {
      const ms = Date.parse(text.replace(" ", "T"));
      return Number.isNaN(ms) ? null : ms;
    }
    const local = LOCAL_DATETIME_RE.exec(text);
    if (local) {
      const year = Number(local[1]);
      const month = Number(local[2]);
      const day = Number(local[3]);
      const hour = Number(local[4]);
      const minute = Number(local[5]);
      const second = local[6] ? Number(local[6]) : 0;
      if (!isValidCalendarDate(year, month, day) || !isValidTime(hour, minute, second)) {
        return null;
      }
      const date = /* @__PURE__ */ new Date(0);
      date.setFullYear(year, month - 1, day);
      date.setHours(hour, minute, second, 0);
      return date.getTime();
    }
    return null;
  }
  var MINUTE_MS = 6e4;
  var HOUR_MS = 60 * MINUTE_MS;
  var DAY_MS = 24 * HOUR_MS;
  var MONTH_MS = 30 * DAY_MS;
  var YEAR_MS = 365 * DAY_MS;
  function formatRelativeAge(value, nowMs = Date.now()) {
    const ms = parseTimestampMs(value);
    if (ms === null || !Number.isFinite(nowMs)) return "";
    const delta = nowMs - ms;
    const abs = Math.abs(delta);
    const future = delta < 0;
    if (abs < MINUTE_MS) return future ? "in <1m" : "just now";
    let amount;
    let unit;
    if (abs < HOUR_MS) {
      amount = Math.floor(abs / MINUTE_MS);
      unit = "m";
    } else if (abs < DAY_MS) {
      amount = Math.floor(abs / HOUR_MS);
      unit = "h";
    } else if (abs < MONTH_MS) {
      amount = Math.floor(abs / DAY_MS);
      unit = "d";
    } else if (abs < YEAR_MS) {
      amount = Math.floor(abs / MONTH_MS);
      unit = "mo";
    } else {
      amount = Math.floor(abs / YEAR_MS);
      unit = "y";
    }
    return future ? `in ${amount}${unit}` : `${amount}${unit} ago`;
  }
  function readJsonPath(data, path) {
    if (!path) return data;
    let current = data;
    for (const segment of path.split(".")) {
      if (current === null || current === void 0) return void 0;
      if (Array.isArray(current)) {
        const index = Number(segment);
        if (!Number.isInteger(index) || index < 0) return void 0;
        current = current[index];
      } else if (typeof current === "object") {
        if (!Object.prototype.hasOwnProperty.call(current, segment)) return void 0;
        current = current[segment];
      } else {
        return void 0;
      }
    }
    return current;
  }
  function formatLiveValue(value) {
    if (typeof value === "string") return value;
    if (typeof value === "number" || typeof value === "boolean" || typeof value === "bigint") {
      return String(value);
    }
    try {
      return JSON.stringify(value) ?? "";
    } catch {
      return "";
    }
  }
  function updateTargets(root, data) {
    const targets = Array.from(root.querySelectorAll("[data-live-target]"));
    if (typeof root.matches === "function" && root.matches("[data-live-target]")) {
      targets.unshift(root);
    }
    for (const target of targets) {
      const key = target.getAttribute("data-live-key") ?? "";
      const value = key ? readJsonPath(data, key) : data;
      if (value === void 0 || value === null) continue;
      const text = formatLiveValue(value);
      target.textContent = text;
      const attr = target.getAttribute("data-live-attr");
      if (attr) target.setAttribute(attr, text);
    }
  }
  var defaultSetTimeout = (fn, ms) => globalThis.setTimeout(fn, ms);
  var defaultClearTimeout = (handle) => globalThis.clearTimeout(handle);
  function defaultIsHidden() {
    return typeof document !== "undefined" && document.hidden;
  }
  function defaultSubscribeVisibility(listener) {
    if (typeof document === "undefined") return () => {
    };
    document.addEventListener("visibilitychange", listener);
    return () => document.removeEventListener("visibilitychange", listener);
  }
  function createPoller(options) {
    const intervalMs = Math.max(250, Math.floor(options.intervalMs ?? 5e3));
    const fetchImpl = options.fetchImpl ?? ((url, init) => globalThis.fetch(url, init));
    const isHidden = options.isHidden ?? defaultIsHidden;
    const subscribeVisibility = options.subscribeVisibility ?? defaultSubscribeVisibility;
    const setTimeoutImpl = options.setTimeoutImpl ?? defaultSetTimeout;
    const clearTimeoutImpl = options.clearTimeoutImpl ?? defaultClearTimeout;
    let running = false;
    let timer = null;
    let controller = null;
    let inFlight = false;
    let unsubscribe = null;
    let generation = 0;
    const clearTimer = () => {
      if (timer !== null) {
        clearTimeoutImpl(timer);
        timer = null;
      }
    };
    const schedule = () => {
      clearTimer();
      if (!running || isHidden()) return;
      timer = setTimeoutImpl(() => {
        timer = null;
        void refresh();
      }, intervalMs);
    };
    const refresh = async () => {
      if (!running || inFlight || isHidden()) return;
      clearTimer();
      const myGeneration = generation;
      inFlight = true;
      const abort = new AbortController();
      controller = abort;
      try {
        const response = await fetchImpl(options.url, { signal: abort.signal });
        if (!response.ok) throw new Error(`live poll failed with HTTP ${response.status}`);
        const data = await response.json();
        if (myGeneration === generation && running && !abort.signal.aborted && !isHidden()) {
          options.onData(data);
        }
      } catch (error) {
        if (myGeneration === generation && running && !abort.signal.aborted) {
          options.onError?.(error);
        }
      } finally {
        if (myGeneration === generation) {
          if (controller === abort) controller = null;
          inFlight = false;
          if (running) schedule();
        }
      }
    };
    const onVisibilityChange = () => {
      if (isHidden()) {
        clearTimer();
        controller?.abort();
      } else if (running) {
        void refresh();
      }
    };
    return {
      start() {
        if (running) return;
        running = true;
        inFlight = false;
        unsubscribe = subscribeVisibility(onVisibilityChange);
        if (!isHidden()) void refresh();
      },
      stop() {
        if (!running) return;
        running = false;
        generation += 1;
        clearTimer();
        controller?.abort();
        controller = null;
        inFlight = false;
        unsubscribe?.();
        unsubscribe = null;
      },
      refresh,
      isRunning() {
        return running;
      }
    };
  }
  function initLivePolling(doc = document) {
    const pollers = [];
    const roots = Array.from(doc.querySelectorAll("[data-live-poll]"));
    for (const root of roots) {
      const url = (root.getAttribute("data-live-url") ?? root.getAttribute("data-live-poll") ?? "").trim();
      if (!url) continue;
      const parsedInterval = Number.parseInt(root.getAttribute("data-live-interval-ms") ?? "", 10);
      const intervalMs = Number.isFinite(parsedInterval) && parsedInterval > 0 ? parsedInterval : 5e3;
      const poller = createPoller({
        url,
        intervalMs,
        fetchImpl: (input, init) => globalThis.fetch(input, init),
        isHidden: () => doc.hidden,
        subscribeVisibility: (listener) => {
          doc.addEventListener("visibilitychange", listener);
          return () => doc.removeEventListener("visibilitychange", listener);
        },
        onData: (data) => {
          updateTargets(root, data);
          root.setAttribute("data-live-state", "ok");
        },
        onError: () => {
          root.setAttribute("data-live-state", "error");
        }
      });
      poller.start();
      pollers.push(poller);
    }
    return () => {
      for (const poller of pollers) poller.stop();
    };
  }
  var SSE_BASE = "http://glue.invalid";
  var FORBIDDEN_SSE_PARAMS = /* @__PURE__ */ new Set([
    "token",
    "access_token",
    "auth",
    "authorization",
    "key",
    "api_key",
    "apikey",
    "secret",
    "password",
    "passwd",
    "sig",
    "signature",
    "session",
    "session_id",
    "sid"
  ]);
  function isSafeSseUrl(raw) {
    const value = raw.trim();
    if (!value || value.startsWith("//")) return false;
    let url;
    try {
      url = new URL(value, SSE_BASE);
    } catch {
      return false;
    }
    if (url.origin !== SSE_BASE) return false;
    if (url.username || url.password) return false;
    for (const name of url.searchParams.keys()) {
      const key = name.toLowerCase();
      if (FORBIDDEN_SSE_PARAMS.has(key) || key.includes("token") || key.includes("secret") || key.includes("password")) {
        return false;
      }
    }
    return true;
  }
  function parseSsePayload(raw) {
    const trimmed = raw.trim();
    if (!trimmed) return "";
    if (trimmed === "[DONE]") return trimmed;
    try {
      return JSON.parse(trimmed);
    } catch {
      return raw;
    }
  }
  function createSseClient(options) {
    if (!isSafeSseUrl(options.url)) {
      throw new Error("refusing unsafe SSE URL");
    }
    const baseDelayMs = Math.max(100, Math.floor(options.baseDelayMs ?? 1e3));
    const maxDelayMs = Math.max(baseDelayMs, Math.floor(options.maxDelayMs ?? 3e4));
    const setTimeoutImpl = options.setTimeoutImpl ?? defaultSetTimeout;
    const clearTimeoutImpl = options.clearTimeoutImpl ?? defaultClearTimeout;
    const eventNames = Array.from(new Set(options.events ?? []));
    let running = false;
    let source = null;
    let connected = false;
    let reconnectTimer = null;
    let reconnectAttempt = 0;
    let generation = 0;
    const closeSource = () => {
      if (!source) return;
      const current = source;
      source = null;
      current.onopen = null;
      current.onerror = null;
      try {
        current.close();
      } catch {
      }
    };
    const clearReconnectTimer = () => {
      if (reconnectTimer !== null) {
        clearTimeoutImpl(reconnectTimer);
        reconnectTimer = null;
      }
    };
    const scheduleReconnect = () => {
      if (!running || reconnectTimer !== null) return;
      const delay = Math.min(
        maxDelayMs,
        baseDelayMs * 2 ** Math.min(reconnectAttempt, 10)
      );
      reconnectAttempt += 1;
      const myGeneration = generation;
      reconnectTimer = setTimeoutImpl(() => {
        reconnectTimer = null;
        if (!running || myGeneration !== generation) return;
        connect();
      }, delay);
    };
    const connect = () => {
      if (!running) return;
      closeSource();
      let next;
      try {
        next = options.eventSourceFactory(options.url);
      } catch (error) {
        options.onError?.(error);
        scheduleReconnect();
        return;
      }
      source = next;
      next.onopen = () => {
        if (source !== next) return;
        connected = true;
        reconnectAttempt = 0;
        options.onOpen?.();
      };
      const onMessage = (eventName) => (event) => {
        if (source !== next) return;
        const raw = typeof event.data === "string" ? event.data : event.data === null || event.data === void 0 ? "" : String(event.data);
        options.onMessage(raw, eventName);
      };
      next.addEventListener("message", onMessage("message"));
      for (const eventName of eventNames) {
        if (!eventName || eventName === "message") continue;
        next.addEventListener(eventName, onMessage(eventName));
      }
      next.onerror = () => {
        if (source !== next) return;
        connected = false;
        closeSource();
        options.onError?.(new Error("SSE connection error"));
        scheduleReconnect();
      };
    };
    return {
      start() {
        if (running) return;
        running = true;
        generation += 1;
        connect();
      },
      stop() {
        running = false;
        connected = false;
        generation += 1;
        clearReconnectTimer();
        closeSource();
      },
      isOpen() {
        return running && connected && source !== null;
      }
    };
  }
  function initSse(doc = document, eventSourceFactory = (url) => new EventSource(url)) {
    const clients = [];
    const roots = Array.from(doc.querySelectorAll("[data-sse-url]"));
    for (const root of roots) {
      const url = (root.getAttribute("data-sse-url") ?? "").trim();
      if (!isSafeSseUrl(url)) continue;
      const events = (root.getAttribute("data-sse-events") ?? "").split(",").map((name) => name.trim()).filter(Boolean);
      const client = createSseClient({
        url,
        eventSourceFactory,
        events,
        onOpen: () => root.setAttribute("data-sse-state", "open"),
        onError: () => root.setAttribute("data-sse-state", "reconnecting"),
        onMessage: (raw, eventName) => {
          const parsed = parseSsePayload(raw);
          updateTargets(root, parsed);
          root.dispatchEvent(
            new CustomEvent("glue:sse-message", {
              detail: { event: eventName, data: parsed, raw },
              bubbles: true
            })
          );
        }
      });
      client.start();
      clients.push(client);
    }
    return () => {
      for (const client of clients) client.stop();
    };
  }
  function confirmMessage(form) {
    const raw = (form.getAttribute("data-confirm") ?? "").trim();
    if (!raw || raw.toLowerCase() === "true") return "Are you sure?";
    if (raw.toLowerCase() === "false") return "";
    return raw;
  }
  function initConfirmForms(doc = document, confirmFn = (message) => window.confirm(message)) {
    const disposers = [];
    const forms = Array.from(doc.querySelectorAll("form[data-confirm]"));
    for (const form of forms) {
      const listener = (event) => {
        const message = confirmMessage(form);
        if (!message) return;
        if (!confirmFn(message)) {
          event.preventDefault();
          event.stopPropagation();
        }
      };
      form.addEventListener("submit", listener);
      disposers.push(() => form.removeEventListener("submit", listener));
    }
    return () => {
      for (const dispose of disposers) dispose();
    };
  }

  // src/sa3.ts
  var SA3_FILTER_FIELDS = [
    "title",
    "agenda_desc",
    "source",
    "agenda",
    "spec",
    "type",
    "release",
    "wi",
    "status"
  ];
  var SA3_FILTER_FIELD_SET = new Set(SA3_FILTER_FIELDS);
  function parseSa3FilterKeywords(raw) {
    const keywords = [];
    let currentQuoted = "";
    let inQuote = false;
    for (const rawPart of raw.split(",")) {
      const part = rawPart.trim();
      if (!inQuote && part.startsWith('"') && part.endsWith('"') && part.length > 1) {
        keywords.push(part.slice(1, -1));
      } else if (!inQuote && part.startsWith('"')) {
        inQuote = true;
        currentQuoted = part.slice(1);
      } else if (inQuote && part.endsWith('"')) {
        currentQuoted += `,${part.slice(0, -1)}`;
        keywords.push(currentQuoted);
        currentQuoted = "";
        inQuote = false;
      } else if (inQuote) {
        currentQuoted += `,${part}`;
      } else {
        keywords.push(part);
      }
    }
    if (inQuote) keywords.push(currentQuoted);
    return keywords.map((keyword) => keyword.trim()).filter((keyword) => keyword.length > 0);
  }
  function shellQuoteSa3(token) {
    let quoted = "'";
    for (const ch of token) {
      if (ch === "'") {
        quoted += "'\\''";
      } else {
        quoted += ch;
      }
    }
    quoted += "'";
    return quoted;
  }
  function quoteSa3Keyword(value) {
    return `"${value.trim()}"`;
  }
  function renderSa3ConditionToken(condition) {
    const values = condition.values.map((value) => value.trim()).filter((value) => value.length > 0).map((value) => quoteSa3Keyword(value));
    const token = `${condition.field}=${values.join(",")}`;
    return shellQuoteSa3(token);
  }
  function renderSa3Condition(condition) {
    const token = renderSa3ConditionToken(condition);
    return condition.negated ? `~ ${token}` : token;
  }
  function usesSa3BooleanPath(text) {
    for (const ch of text) {
      if (ch === "&" || ch === "|" || ch === "~") return true;
    }
    return false;
  }
  function renderSa3BooleanFilter(conditions, operators = []) {
    if (conditions.length === 0) return "";
    let text = "";
    conditions.forEach((condition, index) => {
      if (index > 0) {
        const operator = operators[index - 1] === "|" ? "|" : "&";
        text += ` ${operator} `;
      }
      text += renderSa3Condition(condition);
    });
    if (!usesSa3BooleanPath(text)) text += " &";
    return text;
  }
  function buildSa3StructuredFilter(rows) {
    const operators = [];
    for (let index = 0; index < rows.length; index += 1) {
      const row = rows[index];
      if (index + 1 < rows.length) {
        const raw = (row?.opAfter ?? "").trim();
        if (raw === "" || raw === "&") {
          operators.push("&");
        } else if (raw === "|") {
          operators.push("|");
        } else {
          return {
            text: "",
            error: `Operator after condition ${index + 1} must be '&' or '|', got ${JSON.stringify(raw)}`
          };
        }
      } else {
        operators.push(null);
      }
    }
    const conditions = [];
    const conditionOperators = [];
    for (let index = 0; index < rows.length; index += 1) {
      const row = rows[index];
      if (!row) continue;
      const field = row.field.trim();
      const value = row.value.trim();
      const negate = Boolean(row.negate);
      const present = field.length > 0 || value.length > 0 || negate;
      if (!present) continue;
      if (field.length === 0) {
        return { text: "", error: `Condition ${index + 1}: select a field` };
      }
      if (!SA3_FILTER_FIELD_SET.has(field)) {
        return {
          text: "",
          error: `Condition ${index + 1}: unknown field ${JSON.stringify(field)}`
        };
      }
      const values = parseSa3FilterKeywords(value);
      if (values.length === 0) {
        return {
          text: "",
          error: `Condition ${index + 1}: enter at least one value`
        };
      }
      if (conditions.length > 0) {
        conditionOperators.push(operators[index - 1] ?? "&");
      }
      conditions.push({ field, values, negated: negate });
    }
    if (conditions.length === 0) {
      return { text: "", error: "Please enter at least one structured filter condition" };
    }
    return {
      text: renderSa3BooleanFilter(conditions, conditionOperators),
      error: null
    };
  }
  function summarizeTdocSelection(items) {
    let selectableCount = 0;
    let selectedCount = 0;
    for (const item of items) {
      if (item.disabled) continue;
      selectableCount += 1;
      if (item.checked) selectedCount += 1;
    }
    return {
      checked: selectableCount > 0 && selectedCount === selectableCount,
      indeterminate: selectedCount > 0 && selectedCount < selectableCount,
      selectedCount,
      selectableCount,
      totalCount: items.length
    };
  }
  function applyTdocSelectAll(items, checked) {
    return items.map((item) => ({
      checked: item.disabled ? item.checked : checked,
      disabled: item.disabled
    }));
  }
  var MAX_SA3_CONDITION_ROWS = 8;
  var MIN_SA3_CONDITION_ROWS = 1;
  function bind(target, type, listener, disposers) {
    target.addEventListener(type, listener);
    disposers.push(() => target.removeEventListener(type, listener));
  }
  function conditionRows(builder) {
    return Array.from(builder.querySelectorAll("[data-sa3-condition]"));
  }
  function fieldSelectFor(row) {
    return row.querySelector('select[name^="field_"]') ?? row.querySelector("select");
  }
  function valueInputFor(row) {
    return row.querySelector('input[name^="value_"]') ?? row.querySelector('input[type="text"]');
  }
  function negateInputFor(row) {
    return row.querySelector('input[name^="negate_"]') ?? row.querySelector('input[type="checkbox"]');
  }
  function operatorSelectFor(wrapper) {
    return wrapper.querySelector('select[name^="op_"]') ?? wrapper.querySelector("select");
  }
  function rowOperatorWrapper(row) {
    const next = row.nextElementSibling;
    if (next instanceof HTMLElement && next.hasAttribute("data-sa3-condition-op")) {
      return next;
    }
    return null;
  }
  function readFieldOptions(builder) {
    const select = builder.querySelector('select[name^="field_"]');
    if (!select) return [];
    return Array.from(select.options).map((option) => ({
      value: option.value,
      label: option.textContent ?? option.label ?? option.value
    }));
  }
  function createOperatorWrapper(doc, index) {
    const wrapper = doc.createElement("div");
    wrapper.setAttribute("data-sa3-condition-op", "");
    const label = doc.createElement("label");
    label.htmlFor = `op_${index}`;
    label.textContent = `Operator after condition ${index + 1}`;
    const select = doc.createElement("select");
    select.id = `op_${index}`;
    select.name = `op_${index}`;
    const andOption = doc.createElement("option");
    andOption.value = "&";
    andOption.textContent = "& AND";
    const orOption = doc.createElement("option");
    orOption.value = "|";
    orOption.textContent = "| OR";
    select.append(andOption, orOption);
    wrapper.append(label, select);
    return wrapper;
  }
  function createConditionRow(doc, index, fieldOptions) {
    const row = doc.createElement("div");
    row.className = "row";
    row.setAttribute("data-sa3-condition", "");
    const fieldWrap = doc.createElement("div");
    const fieldLabel = doc.createElement("label");
    fieldLabel.htmlFor = `field_${index}`;
    fieldLabel.textContent = `Condition ${index + 1} field`;
    const fieldSelect = doc.createElement("select");
    fieldSelect.id = `field_${index}`;
    fieldSelect.name = `field_${index}`;
    for (const option of fieldOptions) {
      const node = doc.createElement("option");
      node.value = option.value;
      node.textContent = option.label;
      fieldSelect.append(node);
    }
    fieldWrap.append(fieldLabel, fieldSelect);
    const valueWrap = doc.createElement("div");
    const valueLabel = doc.createElement("label");
    valueLabel.htmlFor = `value_${index}`;
    valueLabel.textContent = `Condition ${index + 1} values (comma-separated)`;
    const valueInput = doc.createElement("input");
    valueInput.id = `value_${index}`;
    valueInput.name = `value_${index}`;
    valueInput.type = "text";
    valueInput.value = "";
    valueInput.placeholder = 'e.g. SCAS, "post quantum"';
    valueWrap.append(valueLabel, valueInput);
    const negateWrap = doc.createElement("div");
    const negateInput = doc.createElement("input");
    negateInput.id = `negate_${index}`;
    negateInput.name = `negate_${index}`;
    negateInput.type = "checkbox";
    negateInput.value = "1";
    const negateLabel = doc.createElement("label");
    negateLabel.htmlFor = `negate_${index}`;
    negateLabel.textContent = `Negate condition ${index + 1}`;
    negateWrap.append(negateInput, negateLabel);
    row.append(fieldWrap, valueWrap, negateWrap);
    return row;
  }
  function ensureRemoveButton(doc, row, index) {
    let button = row.querySelector("[data-sa3-remove-condition]");
    if (!button) {
      button = doc.createElement("button");
      button.type = "button";
      button.className = "btn btn-secondary btn-sm";
      button.setAttribute("data-sa3-remove-condition", "");
      button.textContent = "Remove";
      row.append(button);
    }
    button.setAttribute("aria-label", `Remove condition ${index + 1}`);
    return button;
  }
  function ensureAddButton(doc, builder) {
    let button = builder.querySelector("[data-sa3-add-condition]");
    if (!button) {
      button = doc.createElement("button");
      button.type = "button";
      button.className = "btn btn-secondary";
      button.setAttribute("data-sa3-add-condition", "");
      button.textContent = "Add condition";
      builder.append(button);
    }
    return button;
  }
  function ensurePreviewElement(doc, form, builder) {
    let code = form.querySelector("[data-sa3-generated-filter]") ?? doc.querySelector("[data-sa3-generated-filter]");
    if (!code) {
      const paragraph = doc.createElement("p");
      paragraph.className = "muted";
      paragraph.setAttribute("data-sa3-generated-filter-preview", "");
      const strong = doc.createElement("strong");
      strong.textContent = "Generated legacy filter:";
      code = doc.createElement("code");
      code.setAttribute("data-sa3-generated-filter", "");
      const status2 = doc.createElement("span");
      status2.setAttribute("data-sa3-generated-filter-status", "");
      status2.className = "muted";
      paragraph.append(strong, " ", code, status2);
      builder.insertAdjacentElement("afterend", paragraph);
      return { code, status: status2 };
    }
    let status = code.parentElement?.querySelector("[data-sa3-generated-filter-status]") ?? null;
    if (!status && code.parentElement) {
      status = doc.createElement("span");
      status.setAttribute("data-sa3-generated-filter-status", "");
      status.className = "muted";
      code.insertAdjacentElement("afterend", status);
    }
    return { code, status };
  }
  function ensureSyncControl(doc, form, advancedTextarea) {
    const existing = form.querySelector("[data-sa3-sync-advanced]");
    if (existing) return existing;
    const container = form.querySelector("[data-sa3-advanced]") ?? advancedTextarea.parentElement ?? null;
    const wrapper = doc.createElement("div");
    const checkbox = doc.createElement("input");
    checkbox.type = "checkbox";
    checkbox.id = "sa3-sync-advanced";
    checkbox.setAttribute("data-sa3-sync-advanced", "");
    const label = doc.createElement("label");
    label.htmlFor = "sa3-sync-advanced";
    label.textContent = "Keep advanced filter text in sync with structured rows";
    wrapper.append(checkbox, label);
    if (container) {
      container.append(wrapper);
    } else {
      advancedTextarea.insertAdjacentElement("afterend", wrapper);
    }
    return checkbox;
  }
  function updateBuilderPreview(builder, preview, syncCheckbox, advancedTextarea) {
    const rows = conditionRows(builder).map((row) => {
      const fieldSelect = fieldSelectFor(row);
      const valueInput = valueInputFor(row);
      const negateInput = negateInputFor(row);
      const opWrapper = rowOperatorWrapper(row);
      const opSelect = opWrapper ? operatorSelectFor(opWrapper) : null;
      return {
        field: fieldSelect?.value ?? "",
        value: valueInput?.value ?? "",
        negate: negateInput?.checked ?? false,
        opAfter: opSelect?.value ?? "&"
      };
    });
    const result = buildSa3StructuredFilter(rows);
    preview.code.textContent = result.text;
    preview.code.setAttribute("data-sa3-state", result.error ? "error" : "ok");
    if (preview.status) {
      preview.status.textContent = result.error ? ` ${result.error}` : "";
    }
    if (syncCheckbox?.checked && advancedTextarea) {
      advancedTextarea.value = result.text;
    }
  }
  function renumberConditionRows(doc, builder) {
    const rows = conditionRows(builder);
    const usedOperators = /* @__PURE__ */ new Set();
    rows.forEach((row, index) => {
      const number = index + 1;
      const fieldSelect = fieldSelectFor(row);
      if (fieldSelect) {
        fieldSelect.id = `field_${index}`;
        fieldSelect.name = `field_${index}`;
      }
      const valueInput = valueInputFor(row);
      if (valueInput) {
        valueInput.id = `value_${index}`;
        valueInput.name = `value_${index}`;
      }
      const negateInput = negateInputFor(row);
      if (negateInput) {
        negateInput.id = `negate_${index}`;
        negateInput.name = `negate_${index}`;
      }
      const labels = row.querySelectorAll("label");
      if (labels[0]) {
        labels[0].htmlFor = `field_${index}`;
        labels[0].textContent = `Condition ${number} field`;
      }
      if (labels[1]) {
        labels[1].htmlFor = `value_${index}`;
        labels[1].textContent = `Condition ${number} values (comma-separated)`;
      }
      if (labels[2]) {
        labels[2].htmlFor = `negate_${index}`;
        labels[2].textContent = `Negate condition ${number}`;
      }
      const removeButton = ensureRemoveButton(doc, row, index);
      removeButton.disabled = rows.length <= MIN_SA3_CONDITION_ROWS;
      if (index + 1 < rows.length) {
        let opWrapper = rowOperatorWrapper(row);
        if (!opWrapper) {
          opWrapper = createOperatorWrapper(doc, index);
          row.insertAdjacentElement("afterend", opWrapper);
        }
        const opLabel = opWrapper.querySelector("label");
        if (opLabel) {
          opLabel.htmlFor = `op_${index}`;
          opLabel.textContent = `Operator after condition ${number}`;
        }
        const opSelect = operatorSelectFor(opWrapper);
        if (opSelect) {
          opSelect.id = `op_${index}`;
          opSelect.name = `op_${index}`;
        }
        usedOperators.add(opWrapper);
      }
    });
    const allOperators = Array.from(
      builder.querySelectorAll("[data-sa3-condition-op]")
    );
    for (const wrapper of allOperators) {
      if (!usedOperators.has(wrapper)) wrapper.remove();
    }
    const addButton = ensureAddButton(doc, builder);
    addButton.disabled = rows.length >= MAX_SA3_CONDITION_ROWS;
  }
  function tagOperatorWrappers(builder) {
    for (const row of conditionRows(builder)) {
      const next = row.nextElementSibling;
      if (next instanceof HTMLElement && !next.hasAttribute("data-sa3-condition") && !next.hasAttribute("data-sa3-condition-op") && next.querySelector('select[name^="op_"]')) {
        next.setAttribute("data-sa3-condition-op", "");
      }
    }
  }
  function initFilterBuilders(doc, disposers) {
    const forms = Array.from(doc.querySelectorAll("[data-sa3-filter-form]"));
    for (const form of forms) {
      const builder = form.querySelector("[data-sa3-builder]");
      if (!builder) continue;
      if (conditionRows(builder).length === 0) continue;
      tagOperatorWrappers(builder);
      const fieldOptions = readFieldOptions(builder);
      const preview = ensurePreviewElement(doc, form, builder);
      const advancedTextarea = form.querySelector('[data-sa3-advanced] textarea[name="filter"]') ?? form.querySelector('textarea[name="filter"]');
      const syncCheckbox = advancedTextarea ? ensureSyncControl(doc, form, advancedTextarea) : null;
      renumberConditionRows(doc, builder);
      const updatePreview = () => {
        updateBuilderPreview(builder, preview, syncCheckbox, advancedTextarea);
      };
      const onBuilderChange = () => {
        updatePreview();
      };
      bind(builder, "input", onBuilderChange, disposers);
      bind(builder, "change", onBuilderChange, disposers);
      const addButton = ensureAddButton(doc, builder);
      const onAddClick = (event) => {
        event.preventDefault();
        const rows = conditionRows(builder);
        if (rows.length >= MAX_SA3_CONDITION_ROWS) return;
        const last = rows[rows.length - 1];
        if (!last) return;
        let lastOp = rowOperatorWrapper(last);
        if (!lastOp) {
          lastOp = createOperatorWrapper(doc, rows.length - 1);
          last.insertAdjacentElement("afterend", lastOp);
        }
        const newRow = createConditionRow(doc, rows.length, fieldOptions);
        lastOp.insertAdjacentElement("afterend", newRow);
        renumberConditionRows(doc, builder);
        updatePreview();
        fieldSelectFor(newRow)?.focus();
      };
      bind(addButton, "click", onAddClick, disposers);
      const onBuilderClick = (event) => {
        const target = event.target;
        if (!target || typeof target.closest !== "function") return;
        const removeButton = target.closest("[data-sa3-remove-condition]");
        if (!removeButton || !builder.contains(removeButton)) return;
        event.preventDefault();
        const rows = conditionRows(builder);
        if (rows.length <= MIN_SA3_CONDITION_ROWS) return;
        const row = removeButton.closest("[data-sa3-condition]");
        if (!row || !builder.contains(row)) return;
        const opWrapper = rowOperatorWrapper(row);
        opWrapper?.remove();
        row.remove();
        renumberConditionRows(doc, builder);
        updatePreview();
      };
      bind(builder, "click", onBuilderClick, disposers);
      if (syncCheckbox) {
        const onSyncChange = () => {
          if (syncCheckbox.checked) updatePreview();
        };
        bind(syncCheckbox, "change", onSyncChange, disposers);
      }
      updatePreview();
    }
  }
  function ensureDownloadCount(doc, form) {
    const existing = form.querySelector("[data-sa3-download-count]");
    if (existing) return existing;
    const count = doc.createElement("p");
    count.className = "muted";
    count.setAttribute("data-sa3-download-count", "");
    count.setAttribute("aria-live", "polite");
    const button = form.querySelector("#downloadBtn, button[type='submit']");
    const row = button?.parentElement ?? null;
    if (row && row.parentElement === form) {
      row.insertAdjacentElement("beforebegin", count);
    } else {
      form.append(count);
    }
    return count;
  }
  function initDownloadSelections(doc, disposers) {
    const forms = Array.from(doc.querySelectorAll("[data-sa3-download-form]"));
    for (const form of forms) {
      const selectAll = form.querySelector('[data-sa3-select-all="tdoc"]');
      const checkboxes = Array.from(form.querySelectorAll("[data-sa3-tdoc]"));
      if (!selectAll && checkboxes.length === 0) continue;
      const count = ensureDownloadCount(doc, form);
      const refresh = () => {
        const states = checkboxes.map((checkbox) => ({
          checked: checkbox.checked,
          disabled: checkbox.disabled
        }));
        const summary = summarizeTdocSelection(states);
        if (selectAll) {
          selectAll.checked = summary.checked;
          selectAll.indeterminate = summary.indeterminate;
          selectAll.disabled = summary.selectableCount === 0;
        }
        count.textContent = `${summary.selectedCount} of ${summary.selectableCount} documents selected`;
      };
      const onChange = (event) => {
        const target = event.target;
        if (!target) return;
        if (target === selectAll) {
          const states = checkboxes.map((checkbox) => ({
            checked: checkbox.checked,
            disabled: checkbox.disabled
          }));
          const next = applyTdocSelectAll(states, selectAll.checked);
          checkboxes.forEach((checkbox, index) => {
            const state = next[index];
            if (state) checkbox.checked = state.checked;
          });
          refresh();
        } else if (target.hasAttribute("data-sa3-tdoc")) {
          refresh();
        }
      };
      bind(form, "change", onChange, disposers);
      refresh();
    }
  }
  function initSa3(doc = document) {
    const disposers = [];
    initFilterBuilders(doc, disposers);
    initDownloadSelections(doc, disposers);
    return () => {
      while (disposers.length > 0) {
        const dispose = disposers.pop();
        dispose?.();
      }
    };
  }

  // src/main.ts
  function initTimestamps(doc = document) {
    const nodes = Array.from(doc.querySelectorAll("time[data-timestamp]"));
    for (const node of nodes) {
      const raw = node.getAttribute("data-timestamp") ?? node.getAttribute("datetime") ?? "";
      const formatted = formatLocalTimestamp(raw);
      if (!formatted) continue;
      node.textContent = formatted;
      node.setAttribute("datetime", raw);
    }
  }
  function boot(doc = document) {
    initTimestamps(doc);
    const stopConfirm = initConfirmForms(doc);
    const stopPolling = initLivePolling(doc);
    const stopSse = initSse(doc);
    const stopSa3 = initSa3(doc);
    return () => {
      stopSse();
      stopPolling();
      stopSa3();
      stopConfirm();
    };
  }
  if (typeof document !== "undefined") {
    if (document.readyState === "loading") {
      document.addEventListener("DOMContentLoaded", () => boot(document), { once: true });
    } else {
      boot(document);
    }
  }
  return __toCommonJS(main_exports);
})();
