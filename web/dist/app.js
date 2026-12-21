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
    confirmMessage: () => confirmMessage,
    createPoller: () => createPoller,
    createSseClient: () => createSseClient,
    formatLocalTimestamp: () => formatLocalTimestamp,
    formatRelativeAge: () => formatRelativeAge,
    initConfirmForms: () => initConfirmForms,
    initLivePolling: () => initLivePolling,
    initSse: () => initSse,
    isSafeSseUrl: () => isSafeSseUrl,
    parseSsePayload: () => parseSsePayload,
    parseTimestampMs: () => parseTimestampMs,
    readJsonPath: () => readJsonPath,
    updateTargets: () => updateTargets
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
    return () => {
      stopSse();
      stopPolling();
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
