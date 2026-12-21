import assert from "node:assert/strict";
import { describe, it } from "node:test";

import {
  confirmMessage,
  createPoller,
  createSseClient,
  formatLocalTimestamp,
  formatRelativeAge,
  initConfirmForms,
  isSafeSseUrl,
  parseSsePayload,
  parseTimestampMs,
  readJsonPath,
  updateTargets,
  type PollResponseLike,
  type SseSourceLike,
} from "../src/helpers.js";

const flush = (): Promise<void> =>
  new Promise((resolve) => {
    setImmediate(resolve);
  });

interface FakeTimers {
  setTimeoutImpl: (fn: () => void, ms: number) => unknown;
  clearTimeoutImpl: (handle: unknown) => void;
  advance(ms: number): void;
  pendingCount(): number;
  delays: number[];
}

function createFakeTimers(): FakeTimers {
  let now = 0;
  let nextId = 1;
  const tasks = new Map<number, { at: number; fn: () => void }>();
  const delays: number[] = [];

  const setTimeoutImpl = (fn: () => void, ms: number): unknown => {
    delays.push(ms);
    const id = nextId;
    nextId += 1;
    tasks.set(id, { at: now + ms, fn });
    return id;
  };

  const clearTimeoutImpl = (handle: unknown): void => {
    tasks.delete(handle as number);
  };

  const advance = (ms: number): void => {
    const target = now + ms;
    for (;;) {
      const due = [...tasks.entries()]
        .filter(([, task]) => task.at <= target)
        .sort((a, b) => a[1].at - b[1].at)[0];
      if (!due) break;
      const [id, task] = due;
      tasks.delete(id);
      now = task.at;
      task.fn();
    }
    now = target;
  };

  return {
    setTimeoutImpl,
    clearTimeoutImpl,
    advance,
    pendingCount: () => tasks.size,
    delays,
  };
}

function okJson(data: unknown): PollResponseLike {
  return { ok: true, status: 200, json: async () => data };
}

function pad2(value: number): string {
  return String(value).padStart(2, "0");
}

describe("formatLocalTimestamp", () => {
  it("formats date-only values as local midnight without timezone shifts", () => {
    assert.equal(formatLocalTimestamp("2026-12-21"), "2026-12-21 00:00");
    assert.equal(
      formatLocalTimestamp("2026-12-21", { timeZone: "America/New_York" }),
      "2026-12-21 00:00",
    );
    assert.equal(formatLocalTimestamp("2026-02-29"), "");
    assert.equal(formatLocalTimestamp("2024-02-29"), "2024-02-29 00:00");
  });

  it("converts Z and offset ISO timestamps to 24-hour local time", () => {
    assert.equal(
      formatLocalTimestamp("2026-07-04T12:34:56Z", { timeZone: "UTC" }),
      "2026-07-04 12:34",
    );
    assert.equal(
      formatLocalTimestamp("2026-07-04T12:34:56Z", { timeZone: "Asia/Tokyo" }),
      "2026-07-04 21:34",
    );
    assert.equal(
      formatLocalTimestamp("2026-07-04T09:05:00-04:00", { timeZone: "UTC" }),
      "2026-07-04 13:05",
    );
    assert.equal(
      formatLocalTimestamp("2026-12-31T23:59:59Z", { timeZone: "America/New_York" }),
      "2026-12-31 18:59",
    );
    assert.equal(
      formatLocalTimestamp("2026-01-01T00:05:00Z", { timeZone: "Asia/Kolkata" }),
      "2026-01-01 05:35",
    );
  });

  it("formats wall-clock and epoch input with zero padding and no AM/PM", () => {
    assert.equal(formatLocalTimestamp("2026-03-05T07:08"), "2026-03-05 07:08");
    assert.equal(formatLocalTimestamp("2026-03-05 23:59:59"), "2026-03-05 23:59");
    assert.equal(formatLocalTimestamp("2026-03-05T24:00"), "");

    const epoch = Date.UTC(2026, 0, 2, 3, 4, 5);
    const local = new Date(epoch);
    const expectedLocal = `${local.getFullYear()}-${pad2(local.getMonth() + 1)}-${pad2(
      local.getDate(),
    )} ${pad2(local.getHours())}:${pad2(local.getMinutes())}`;
    const rendered = formatLocalTimestamp(epoch);
    assert.equal(rendered, expectedLocal);
    assert.match(rendered, /^\d{4}-\d{2}-\d{2} \d{2}:\d{2}$/);
    assert.doesNotMatch(rendered, /AM|PM/i);

    assert.equal(formatLocalTimestamp(new Date(epoch), { timeZone: "UTC" }), "2026-01-02 03:04");
    assert.equal(formatLocalTimestamp("not-a-date"), "");
    assert.equal(formatLocalTimestamp(""), "");
    assert.equal(formatLocalTimestamp(null), "");
    assert.equal(formatLocalTimestamp(Number.NaN), "");
  });
});

