// Thin, dependency-free browser enhancement helpers for the shared Glue UI.
// Everything here is progressive enhancement: pages must remain usable when
// JavaScript is disabled or fails to load.

// ---------------------------------------------------------------------------
// Deterministic formatting
// ---------------------------------------------------------------------------

export interface TimestampFormatOptions {
  /** Optional IANA time zone (mainly for deterministic tests); defaults to browser-local time. */
  timeZone?: string;
}

const DATE_ONLY_RE = /^(\d{4})-(\d{2})-(\d{2})$/;
const LOCAL_DATETIME_RE =
  /^(\d{4})-(\d{2})-(\d{2})[T ](\d{2}):(\d{2})(?::(\d{2})(?:\.(\d{1,9}))?)?$/;
const ZONED_DATETIME_RE =
  /^\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}(?::\d{2}(?:\.\d{1,9})?)?(?:[Zz]|[+-]\d{2}:?\d{2})$/;

function pad2(value: number): string {
  return String(value).padStart(2, "0");
}

function pad4(value: number): string {
  return String(value).padStart(4, "0");
}

function isValidCalendarDate(year: number, month: number, day: number): boolean {
  if (month < 1 || month > 12 || day < 1 || day > 31) return false;
  const date = new Date(0);
  date.setUTCFullYear(year, month - 1, day);
  return (
    date.getUTCFullYear() === year &&
    date.getUTCMonth() === month - 1 &&
    date.getUTCDate() === day
  );
}

function isValidTime(hour: number, minute: number, second: number): boolean {
  return hour >= 0 && hour <= 23 && minute >= 0 && minute <= 59 && second >= 0 && second <= 59;
}

function formatParts(year: number, month: number, day: number, hour: number, minute: number): string {
  return `${pad4(year)}-${pad2(month)}-${pad2(day)} ${pad2(hour)}:${pad2(minute)}`;
}

function formatEpochMs(ms: number, timeZone?: string): string {
  if (!Number.isFinite(ms)) return "";
  const date = new Date(ms);
  if (Number.isNaN(date.getTime())) return "";
  if (!timeZone) {
    return formatParts(
      date.getFullYear(),
      date.getMonth() + 1,
      date.getDate(),
      date.getHours(),
      date.getMinutes(),
    );
  }
  let parts: Intl.DateTimeFormatPart[];
  try {
    parts = new Intl.DateTimeFormat("en-GB", {
      timeZone,
      year: "numeric",
      month: "2-digit",
      day: "2-digit",
      hour: "2-digit",
      minute: "2-digit",
      hourCycle: "h23",
    }).formatToParts(date);
  } catch {
    return "";
  }
  const get = (type: Intl.DateTimeFormatPartTypes): string =>
    parts.find((part) => part.type === type)?.value ?? "";
  const year = Number(get("year"));
  const month = Number(get("month"));
  const day = Number(get("day"));
  const rawHour = Number(get("hour"));
  const minute = Number(get("minute"));
  if (![year, month, day, rawHour, minute].every(Number.isFinite)) return "";
  const hour = rawHour === 24 ? 0 : rawHour;
  return formatParts(year, month, day, hour, minute);
}

/**
 * Format a timestamp as `YYYY-MM-DD HH:MM` in local 24-hour time.
 *
 * Accepted inputs:
 * - `Date` or epoch milliseconds: converted to local time (or `options.timeZone`).
 * - Date-only `YYYY-MM-DD`: rendered as `YYYY-MM-DD 00:00` without timezone shifts.
 * - Wall-clock ISO `YYYY-MM-DDTHH:MM[:SS]`: rendered as-is (local wall time).
 * - Offset/Z ISO timestamps: converted to local time (or `options.timeZone`).
 *
 * Returns an empty string for missing or invalid input.
 */
export function formatLocalTimestamp(
  value: string | number | Date | null | undefined,
  options: TimestampFormatOptions = {},
): string {
  if (value === null || value === undefined) return "";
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

/** Parse a supported timestamp into epoch milliseconds, or `null` when invalid. */
export function parseTimestampMs(value: string | number | Date | null | undefined): number | null {
  if (value === null || value === undefined) return null;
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
    const date = new Date(0);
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
    const date = new Date(0);
    date.setFullYear(year, month - 1, day);
    date.setHours(hour, minute, second, 0);
    return date.getTime();
  }

  return null;
}

const MINUTE_MS = 60_000;
const HOUR_MS = 60 * MINUTE_MS;
const DAY_MS = 24 * HOUR_MS;
const MONTH_MS = 30 * DAY_MS;
const YEAR_MS = 365 * DAY_MS;

/**
 * Render a compact relative age such as `5m ago` or `in 2h`.
 * `nowMs` is injectable for deterministic tests.
 */
