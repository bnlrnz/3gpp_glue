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
    MIRKO_AGENDA_LABEL_MAX_SCALE: () => MIRKO_AGENDA_LABEL_MAX_SCALE,
    MIRKO_MAX_ZOOM: () => MIRKO_MAX_ZOOM,
    MIRKO_MIN_ZOOM: () => MIRKO_MIN_ZOOM,
    MIRKO_WHEEL_ZOOM_FACTOR: () => MIRKO_WHEEL_ZOOM_FACTOR,
    MIRKO_ZOOM_STEP: () => MIRKO_ZOOM_STEP,
    SA3_FILTER_FIELDS: () => SA3_FILTER_FIELDS,
    SPECS_LIVE_SEARCH_MIN_LENGTH: () => SPECS_LIVE_SEARCH_MIN_LENGTH,
    agendaLabelScaleForZoom: () => agendaLabelScaleForZoom,
    agendaLabelTransform: () => agendaLabelTransform,
    applyTdocSelectAll: () => applyTdocSelectAll,
    basePathFromLocation: () => basePathFromLocation,
    buildAgendaBandModels: () => buildAgendaBandModels,
    buildAgendaGroupModels: () => buildAgendaGroupModels,
    buildEdgeModel: () => buildEdgeModel,
    buildGraphModel: () => buildGraphModel,
    buildMailMarkerModels: () => buildMailMarkerModels,
    buildMailPreviewModel: () => buildMailPreviewModel,
    buildNodeModel: () => buildNodeModel,
    buildSa3StructuredFilter: () => buildSa3StructuredFilter,
    buildSpecsSearchUrl: () => buildSpecsSearchUrl,
    buildViewLinkModels: () => buildViewLinkModels,
    cameraViewBox: () => cameraViewBox,
    clampCamera: () => clampCamera,
    clampZoom: () => clampZoom,
    confirmMessage: () => confirmMessage,
    createPoller: () => createPoller,
    createSseClient: () => createSseClient,
    detailFragmentUrl: () => detailFragmentUrl,
    edgePathFromGeometry: () => edgePathFromGeometry,
    formatLocalTimestamp: () => formatLocalTimestamp,
    formatRelativeAge: () => formatRelativeAge,
    formatSvgNumber: () => formatSvgNumber,
    initAnalyticsGallery: () => initAnalyticsGallery,
    initConfirmForms: () => initConfirmForms,
    initLivePolling: () => initLivePolling,
    initMirko: () => initMirko,
    initMirkoFilterMenus: () => initMirkoFilterMenus,
    initMirkoNotifications: () => initMirkoNotifications,
    initMirkoTabBadges: () => initMirkoTabBadges,
    initMirkoViewSwitcher: () => initMirkoViewSwitcher,
    initMirkoWorkspace: () => initMirkoWorkspace,
    initSa3: () => initSa3,
    initScasCompareNav: () => initScasCompareNav,
    initSpecsSearch: () => initSpecsSearch,
    initSse: () => initSse,
    isNodeHovered: () => isNodeHovered,
    isNodeSelected: () => isNodeSelected,
    isSafeSseUrl: () => isSafeSseUrl,
    lineageViewHref: () => lineageViewHref,
    mailApiUrl: () => mailApiUrl,
    mailDate: () => mailDate,
    mailDetailHref: () => mailDetailHref,
    mailFrom: () => mailFrom,
    mailSubject: () => mailSubject,
    nodeDetailHref: () => nodeDetailHref,
    normalizeBasePath: () => normalizeBasePath,
    panCameraByPixels: () => panCameraByPixels,
    parseMirkoLayout: () => parseMirkoLayout,
    parseMirkoTabs: () => parseMirkoTabs,
    parseSa3FilterKeywords: () => parseSa3FilterKeywords,
    parseSelection: () => parseSelection,
    parseSsePayload: () => parseSsePayload,
    parseTimestampMs: () => parseTimestampMs,
    quoteSa3Keyword: () => quoteSa3Keyword,
    readJsonPath: () => readJsonPath,
    renderSa3BooleanFilter: () => renderSa3BooleanFilter,
    renderSa3Condition: () => renderSa3Condition,
    renderSa3ConditionToken: () => renderSa3ConditionToken,
    renderSpecsResults: () => renderSpecsResults,
    scasDiffNavForHash: () => scasDiffNavForHash,
    selectionForNode: () => selectionForNode,
    shellQuoteSa3: () => shellQuoteSa3,
    shouldLiveSearch: () => shouldLiveSearch,
    specsEmptyMessage: () => specsEmptyMessage,
    summarizeTdocSelection: () => summarizeTdocSelection,
    truncateLabel: () => truncateLabel,
    updateHoveredNode: () => updateHoveredNode,
    updateTargets: () => updateTargets,
    usesSa3BooleanPath: () => usesSa3BooleanPath,
    viewBoxAttribute: () => viewBoxAttribute,
    zoomCameraAt: () => zoomCameraAt,
    zoomCameraByStep: () => zoomCameraByStep,
    zoomCameraByWheel: () => zoomCameraByWheel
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

  // src/mirko.ts
  function isRecord(value) {
    return typeof value === "object" && value !== null && !Array.isArray(value);
  }
  function isFiniteNumber(value) {
    return typeof value === "number" && Number.isFinite(value);
  }
  function isStringArray(value) {
    return Array.isArray(value) && value.every((item) => typeof item === "string");
  }
  function isOptionalBoolean(value) {
    return value === void 0 || typeof value === "boolean";
  }
  function isPoint(value) {
    return isRecord(value) && isFiniteNumber(value.x) && isFiniteNumber(value.y);
  }
  function isEdgeSegment(value) {
    if (!isRecord(value) || typeof value.type !== "string") return false;
    if (value.type === "line") {
      return isPoint(value.start) && isPoint(value.end);
    }
    if (value.type === "cubic_bezier") {
      return isPoint(value.start) && isPoint(value.control1) && isPoint(value.control2) && isPoint(value.end);
    }
    return false;
  }
  function isEdgeGeometry(value) {
    return isRecord(value) && isPoint(value.start) && isPoint(value.end) && isPoint(value.midpoint) && typeof value.path === "string" && Array.isArray(value.segments) && value.segments.every(isEdgeSegment);
  }
  function isNodeFlags(value) {
    if (!isRecord(value)) return false;
    return typeof value.is_draft === "boolean" && typeof value.is_tracked === "boolean" && typeof value.is_provisional === "boolean" && typeof value.is_hidden === "boolean" && typeof value.has_status === "boolean" && typeof value.has_notes === "boolean" && typeof value.has_badge === "boolean" && isOptionalBoolean(value.has_conflict) && isOptionalBoolean(value.has_notification);
  }
  function isNodeStyles(value) {
    return isRecord(value) && typeof value.state_class === "string" && typeof value.tint_class === "string" && typeof value.badge_class === "string" && isStringArray(value.classes);
  }
  function isLineageNode(value) {
    if (!isRecord(value)) return false;
    return typeof value.tdoc_number === "string" && typeof value.node_kind === "string" && typeof value.is_tracked === "boolean" && typeof value.is_provisional === "boolean" && typeof value.notes_count === "number" && typeof value.is_hidden === "boolean";
  }
  function isPositionedNode(value) {
    if (!isRecord(value)) return false;
    return typeof value.id === "string" && typeof value.node_kind === "string" && isLineageNode(value.node) && isFiniteNumber(value.x) && isFiniteNumber(value.y) && isFiniteNumber(value.width) && value.width > 0 && isFiniteNumber(value.height) && value.height > 0 && isFiniteNumber(value.depth) && isFiniteNumber(value.lane) && isFiniteNumber(value.band) && isNodeFlags(value.flags) && isNodeStyles(value.styles);
  }
  function isMailSummary(value) {
    return isRecord(value) && isFiniteNumber(value.id) && typeof value.message_id === "string" && typeof value.ingested_at === "string";
  }
  function isExpandedMailMarker(value) {
    return isRecord(value) && isFiniteNumber(value.id) && isFiniteNumber(value.x) && isFiniteNumber(value.y) && typeof value.label === "string";
  }
  function isMailMarker(value) {
    return isRecord(value) && typeof value.key === "string" && isFiniteNumber(value.x) && isFiniteNumber(value.y) && typeof value.bulk === "boolean" && isFiniteNumber(value.count) && typeof value.label === "string" && Array.isArray(value.mail_ids) && value.mail_ids.every((id) => isFiniteNumber(id)) && Array.isArray(value.expanded) && value.expanded.every(isExpandedMailMarker);
  }
  function isPositionedEdge(value) {
    if (!isRecord(value)) return false;
    return typeof value.id === "string" && typeof value.key === "string" && isFiniteNumber(value.index) && typeof value.source === "string" && typeof value.target === "string" && typeof value.kind === "string" && isFiniteNumber(value.confidence) && typeof value.verified === "boolean" && typeof value.active === "boolean" && typeof value.muted === "boolean" && (value.source_ref === null || typeof value.source_ref === "string") && isFiniteNumber(value.source_band) && isFiniteNumber(value.target_band) && isEdgeGeometry(value.geometry) && isRecord(value.style) && isStringArray(value.style.classes) && Array.isArray(value.emails) && value.emails.every(isMailSummary) && (value.mail_marker === null || isMailMarker(value.mail_marker));
  }
  function isAgendaBand(value) {
    return isRecord(value) && isFiniteNumber(value.band) && typeof value.agenda === "string" && (value.topic === null || typeof value.topic === "string") && isFiniteNumber(value.y) && isFiniteNumber(value.height) && isFiniteNumber(value.lane_start) && isFiniteNumber(value.lane_end) && isFiniteNumber(value.lane_count) && isStringArray(value.node_ids);
  }
  function isAgendaGroupBox(value) {
    return isRecord(value) && isFiniteNumber(value.band) && typeof value.agenda === "string" && (value.topic === null || typeof value.topic === "string") && isFiniteNumber(value.x) && isFiniteNumber(value.y) && isFiniteNumber(value.width) && isFiniteNumber(value.height) && isFiniteNumber(value.lane_start) && isFiniteNumber(value.lane_end) && isFiniteNumber(value.lane_count) && isStringArray(value.node_ids);
  }
  function parseMirkoLayout(raw) {
    if (typeof raw !== "string" || !raw.trim()) return null;
    let value;
    try {
      value = JSON.parse(raw);
    } catch {
      return null;
    }
    if (!isRecord(value)) return null;
    if (!Array.isArray(value.nodes) || !value.nodes.every(isPositionedNode) || !Array.isArray(value.edges) || !value.edges.every(isPositionedEdge) || !Array.isArray(value.agenda_groups) || !value.agenda_groups.every(isAgendaGroupBox) || !Array.isArray(value.bands) || !value.bands.every(isAgendaBand) || !isFiniteNumber(value.width) || value.width <= 0 || !isFiniteNumber(value.height) || value.height <= 0 || !isFiniteNumber(value.base_width) || value.base_width <= 0) {
      return null;
    }
    return value;
  }
  function parseStringList(value) {
    if (!Array.isArray(value)) return [];
    const result = [];
    for (const item of value) {
      if (typeof item === "string" && item) result.push(item);
    }
    return result;
  }
  function parseBool(value, fallback) {
    return typeof value === "boolean" ? value : fallback;
  }
  function parseMirkoFilters(value) {
    const raw = isRecord(value) ? value : {};
    return {
      agenda: parseStringList(raw.agenda),
      type: parseStringList(raw.type),
      state: parseStringList(raw.state),
      source: parseStringList(raw.source),
      tracked: parseBool(raw.tracked, false),
      include_ephemeral: parseBool(raw.include_ephemeral, true),
      hide_withdrawn: parseBool(raw.hide_withdrawn, false),
      hide_not_treated: parseBool(raw.hide_not_treated, false),
      hide_unknown: parseBool(raw.hide_unknown, false),
      show_hidden: parseBool(raw.show_hidden, false)
    };
  }
  function parseMirkoTabs(raw) {
    if (typeof raw !== "string" || !raw.trim()) return null;
    let value;
    try {
      value = JSON.parse(raw);
    } catch {
      return null;
    }
    if (!isRecord(value) || !Array.isArray(value.views)) return null;
    const views = [];
    for (const item of value.views) {
      if (!isRecord(item) || typeof item.id !== "string" || typeof item.label !== "string") {
        return null;
      }
      views.push({
        id: item.id,
        label: item.label,
        filters: parseMirkoFilters(item.filters)
      });
    }
    const requested = typeof value.active_id === "string" ? value.active_id : "";
    const activeId = requested && views.some((view) => view.id === requested) ? requested : views[0]?.id ?? "";
    return { views, activeId };
  }
  function formatSvgNumber(value) {
    if (!Number.isFinite(value)) return "0";
    const rounded = Math.round(value * 1e3) / 1e3;
    if (Object.is(rounded, -0)) return "0";
    return String(rounded);
  }
  function clampNumber(value, min, max) {
    if (!Number.isFinite(value)) return min;
    return Math.min(max, Math.max(min, value));
  }
  function pointPair(point) {
    return `${formatSvgNumber(point.x)} ${formatSvgNumber(point.y)}`;
  }
  function edgePathFromGeometry(geometry) {
    const segments = geometry.segments;
    if (segments.length === 0) {
      if (typeof geometry.path === "string" && geometry.path.trim()) return geometry.path.trim();
      return `M ${pointPair(geometry.start)} L ${pointPair(geometry.end)}`;
    }
    let path = "";
    let last = null;
    for (const segment of segments) {
      if (segment.type === "line") {
        if (!last || last.x !== segment.start.x || last.y !== segment.start.y) {
          path += `${path ? " " : ""}M ${pointPair(segment.start)}`;
        }
        path += ` L ${pointPair(segment.end)}`;
        last = segment.end;
      } else {
        if (!last || last.x !== segment.start.x || last.y !== segment.start.y) {
          path += `${path ? " " : ""}M ${pointPair(segment.start)}`;
        }
        path += ` C ${pointPair(segment.control1)}, ${pointPair(segment.control2)}, ` + pointPair(segment.end);
        last = segment.end;
      }
    }
    return path.trim();
  }
  function agendaLabelScaleForZoom(zoom) {
    if (!Number.isFinite(zoom) || zoom <= 0) return MIRKO_AGENDA_LABEL_MAX_SCALE;
    return Math.min(1 / zoom, MIRKO_AGENDA_LABEL_MAX_SCALE);
  }
  function agendaLabelTransform(group, placement, labelScale) {
    const y = placement === "bottom" ? group.y + group.height : group.y;
    const scale = Number.isFinite(labelScale) ? labelScale : 1;
    return `translate(${formatSvgNumber(group.x)}, ${formatSvgNumber(y)}) scale(${formatSvgNumber(scale)})`;
  }
  var MIRKO_MIN_ZOOM = 0.2;
  var MIRKO_MAX_ZOOM = 1.8;
  var MIRKO_ZOOM_STEP = 0.1;
  var MIRKO_WHEEL_ZOOM_FACTOR = 15e-4;
  var MIRKO_AGENDA_LABEL_MAX_SCALE = 2.2;
  function clampZoom(zoom) {
    if (!Number.isFinite(zoom)) return 1;
    return Math.min(MIRKO_MAX_ZOOM, Math.max(MIRKO_MIN_ZOOM, zoom));
  }
  function viewportSize(layoutWidth, layoutHeight, viewportWidth, viewportHeight) {
    const layoutW = isFiniteNumber(layoutWidth) && layoutWidth > 0 ? layoutWidth : 320;
    const layoutH = isFiniteNumber(layoutHeight) && layoutHeight > 0 ? layoutHeight : 180;
    return {
      width: isFiniteNumber(viewportWidth) && viewportWidth > 0 ? viewportWidth : layoutW,
      height: isFiniteNumber(viewportHeight) && viewportHeight > 0 ? viewportHeight : layoutH
    };
  }
  function clampCamera(camera, layoutWidth, layoutHeight, viewportWidth, viewportHeight) {
    const layoutW = isFiniteNumber(layoutWidth) && layoutWidth > 0 ? layoutWidth : 320;
    const layoutH = isFiniteNumber(layoutHeight) && layoutHeight > 0 ? layoutHeight : 180;
    const viewport = viewportSize(layoutWidth, layoutHeight, viewportWidth, viewportHeight);
    const zoom = clampZoom(camera.zoom);
    const viewWidth = viewport.width / zoom;
    const viewHeight = viewport.height / zoom;
    const maxX = Math.max(0, layoutW - viewWidth);
    const maxY = Math.max(0, layoutH - viewHeight);
    return {
      zoom,
      x: clampNumber(camera.x, 0, maxX),
      y: clampNumber(camera.y, 0, maxY)
    };
  }
  function cameraViewBox(camera, layoutWidth, layoutHeight, viewportWidth, viewportHeight) {
    const clamped = clampCamera(camera, layoutWidth, layoutHeight, viewportWidth, viewportHeight);
    const viewport = viewportSize(layoutWidth, layoutHeight, viewportWidth, viewportHeight);
    return {
      x: clamped.x,
      y: clamped.y,
      width: viewport.width / clamped.zoom,
      height: viewport.height / clamped.zoom
    };
  }
  function viewBoxAttribute(viewBox) {
    return [
      formatSvgNumber(viewBox.x),
      formatSvgNumber(viewBox.y),
      formatSvgNumber(viewBox.width),
      formatSvgNumber(viewBox.height)
    ].join(" ");
  }
  function panCameraByPixels(camera, deltaX, deltaY, layoutWidth, layoutHeight, viewportWidth, viewportHeight) {
    const current = clampCamera(camera, layoutWidth, layoutHeight, viewportWidth, viewportHeight);
    const dx = Number.isFinite(deltaX) ? deltaX : 0;
    const dy = Number.isFinite(deltaY) ? deltaY : 0;
    return clampCamera(
      {
        zoom: current.zoom,
        x: current.x - dx / current.zoom,
        y: current.y - dy / current.zoom
      },
      layoutWidth,
      layoutHeight,
      viewportWidth,
      viewportHeight
    );
  }
  function zoomCameraAt(camera, nextZoom, anchorX, anchorY, layoutWidth, layoutHeight, viewportWidth, viewportHeight) {
    const current = clampCamera(camera, layoutWidth, layoutHeight, viewportWidth, viewportHeight);
    const viewport = viewportSize(layoutWidth, layoutHeight, viewportWidth, viewportHeight);
    const zoom = clampZoom(nextZoom);
    const fractionX = clampNumber(anchorX / viewport.width, 0, 1);
    const fractionY = clampNumber(anchorY / viewport.height, 0, 1);
    const contentX = current.x + fractionX * (viewport.width / current.zoom);
    const contentY = current.y + fractionY * (viewport.height / current.zoom);
    return clampCamera(
      {
        zoom,
        x: contentX - fractionX * (viewport.width / zoom),
        y: contentY - fractionY * (viewport.height / zoom)
      },
      layoutWidth,
      layoutHeight,
      viewportWidth,
      viewportHeight
    );
  }
  function zoomCameraByStep(camera, direction, layoutWidth, layoutHeight, viewportWidth, viewportHeight) {
    const viewport = viewportSize(layoutWidth, layoutHeight, viewportWidth, viewportHeight);
    const current = clampCamera(camera, layoutWidth, layoutHeight, viewportWidth, viewportHeight);
    const step = direction > 0 ? 1 : direction < 0 ? -1 : 0;
    const nextZoom = clampZoom(
      Math.round((current.zoom + step * MIRKO_ZOOM_STEP) * 1e3) / 1e3
    );
    return zoomCameraAt(
      current,
      nextZoom,
      viewport.width / 2,
      viewport.height / 2,
      layoutWidth,
      layoutHeight,
      viewportWidth,
      viewportHeight
    );
  }
  function zoomCameraByWheel(camera, deltaY, deltaMode, anchorX, anchorY, layoutWidth, layoutHeight, viewportWidth, viewportHeight) {
    const current = clampCamera(camera, layoutWidth, layoutHeight, viewportWidth, viewportHeight);
    const delta = deltaMode === 1 ? deltaY * 16 : deltaY;
    const factor = Math.exp(-delta * MIRKO_WHEEL_ZOOM_FACTOR);
    const nextZoom = clampZoom(current.zoom * factor);
    return zoomCameraAt(
      current,
      nextZoom,
      anchorX,
      anchorY,
      layoutWidth,
      layoutHeight,
      viewportWidth,
      viewportHeight
    );
  }
  function parseSelection(selectedTdoc, selectedDraft) {
    const tdoc = typeof selectedTdoc === "string" ? selectedTdoc.trim() : "";
    const draftText = typeof selectedDraft === "string" ? selectedDraft.trim() : "";
    const draft = /^[1-9]\d*$/.test(draftText) ? draftText : "";
    return { tdoc, draft };
  }
  function isNodeSelected(node, selection) {
    if (node.node.node_kind === "draft" || node.flags.is_draft) {
      return selection.draft !== "" && node.node.artifact_id !== null && node.node.artifact_id !== void 0 && String(node.node.artifact_id) === selection.draft;
    }
    return selection.tdoc !== "" && node.node.tdoc_number === selection.tdoc;
  }
  function selectionForNode(node) {
    if (node.node.node_kind === "draft" && node.node.artifact_id != null) {
      return { tdoc: "", draft: String(node.node.artifact_id) };
    }
    return { tdoc: node.node.tdoc_number, draft: "" };
  }
  function updateHoveredNode(current, next) {
    const normalized = typeof next === "string" ? next.trim() : "";
    if (!normalized) return null;
    return normalized === current ? current : normalized;
  }
  function isNodeHovered(nodeId, hoveredId) {
    return hoveredId !== null && hoveredId === nodeId;
  }
  function normalizeBasePath(basePath) {
    if (typeof basePath !== "string") return "";
    const trimmed = basePath.trim();
    if (!trimmed || trimmed === "/") return "";
    const prefixed = trimmed.startsWith("/") ? trimmed : `/${trimmed}`;
    return prefixed.replace(/\/+$/, "");
  }
  function basePathFromLocation(pathname) {
    if (typeof pathname !== "string" || !pathname) return "";
    if (pathname === "/") return "";
    if (pathname.endsWith("/")) return normalizeBasePath(pathname.slice(0, -1));
    if (!pathname.includes(".")) return normalizeBasePath(pathname);
    return "";
  }
  function nodeDetailHref(node, basePath = "") {
    const prefix = normalizeBasePath(basePath);
    if (node.node_kind === "draft") {
      if (node.artifact_id != null && Number.isInteger(node.artifact_id) && node.artifact_id > 0) {
        return `${prefix}/?tab=lineage&draft=${node.artifact_id}`;
      }
      const fallback = (node.attached_to ?? "").trim() || node.tdoc_number;
      return `${prefix}/?tab=lineage&tdoc=${encodeURIComponent(fallback)}`;
    }
    return `${prefix}/?tab=lineage&tdoc=${encodeURIComponent(node.tdoc_number)}`;
  }
  function mailDetailHref(mailId, basePath = "") {
    return `${normalizeBasePath(basePath)}/?tab=mail&mail=${mailId}`;
  }
  function mailApiUrl(mailId, basePath = "") {
    return `${normalizeBasePath(basePath)}/api/v1/mail/${mailId}`;
  }
  function detailFragmentUrl(selection, viewId = "", basePath = "") {
    const params = [];
    if (selection.tdoc) {
      params.push(`tdoc=${encodeURIComponent(selection.tdoc)}`);
    } else if (selection.draft) {
      params.push(`draft=${encodeURIComponent(selection.draft)}`);
    }
    if (viewId) {
      params.push(`view=${encodeURIComponent(viewId)}`);
    }
    const query = params.length > 0 ? `?${params.join("&")}` : "";
    return `${normalizeBasePath(basePath)}/ui/detail${query}`;
  }
  function lineageViewHref(viewId, basePath = "") {
    return `${normalizeBasePath(basePath)}/?tab=lineage&view=${encodeURIComponent(viewId)}`;
  }
  function truncateLabel(value, maxChars) {
    if (!Number.isFinite(maxChars) || maxChars <= 0) return "";
    return value.length > maxChars ? value.slice(0, Math.max(0, maxChars - 1)) + "…" : value;
  }
  function statusGlyph(status, notesCount) {
    const normalized = (status ?? "").trim().toLowerCase();
    if (normalized === "support") return "✓";
    if (normalized === "object") return "✕";
    if (normalized === "clarify") return "?";
    if (normalized !== "") return "•";
    if (notesCount > 9) return "9+";
    return notesCount > 0 ? String(notesCount) : "";
  }
  function buildNodeAriaLabel(node, conflict, notification) {
    if (node.node_kind === "draft") {
      return `draft ${node.title ?? ""} for ${node.attached_to ?? ""} ${node.status ?? "unknown"}${node.is_tracked ? " tracked" : ""}${node.is_hidden ? " hidden" : ""}${conflict ? " conflict" : ""}${notification ? " notified" : ""}`;
    }
    return `${node.tdoc_number} ${node.title ?? ""} ${node.decision ?? "unknown"}${node.is_tracked ? " tracked" : ""}${node.is_provisional ? " provisional" : ""}${node.is_hidden ? " hidden" : ""}${conflict ? " conflict" : ""}${notification ? " notified" : ""}`;
  }
  function buildNodeModel(node, options = {}) {
    const raw = node.node;
    const flags = node.flags;
    const draft = node.node_kind === "draft" || flags.is_draft;
    const conflict = flags.has_conflict === true;
    const notification = flags.has_notification === true;
    const classes = [];
    const pushClass = (token) => {
      if (token && !classes.includes(token)) classes.push(token);
    };
    for (const token of node.styles.classes) pushClass(token);
    pushClass("node");
    if (node.styles.state_class) pushClass(node.styles.state_class);
    if (flags.is_tracked) pushClass("tracked");
    if (flags.is_provisional) pushClass("provisional");
    if (draft) pushClass("draft");
    if (flags.is_hidden) pushClass("manually-hidden");
    if (node.styles.tint_class) pushClass(node.styles.tint_class);
    if (conflict) pushClass("has-conflict");
    if (notification) pushClass("has-notification");
    if (options.selected) pushClass("selected");
    const title = raw.title?.trim() || "Untitled";
    const state = raw.status?.trim() || raw.decision?.trim() || "unknown";
    const badgeTitle = flags.has_status ? `${raw.node_status ?? ""} status` : `${raw.notes_count} ${raw.notes_count === 1 ? "note" : "notes"}`;
    const badgeGlyph = flags.has_badge ? statusGlyph(flags.has_status ? raw.node_status : null, raw.notes_count) : "";
    const tdocText = draft ? "DRAFT" : raw.tdoc_number;
    const preview = `${draft ? `Draft ${raw.tdoc_number.replace(/^draft:/, "")}` : raw.tdoc_number} — ${title} (${state})${raw.agenda_item ? ` · ${raw.agenda_item}` : ""}`;
    const titleText = `${raw.tdoc_number} — ${title} (${state})${raw.agenda_item ? ` · ${raw.agenda_item}` : ""}`;
    return {
      id: node.id,
      nodeKind: node.node_kind,
      tdocNumber: raw.tdoc_number,
      title,
      x: node.x,
      y: node.y,
      width: node.width,
      height: node.height,
      depth: node.depth,
      lane: node.lane,
      band: node.band,
      classes,
      selected: Boolean(options.selected),
      draft,
      tracked: flags.is_tracked,
      provisional: flags.is_provisional,
      hidden: flags.is_hidden,
      hasStatus: flags.has_status,
      hasNotes: flags.has_notes,
      hasBadge: flags.has_badge,
      hasConflict: conflict,
      hasNotification: notification,
      badgeClass: flags.has_badge ? node.styles.badge_class : "",
      badgeTitle,
      badgeGlyph,
      stateClass: node.styles.state_class,
      stateLabel: truncateLabel(state, 22),
      tdocLabel: truncateLabel(tdocText, 20),
      titleLabel: title.slice(0, 26),
      ariaLabel: buildNodeAriaLabel(raw, conflict, notification),
      titleText,
      preview,
      href: nodeDetailHref(raw, options.basePath ?? ""),
      attachmentId: raw.artifact_id ?? null,
      selection: selectionForNode(node)
    };
  }
  function buildEdgeModel(edge) {
    const classes = [];
    const pushClass = (token) => {
      if (token && !classes.includes(token)) classes.push(token);
    };
    for (const token of edge.style.classes) pushClass(token);
    pushClass("edge");
    pushClass(edge.kind);
    pushClass(edge.verified ? "verified" : "unverified");
    if (!edge.active || edge.muted) pushClass("muted");
    if (!edge.active) pushClass("inactive");
    const sourceRef = (edge.source_ref ?? "").trim();
    const state = edge.muted ? "muted" : edge.active ? "active" : "inactive";
    return {
      id: edge.id,
      key: edge.key,
      source: edge.source,
      target: edge.target,
      kind: edge.kind,
      classes,
      path: edgePathFromGeometry(edge.geometry),
      start: edge.geometry.start,
      end: edge.geometry.end,
      midpoint: edge.geometry.midpoint,
      verified: edge.verified,
      active: edge.active,
      muted: edge.muted,
      inactive: !edge.active,
      sourceRef,
      label: sourceRef,
      title: `${edge.source} → ${edge.target} (${edge.kind}, ${edge.verified ? "verified" : "unverified"}${!edge.active ? ", inactive" : ""}${edge.muted ? ", muted" : ""})${sourceRef ? ` · ${sourceRef}` : ""}`,
      state
    };
  }
  function buildAgendaGroupModels(layout, zoom) {
    const labelScale = agendaLabelScaleForZoom(zoom);
    return layout.agenda_groups.map((group) => ({
      band: group.band,
      agenda: group.agenda,
      topic: group.topic,
      x: group.x,
      y: group.y,
      width: group.width,
      height: group.height,
      laneStart: group.lane_start,
      laneEnd: group.lane_end,
      laneCount: group.lane_count,
      classes: ["agenda-group"],
      labelScale,
      topTransform: agendaLabelTransform(group, "top", labelScale),
      bottomTransform: agendaLabelTransform(group, "bottom", labelScale)
    }));
  }
  function buildAgendaBandModels(layout) {
    return layout.bands.map((band) => {
      const agenda = band.agenda.trim();
      const unnamed = agenda === "";
      return {
        band: band.band,
        agenda,
        topic: band.topic,
        y: band.y,
        height: band.height,
        laneStart: band.lane_start,
        laneEnd: band.lane_end,
        laneCount: band.lane_count,
        unnamed,
        label: unnamed ? "Unassigned" : agenda,
        classes: unnamed ? ["agenda-band", "unnamed"] : ["agenda-band"]
      };
    });
  }
  function buildMailMarkerModels(layout, expandedEdgeKey = null) {
    const markers = [];
    for (const edge of layout.edges) {
      const marker = edge.mail_marker;
      if (!marker) continue;
      const byId = /* @__PURE__ */ new Map();
      for (const mail of edge.emails) byId.set(mail.id, mail);
      if (expandedEdgeKey !== null && expandedEdgeKey === edge.key && marker.count > 1) {
        for (const expanded of marker.expanded) {
          const mail = byId.get(expanded.id);
          markers.push({
            id: `${edge.key}:${edge.id}:${expanded.id}`,
            edgeKey: edge.key,
            x: expanded.x,
            y: expanded.y,
            bulk: false,
            count: 1,
            label: expanded.label,
            mailIds: [expanded.id],
            mails: mail ? [mail] : [],
            expandedMarker: true
          });
        }
        continue;
      }
      let mails = [];
      if (marker.mail_ids.length > 0) {
        mails = marker.mail_ids.map((id) => byId.get(id)).filter((mail) => mail !== void 0);
      } else {
        mails = edge.emails.slice();
      }
      markers.push({
        id: `${edge.key}:${edge.id}`,
        edgeKey: edge.key,
        x: marker.x,
        y: marker.y,
        bulk: marker.bulk,
        count: marker.count,
        label: marker.label,
        mailIds: marker.mail_ids.slice(),
        mails,
        expandedMarker: false
      });
    }
    return markers;
  }
  function mailSubject(mail) {
    const subject = (mail.subject ?? "").trim();
    return subject || "(no subject)";
  }
  function mailFrom(mail) {
    const from = (mail.from_addr ?? "").trim();
    return from || "unknown sender";
  }
  function mailDate(mail) {
    return (mail.date_utc ?? mail.ingested_at ?? "").trim();
  }
  function buildMailPreviewModel(mails, maxItems = 4) {
    const limit = Math.max(0, Math.floor(maxItems));
    return {
      count: mails.length,
      items: mails.slice(0, limit).map((mail) => ({
        id: mail.id,
        subject: mailSubject(mail),
        from: mailFrom(mail),
        date: mailDate(mail)
      })),
      more: Math.max(0, mails.length - limit)
    };
  }
  function buildViewLinkModels(tabs, basePath = "") {
    if (!tabs) return [];
    return tabs.views.map((view) => ({
      id: view.id,
      label: view.label,
      href: lineageViewHref(view.id, basePath),
      active: view.id === tabs.activeId
    }));
  }
  function buildGraphModel(layout, options = {}) {
    const selection = options.selection ?? { tdoc: "", draft: "" };
    const zoom = options.zoom ?? 1;
    const basePath = options.basePath ?? "";
    return {
      layout,
      nodes: layout.nodes.map(
        (node) => buildNodeModel(node, {
          selected: isNodeSelected(node, selection),
          basePath
        })
      ),
      edges: layout.edges.map(buildEdgeModel),
      agendaGroups: buildAgendaGroupModels(layout, zoom),
      bands: buildAgendaBandModels(layout),
      mailMarkers: buildMailMarkerModels(layout, options.expandedEdgeKey ?? null)
    };
  }
  var SVG_NS = "http://www.w3.org/2000/svg";
  function svgElement(doc, tag, attrs = {}, text) {
    const element = doc.createElementNS(SVG_NS, tag);
    for (const [name, value] of Object.entries(attrs)) {
      if (value !== void 0) element.setAttribute(name, String(value));
    }
    if (text !== void 0) element.textContent = text;
    return element;
  }
  function htmlElement(doc, tag, className, text) {
    const element = doc.createElement(tag);
    if (className) element.className = className;
    if (text !== void 0) element.textContent = text;
    return element;
  }
  function listen(target, type, listener, disposers, options) {
    target.addEventListener(type, listener, options);
    disposers.push(() => target.removeEventListener(type, listener, options));
  }
  function closestElement(target, selector) {
    if (target === null || target === void 0) return null;
    const candidate = target;
    if (typeof candidate.closest !== "function") return null;
    return candidate.closest(selector);
  }
  function eventTarget(event) {
    return event.target ?? null;
  }
  function windowOf(doc) {
    return doc.defaultView ?? (typeof window !== "undefined" ? window : null);
  }
  function locationOf(doc) {
    const win = windowOf(doc);
    if (win?.location) return win.location;
    const maybe = doc.location;
    return maybe ?? null;
  }
  function elementSize(element, fallbackWidth, fallbackHeight) {
    const rect = typeof element.getBoundingClientRect === "function" ? element.getBoundingClientRect() : null;
    const width = rect && Number.isFinite(rect.width) && rect.width > 0 ? rect.width : element.clientWidth > 0 ? element.clientWidth : fallbackWidth;
    const height = rect && Number.isFinite(rect.height) && rect.height > 0 ? rect.height : element.clientHeight > 0 ? element.clientHeight : fallbackHeight;
    return {
      width,
      height,
      left: rect && Number.isFinite(rect.left) ? rect.left : 0,
      top: rect && Number.isFinite(rect.top) ? rect.top : 0
    };
  }
  function initMirko(doc = typeof document === "undefined" ? void 0 : document) {
    if (!doc) return () => {
    };
    const host = doc.querySelector("#lineageGraph[data-mirko-lineage]") ?? doc.querySelector("[data-mirko-lineage]");
    if (!host) return () => {
    };
    if (host.getAttribute("data-mirko-state") === "ready") return () => {
    };
    const layout = parseMirkoLayout(host.getAttribute("data-layout"));
    if (!layout) return () => {
    };
    const tabs = parseMirkoTabs(host.getAttribute("data-tabs"));
    const selection = parseSelection(
      host.getAttribute("data-selected-tdoc"),
      host.getAttribute("data-selected-draft")
    );
    const explicitBase = host.getAttribute("data-base-path");
    const basePath = explicitBase !== null && explicitBase !== void 0 ? normalizeBasePath(explicitBase) : basePathFromLocation(locationOf(doc)?.pathname ?? "");
    const disposers = [];
    let closed = false;
    const originalChildren = [];
    for (let index = 0; index < host.childNodes.length; index += 1) {
      const child = host.childNodes.item(index);
      if (child) originalChildren.push(child);
    }
    const fallback = doc.querySelector("#lineageFallback") ?? doc.querySelector("[data-mirko-lineage-fallback]");
    let hidFallback = false;
    let dialogCleanup = null;
    let previewHide = null;
    const cleanup = () => {
      if (closed) return;
      closed = true;
      previewHide?.();
      dialogCleanup?.();
      dialogCleanup = null;
      while (disposers.length > 0) {
        const dispose = disposers.pop();
        try {
          dispose?.();
        } catch {
        }
      }
      const wrapper = host.querySelector(".mirko-lineage");
      if (wrapper && wrapper.parentElement === host) {
        wrapper.remove();
      }
      while (host.firstChild) host.removeChild(host.firstChild);
      for (const child of originalChildren) {
        host.appendChild(child);
      }
      if (hidFallback && fallback) {
        fallback.hidden = false;
        fallback.removeAttribute("hidden");
      }
      host.removeAttribute("data-mirko-state");
    };
    try {
      const render = createMirkoRenderer(
        doc,
        host,
        layout,
        tabs,
        selection,
        basePath,
        disposers
      );
      previewHide = render.hidePreview;
      dialogCleanup = render.closeDialog;
      const wrapper = render.wrapper;
      while (host.firstChild) host.removeChild(host.firstChild);
      host.appendChild(wrapper);
      host.setAttribute("data-mirko-state", "ready");
      render.refresh();
      if (fallback) {
        fallback.hidden = true;
        fallback.setAttribute("hidden", "");
        hidFallback = true;
      }
      const win = windowOf(doc);
      if (win) {
        const onResize = () => render.refresh();
        listen(win, "resize", onResize, disposers);
      }
      return cleanup;
    } catch {
      while (disposers.length > 0) {
        const dispose = disposers.pop();
        try {
          dispose?.();
        } catch {
        }
      }
      return () => {
      };
    }
  }
  function createMirkoRenderer(doc, host, layout, tabs, initialSelection, basePath, disposers) {
    let selection = initialSelection;
    let camera = { zoom: 1, x: 0, y: 0 };
    let expandedEdgeKey = null;
    let hoveredNodeId = null;
    let activeDialogMarker = null;
    let activeDialogAbort = null;
    let detailAbort = null;
    let detailRequest = 0;
    const viewId = host.getAttribute("data-view-id") ?? "";
    const csrfToken = host.getAttribute("data-csrf-token") ?? doc.querySelector(".mirko-session")?.getAttribute("data-csrf-token") ?? "";
    let tabsState = tabs;
    const saveViewLabel = async (targetId, label) => {
      if (!tabsState) return;
      const trimmed = label.trim().slice(0, 80);
      if (!trimmed) return;
      const views = tabsState.views.map((view) => ({
        id: view.id,
        label: view.id === targetId ? trimmed : view.label,
        filters: view.filters
      }));
      const fetchImpl = typeof globalThis.fetch === "function" ? globalThis.fetch : null;
      if (!fetchImpl) throw new Error("fetch unavailable");
      const url = `${basePath}/api/v1/lineage-views?_csrf=${encodeURIComponent(csrfToken)}`;
      const response = await fetchImpl(url, {
        method: "PUT",
        headers: {
          "Content-Type": "application/json",
          Accept: "application/json",
          "X-CSRF-Token": csrfToken
        },
        body: JSON.stringify({
          views,
          active_id: tabsState.activeId || targetId
        })
      });
      if (!response.ok) throw new Error(`HTTP ${response.status}`);
      const updated = tabsState.views.find((view) => view.id === targetId);
      if (updated) updated.label = trimmed;
    };
    const beginViewRename = (wrapper2, anchor, viewIdToRename, currentLabel, editButton) => {
      if (wrapper2.querySelector(".mirko-view-rename")) return;
      const input = htmlElement(doc, "input", "mirko-view-rename");
      input.type = "text";
      input.value = currentLabel;
      input.maxLength = 80;
      input.setAttribute("aria-label", `Rename ${currentLabel}`);
      anchor.hidden = true;
      if (editButton) editButton.hidden = true;
      wrapper2.insertBefore(input, anchor);
      input.focus();
      input.select();
      let finished = false;
      const cleanup = () => {
        input.remove();
        anchor.hidden = false;
        if (editButton) editButton.hidden = false;
      };
      const finish = (save) => {
        if (finished) return;
        finished = true;
        const nextLabel = input.value.trim();
        if (!save || !nextLabel || nextLabel === currentLabel) {
          cleanup();
          return;
        }
        void saveViewLabel(viewIdToRename, nextLabel).then(() => {
          anchor.textContent = nextLabel;
          if (editButton) {
            editButton.setAttribute("aria-label", `Rename ${nextLabel}`);
            editButton.setAttribute("title", `Rename ${nextLabel}`);
          }
          cleanup();
        }).catch(() => {
          cleanup();
          if (typeof win?.alert === "function") {
            win.alert(`Could not rename lineage view ${currentLabel}.`);
          }
        });
      };
      input.addEventListener("keydown", (event) => {
        if (event.key === "Enter") {
          event.preventDefault();
          finish(true);
        } else if (event.key === "Escape") {
          event.preventDefault();
          finish(false);
        }
      });
      input.addEventListener("blur", () => finish(true));
    };
    const wrapper = htmlElement(doc, "div", "mirko-lineage");
    const toolbar = htmlElement(doc, "div", "mirko-toolbar");
    const counts = htmlElement(
      doc,
      "span",
      "mirko-count",
      `${layout.nodes.length} node(s) · ${layout.edges.length} edge(s)`
    );
    toolbar.appendChild(counts);
    const tabLinks = buildViewLinkModels(tabsState, basePath);
    if (tabLinks.length > 0) {
      const nav = htmlElement(doc, "nav", "mirko-view-tabs");
      nav.setAttribute("aria-label", "Lineage views");
      for (const link of tabLinks) {
        const tabWrapper = htmlElement(doc, "span", "mirko-view-tab");
        const anchor = htmlElement(doc, "a", void 0, link.label);
        anchor.setAttribute("href", link.href);
        anchor.setAttribute("data-view-id", link.id);
        if (link.active) anchor.setAttribute("aria-current", "page");
        let editButton = null;
        if (link.active) {
          editButton = htmlElement(doc, "button", "mirko-view-edit", "✎");
          editButton.setAttribute("type", "button");
          editButton.setAttribute("aria-label", `Rename ${link.label}`);
          editButton.setAttribute("title", `Rename ${link.label}`);
          editButton.addEventListener("click", (event) => {
            event.preventDefault();
            event.stopPropagation();
            const currentLabel = anchor.textContent?.trim() || link.label;
            beginViewRename(tabWrapper, anchor, link.id, currentLabel, editButton);
          });
        }
        tabWrapper.append(anchor);
        if (editButton) tabWrapper.append(editButton);
        nav.appendChild(tabWrapper);
      }
      toolbar.appendChild(nav);
    }
    const newViewTemplate = doc.querySelector("#mirkoNewViewTemplate");
    const newViewControls = newViewTemplate?.content.querySelector(".mirko-new-view");
    if (newViewControls) {
      toolbar.appendChild(newViewControls.cloneNode(true));
    }
    const zoomControls = htmlElement(doc, "span", "mirko-zoom-controls");
    const zoomOut = htmlElement(doc, "button", "btn btn-secondary btn-sm", "−");
    zoomOut.setAttribute("type", "button");
    zoomOut.setAttribute("aria-label", "Zoom out");
    const zoomLevel = htmlElement(doc, "span", "mirko-zoom-level", "100%");
    zoomLevel.setAttribute("aria-live", "polite");
    const zoomIn = htmlElement(doc, "button", "btn btn-secondary btn-sm", "+");
    zoomIn.setAttribute("type", "button");
    zoomIn.setAttribute("aria-label", "Zoom in");
    const zoomReset = htmlElement(doc, "button", "btn btn-secondary btn-sm", "Reset");
    zoomReset.setAttribute("type", "button");
    zoomReset.setAttribute("aria-label", "Reset zoom");
    zoomControls.append(zoomOut, zoomLevel, zoomIn, zoomReset);
    toolbar.appendChild(zoomControls);
    const hoverStatus = htmlElement(doc, "span", "mirko-hover-status");
    hoverStatus.setAttribute("role", "status");
    hoverStatus.setAttribute("aria-live", "polite");
    toolbar.appendChild(hoverStatus);
    wrapper.appendChild(toolbar);
    const viewport = htmlElement(doc, "div", "mirko-viewport");
    viewport.setAttribute("data-mirko-viewport", "");
    const svg = svgElement(doc, "svg", {
      class: "mirko-svg",
      role: "img",
      "aria-label": `TDoc lineage graph: ${layout.nodes.length} node(s), ${layout.edges.length} edge(s)`,
      viewBox: viewBoxAttribute(
        cameraViewBox(camera, layout.width, layout.height, layout.width, layout.height)
      ),
      preserveAspectRatio: "xMinYMin meet"
    });
    viewport.appendChild(svg);
    wrapper.appendChild(viewport);
    const previewCard = htmlElement(doc, "div", "mirko-mail-preview");
    previewCard.setAttribute("role", "tooltip");
    previewCard.setAttribute("data-mirko-mail-preview", "");
    previewCard.hidden = true;
    wrapper.appendChild(previewCard);
    const defs = svgElement(doc, "defs");
    const arrowMarker = svgElement(doc, "marker", {
      id: "mirko-edge-arrow",
      viewBox: "0 0 10 10",
      refX: "9",
      refY: "5",
      markerWidth: "6",
      markerHeight: "6",
      orient: "auto-start-reverse"
    });
    arrowMarker.appendChild(
      svgElement(doc, "path", {
        d: "M 0 0 L 10 5 L 0 10 z",
        class: "mirko-edge-arrow"
      })
    );
    defs.appendChild(arrowMarker);
    svg.appendChild(defs);
    const graphModel = buildGraphModel(layout, {
      selection,
      zoom: camera.zoom,
      expandedEdgeKey,
      basePath
    });
    const groupsLayer = svgElement(doc, "g", {
      class: "agenda-groups",
      "aria-hidden": "true"
    });
    for (const group of graphModel.agendaGroups) {
      const groupElement = svgElement(doc, "g", {
        class: group.classes.join(" "),
        "data-agenda": group.agenda,
        "data-band": String(group.band)
      });
      groupElement.appendChild(
        svgElement(doc, "rect", {
          x: formatSvgNumber(group.x),
          y: formatSvgNumber(group.y),
          width: formatSvgNumber(group.width),
          height: formatSvgNumber(group.height),
          rx: "10",
          "vector-effect": "non-scaling-stroke"
        })
      );
      for (const placement of ["top", "bottom"]) {
        const labelGroup = svgElement(doc, "g", {
          "data-mirko-agenda-label": placement,
          "data-agenda-x": formatSvgNumber(group.x),
          "data-agenda-y": formatSvgNumber(group.y),
          "data-agenda-height": formatSvgNumber(group.height),
          transform: placement === "top" ? group.topTransform : group.bottomTransform
        });
        const label = svgElement(doc, "text", {
          class: "agenda-group-label",
          x: "2",
          y: placement === "top" ? "-6" : "14"
        });
        label.textContent = group.agenda;
        if (group.topic) {
          label.appendChild(
            svgElement(doc, "tspan", {
              class: "agenda-group-topic",
              dx: "8"
            }, group.topic)
          );
        }
        labelGroup.appendChild(label);
        groupElement.appendChild(labelGroup);
      }
      groupsLayer.appendChild(groupElement);
    }
    svg.appendChild(groupsLayer);
    const edgesLayer = svgElement(doc, "g", {
      class: "edges",
      "aria-hidden": "true"
    });
    for (const edge of graphModel.edges) {
      const edgeGroup = svgElement(doc, "g", {
        class: "edge-group",
        "data-mirko-edge": edge.id
      });
      edgeGroup.appendChild(svgElement(doc, "title", {}, edge.title));
      edgeGroup.appendChild(
        svgElement(doc, "path", {
          class: edge.classes.join(" "),
          d: edge.path,
          "data-edge-id": edge.id,
          "data-source": edge.source,
          "data-target": edge.target,
          "data-kind": edge.kind,
          "data-edge-state": edge.state,
          "marker-end": "url(#mirko-edge-arrow)"
        })
      );
      edgesLayer.appendChild(edgeGroup);
    }
    svg.appendChild(edgesLayer);
    const mailLayer = svgElement(doc, "g", {
      class: "edge-mails",
      "data-mirko-mail-layer": ""
    });
    svg.appendChild(mailLayer);
    const nodesLayer = svgElement(doc, "g", { class: "nodes" });
    const nodeById = /* @__PURE__ */ new Map();
    const nodesByIdRaw = /* @__PURE__ */ new Map();
    for (const rawNode of layout.nodes) nodesByIdRaw.set(rawNode.id, rawNode);
    for (const node of graphModel.nodes) {
      nodeById.set(node.id, node);
      const nodeElement = svgElement(doc, "g", {
        class: node.classes.join(" "),
        role: "button",
        tabindex: "0",
        "aria-label": node.ariaLabel,
        "aria-current": node.selected ? "true" : void 0,
        transform: `translate(${formatSvgNumber(node.x)}, ${formatSvgNumber(node.y)})`,
        "data-mirko-node": node.id,
        "data-node-kind": node.nodeKind,
        "data-node-href": node.href
      });
      nodeElement.appendChild(
        svgElement(doc, "rect", {
          width: formatSvgNumber(node.width),
          height: formatSvgNumber(node.height),
          rx: "9"
        })
      );
      if (!node.draft) {
        nodeElement.appendChild(
          svgElement(doc, "circle", {
            cx: "18",
            cy: "18",
            r: "7",
            class: "state-bubble"
          })
        );
      }
      nodeElement.appendChild(svgElement(doc, "title", {}, node.titleText));
      nodeElement.appendChild(
        svgElement(doc, "text", {
          x: node.draft ? "12" : "32",
          y: "22",
          class: "node-id"
        }, node.tdocLabel)
      );
      if (node.tracked && !node.draft) {
        nodeElement.appendChild(
          svgElement(doc, "text", {
            x: formatSvgNumber(node.hasBadge ? node.width - 40 : node.width - 16),
            y: "23",
            class: "node-star"
          }, "★")
        );
      }
      if (node.hasBadge) {
        const badge = svgElement(doc, "g", {
          class: `node-note-badge node-badge-icon ${node.badgeClass}`.trim(),
          "data-badge": node.hasStatus ? "status" : "notes"
        });
        badge.appendChild(svgElement(doc, "title", {}, node.badgeTitle));
        badge.appendChild(
          svgElement(doc, "circle", {
            cx: formatSvgNumber(node.width - 17),
            cy: "17",
            r: "8",
            class: "node-badge-bg"
          })
        );
        badge.appendChild(
          svgElement(doc, "text", {
            x: formatSvgNumber(node.width - 17),
            y: "21",
            "text-anchor": "middle",
            class: "node-badge-glyph"
          }, node.badgeGlyph)
        );
        nodeElement.appendChild(badge);
      }
      if (node.hasConflict) {
        nodeElement.appendChild(
          svgElement(doc, "text", {
            x: formatSvgNumber(node.width - 40),
            y: "23",
            class: "node-marker node-marker-conflict",
            "aria-hidden": "true"
          }, "!")
        );
      }
      if (node.hasNotification) {
        nodeElement.appendChild(
          svgElement(doc, "circle", {
            cx: formatSvgNumber(node.width - 13),
            cy: "48",
            r: "4",
            class: "node-marker node-marker-notification",
            "aria-hidden": "true"
          })
        );
      }
      nodeElement.appendChild(
        svgElement(doc, "text", {
          x: "14",
          y: "45",
          class: "node-title"
        }, node.titleLabel)
      );
      nodeElement.appendChild(
        svgElement(doc, "text", {
          x: formatSvgNumber(node.width - 12),
          y: "58",
          class: "node-state",
          "text-anchor": "end"
        }, node.stateLabel)
      );
      nodesLayer.appendChild(nodeElement);
    }
    if (graphModel.nodes.length === 0) {
      nodesLayer.appendChild(
        svgElement(
          doc,
          "text",
          { class: "mirko-empty", x: "16", y: "32" },
          "No nodes match the current filters."
        )
      );
    }
    svg.appendChild(nodesLayer);
    let mailMarkersById = /* @__PURE__ */ new Map();
    const renderMailMarkers = () => {
      while (mailLayer.firstChild) mailLayer.removeChild(mailLayer.firstChild);
      const markers = buildMailMarkerModels(layout, expandedEdgeKey);
      mailMarkersById = /* @__PURE__ */ new Map();
      for (const marker of markers) {
        mailMarkersById.set(marker.id, marker);
        const markerElement = svgElement(doc, "g", {
          class: `edge-mail${marker.bulk ? " bulk" : ""}`,
          role: "button",
          tabindex: "0",
          "aria-label": marker.label,
          transform: `translate(${formatSvgNumber(marker.x)}, ${formatSvgNumber(marker.y)})`,
          "data-mirko-mail": marker.id,
          "data-mail-edge-key": marker.edgeKey
        });
        markerElement.appendChild(svgElement(doc, "title", {}, marker.label));
        markerElement.appendChild(
          svgElement(doc, "circle", { class: "edge-mail-bg", r: "12" })
        );
        const icon = svgElement(doc, "g", {
          class: "edge-mail-icon",
          "aria-hidden": "true"
        });
        icon.appendChild(
          svgElement(doc, "rect", {
            x: "-8",
            y: "-6",
            width: "16",
            height: "12",
            rx: "1.5",
            fill: "none",
            stroke: "currentColor",
            "stroke-width": "1.4"
          })
        );
        icon.appendChild(
          svgElement(doc, "path", {
            d: "M -8 -5 L 0 1 L 8 -5",
            fill: "none",
            stroke: "currentColor",
            "stroke-width": "1.4",
            "stroke-linecap": "round",
            "stroke-linejoin": "round"
          })
        );
        markerElement.appendChild(icon);
        if (marker.bulk) {
          const count = svgElement(doc, "g", {
            class: "edge-mail-count",
            transform: "translate(11, -11)",
            "aria-hidden": "true"
          });
          count.appendChild(svgElement(doc, "circle", { r: "7" }));
          count.appendChild(
            svgElement(doc, "text", {
              x: "0",
              y: "3",
              "text-anchor": "middle"
            }, String(marker.count))
          );
          markerElement.appendChild(count);
        }
        mailLayer.appendChild(markerElement);
      }
    };
    renderMailMarkers();
    const win = windowOf(doc);
    const nowMs = () => typeof win?.performance?.now === "function" ? win.performance.now() : Date.now();
    const requestFrame = (callback) => {
      if (typeof win?.requestAnimationFrame === "function") {
        return win.requestAnimationFrame(callback);
      }
      return setTimeout(() => callback(nowMs()), 16);
    };
    const cancelFrame = (handle) => {
      if (typeof win?.cancelAnimationFrame === "function") {
        win.cancelAnimationFrame(handle);
      } else {
        clearTimeout(handle);
      }
    };
    let refreshFrame = null;
    let stopped = false;
    const refresh = () => {
      const size = elementSize(viewport, layout.width, layout.height);
      const viewBox = cameraViewBox(camera, layout.width, layout.height, size.width, size.height);
      svg.setAttribute("viewBox", viewBoxAttribute(viewBox));
      zoomLevel.textContent = `${Math.round(camera.zoom * 100)}%`;
      const labelScale = agendaLabelScaleForZoom(camera.zoom);
      const labels = svg.querySelectorAll("[data-mirko-agenda-label]");
      for (let index = 0; index < labels.length; index += 1) {
        const label = labels.item(index);
        const placement = label.getAttribute("data-mirko-agenda-label");
        const x = Number(label.getAttribute("data-agenda-x") ?? "0");
        const y = Number(label.getAttribute("data-agenda-y") ?? "0");
        const height = Number(label.getAttribute("data-agenda-height") ?? "0");
        label.setAttribute(
          "transform",
          agendaLabelTransform(
            { x, y, height },
            placement === "bottom" ? "bottom" : "top",
            labelScale
          )
        );
      }
    };
    const scheduleRefresh = () => {
      if (stopped || refreshFrame !== null) return;
      refreshFrame = requestFrame(() => {
        refreshFrame = null;
        if (!stopped) refresh();
      });
    };
    disposers.push(() => {
      stopped = true;
      if (refreshFrame !== null) {
        cancelFrame(refreshFrame);
        refreshFrame = null;
      }
    });
    const winApis = win;
    const globalApi = globalThis;
    const ResizeObserverCtor = typeof winApis?.ResizeObserver === "function" ? winApis.ResizeObserver : typeof globalApi.ResizeObserver === "function" ? globalApi.ResizeObserver : null;
    if (ResizeObserverCtor) {
      const observer = new ResizeObserverCtor(() => scheduleRefresh());
      observer.observe(viewport);
      disposers.push(() => observer.disconnect());
    }
    const hidePreview = () => {
      previewCard.hidden = true;
      previewCard.setAttribute("hidden", "");
      while (previewCard.firstChild) previewCard.removeChild(previewCard.firstChild);
    };
    const showPreview = (marker, markerElement) => {
      while (previewCard.firstChild) previewCard.removeChild(previewCard.firstChild);
      const preview = buildMailPreviewModel(marker.mails, 4);
      if (preview.count === 0) {
        hidePreview();
        return;
      }
      if (preview.count > 1) {
        previewCard.appendChild(
          htmlElement(doc, "div", "mirko-mail-preview-count", `${preview.count} mails`)
        );
      }
      for (const item of preview.items) {
        const row = htmlElement(doc, "div", "mirko-mail-preview-item");
        row.appendChild(htmlElement(doc, "strong", void 0, item.subject));
        row.appendChild(htmlElement(doc, "span", void 0, item.from));
        previewCard.appendChild(row);
      }
      if (preview.more > 0) {
        previewCard.appendChild(
          htmlElement(doc, "div", "mirko-mail-preview-more", `+${preview.more} more`)
        );
      }
      previewCard.hidden = false;
      previewCard.removeAttribute("hidden");
      const rect = typeof markerElement.getBoundingClientRect === "function" ? markerElement.getBoundingClientRect() : null;
      const win2 = windowOf(doc);
      const innerWidth = win2?.innerWidth ?? 1280;
      const centerX = rect ? rect.left + rect.width / 2 : 170;
      const top = rect ? rect.bottom + 8 : 160;
      previewCard.style.left = `${Math.round(Math.max(170, Math.min(centerX, innerWidth - 170)))}px`;
      previewCard.style.top = `${Math.round(Math.max(8, top))}px`;
    };
    const closeDialog = () => {
      activeDialogAbort?.abort();
      activeDialogAbort = null;
      const existing = wrapper.querySelector("[data-mirko-mail-dialog]");
      if (existing) existing.remove();
      const focusBack = activeDialogMarker;
      activeDialogMarker = null;
      if (focusBack && typeof focusBack.focus === "function") {
        if (wrapper.contains(focusBack)) focusBack.focus();
      }
    };
    const openMailDialog = (mail, markerElement) => {
      closeDialog();
      const backdrop = htmlElement(doc, "div", "mirko-mail-backdrop");
      backdrop.setAttribute("data-mirko-mail-dialog", "");
      const dialog = htmlElement(doc, "section", "mirko-mail-dialog");
      dialog.setAttribute("role", "dialog");
      dialog.setAttribute("aria-modal", "true");
      dialog.setAttribute("aria-label", `Mail: ${mailSubject(mail)}`);
      const header = htmlElement(doc, "header", "mirko-mail-dialog-header");
      const titleWrap = htmlElement(doc, "div");
      titleWrap.appendChild(htmlElement(doc, "h2", void 0, mailSubject(mail)));
      titleWrap.appendChild(
        htmlElement(
          doc,
          "p",
          void 0,
          `${mailFrom(mail)}${mail.date_utc ? ` · ${mail.date_utc}` : ""}`
        )
      );
      const closeButton = htmlElement(doc, "button", "btn btn-secondary btn-sm", "Close");
      closeButton.setAttribute("type", "button");
      header.append(titleWrap, closeButton);
      dialog.appendChild(header);
      const actions = htmlElement(doc, "p", "mirko-mail-dialog-links");
      const openLink = htmlElement(doc, "a", void 0, "Open in mail viewer");
      openLink.setAttribute("href", mailDetailHref(mail.id, basePath));
      actions.appendChild(openLink);
      dialog.appendChild(actions);
      const bodyContainer = htmlElement(
        doc,
        "div",
        "mirko-mail-dialog-body"
      );
      const loading = htmlElement(doc, "p", "muted", "Loading mail body…");
      bodyContainer.appendChild(loading);
      dialog.appendChild(bodyContainer);
      backdrop.appendChild(dialog);
      const onBackdropDown = (event) => {
        if (event.target === backdrop) closeDialog();
      };
      backdrop.addEventListener("mousedown", onBackdropDown);
      closeButton.addEventListener("click", () => closeDialog());
      backdrop.addEventListener("keydown", (event) => {
        if (event.key === "Escape") {
          event.preventDefault();
          closeDialog();
        }
      });
      activeDialogMarker = markerElement;
      wrapper.appendChild(backdrop);
      closeButton.focus?.();
      const fetchImpl = typeof globalThis.fetch === "function" ? globalThis.fetch : null;
      if (fetchImpl) {
        const abort = typeof AbortController !== "undefined" ? new AbortController() : null;
        activeDialogAbort = abort;
        void fetchImpl(mailApiUrl(mail.id, basePath), {
          headers: { Accept: "application/json" },
          signal: abort?.signal
        }).then(async (response) => {
          if (!response.ok) throw new Error(`HTTP ${response.status}`);
          const data = await response.json();
          if (activeDialogAbort !== abort) return;
          const body = isRecord(data) && typeof data.body === "string" ? data.body : "";
          loading.remove();
          const pre = htmlElement(
            doc,
            "pre",
            "mirko-mail-body",
            body.trim() ? body : "No plain-text body available."
          );
          bodyContainer.appendChild(pre);
        }).catch(() => {
          if (activeDialogAbort !== abort) return;
          loading.textContent = "Could not load mail body. Use the mail viewer link above.";
        });
      } else {
        loading.textContent = "Mail body unavailable in this view. Use the mail viewer link above.";
      }
    };
    const setNodeSelectionVisual = (nodeElement) => {
      const previous = svg.querySelectorAll(".node.selected");
      for (let index = 0; index < previous.length; index += 1) {
        const element = previous.item(index);
        if (element !== nodeElement) {
          element.classList.remove("selected");
          element.removeAttribute("aria-current");
        }
      }
      if (nodeElement && nodeElement.classList) {
        nodeElement.classList.add("selected");
        nodeElement.setAttribute("aria-current", "true");
      }
    };
    const bindDetailConfirmForms = (panel) => {
      const forms = panel.querySelectorAll("form[data-confirm]");
      for (let index = 0; index < forms.length; index += 1) {
        const form = forms.item(index);
        if (form.dataset.mirkoConfirmBound === "1") continue;
        form.dataset.mirkoConfirmBound = "1";
        form.addEventListener("submit", (event) => {
          const raw = (form.getAttribute("data-confirm") ?? "").trim();
          const message = raw === "" || raw === "true" ? "Are you sure you want to continue?" : raw;
          const confirmFn = win?.confirm;
          if (typeof confirmFn === "function" && !confirmFn.call(win, message)) {
            event.preventDefault();
            event.stopPropagation();
          }
        });
      }
    };
    const removeDetailPanel = () => {
      const workspace = doc.querySelector(".mirko-workspace");
      if (!workspace) return;
      const existing = workspace.querySelector(".detail-panel");
      if (existing) existing.remove();
      workspace.classList.remove("has-detail");
      scheduleRefresh();
    };
    const navigateTo = (href) => {
      const location = locationOf(doc);
      if (!location) return;
      if (typeof location.assign === "function") location.assign(href);
      else location.href = href;
    };
    const loadDetailPanel = (nextSelection, href, options) => {
      const fetchImpl = typeof globalThis.fetch === "function" ? globalThis.fetch : null;
      if (!fetchImpl) {
        navigateTo(href);
        return;
      }
      detailAbort?.abort();
      const abort = typeof AbortController !== "undefined" ? new AbortController() : null;
      detailAbort = abort;
      const requestId = ++detailRequest;
      const url = detailFragmentUrl(nextSelection, viewId, basePath);
      void fetchImpl(url, {
        headers: { Accept: "text/html" },
        signal: abort?.signal
      }).then(async (response) => {
        if (!response.ok) throw new Error(`HTTP ${response.status}`);
        const html = await response.text();
        if (requestId !== detailRequest) return;
        const holder = doc.createElement("template");
        holder.innerHTML = html;
        const panel = holder.content.querySelector(".detail-panel");
        const workspace = doc.querySelector(".mirko-workspace");
        if (!panel) throw new Error("detail fragment missing panel");
        if (!workspace) throw new Error("workspace missing");
        bindDetailConfirmForms(panel);
        const existing = workspace.querySelector(".detail-panel");
        if (existing) {
          existing.replaceWith(panel);
        } else {
          workspace.appendChild(panel);
          workspace.classList.add("has-detail");
        }
        scheduleRefresh();
        requestFrame(() => refresh());
        const location = locationOf(doc);
        if (options.pushHistory && location) {
          const history = win?.history;
          if (history && typeof history.pushState === "function") {
            try {
              history.pushState({ mirkoDetail: true }, "", href);
            } catch {
            }
          } else if (typeof location.assign === "function") {
            location.assign(href);
          }
        }
      }).catch(() => {
        if (requestId !== detailRequest) return;
        navigateTo(href);
      });
    };
    const activateNode = (nodeElement) => {
      const id = nodeElement.getAttribute("data-mirko-node");
      if (!id) return;
      const model = nodeById.get(id);
      if (!model) return;
      selection = model.selection;
      host.setAttribute("data-selected-tdoc", selection.tdoc);
      host.setAttribute("data-selected-draft", selection.draft);
      setNodeSelectionVisual(nodeElement);
      loadDetailPanel(selection, model.href, { pushHistory: true });
    };
    const onPopState = () => {
      const location = locationOf(doc);
      if (!location) return;
      const rawSearch = location.search.startsWith("?") ? location.search.slice(1) : location.search;
      const params = /* @__PURE__ */ new Map();
      for (const pair of rawSearch.split("&")) {
        if (!pair) continue;
        const parts = pair.split("=");
        const key = parts[0] ?? "";
        const value = parts[1] ?? "";
        try {
          params.set(decodeURIComponent(key), decodeURIComponent(value.replace(/\+/g, " ")));
        } catch {
        }
      }
      const tab = params.get("tab") ?? "";
      if (tab !== "" && tab !== "lineage") {
        win?.location?.reload();
        return;
      }
      const nextSelection = parseSelection(params.get("tdoc") ?? "", params.get("draft") ?? "");
      selection = nextSelection;
      host.setAttribute("data-selected-tdoc", selection.tdoc);
      host.setAttribute("data-selected-draft", selection.draft);
      if (!selection.tdoc && !selection.draft) {
        detailRequest += 1;
        detailAbort?.abort();
        detailAbort = null;
        removeDetailPanel();
        setNodeSelectionVisual(null);
        return;
      }
      let matchedElement = null;
      for (const node of Array.from(svg.querySelectorAll("[data-mirko-node]"))) {
        const model = nodeById.get(node.getAttribute("data-mirko-node") ?? "");
        if (model && model.selection.tdoc === selection.tdoc && model.selection.draft === selection.draft) {
          matchedElement = node;
          break;
        }
      }
      setNodeSelectionVisual(matchedElement);
      const href = `${location.pathname}${location.search}`;
      loadDetailPanel(selection, href, { pushHistory: false });
    };
    if (win) {
      listen(win, "popstate", onPopState, disposers);
    }
    disposers.push(() => {
      detailRequest += 1;
      detailAbort?.abort();
      detailAbort = null;
    });
    const activateMail = (markerElement) => {
      const id = markerElement.getAttribute("data-mirko-mail") ?? "";
      const marker = mailMarkersById.get(id);
      if (!marker) return;
      hidePreview();
      if (marker.bulk) {
        expandedEdgeKey = expandedEdgeKey === marker.edgeKey ? null : marker.edgeKey;
        renderMailMarkers();
        return;
      }
      const mail = marker.mails[0];
      if (mail) openMailDialog(mail, markerElement);
    };
    const onClick = (event) => {
      const target = eventTarget(event);
      const marker = closestElement(target, "[data-mirko-mail]");
      if (marker && svg.contains(marker)) {
        event.preventDefault();
        event.stopPropagation();
        activateMail(marker);
        return;
      }
      const node = closestElement(target, "[data-mirko-node]");
      if (node && svg.contains(node)) {
        event.preventDefault();
        activateNode(node);
      }
    };
    listen(wrapper, "click", onClick, disposers);
    const onKeyDown = (event) => {
      const keyEvent = event;
      if (keyEvent.key === "Escape") {
        if (wrapper.querySelector("[data-mirko-mail-dialog]")) {
          keyEvent.preventDefault();
          closeDialog();
          return;
        }
        hidePreview();
        return;
      }
      if (keyEvent.key !== "Enter" && keyEvent.key !== " ") return;
      const target = eventTarget(event);
      const marker = closestElement(target, "[data-mirko-mail]");
      if (marker && svg.contains(marker)) {
        keyEvent.preventDefault();
        keyEvent.stopPropagation();
        activateMail(marker);
        return;
      }
      const node = closestElement(target, "[data-mirko-node]");
      if (node && svg.contains(node)) {
        keyEvent.preventDefault();
        activateNode(node);
      }
    };
    listen(wrapper, "keydown", onKeyDown, disposers);
    const markerFromTarget = (target) => {
      const marker = closestElement(target, "[data-mirko-mail]");
      return marker && svg.contains(marker) ? marker : null;
    };
    const onPointerOver = (event) => {
      const marker = markerFromTarget(eventTarget(event));
      if (marker) {
        const model = mailMarkersById.get(marker.getAttribute("data-mirko-mail") ?? "");
        if (model) showPreview(model, marker);
        return;
      }
      const node = closestElement(eventTarget(event), "[data-mirko-node]");
      if (node && svg.contains(node)) {
        const model = nodeById.get(node.getAttribute("data-mirko-node") ?? "");
        if (model) {
          hoveredNodeId = updateHoveredNode(hoveredNodeId, model.id);
          hoverStatus.textContent = model.preview;
        }
      }
    };
    const onPointerOut = (event) => {
      const related = event.relatedTarget ?? null;
      const marker = markerFromTarget(eventTarget(event));
      if (marker) {
        if (!related || !marker.contains(related)) hidePreview();
        return;
      }
      const node = closestElement(eventTarget(event), "[data-mirko-node]");
      if (node) {
        if (related && node.contains(related)) return;
        hoveredNodeId = updateHoveredNode(hoveredNodeId, null);
        hoverStatus.textContent = "";
      }
    };
    const onFocusIn = (event) => {
      const marker = markerFromTarget(eventTarget(event));
      if (marker) {
        const model = mailMarkersById.get(marker.getAttribute("data-mirko-mail") ?? "");
        if (model) showPreview(model, marker);
        return;
      }
      const node = closestElement(eventTarget(event), "[data-mirko-node]");
      if (node && svg.contains(node)) {
        const model = nodeById.get(node.getAttribute("data-mirko-node") ?? "");
        if (model) {
          hoveredNodeId = updateHoveredNode(hoveredNodeId, model.id);
          hoverStatus.textContent = model.preview;
        }
      }
    };
    const onFocusOut = (event) => {
      const related = event.relatedTarget ?? null;
      const marker = markerFromTarget(eventTarget(event));
      if (marker) {
        if (!related || !marker.contains(related)) hidePreview();
        return;
      }
      const node = closestElement(eventTarget(event), "[data-mirko-node]");
      if (node) {
        if (related && node.contains(related)) return;
        hoveredNodeId = updateHoveredNode(hoveredNodeId, null);
        hoverStatus.textContent = "";
      }
    };
    listen(wrapper, "pointerover", onPointerOver, disposers);
    listen(wrapper, "pointerout", onPointerOut, disposers);
    listen(wrapper, "focusin", onFocusIn, disposers);
    listen(wrapper, "focusout", onFocusOut, disposers);
    const runZoomStep = (direction) => {
      stopFling();
      const size = elementSize(viewport, layout.width, layout.height);
      camera = zoomCameraByStep(
        camera,
        direction,
        layout.width,
        layout.height,
        size.width,
        size.height
      );
      refresh();
    };
    listen(zoomOut, "click", () => runZoomStep(-1), disposers);
    listen(zoomIn, "click", () => runZoomStep(1), disposers);
    listen(
      zoomReset,
      "click",
      () => {
        stopFling();
        camera = { zoom: 1, x: 0, y: 0 };
        refresh();
      },
      disposers
    );
    const onWheel = (event) => {
      const wheel = event;
      const size = elementSize(viewport, layout.width, layout.height);
      if (wheel.ctrlKey || wheel.metaKey) {
        wheel.preventDefault();
        stopFling();
        camera = zoomCameraByWheel(
          camera,
          wheel.deltaY,
          wheel.deltaMode ?? 0,
          wheel.clientX - size.left,
          wheel.clientY - size.top,
          layout.width,
          layout.height,
          size.width,
          size.height
        );
        scheduleRefresh();
        return;
      }
      wheel.preventDefault();
      stopFling();
      const unit = wheel.deltaMode === 1 ? 16 : wheel.deltaMode === 2 ? size.height : 1;
      let dx = (wheel.deltaX ?? 0) * unit;
      let dy = (wheel.deltaY ?? 0) * unit;
      if (wheel.shiftKey && dx === 0) {
        dx = dy;
        dy = 0;
      }
      if (dx === 0 && dy === 0) return;
      camera = panCameraByPixels(
        camera,
        -dx,
        -dy,
        layout.width,
        layout.height,
        size.width,
        size.height
      );
      scheduleRefresh();
    };
    listen(viewport, "wheel", onWheel, disposers, { passive: false });
    let drag = null;
    let fling = null;
    const stopFling = () => {
      if (fling) {
        cancelFrame(fling.frame);
        fling = null;
      }
    };
    disposers.push(stopFling);
    const startFling = (samples) => {
      const now = nowMs();
      const recent = samples.filter((sample) => now - sample.time <= 120);
      if (recent.length < 2) return;
      const first = recent[0];
      const last = recent[recent.length - 1];
      if (!first || !last) return;
      const elapsed = last.time - first.time;
      if (elapsed <= 0) return;
      const vx = (last.x - first.x) / elapsed * 0.9;
      const vy = (last.y - first.y) / elapsed * 0.9;
      if (Math.hypot(vx, vy) < 0.15) return;
      const state = { frame: 0, vx, vy, last: now };
      fling = state;
      const step = (time) => {
        if (fling !== state || stopped) return;
        const dt = Math.min(Math.max(time - state.last, 0), 50);
        state.last = time;
        const size = elementSize(viewport, layout.width, layout.height);
        const previous = camera;
        camera = panCameraByPixels(
          camera,
          state.vx * dt,
          state.vy * dt,
          layout.width,
          layout.height,
          size.width,
          size.height
        );
        if (previous.x === camera.x && previous.y === camera.y) {
          stopFling();
          refresh();
          return;
        }
        refresh();
        const decay = Math.pow(0.94, dt / 16.67);
        state.vx *= decay;
        state.vy *= decay;
        if (Math.hypot(state.vx, state.vy) < 0.02) {
          fling = null;
          return;
        }
        state.frame = requestFrame(step);
      };
      state.frame = requestFrame(step);
    };
    const onPointerDown = (event) => {
      const pointer = event;
      if (pointer.button !== void 0 && pointer.button !== 0) return;
      const target = eventTarget(event);
      if (closestElement(target, "[data-mirko-node], [data-mirko-mail], button, a")) {
        return;
      }
      stopFling();
      drag = {
        pointerId: pointer.pointerId,
        startX: pointer.clientX,
        startY: pointer.clientY,
        camera,
        moved: false,
        samples: [{ time: nowMs(), x: pointer.clientX, y: pointer.clientY }]
      };
      if (typeof viewport.setPointerCapture === "function") {
        try {
          viewport.setPointerCapture(pointer.pointerId);
        } catch {
        }
      }
    };
    const onPointerMove = (event) => {
      if (!drag) return;
      const pointer = event;
      if (pointer.pointerId !== drag.pointerId) return;
      const dx = pointer.clientX - drag.startX;
      const dy = pointer.clientY - drag.startY;
      if (!drag.moved && Math.hypot(dx, dy) <= 3) return;
      drag.moved = true;
      viewport.classList.add("panning");
      const size = elementSize(viewport, layout.width, layout.height);
      camera = panCameraByPixels(
        drag.camera,
        dx,
        dy,
        layout.width,
        layout.height,
        size.width,
        size.height
      );
      const now = nowMs();
      drag.samples.push({ time: now, x: pointer.clientX, y: pointer.clientY });
      drag.samples = drag.samples.filter((sample) => now - sample.time <= 120);
      scheduleRefresh();
    };
    const endPan = (event) => {
      if (!drag) return;
      const pointer = event;
      if (pointer.pointerId !== drag.pointerId) return;
      const moved = drag.moved;
      const samples = drag.samples;
      drag = null;
      viewport.classList.remove("panning");
      if (typeof viewport.releasePointerCapture === "function") {
        try {
          viewport.releasePointerCapture(pointer.pointerId);
        } catch {
        }
      }
      if (moved) {
        startFling(samples);
        event.preventDefault();
      }
    };
    listen(viewport, "pointerdown", onPointerDown, disposers);
    listen(viewport, "pointermove", onPointerMove, disposers);
    listen(viewport, "pointerup", endPan, disposers);
    listen(viewport, "pointercancel", endPan, disposers);
    return {
      wrapper,
      refresh,
      hidePreview,
      closeDialog
    };
  }
  function initMirkoFilterMenus(doc = typeof document === "undefined" ? void 0 : document) {
    if (!doc) return () => {
    };
    const menus = Array.from(doc.querySelectorAll("[data-filter-menu]"));
    if (menus.length === 0) return () => {
    };
    const cleanups = [];
    const listenMenu = (target, type, listener) => {
      target.addEventListener(type, listener);
      cleanups.push(() => target.removeEventListener(type, listener));
    };
    const updateCount = (menu) => {
      const label = menu.getAttribute("data-filter-label") ?? "";
      const summary = menu.querySelector("[data-filter-summary]");
      const countBadge = menu.querySelector("[data-filter-count]");
      const checked = menu.querySelectorAll(
        'input[type="checkbox"]:checked'
      ).length;
      if (summary && label) {
        summary.textContent = checked > 0 ? `${label} (${checked})` : label;
      }
      if (countBadge) {
        countBadge.textContent = checked > 0 ? String(checked) : "";
        countBadge.hidden = checked === 0;
      }
    };
    for (const menu of menus) {
      updateCount(menu);
      const search = menu.querySelector("[data-filter-search]");
      if (search) {
        listenMenu(search, "input", () => {
          const query = search.value.trim().toLowerCase();
          const options = menu.querySelectorAll("[data-filter-option]");
          let visible = 0;
          for (let index = 0; index < options.length; index += 1) {
            const option = options.item(index);
            if (!option) continue;
            const text = (option.getAttribute("data-filter-text") ?? option.textContent ?? "").toLowerCase();
            const show = query === "" || text.includes(query);
            option.hidden = !show;
            if (show) visible += 1;
          }
          const empty = menu.querySelector("[data-filter-empty]");
          if (empty) empty.hidden = visible > 0 || options.length === 0;
        });
        listenMenu(search, "keydown", (event) => {
          if (event.key === "Enter") {
            event.preventDefault();
          }
        });
      }
      listenMenu(menu, "change", () => updateCount(menu));
      listenMenu(menu, "toggle", () => {
        if (menu.open !== true) return;
        for (const other of menus) {
          if (other !== menu && other.open) {
            other.open = false;
          }
        }
      });
    }
    const onPointerDown = (event) => {
      const target = event.target;
      if (target?.closest?.("[data-filter-menu]")) return;
      for (const menu of menus) {
        if (menu.open) {
          menu.open = false;
        }
      }
    };
    listenMenu(doc, "pointerdown", onPointerDown);
    return () => {
      while (cleanups.length > 0) {
        const cleanup = cleanups.pop();
        try {
          cleanup?.();
        } catch {
        }
      }
    };
  }
  function readBrowserStorage(win, key) {
    try {
      return win?.localStorage?.getItem(key) ?? null;
    } catch {
      return null;
    }
  }
  function writeBrowserStorage(win, key, value) {
    try {
      win?.localStorage?.setItem(key, value);
    } catch {
    }
  }
  function initMirkoTabBadges(doc = typeof document === "undefined" ? void 0 : document) {
    if (!doc) return () => {
    };
    const logLink = doc.querySelector('[data-tab="log"]');
    if (!logLink) return () => {
    };
    const win = windowOf(doc);
    const session = doc.querySelector(".mirko-session");
    const meetingKey = session?.getAttribute("data-meeting-id") || locationOf(doc)?.pathname || "session";
    const key = `mirko.log.seen.${meetingKey}`;
    const count = Number.parseInt(logLink.getAttribute("data-count") ?? "", 10);
    if (!Number.isFinite(count)) return () => {
    };
    const badge = logLink.querySelector('[data-tab-count="log"]');
    if (logLink.getAttribute("aria-current") === "page") {
      writeBrowserStorage(win, key, String(count));
      if (badge) badge.remove();
      return () => {
      };
    }
    const seen = Number.parseInt(readBrowserStorage(win, key) ?? "", 10);
    if (badge && Number.isFinite(seen) && seen >= count) {
      badge.remove();
    }
    return () => {
    };
  }
  function initMirkoNotifications(doc = typeof document === "undefined" ? void 0 : document) {
    if (!doc) return () => {
    };
    const win = windowOf(doc);
    if (!win) return () => {
    };
    const session = doc.querySelector(".mirko-session");
    const settings = doc.querySelector("[data-mirko-notifications-settings]");
    const toggle = settings?.querySelector("[data-mirko-notifications-toggle]") ?? null;
    const testButton = settings?.querySelector("[data-mirko-notifications-test]") ?? null;
    const status = settings?.querySelector("[data-mirko-notifications-status]") ?? null;
    const winNotificationApi = win;
    const globalNotificationApi = globalThis;
    const NotificationCtor = typeof winNotificationApi.Notification === "function" ? winNotificationApi.Notification : typeof globalNotificationApi.Notification === "function" ? globalNotificationApi.Notification : null;
    const supported = NotificationCtor !== null;
    const enabledKey = "mirko.notifications.enabled";
    const meetingKey = session?.getAttribute("data-meeting-id") || locationOf(doc)?.pathname || "session";
    const announcedKey = `mirko.notifications.seen.${meetingKey}`;
    const meetingTitle = session?.getAttribute("data-meeting-title") || "Mirko";
    const basePath = normalizeBasePath(session?.getAttribute("data-base-path") ?? "") || basePathFromLocation(locationOf(doc)?.pathname ?? "");
    const isEnabled = () => readBrowserStorage(win, enabledKey) === "1";
    const setEnabled = (value) => writeBrowserStorage(win, enabledKey, value ? "1" : "0");
    const permission = () => supported && NotificationCtor ? NotificationCtor.permission : "unsupported";
    const updateSettingsUi = (message) => {
      const perm = permission();
      if (toggle) {
        toggle.disabled = !supported;
        toggle.checked = supported && isEnabled() && perm === "granted";
      }
      if (!status) return;
      if (message) {
        status.textContent = message;
        return;
      }
      if (!supported) {
        status.textContent = "Desktop notifications are not supported in this browser (a secure context is required).";
      } else if (perm === "denied") {
        status.textContent = "Desktop notifications are blocked by browser settings for this site.";
      } else if (perm === "default") {
        status.textContent = "Browser notification permission has not been requested yet. Enable notifications or send a test.";
      } else if (isEnabled()) {
        status.textContent = "Desktop notifications are enabled for this browser.";
      } else {
        status.textContent = "Browser permission is granted, but desktop notifications are turned off.";
      }
    };
    const readAnnounced = () => {
      const raw = readBrowserStorage(win, announcedKey);
      if (!raw) return /* @__PURE__ */ new Set();
      try {
        const parsed = JSON.parse(raw);
        if (!Array.isArray(parsed)) return /* @__PURE__ */ new Set();
        return new Set(parsed.filter((item) => typeof item === "string"));
      } catch {
        return /* @__PURE__ */ new Set();
      }
    };
    const writeAnnounced = (refs) => {
      writeBrowserStorage(win, announcedKey, JSON.stringify([...refs].slice(-200)));
    };
    let stopped = false;
    let pollAbort = null;
    let pollInterval = null;
    const pollNotifications = async () => {
      if (stopped || !supported || !NotificationCtor) return;
      if (!isEnabled() || NotificationCtor.permission !== "granted") return;
      const fetchImpl = typeof globalThis.fetch === "function" ? globalThis.fetch : null;
      if (!fetchImpl) return;
      pollAbort?.abort();
      const abort = typeof AbortController !== "undefined" ? new AbortController() : null;
      pollAbort = abort;
      try {
        const response = await fetchImpl(
          `${basePath}/api/v1/notifications?only_unseen=true&limit=50`,
          {
            headers: { Accept: "application/json" },
            signal: abort?.signal
          }
        );
        if (!response.ok || stopped) return;
        const data = await response.json();
        if (!Array.isArray(data) || stopped) return;
        const hadBaseline = readBrowserStorage(win, announcedKey) !== null;
        const announced = readAnnounced();
        let changed = !hadBaseline;
        for (const item of data) {
          if (!isRecord(item)) continue;
          const ref = typeof item.ref === "string" ? item.ref : typeof item.reference === "string" ? item.reference : "";
          if (!ref || announced.has(ref)) continue;
          announced.add(ref);
          changed = true;
          if (!hadBaseline || item.seen === true) continue;
          const title = typeof item.title === "string" && item.title.trim() ? item.title.trim() : "Mirko notification";
          const detail = typeof item.detail === "string" ? item.detail : Array.isArray(item.tdocs) ? item.tdocs.filter((tdoc) => typeof tdoc === "string").join(", ") : "";
          try {
            doc.dispatchEvent(
              new CustomEvent("mirko:notification", {
                detail: { ref, kind: item.kind },
                bubbles: true
              })
            );
          } catch {
          }
          try {
            const notification = new NotificationCtor(title, {
              body: detail,
              tag: `mirko-${ref}`
            });
            const mailMatch = /^mail-(\d+)$/.exec(ref);
            const targetHref = mailMatch && mailMatch[1] ? mailDetailHref(Number(mailMatch[1]), basePath) : "";
            notification.onclick = () => {
              win.focus();
              if (targetHref) {
                const location = locationOf(doc);
                if (location) {
                  if (typeof location.assign === "function") location.assign(targetHref);
                  else location.href = targetHref;
                }
              }
              notification.close();
            };
          } catch {
          }
        }
        if (changed) writeAnnounced(announced);
      } catch {
      }
    };
    const requestPermission = async () => {
      if (!supported || !NotificationCtor) return "unsupported";
      if (NotificationCtor.permission !== "default") {
        return NotificationCtor.permission;
      }
      try {
        return await NotificationCtor.requestPermission();
      } catch {
        return NotificationCtor.permission;
      }
    };
    const cleanups = [];
    if (toggle) {
      const listener = () => {
        if (!toggle.checked) {
          setEnabled(false);
          updateSettingsUi();
          return;
        }
        void requestPermission().then((result) => {
          if (result === "granted") {
            setEnabled(true);
            updateSettingsUi();
            void pollNotifications();
          } else {
            setEnabled(false);
            updateSettingsUi();
          }
        });
      };
      toggle.addEventListener("change", listener);
      cleanups.push(() => toggle.removeEventListener("change", listener));
    }
    if (testButton) {
      const listener = () => {
        void requestPermission().then((result) => {
          if (result !== "granted" || !NotificationCtor) {
            updateSettingsUi();
            return;
          }
          try {
            new NotificationCtor("Mirko test notification", {
              body: `Desktop notifications are working for ${meetingTitle}.`,
              tag: "mirko-test"
            });
            updateSettingsUi("Test notification sent.");
          } catch {
            updateSettingsUi("Could not create a desktop notification.");
          }
        });
      };
      testButton.addEventListener("click", listener);
      cleanups.push(() => testButton.removeEventListener("click", listener));
    }
    if (settings) updateSettingsUi();
    if (supported && typeof win.setInterval === "function") {
      pollInterval = win.setInterval(() => void pollNotifications(), 3e4);
      void pollNotifications();
    }
    return () => {
      stopped = true;
      if (pollInterval !== null && typeof win.clearInterval === "function") {
        win.clearInterval(pollInterval);
      }
      pollAbort?.abort();
      pollAbort = null;
      while (cleanups.length > 0) cleanups.pop()?.();
    };
  }
  function initMirkoViewSwitcher(doc = typeof document === "undefined" ? void 0 : document, remount = () => {
  }) {
    if (!doc) return () => {
    };
    const win = windowOf(doc);
    let requestSeq = 0;
    let abortController = null;
    const navigateTo = (href) => {
      const location = locationOf(doc);
      if (!location) return;
      if (typeof location.assign === "function") location.assign(href);
      else location.href = href;
    };
    const basePathFor = () => {
      const session = doc.querySelector(".mirko-session");
      return normalizeBasePath(session?.getAttribute("data-base-path") ?? "") || basePathFromLocation(locationOf(doc)?.pathname ?? "");
    };
    const loadView = (viewId, href, selection, pushHistory) => {
      const fetchImpl = typeof globalThis.fetch === "function" ? globalThis.fetch : null;
      if (!fetchImpl) {
        navigateTo(href);
        return;
      }
      abortController?.abort();
      const abort = typeof AbortController !== "undefined" ? new AbortController() : null;
      abortController = abort;
      const requestId = ++requestSeq;
      let url = `${basePathFor()}/ui/lineage?view=${encodeURIComponent(viewId)}`;
      if (selection.tdoc) {
        url += `&tdoc=${encodeURIComponent(selection.tdoc)}`;
      } else if (selection.draft) {
        url += `&draft=${encodeURIComponent(selection.draft)}`;
      }
      void fetchImpl(url, {
        headers: { Accept: "text/html" },
        signal: abort?.signal
      }).then(async (response) => {
        if (!response.ok) throw new Error(`HTTP ${response.status}`);
        const html = await response.text();
        if (requestId !== requestSeq) return;
        const holder = doc.createElement("template");
        holder.innerHTML = html;
        const fresh = holder.content.querySelector(".mirko-lineage-card");
        const current = doc.querySelector(".mirko-lineage-card");
        if (!fresh || !current) throw new Error("lineage fragment missing card");
        current.replaceWith(fresh);
        remount();
        if (pushHistory) {
          const history = win?.history;
          if (history && typeof history.pushState === "function") {
            try {
              history.pushState({ mirkoView: viewId }, "", href);
            } catch {
            }
          }
        }
      }).catch(() => {
        if (requestId !== requestSeq) return;
        navigateTo(href);
      });
    };
    const parseLocation = () => {
      const location = locationOf(doc);
      const search = location?.search ?? "";
      const raw = search.startsWith("?") ? search.slice(1) : search;
      const params = /* @__PURE__ */ new Map();
      for (const pair of raw.split("&")) {
        if (!pair) continue;
        const parts = pair.split("=");
        const key = parts[0] ?? "";
        const value = parts[1] ?? "";
        try {
          params.set(decodeURIComponent(key), decodeURIComponent(value.replace(/\+/g, " ")));
        } catch {
        }
      }
      return {
        view: params.get("view") ?? "",
        selection: parseSelection(params.get("tdoc") ?? "", params.get("draft") ?? ""),
        href: `${location?.pathname ?? "/"}${search}`
      };
    };
    const onClick = (event) => {
      const link = closestElement(
        eventTarget(event),
        ".mirko-view-tabs a[data-view-id]"
      );
      if (!link) return;
      event.preventDefault();
      if (link.getAttribute("aria-current") === "page") return;
      const viewId = link.getAttribute("data-view-id") ?? "";
      if (!viewId) return;
      const host = doc.querySelector("#lineageGraph[data-mirko-lineage]");
      const selection = parseSelection(
        host?.getAttribute("data-selected-tdoc") ?? "",
        host?.getAttribute("data-selected-draft") ?? ""
      );
      let href = link.getAttribute("href") ?? "";
      if (selection.tdoc) {
        href += `${href.includes("?") ? "&" : "?"}tdoc=${encodeURIComponent(selection.tdoc)}`;
      } else if (selection.draft) {
        href += `${href.includes("?") ? "&" : "?"}draft=${encodeURIComponent(selection.draft)}`;
      }
      loadView(viewId, href, selection, true);
    };
    const onPopState = () => {
      const current = doc.querySelector("#lineageGraph[data-mirko-lineage]")?.getAttribute("data-view-id") ?? "";
      const parsed = parseLocation();
      if (!parsed.view || parsed.view === current) return;
      loadView(parsed.view, parsed.href, parsed.selection, false);
    };
    doc.addEventListener("click", onClick);
    if (win) win.addEventListener("popstate", onPopState);
    return () => {
      doc.removeEventListener("click", onClick);
      if (win) win.removeEventListener("popstate", onPopState);
      abortController?.abort();
      abortController = null;
    };
  }
  function initMirkoWorkspace(doc = typeof document === "undefined" ? void 0 : document) {
    if (!doc) return () => {
    };
    const win = windowOf(doc);
    let stopGraph = () => {
    };
    let stopFilters = () => {
    };
    const mount = () => {
      stopGraph();
      stopFilters();
      stopGraph = initMirko(doc);
      stopFilters = initMirkoFilterMenus(doc);
    };
    mount();
    const stopSwitcher = initMirkoViewSwitcher(doc, mount);
    let stopped = false;
    let refreshing = false;
    const refreshLineage = async () => {
      if (stopped || refreshing) return;
      if (doc.hidden) return;
      if (doc.querySelector("[data-mirko-mail-dialog]")) return;
      const fetchImpl = typeof globalThis.fetch === "function" ? globalThis.fetch : null;
      if (!fetchImpl) return;
      const currentCard = doc.querySelector(".mirko-lineage-card");
      const host = doc.querySelector("#lineageGraph[data-mirko-lineage]");
      if (!currentCard || !host) return;
      if (host.getAttribute("data-mirko-state") !== "ready") return;
      const viewId = host.getAttribute("data-view-id") ?? "";
      const tdoc = host.getAttribute("data-selected-tdoc") ?? "";
      const draft = host.getAttribute("data-selected-draft") ?? "";
      let prefix = normalizeBasePath(
        doc.querySelector(".mirko-session")?.getAttribute("data-base-path") ?? ""
      );
      if (!prefix) {
        prefix = basePathFromLocation(locationOf(doc)?.pathname ?? "");
      }
      let url = `${prefix}/ui/lineage?view=${encodeURIComponent(viewId)}`;
      if (tdoc) url += `&tdoc=${encodeURIComponent(tdoc)}`;
      else if (draft) url += `&draft=${encodeURIComponent(draft)}`;
      refreshing = true;
      try {
        const response = await fetchImpl(url, { headers: { Accept: "text/html" } });
        if (!response.ok || stopped) return;
        const html = await response.text();
        if (stopped) return;
        if (doc.querySelector(".mirko-lineage-card") !== currentCard || doc.querySelector("#lineageGraph[data-mirko-lineage]") !== host) {
          return;
        }
        if (doc.querySelector("[data-mirko-mail-dialog]")) return;
        const holder = doc.createElement("template");
        holder.innerHTML = html;
        const fresh = holder.content.querySelector(".mirko-lineage-card");
        if (!fresh) return;
        const freshHost = fresh.querySelector(
          "#lineageGraph[data-mirko-lineage]"
        );
        const sameLayout = freshHost?.getAttribute("data-layout") === host.getAttribute("data-layout");
        const sameTabs = freshHost?.getAttribute("data-tabs") === host.getAttribute("data-tabs");
        if (sameLayout && sameTabs) return;
        currentCard.replaceWith(fresh);
        mount();
      } catch {
      } finally {
        refreshing = false;
      }
    };
    const onNotification = () => {
      void refreshLineage();
    };
    doc.addEventListener("mirko:notification", onNotification);
    const onVisibility = () => {
      if (!doc.hidden) void refreshLineage();
    };
    doc.addEventListener("visibilitychange", onVisibility);
    const refreshInterval = win && typeof win.setInterval === "function" ? win.setInterval(() => void refreshLineage(), 15e3) : null;
    return () => {
      stopped = true;
      if (refreshInterval !== null && win && typeof win.clearInterval === "function") {
        win.clearInterval(refreshInterval);
      }
      doc.removeEventListener("mirko:notification", onNotification);
      doc.removeEventListener("visibilitychange", onVisibility);
      stopSwitcher();
      stopGraph();
      stopFilters();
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

  // src/scas.ts
  function scasDiffNavForHash(hash, anchors, fallback) {
    const id = hash.startsWith("#") ? hash.slice(1) : hash;
    if (!id) return fallback;
    const anchor = anchors.find((item) => item.id === id);
    if (!anchor) return fallback;
    return { prev: anchor.prev, next: anchor.next };
  }
  function initScasCompareNav(doc = document) {
    const disposers = [];
    const roots = Array.from(doc.querySelectorAll("[data-diff-nav]"));
    for (const root of roots) {
      const prevLink = root.querySelector("[data-diff-prev-link]");
      const nextLink = root.querySelector("[data-diff-next-link]");
      if (!prevLink || !nextLink) continue;
      const anchors = Array.from(
        root.querySelectorAll("[data-diff-anchor-id]")
      ).map((node) => ({
        id: node.getAttribute("data-diff-anchor-id") ?? "",
        prev: node.getAttribute("data-diff-prev") ?? "",
        next: node.getAttribute("data-diff-next") ?? ""
      })).filter((anchor) => anchor.id !== "" && anchor.prev !== "" && anchor.next !== "");
      const fallback = {
        prev: prevLink.getAttribute("href") ?? "",
        next: nextLink.getAttribute("href") ?? ""
      };
      const apply = (hash) => {
        const target = scasDiffNavForHash(hash, anchors, fallback);
        if (!target.prev || !target.next) return;
        prevLink.setAttribute("href", target.prev);
        nextLink.setAttribute("href", target.next);
      };
      const win = doc.defaultView;
      const onHash = () => apply(win?.location.hash ?? "");
      apply(win?.location.hash ?? "");
      win?.addEventListener("hashchange", onHash);
      disposers.push(() => win?.removeEventListener("hashchange", onHash));
    }
    return () => {
      for (const dispose of disposers) dispose();
    };
  }

  // src/analytics.ts
  var PREVIEW_TEXT_LIMIT = 2e6;
  function parseSidecarHeader(text) {
    const meta = {};
    for (const line of text.split("\n")) {
      if (line.trim() === "# ---") break;
      if (!line.startsWith("# ")) break;
      const body = line.slice(2).trim();
      const colon = body.indexOf(":");
      if (colon <= 0) continue;
      meta[body.slice(0, colon).trim().toLowerCase()] = body.slice(colon + 1).trim();
    }
    return meta;
  }
  function tileCategories(tile) {
    const raw = tile.dataset.categories ?? "";
    return raw.split(/\s+/).filter(Boolean);
  }
  function isImageTile(tile) {
    const kind = tile.dataset.kind ?? "";
    return kind === "png" || kind === "gif";
  }
  function initAnalyticsGallery(doc = document) {
    const gallery = doc.querySelector("[data-analytics-gallery]");
    if (!gallery) return () => {
    };
    const tiles = Array.from(gallery.querySelectorAll("[data-gallery-tile]"));
    const chips = Array.from(doc.querySelectorAll("[data-gallery-filter]"));
    const empty = doc.querySelector("[data-gallery-empty]");
    const dialog = doc.querySelector("#analytics-preview");
    if (tiles.length === 0) return () => {
    };
    const disposers = [];
    let activeFilter = "all";
    let visibleTiles = tiles.slice();
    let currentIndex = -1;
    let previewToken = 0;
    const titleEl = doc.querySelector("#analytics-preview-title");
    const metaEl = doc.querySelector("#analytics-preview-meta");
    const captionEl = doc.querySelector("#analytics-preview-caption");
    const bodyEl = doc.querySelector("#analytics-preview-body");
    const downloadEl = doc.querySelector("#analytics-preview-download");
    const sidecarEl = doc.querySelector("#analytics-preview-sidecar");
    const closeButton = dialog?.querySelector("[data-preview-close]");
    const prevButton = dialog?.querySelector("[data-preview-prev]");
    const nextButton = dialog?.querySelector("[data-preview-next]");
    const applyFilter = (value) => {
      activeFilter = value;
      visibleTiles = [];
      for (const tile of tiles) {
        const matches = value === "all" || tileCategories(tile).includes(value);
        tile.hidden = !matches;
        if (matches) visibleTiles.push(tile);
      }
      for (const chip of chips) {
        const active = (chip.dataset.galleryFilter ?? "all") === activeFilter;
        chip.classList.toggle("active", active);
        chip.setAttribute("aria-pressed", active ? "true" : "false");
      }
      if (empty) empty.hidden = visibleTiles.length > 0;
    };
    for (const chip of chips) {
      const onClick = () => applyFilter(chip.dataset.galleryFilter ?? "all");
      chip.addEventListener("click", onClick);
      disposers.push(() => chip.removeEventListener("click", onClick));
    }
    const closePreview = () => {
      if (!dialog) return;
      if (dialog.open) {
        if (typeof dialog.close === "function") dialog.close();
        else dialog.removeAttribute("open");
      }
    };
    const loadPreview = (index) => {
      if (!dialog) return;
      const tile = visibleTiles[index];
      if (!tile) return;
      currentIndex = index;
      const token = ++previewToken;
      const title = tile.dataset.title || tile.dataset.download || "Artifact";
      const href = tile.getAttribute("href") ?? "#";
      const sidecarHref = tile.dataset.sidecarHref ?? "";
      const hasSidecar = tile.dataset.hasSidecar === "true" && sidecarHref !== "";
      if (titleEl) titleEl.textContent = title;
      if (metaEl) {
        metaEl.textContent = [tile.dataset.recipe, tile.dataset.created].filter(Boolean).join(" · ");
      }
      if (captionEl) captionEl.textContent = tile.dataset.caption ?? "";
      if (bodyEl) bodyEl.replaceChildren();
      if (downloadEl) {
        downloadEl.href = href;
        downloadEl.setAttribute("download", tile.dataset.download || "artifact");
        downloadEl.textContent = `Download ${tile.dataset.download || "artifact"}`;
      }
      if (sidecarEl) {
        if (hasSidecar) {
          sidecarEl.href = sidecarHref;
          sidecarEl.setAttribute(
            "download",
            tile.dataset.sidecarName || "data.txt"
          );
          sidecarEl.textContent = `Download data ${tile.dataset.sidecarName || "(.txt)"}`;
          sidecarEl.hidden = false;
        } else {
          sidecarEl.hidden = true;
          sidecarEl.removeAttribute("href");
        }
      }
      if (prevButton) prevButton.disabled = index <= 0;
      if (nextButton) nextButton.disabled = index >= visibleTiles.length - 1;
      if (!dialog.open) {
        if (typeof dialog.showModal === "function") {
          try {
            dialog.showModal();
          } catch {
            dialog.setAttribute("open", "");
          }
        } else {
          dialog.setAttribute("open", "");
        }
      }
      if (isImageTile(tile)) {
        if (bodyEl) {
          const image = doc.createElement("img");
          image.src = href;
          image.alt = title;
          bodyEl.append(image);
        }
        if (hasSidecar && captionEl) {
          fetch(sidecarHref, { cache: "no-store" }).then((response) => response.ok ? response.text() : "").then((text) => {
            if (token !== previewToken || !text) return;
            const meta = parseSidecarHeader(text);
            if (meta.description) captionEl.textContent = meta.description;
          }).catch(() => {
          });
        }
        return;
      }
      if (captionEl) captionEl.textContent = tile.dataset.caption ?? "";
      fetch(href, { cache: "no-store" }).then((response) => {
        if (!response.ok) throw new Error(`HTTP ${response.status}`);
        return response.text();
      }).then((text) => {
        if (token !== previewToken || !bodyEl) return;
        const pre = doc.createElement("pre");
        pre.textContent = text.length > PREVIEW_TEXT_LIMIT ? `${text.slice(0, PREVIEW_TEXT_LIMIT)}

… preview truncated` : text;
        bodyEl.replaceChildren(pre);
      }).catch((error) => {
        if (token !== previewToken || !bodyEl) return;
        const message = doc.createElement("p");
        message.className = "muted";
        message.textContent = `Could not load preview: ${String(error)}`;
        bodyEl.replaceChildren(message);
      });
    };
    const stepPreview = (delta) => {
      const next = currentIndex + delta;
      if (next < 0 || next >= visibleTiles.length) return;
      loadPreview(next);
    };
    for (const tile of tiles) {
      const onClick = (event) => {
        if (event.defaultPrevented || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) {
          return;
        }
        if (event.button !== 0) return;
        const index = visibleTiles.indexOf(tile);
        if (index < 0) return;
        event.preventDefault();
        loadPreview(index);
      };
      tile.addEventListener("click", onClick);
      disposers.push(() => tile.removeEventListener("click", onClick));
    }
    if (dialog) {
      const onClose = () => {
        previewToken += 1;
        currentIndex = -1;
      };
      const onBackdrop = (event) => {
        if (event.target === dialog) closePreview();
      };
      const onKeydown = (event) => {
        if (event.key === "ArrowLeft") {
          event.preventDefault();
          stepPreview(-1);
        } else if (event.key === "ArrowRight") {
          event.preventDefault();
          stepPreview(1);
        }
      };
      dialog.addEventListener("close", onClose);
      dialog.addEventListener("click", onBackdrop);
      dialog.addEventListener("keydown", onKeydown);
      disposers.push(() => {
        dialog.removeEventListener("close", onClose);
        dialog.removeEventListener("click", onBackdrop);
        dialog.removeEventListener("keydown", onKeydown);
      });
    }
    if (closeButton) {
      const onClick = () => closePreview();
      closeButton.addEventListener("click", onClick);
      disposers.push(() => closeButton.removeEventListener("click", onClick));
    }
    if (prevButton) {
      const onClick = () => stepPreview(-1);
      prevButton.addEventListener("click", onClick);
      disposers.push(() => prevButton.removeEventListener("click", onClick));
    }
    if (nextButton) {
      const onClick = () => stepPreview(1);
      nextButton.addEventListener("click", onClick);
      disposers.push(() => nextButton.removeEventListener("click", onClick));
    }
    applyFilter(activeFilter);
    return () => {
      for (const dispose of disposers) dispose();
    };
  }

  // src/specs.ts
  var SPECS_LIVE_SEARCH_MIN_LENGTH = 3;
  function shouldLiveSearch(query) {
    return query.trim().length > SPECS_LIVE_SEARCH_MIN_LENGTH;
  }
  function buildSpecsSearchUrl(endpoint, query, release, latestOnly) {
    const params = new URLSearchParams();
    params.set("q", query.trim());
    if (release.trim() !== "") params.set("release", release.trim());
    if (latestOnly) params.set("latest", "1");
    return `${endpoint}?${params.toString()}`;
  }
  function specsEmptyMessage(query) {
    const trimmed = query.trim();
    return trimmed === "" ? "No specifications are indexed yet." : `No specifications match “${trimmed}”.`;
  }
  function createBadge(doc, className, text) {
    const badge = doc.createElement("span");
    badge.className = className;
    badge.textContent = text;
    return badge;
  }
  function createResultRow(doc, spec) {
    const row = doc.createElement("tr");
    const docCell = doc.createElement("th");
    docCell.scope = "row";
    docCell.textContent = spec.doc_number;
    row.append(docCell);
    const titleCell = doc.createElement("td");
    const link = doc.createElement("a");
    link.href = spec.url;
    link.textContent = spec.display_title;
    titleCell.append(link);
    if (spec.latest) titleCell.append(" ", createBadge(doc, "pill pill-ok", "latest"));
    if (spec.duplicate) titleCell.append(" ", createBadge(doc, "pill pill-warn", "duplicate"));
    if (spec.fallback) {
      titleCell.append(
        " ",
        createBadge(doc, "pill pill-info", `${spec.format} fallback`)
      );
    }
    row.append(titleCell);
    const releaseCell = doc.createElement("td");
    releaseCell.textContent = spec.release_label;
    row.append(releaseCell);
    const versionCell = doc.createElement("td");
    versionCell.textContent = spec.version_label;
    row.append(versionCell);
    const fileCell = doc.createElement("td");
    const code = doc.createElement("code");
    code.textContent = spec.filename;
    fileCell.append(code);
    row.append(fileCell);
    return row;
  }
  function createResultsTable(doc) {
    const wrap = doc.createElement("div");
    wrap.className = "table-wrap";
    const table = doc.createElement("table");
    const caption = doc.createElement("caption");
    caption.textContent = "Matching specifications in the local archive";
    table.append(caption);
    const thead = doc.createElement("thead");
    const headRow = doc.createElement("tr");
    for (const heading of ["Document", "Title", "Release", "Version", "File"]) {
      const th = doc.createElement("th");
      th.scope = "col";
      th.textContent = heading;
      headRow.append(th);
    }
    thead.append(headRow);
    const tbody = doc.createElement("tbody");
    tbody.setAttribute("data-specs-results-body", "");
    table.append(thead, tbody);
    wrap.append(table);
    return tbody;
  }
  function renderSpecsResults(doc, resultsRoot, payload) {
    const summary = resultsRoot.querySelector("[data-specs-results-summary]");
    if (summary) {
      summary.textContent = `${payload.count} shown · ${payload.total} indexed`;
      summary.hidden = payload.specs.length === 0;
    }
    const content = resultsRoot.querySelector("[data-specs-results-content]");
    if (!content) return;
    if (payload.specs.length === 0) {
      const empty = doc.createElement("p");
      empty.className = "muted";
      empty.setAttribute("data-specs-results-empty", "");
      empty.textContent = specsEmptyMessage(payload.query);
      content.replaceChildren(empty);
      return;
    }
    let tbody = content.querySelector("[data-specs-results-body]");
    if (!tbody) {
      tbody = createResultsTable(doc);
      const wrap = tbody.closest(".table-wrap");
      if (wrap) content.replaceChildren(wrap);
    }
    tbody.replaceChildren();
    for (const spec of payload.specs) {
      tbody.append(createResultRow(doc, spec));
    }
  }
  function initSpecsSearch(doc = document, options = {}) {
    const form = doc.querySelector("[data-specs-search]");
    if (!form) return () => {
    };
    const input = form.querySelector('input[name="q"]');
    if (!input) return () => {
    };
    const releaseSelect = form.querySelector('select[name="release"]');
    const latestCheckbox = form.querySelector('input[name="latest"]');
    const resultsRoot = doc.querySelector("[data-specs-results]");
    const endpoint = form.getAttribute("data-specs-search-url") || "/api/search";
    const fetchImpl = options.fetchImpl ?? ((url, init) => globalThis.fetch(url, init));
    const debounceMs = options.debounceMs ?? 200;
    if (doc.activeElement !== input && typeof input.focus === "function") {
      input.focus();
    }
    const disposers = [];
    let timer;
    let controller;
    let requestSeq = 0;
    const clearTimer = () => {
      if (timer !== void 0) {
        clearTimeout(timer);
        timer = void 0;
      }
    };
    const abortInFlight = () => {
      controller?.abort();
      controller = void 0;
    };
    const runSearch = async () => {
      const query = input.value;
      if (!shouldLiveSearch(query) || !resultsRoot) return;
      abortInFlight();
      const current = new AbortController();
      controller = current;
      const seq = ++requestSeq;
      const url = buildSpecsSearchUrl(
        endpoint,
        query,
        releaseSelect?.value ?? "",
        latestCheckbox?.checked ?? false
      );
      try {
        const response = await fetchImpl(url, {
          headers: { Accept: "application/json" },
          cache: "no-store",
          signal: current.signal
        });
        if (!response.ok) return;
        const payload = await response.json();
        if (seq !== requestSeq || current.signal.aborted) return;
        renderSpecsResults(doc, resultsRoot, payload);
      } catch (error) {
        if (error?.name === "AbortError") return;
      }
    };
    const scheduleSearch = () => {
      clearTimer();
      if (!shouldLiveSearch(input.value)) {
        abortInFlight();
        return;
      }
      timer = setTimeout(() => {
        timer = void 0;
        void runSearch();
      }, debounceMs);
    };
    const onInput = () => scheduleSearch();
    const onFilterChange = () => {
      if (shouldLiveSearch(input.value)) scheduleSearch();
    };
    const onSubmit = () => {
      clearTimer();
      abortInFlight();
    };
    input.addEventListener("input", onInput);
    releaseSelect?.addEventListener("change", onFilterChange);
    latestCheckbox?.addEventListener("change", onFilterChange);
    form.addEventListener("submit", onSubmit);
    disposers.push(() => input.removeEventListener("input", onInput));
    if (releaseSelect) {
      disposers.push(() => releaseSelect.removeEventListener("change", onFilterChange));
    }
    if (latestCheckbox) {
      disposers.push(() => latestCheckbox.removeEventListener("change", onFilterChange));
    }
    disposers.push(() => form.removeEventListener("submit", onSubmit));
    return () => {
      clearTimer();
      abortInFlight();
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
    const stopSa3 = initSa3(doc);
    const stopMirko = initMirkoWorkspace(doc);
    const stopMirkoTabBadges = initMirkoTabBadges(doc);
    const stopMirkoNotifications = initMirkoNotifications(doc);
    const stopScasCompareNav = initScasCompareNav(doc);
    const stopAnalyticsGallery = initAnalyticsGallery(doc);
    const stopSpecsSearch = initSpecsSearch(doc);
    return () => {
      stopSpecsSearch();
      stopAnalyticsGallery();
      stopScasCompareNav();
      stopMirkoNotifications();
      stopMirkoTabBadges();
      stopMirko();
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