describe("formatRelativeAge", () => {
  it("renders compact past and future ages deterministically", () => {
    const now = Date.UTC(2026, 11, 21, 12, 0, 0);
    const ago = (ms: number): string => new Date(now - ms).toISOString();

    assert.equal(formatRelativeAge(ago(0), now), "just now");
    assert.equal(formatRelativeAge(ago(30_000), now), "just now");
    assert.equal(formatRelativeAge(ago(60_000), now), "1m ago");
    assert.equal(formatRelativeAge(ago(5 * 60_000 + 30_000), now), "5m ago");
    assert.equal(formatRelativeAge(ago(3 * 3_600_000), now), "3h ago");
    assert.equal(formatRelativeAge(ago(2 * 86_400_000), now), "2d ago");
    assert.equal(formatRelativeAge(ago(65 * 86_400_000), now), "2mo ago");
    assert.equal(formatRelativeAge(ago(2 * 365 * 86_400_000), now), "2y ago");
    assert.equal(formatRelativeAge(new Date(now + 30_000).toISOString(), now), "in <1m");
    assert.equal(formatRelativeAge(new Date(now + 2 * 3_600_000).toISOString(), now), "in 2h");
    assert.equal(formatRelativeAge("nope", now), "");
  });

  it("parses date-only strings as local calendar dates", () => {
    assert.equal(parseTimestampMs("2026-12-21"), new Date(2026, 11, 21).getTime());
    assert.equal(parseTimestampMs("2026-12-21T09:30"), new Date(2026, 11, 21, 9, 30).getTime());
    assert.equal(parseTimestampMs("2026-12-21T09:30:00Z"), Date.UTC(2026, 11, 21, 9, 30));
    assert.equal(parseTimestampMs("2026-02-30"), null);
  });
});

describe("JSON targeting", () => {
  it("reads dot paths and updates marked targets while preserving missing fallbacks", () => {
    assert.equal(readJsonPath({ status: { count: 3, items: ["a", "b"] } }, "status.count"), 3);
    assert.equal(readJsonPath({ status: { items: ["a", "b"] } }, "status.items.1"), "b");
    assert.equal(readJsonPath({ status: null }, "status.count"), undefined);
    assert.equal(readJsonPath({ status: {} }, "status.constructor"), undefined);

    class FakeTarget {
      textContent = "server fallback";
      attrs = new Map<string, string>([
        ["data-live-target", ""],
        ["data-live-key", "status.label"],
        ["data-live-attr", "data-value"],
      ]);
      getAttribute(name: string): string | null {
        return this.attrs.get(name) ?? null;
      }
      setAttribute(name: string, value: string): void {
        this.attrs.set(name, value);
      }
    }
    const label = new FakeTarget();
    const number = new FakeTarget();
    number.attrs.set("data-live-key", "status.count");
    const missing = new FakeTarget();
    missing.attrs.set("data-live-key", "status.missing");
    const targetNodes: FakeTarget[] = [label, number, missing];
    const root = {
      querySelectorAll: (selector: string) =>
        selector === "[data-live-target]" ? targetNodes : [],
      matches: () => false,
    } as unknown as ParentNode;

    updateTargets(root, { status: { label: "ok", count: 0 } });
    assert.equal(label.textContent, "ok");
    assert.equal(label.attrs.get("data-value"), "ok");
    assert.equal(number.textContent, "0");
    assert.equal(missing.textContent, "server fallback");
  });
});