export function formatRelativeAge(
  value: string | number | Date | null | undefined,
  nowMs: number = Date.now(),
): string {
  const ms = parseTimestampMs(value);
  if (ms === null || !Number.isFinite(nowMs)) return "";
  const delta = nowMs - ms;
  const abs = Math.abs(delta);
  const future = delta < 0;

  if (abs < MINUTE_MS) return future ? "in <1m" : "just now";

  let amount: number;
  let unit: string;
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

// ---------------------------------------------------------------------------
// JSON targeting (used by polling and SSE islands)
// ---------------------------------------------------------------------------

/** Read a dot-separated key path (`"status.count"`, `"items.0.name"`) from JSON-ish data. */
export function readJsonPath(data: unknown, path: string): unknown {
  if (!path) return data;
  let current: unknown = data;
  for (const segment of path.split(".")) {
    if (current === null || current === undefined) return undefined;
    if (Array.isArray(current)) {
      const index = Number(segment);
      if (!Number.isInteger(index) || index < 0) return undefined;
      current = current[index];
    } else if (typeof current === "object") {
      if (!Object.prototype.hasOwnProperty.call(current, segment)) return undefined;
      current = (current as Record<string, unknown>)[segment];
    } else {
      return undefined;
    }
  }
  return current;
}

function formatLiveValue(value: unknown): string {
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

/**
 * Update every `[data-live-target]` inside `root` from `data`.
 * `data-live-key` selects a dot path; absent key feeds the whole payload.
 * Missing/null values leave the server-rendered fallback untouched.
 * `data-live-attr` optionally mirrors the text into another attribute.
 */
export function updateTargets(root: ParentNode, data: unknown): void {
  const targets = Array.from(root.querySelectorAll<HTMLElement>("[data-live-target]"));
  if (
    typeof (root as Element).matches === "function" &&
    (root as Element).matches("[data-live-target]")
  ) {
    targets.unshift(root as unknown as HTMLElement);
  }
  for (const target of targets) {
    const key = target.getAttribute("data-live-key") ?? "";
    const value = key ? readJsonPath(data, key) : data;
    if (value === undefined || value === null) continue;
    const text = formatLiveValue(value);
    target.textContent = text;
    const attr = target.getAttribute("data-live-attr");
    if (attr) target.setAttribute(attr, text);
  }
}

// ---------------------------------------------------------------------------
// Live polling
// ---------------------------------------------------------------------------

export interface PollResponseLike {
  ok: boolean;
  status: number;
  json(): Promise<unknown>;
}

export type PollFetch = (
  url: string,
  init: { signal: AbortSignal },
) => Promise<PollResponseLike>;

export interface PollerOptions {
  url: string;
  intervalMs?: number;
  fetchImpl?: PollFetch;
  onData: (data: unknown) => void;
  onError?: (error: unknown) => void;
  isHidden?: () => boolean;
  /** Subscribe to visibility changes; returns an unsubscribe function. */
  subscribeVisibility?: (listener: () => void) => () => void;
  setTimeoutImpl?: (fn: () => void, ms: number) => unknown;
  clearTimeoutImpl?: (handle: unknown) => void;
}

export interface PollerHandle {
  start(): void;
  stop(): void;
  refresh(): Promise<void>;
  isRunning(): boolean;
}

const defaultSetTimeout = (fn: () => void, ms: number): unknown => globalThis.setTimeout(fn, ms);
const defaultClearTimeout = (handle: unknown): void =>
  globalThis.clearTimeout(handle as ReturnType<typeof setTimeout>);

function defaultIsHidden(): boolean {
  return typeof document !== "undefined" && document.hidden;
}

function defaultSubscribeVisibility(listener: () => void): () => void {
  if (typeof document === "undefined") return () => {};
  document.addEventListener("visibilitychange", listener);
  return () => document.removeEventListener("visibilitychange", listener);
}

/**
 * Create a self-scheduling JSON poller.
 *
 * - Fetches immediately on `start()` and then `intervalMs` after each completed fetch.
 * - Never overlaps requests and aborts in-flight work on `stop()` or when hidden.
 * - Pauses while hidden and refreshes immediately when visible again.
 */
export function createPoller(options: PollerOptions): PollerHandle {
  const intervalMs = Math.max(250, Math.floor(options.intervalMs ?? 5000));
  const fetchImpl: PollFetch =
    options.fetchImpl ??
    ((url, init) => globalThis.fetch(url, init) as unknown as Promise<PollResponseLike>);
  const isHidden = options.isHidden ?? defaultIsHidden;
  const subscribeVisibility = options.subscribeVisibility ?? defaultSubscribeVisibility;
  const setTimeoutImpl = options.setTimeoutImpl ?? defaultSetTimeout;
  const clearTimeoutImpl = options.clearTimeoutImpl ?? defaultClearTimeout;

  let running = false;
  let timer: unknown = null;
  let controller: AbortController | null = null;
  let inFlight = false;
  let unsubscribe: (() => void) | null = null;
  let generation = 0;

  const clearTimer = (): void => {
    if (timer !== null) {
      clearTimeoutImpl(timer);
      timer = null;
    }
  };

  const schedule = (): void => {
    clearTimer();
    if (!running || isHidden()) return;
    timer = setTimeoutImpl(() => {
      timer = null;
      void refresh();
    }, intervalMs);
  };

  const refresh = async (): Promise<void> => {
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

  const onVisibilityChange = (): void => {
    if (isHidden()) {
      clearTimer();
      controller?.abort();
    } else if (running) {
      void refresh();
    }
  };

  return {
    start(): void {
      if (running) return;
      running = true;
      inFlight = false;
      unsubscribe = subscribeVisibility(onVisibilityChange);
      if (!isHidden()) void refresh();
    },
    stop(): void {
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
    isRunning(): boolean {
      return running;
    },
  };
}

/**
 * Wire every `[data-live-poll]` island:
 * - URL from `data-live-url` (or the attribute value itself).
 * - Interval from `data-live-interval-ms` (default 5000, minimum 250).
 * - Updates descendant `[data-live-target]` elements and sets `data-live-state`.
 */
export function initLivePolling(doc: Document = document): () => void {
  const pollers: PollerHandle[] = [];
  const roots = Array.from(doc.querySelectorAll<HTMLElement>("[data-live-poll]"));
  for (const root of roots) {
    const url = (root.getAttribute("data-live-url") ?? root.getAttribute("data-live-poll") ?? "").trim();
    if (!url) continue;
    const parsedInterval = Number.parseInt(root.getAttribute("data-live-interval-ms") ?? "", 10);
    const intervalMs = Number.isFinite(parsedInterval) && parsedInterval > 0 ? parsedInterval : 5000;
    const poller = createPoller({
      url,
      intervalMs,
      fetchImpl: (input, init) =>
        globalThis.fetch(input, init) as unknown as Promise<PollResponseLike>,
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
      },
    });
    poller.start();
    pollers.push(poller);
  }
  return () => {
    for (const poller of pollers) poller.stop();
  };
}

// ---------------------------------------------------------------------------
// Server-sent events
// ---------------------------------------------------------------------------

export interface SseSourceLike {
  onopen: ((event: unknown) => void) | null;
  onerror: ((event: unknown) => void) | null;
  addEventListener(type: string, listener: (event: { data?: unknown }) => void): void;
  close(): void;
}

export interface SseClientOptions {
  url: string;
  eventSourceFactory: (url: string) => SseSourceLike;
  onMessage: (data: string, event: string) => void;
  onOpen?: () => void;
  onError?: (error: unknown) => void;
  events?: string[];
  baseDelayMs?: number;
  maxDelayMs?: number;
  setTimeoutImpl?: (fn: () => void, ms: number) => unknown;
  clearTimeoutImpl?: (handle: unknown) => void;
}

export interface SseClientHandle {
  start(): void;
  stop(): void;
  isOpen(): boolean;
}

const SSE_BASE = "http://glue.invalid";
const FORBIDDEN_SSE_PARAMS = new Set([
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
  "sid",
]);

/**
 * True when an SSE URL is same-origin/relative and carries no credential-like
 * query parameters or userinfo. The shell must never mint secret-bearing URLs.
 */
export function isSafeSseUrl(raw: string): boolean {
  const value = raw.trim();
  if (!value || value.startsWith("//")) return false;
  let url: URL;
  try {
    url = new URL(value, SSE_BASE);
  } catch {
    return false;
  }
  if (url.origin !== SSE_BASE) return false;
  if (url.username || url.password) return false;
  for (const name of url.searchParams.keys()) {
    const key = name.toLowerCase();
    if (
      FORBIDDEN_SSE_PARAMS.has(key) ||
      key.includes("token") ||
      key.includes("secret") ||
      key.includes("password")
    ) {
      return false;
    }
  }
  return true;
}

/** Parse an SSE `data:` payload as JSON when possible; otherwise return the raw string. */
export function parseSsePayload(raw: string): unknown {
  const trimmed = raw.trim();
  if (!trimmed) return "";
  if (trimmed === "[DONE]") return trimmed;
  try {
    return JSON.parse(trimmed) as unknown;
  } catch {
    return raw;
  }
}

/**
 * Reconnect-safe thin SSE client with capped exponential backoff.
 * The browser EventSource reconnects on its own; this wrapper owns the
 * connection lifecycle so errors, cleanup and tests are deterministic.
 */
export function createSseClient(options: SseClientOptions): SseClientHandle {
  if (!isSafeSseUrl(options.url)) {
    throw new Error("refusing unsafe SSE URL");
  }
  const baseDelayMs = Math.max(100, Math.floor(options.baseDelayMs ?? 1000));
  const maxDelayMs = Math.max(baseDelayMs, Math.floor(options.maxDelayMs ?? 30_000));
  const setTimeoutImpl = options.setTimeoutImpl ?? defaultSetTimeout;
  const clearTimeoutImpl = options.clearTimeoutImpl ?? defaultClearTimeout;
  const eventNames = Array.from(new Set(options.events ?? []));

  let running = false;
  let source: SseSourceLike | null = null;
  let connected = false;
  let reconnectTimer: unknown = null;
  let reconnectAttempt = 0;
  let generation = 0;

  const closeSource = (): void => {
    if (!source) return;
    const current = source;
    source = null;
    current.onopen = null;
    current.onerror = null;
    try {
      current.close();
    } catch {
      // Ignore close failures from a broken connection.
    }
  };

  const clearReconnectTimer = (): void => {
    if (reconnectTimer !== null) {
      clearTimeoutImpl(reconnectTimer);
      reconnectTimer = null;
    }
  };

  const scheduleReconnect = (): void => {
    if (!running || reconnectTimer !== null) return;
    const delay = Math.min(
      maxDelayMs,
      baseDelayMs * 2 ** Math.min(reconnectAttempt, 10),
    );
    reconnectAttempt += 1;
    const myGeneration = generation;
    reconnectTimer = setTimeoutImpl(() => {
      reconnectTimer = null;
      if (!running || myGeneration !== generation) return;
      connect();
    }, delay);
  };

  const connect = (): void => {
    if (!running) return;
    closeSource();
    let next: SseSourceLike;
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
    const onMessage = (eventName: string) => (event: { data?: unknown }) => {
      if (source !== next) return;
      const raw =
        typeof event.data === "string"
          ? event.data
          : event.data === null || event.data === undefined
            ? ""
            : String(event.data);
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
    start(): void {
      if (running) return;
      running = true;
      generation += 1;
      connect();
    },
    stop(): void {
      running = false;
      connected = false;
      generation += 1;
      clearReconnectTimer();
      closeSource();
    },
    isOpen(): boolean {
      return running && connected && source !== null;
    },
  };
}

/**
 * Wire every `[data-sse-url]` island (same-origin URL required, no secrets).
 * - Optional `data-sse-events` is a comma-separated list of named SSE events.
 * - Updates descendant `[data-live-target]` elements and `data-sse-state`.
 * - Dispatches a bubbling `glue:sse-message` CustomEvent for page-specific views.
 */
export function initSse(
  doc: Document = document,
  eventSourceFactory: (url: string) => SseSourceLike = (url) =>
    new EventSource(url) as unknown as SseSourceLike,
): () => void {
  const clients: SseClientHandle[] = [];
  const roots = Array.from(doc.querySelectorAll<HTMLElement>("[data-sse-url]"));
  for (const root of roots) {
    const url = (root.getAttribute("data-sse-url") ?? "").trim();
    if (!isSafeSseUrl(url)) continue;
    const events = (root.getAttribute("data-sse-events") ?? "")
      .split(",")
      .map((name) => name.trim())
      .filter(Boolean);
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
            bubbles: true,
          }),
        );
      },
    });
    client.start();
    clients.push(client);
  }
  return () => {
    for (const client of clients) client.stop();
  };
}

// ---------------------------------------------------------------------------
// Confirmation forms
// ---------------------------------------------------------------------------

/** Resolve the confirmation prompt for a form with `data-confirm`. */
export function confirmMessage(form: Element): string {
  const raw = (form.getAttribute("data-confirm") ?? "").trim();
  if (!raw || raw.toLowerCase() === "true") return "Are you sure?";
  if (raw.toLowerCase() === "false") return "";
  return raw;
}

/**
 * Attach confirmation dialogs to `form[data-confirm]`.
 * `data-confirm="Delete this item?"` sets the prompt; empty or `"true"` uses a
 * generic prompt. Returns a disposer that removes all listeners.
 */
export function initConfirmForms(
  doc: Document = document,
  confirmFn: (message: string) => boolean = (message) => window.confirm(message),
): () => void {
  const disposers: Array<() => void> = [];
  const forms = Array.from(doc.querySelectorAll<HTMLFormElement>("form[data-confirm]"));
  for (const form of forms) {
    const listener = (event: Event): void => {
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