describe("createPoller", () => {
  it("fetches immediately, schedules after completion, and never overlaps", async () => {
    const timers = createFakeTimers();
    const calls: string[] = [];
    const pending: Array<(response: PollResponseLike) => void> = [];
    const received: unknown[] = [];

    const poller = createPoller({
      url: "/api/status",
      intervalMs: 1000,
      fetchImpl: (url) => {
        calls.push(url);
        return new Promise<PollResponseLike>((resolve) => pending.push(resolve));
      },
      onData: (data) => received.push(data),
      isHidden: () => false,
      subscribeVisibility: () => () => {},
      setTimeoutImpl: timers.setTimeoutImpl,
      clearTimeoutImpl: timers.clearTimeoutImpl,
    });

    poller.start();
    assert.equal(calls.length, 1);
    assert.equal(timers.pendingCount(), 0);
    pending.shift()!(okJson({ state: "one" }));
    await flush();
    assert.deepEqual(received, [{ state: "one" }]);
    assert.equal(timers.pendingCount(), 1);
    assert.deepEqual(timers.delays, [1000]);

    timers.advance(999);
    assert.equal(calls.length, 1);
    timers.advance(1);
    assert.equal(calls.length, 2);
    pending.shift()!(okJson({ state: "two" }));
    await flush();
    assert.deepEqual(received, [{ state: "one" }, { state: "two" }]);

    poller.stop();
    assert.equal(poller.isRunning(), false);
    assert.equal(timers.pendingCount(), 0);
  });

  it("pauses while hidden, aborts in-flight fetch, and refreshes on visible", async () => {
    const timers = createFakeTimers();
    let hidden = false;
    const visibilityListeners: Array<() => void> = [];
    const pending: Array<{
      resolve: (response: PollResponseLike) => void;
      reject: (error: unknown) => void;
    }> = [];
    const signals: AbortSignal[] = [];
    const received: unknown[] = [];
    const errors: unknown[] = [];

    const poller = createPoller({
      url: "/api/live",
      intervalMs: 5000,
      fetchImpl: (_url, init) => {
        signals.push(init.signal);
        return new Promise<PollResponseLike>((resolve, reject) => {
          pending.push({ resolve, reject });
          init.signal.addEventListener("abort", () => reject(new Error("aborted")));
        });
      },
      onData: (data) => received.push(data),
      onError: (error) => errors.push(error),
      isHidden: () => hidden,
      subscribeVisibility: (listener) => {
        visibilityListeners.push(listener);
        return () => {
          const index = visibilityListeners.indexOf(listener);
          if (index >= 0) visibilityListeners.splice(index, 1);
        };
      },
      setTimeoutImpl: timers.setTimeoutImpl,
      clearTimeoutImpl: timers.clearTimeoutImpl,
    });

    poller.start();
    assert.equal(signals.length, 1);
    pending.shift()!.resolve(okJson({ n: 1 }));
    await flush();
    assert.deepEqual(received, [{ n: 1 }]);
    assert.equal(timers.pendingCount(), 1);

    hidden = true;
    visibilityListeners[0]?.();
    assert.equal(timers.pendingCount(), 0);
    timers.advance(20_000);
    assert.equal(signals.length, 1);

    hidden = false;
    visibilityListeners[0]?.();
    assert.equal(signals.length, 2);
    assert.equal(signals[1]!.aborted, false);

    // Hidden again mid-flight aborts the request without reporting an error.
    hidden = true;
    visibilityListeners[0]?.();
    assert.equal(signals[1]!.aborted, true);
    await flush();
    assert.equal(errors.length, 0);
    assert.deepEqual(received, [{ n: 1 }]);
    assert.equal(timers.pendingCount(), 0);

    hidden = false;
    visibilityListeners[0]?.();
    assert.equal(signals.length, 3);
    pending.pop()!.resolve(okJson({ n: 2 }));
    await flush();
    assert.deepEqual(received, [{ n: 1 }, { n: 2 }]);

    poller.stop();
    assert.equal(visibilityListeners.length, 0);
    timers.advance(10_000);
    assert.equal(signals.length, 3);
  });

  it("reports errors and keeps polling until stop aborts in-flight work", async () => {
    const timers = createFakeTimers();
    const pending: Array<{
      resolve: (response: PollResponseLike) => void;
      reject: (error: unknown) => void;
    }> = [];
    const signals: AbortSignal[] = [];
    const errors: unknown[] = [];
    let calls = 0;

    const poller = createPoller({
      url: "/api/flaky",
      intervalMs: 1000,
      fetchImpl: (_url, init) => {
        calls += 1;
        signals.push(init.signal);
        return new Promise<PollResponseLike>((resolve, reject) => {
          pending.push({ resolve, reject });
          init.signal.addEventListener("abort", () => reject(new Error("aborted")));
        });
      },
      onData: () => {
        assert.fail("onData must not run for a failed response");
      },
      onError: (error) => errors.push(error),
      isHidden: () => false,
      subscribeVisibility: () => () => {},
      setTimeoutImpl: timers.setTimeoutImpl,
      clearTimeoutImpl: timers.clearTimeoutImpl,
    });

    poller.start();
    pending.shift()!.resolve({ ok: false, status: 503, json: async () => ({}) });
    await flush();
    assert.equal(errors.length, 1);
    assert.match(String(errors[0]), /HTTP 503/);
    assert.equal(timers.pendingCount(), 1);

    timers.advance(1000);
    assert.equal(calls, 2);
    assert.equal(signals[1]!.aborted, false);
    poller.stop();
    assert.equal(signals[1]!.aborted, true);
    assert.equal(timers.pendingCount(), 0);
    await flush();
    assert.equal(errors.length, 1);
    timers.advance(5000);
    assert.equal(calls, 2);
  });
});

interface FakeSseSource extends SseSourceLike {
  closed: boolean;
  emitOpen(): void;
  emitError(): void;
  emit(type: string, data: unknown): void;
}

function createFakeSseSource(): FakeSseSource {
  const listeners = new Map<string, Array<(event: { data?: unknown }) => void>>();
  const source: FakeSseSource = {
    onopen: null,
    onerror: null,
    closed: false,
    addEventListener(type, listener) {
      const list = listeners.get(type) ?? [];
      list.push(listener);
      listeners.set(type, list);
    },
    close() {
      source.closed = true;
    },
    emitOpen() {
      source.onopen?.({});
    },
    emitError() {
      source.onerror?.({});
    },
    emit(type, data) {
      for (const listener of listeners.get(type) ?? []) listener({ data });
    },
  };
  return source;
}

describe("SSE helpers", () => {
  it("accepts only same-origin credential-free SSE URLs and parses payloads", () => {
    assert.equal(isSafeSseUrl("/session/slug/events"), true);
    assert.equal(isSafeSseUrl("/session/slug/events?filter=active"), true);
    assert.equal(isSafeSseUrl("/session/slug/events?token=abc"), false);
    assert.equal(isSafeSseUrl("/session/slug/events?api_key=abc"), false);
    assert.equal(isSafeSseUrl("/session/slug/events?access_token=abc"), false);
    assert.equal(isSafeSseUrl("/session/slug/events?password=abc"), false);
    assert.equal(isSafeSseUrl("https://cdn.example.net/events"), false);
    assert.equal(isSafeSseUrl("//cdn.example.net/events"), false);
    assert.equal(isSafeSseUrl(""), false);

    assert.equal(parseSsePayload("[DONE]"), "[DONE]");
    assert.deepEqual(parseSsePayload('{"n":1}'), { n: 1 });
    assert.equal(parseSsePayload("plain text"), "plain text");

    assert.throws(
      () =>
        createSseClient({
          url: "/events?token=secret",
          eventSourceFactory: createFakeSseSource,
          onMessage: () => {},
        }),
      /unsafe SSE URL/,
    );
  });

  it("delivers named events and reconnects with capped backoff, resetting after open", () => {
    const timers = createFakeTimers();
    const sources: FakeSseSource[] = [];
    const messages: Array<{ data: string; event: string }> = [];
    const errors: unknown[] = [];

    const client = createSseClient({
      url: "/session/slug/events",
      events: ["update", "update"],
      eventSourceFactory: () => {
        const source = createFakeSseSource();
        sources.push(source);
        return source;
      },
      onMessage: (data, event) => messages.push({ data, event }),
      onError: (error) => errors.push(error),
      baseDelayMs: 100,
      maxDelayMs: 250,
      setTimeoutImpl: timers.setTimeoutImpl,
      clearTimeoutImpl: timers.clearTimeoutImpl,
    });

    client.start();
    assert.equal(sources.length, 1);
    assert.equal(client.isOpen(), false);
    sources[0]!.emit("message", "hello");
    sources[0]!.emit("update", '{"n":1}');
    assert.deepEqual(messages, [
      { data: "hello", event: "message" },
      { data: '{"n":1}', event: "update" },
    ]);
    sources[0]!.emitOpen();
    assert.equal(client.isOpen(), true);

    sources[0]!.emitError();
    assert.equal(sources[0]!.closed, true);
    assert.equal(client.isOpen(), false);
    assert.equal(errors.length, 1);
    assert.deepEqual(timers.delays, [100]);

    timers.advance(99);
    assert.equal(sources.length, 1);
    timers.advance(1);
    assert.equal(sources.length, 2);
    sources[1]!.emitError();
    assert.deepEqual(timers.delays, [100, 200]);

    timers.advance(200);
    assert.equal(sources.length, 3);
    sources[2]!.emitError();
    assert.deepEqual(timers.delays, [100, 200, 250]);

    timers.advance(250);
    assert.equal(sources.length, 4);
    sources[3]!.emitOpen();
    assert.equal(client.isOpen(), true);
    sources[3]!.emitError();
    assert.deepEqual(timers.delays, [100, 200, 250, 100]);

    timers.advance(100);
    assert.equal(sources.length, 5);
    sources[4]!.emitOpen();
    client.stop();
    assert.equal(sources[4]!.closed, true);
    assert.equal(client.isOpen(), false);
    assert.equal(timers.pendingCount(), 0);
    timers.advance(10_000);
    assert.equal(sources.length, 5);
  });
});

describe("confirm forms", () => {
  it("prevents submit only when the confirmation is rejected and cleans up", () => {
    class FakeForm {
      listeners: Array<(event: Event) => void> = [];
      getAttribute(name: string): string | null {
        return name === "data-confirm" ? "Delete 3 items?" : null;
      }
      addEventListener(type: string, listener: (event: Event) => void): void {
        if (type === "submit") this.listeners.push(listener);
      }
      removeEventListener(type: string, listener: (event: Event) => void): void {
        if (type !== "submit") return;
        const index = this.listeners.indexOf(listener);
        if (index >= 0) this.listeners.splice(index, 1);
      }
    }
    const form = new FakeForm();
    const doc = {
      querySelectorAll: (selector: string) => (selector === "form[data-confirm]" ? [form] : []),
    } as unknown as Document;

    const prompts: string[] = [];
    let answer = false;
    const dispose = initConfirmForms(doc, (message) => {
      prompts.push(message);
      return answer;
    });
    assert.equal(confirmMessage(form as unknown as Element), "Delete 3 items?");
    assert.equal(form.listeners.length, 1);

    const submit = (): boolean => {
      let prevented = false;
      const event = {
        preventDefault: () => {
          prevented = true;
        },
        stopPropagation: () => {},
      } as unknown as Event;
      for (const listener of [...form.listeners]) listener(event);
      return prevented;
    };

    assert.equal(submit(), true);
    assert.deepEqual(prompts, ["Delete 3 items?"]);
    answer = true;
    assert.equal(submit(), false);
    dispose();
    assert.equal(form.listeners.length, 0);
  });

  it("falls back to a generic prompt for empty or true data-confirm values", () => {
    const element = (value: string | null): Element =>
      ({
        getAttribute: (name: string) => (name === "data-confirm" ? value : null),
      }) as unknown as Element;
    assert.equal(confirmMessage(element("")), "Are you sure?");
    assert.equal(confirmMessage(element(null)), "Are you sure?");
    assert.equal(confirmMessage(element("true")), "Are you sure?");
    assert.equal(confirmMessage(element("false")), "");
    assert.equal(confirmMessage(element("  Publish?  ")), "Publish?");
  });
});
