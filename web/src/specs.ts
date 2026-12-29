// Thin progressive-enhancement island for the 3GPP Spec Butler page.
//
// The server renders the archive status, search form and initial results; this
// module focuses the search field on load and refreshes the results table from
// `/api/search` as the user types more than three characters. Without
// JavaScript the page remains a normal GET search form.

export interface SpecSearchEntry {
  filename: string;
  format: string;
  fallback: boolean;
  doc_key: string;
  doc_number: string;
  doc_type: string;
  title: string;
  display_title: string;
  release: number | null;
  release_label: string;
  version: string | null;
  version_label: string;
  version_code: string;
  series: string;
  latest: boolean;
  duplicate: boolean;
  size: number;
  mtime: number;
  url: string;
}

export interface SpecSearchResponse {
  query: string;
  count: number;
  total: number;
  latest_only: boolean;
  release: number | null;
  specs: SpecSearchEntry[];
}

/** Minimum typed length before live search kicks in (strictly more than this). */
export const SPECS_LIVE_SEARCH_MIN_LENGTH = 3;

export type SpecsFetch = (input: string, init?: RequestInit) => Promise<Response>;

/** True when the query is long enough to trigger a live search. */
export function shouldLiveSearch(query: string): boolean {
  return query.trim().length > SPECS_LIVE_SEARCH_MIN_LENGTH;
}

/** Build the `/api/search` URL for the current search controls. */
export function buildSpecsSearchUrl(
  endpoint: string,
  query: string,
  release: string,
  latestOnly: boolean,
): string {
  const params = new URLSearchParams();
  params.set("q", query.trim());
  if (release.trim() !== "") params.set("release", release.trim());
  if (latestOnly) params.set("latest", "1");
  return `${endpoint}?${params.toString()}`;
}

/** Message shown when a live search returns no matches. */
export function specsEmptyMessage(query: string): string {
  const trimmed = query.trim();
  return trimmed === ""
    ? "No specifications are indexed yet."
    : `No specifications match “${trimmed}”.`;
}

function createBadge(doc: Document, className: string, text: string): HTMLSpanElement {
  const badge = doc.createElement("span");
  badge.className = className;
  badge.textContent = text;
  return badge;
}

function createResultRow(doc: Document, spec: SpecSearchEntry): HTMLTableRowElement {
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
      createBadge(doc, "pill pill-info", `${spec.format} fallback`),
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

function createResultsTable(doc: Document): HTMLTableSectionElement {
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

/** Render one `/api/search` payload into the results section. */
export function renderSpecsResults(
  doc: Document,
  resultsRoot: HTMLElement,
  payload: SpecSearchResponse,
): void {
  const summary = resultsRoot.querySelector<HTMLElement>("[data-specs-results-summary]");
  if (summary) {
    summary.textContent = `${payload.count} shown · ${payload.total} indexed`;
    summary.hidden = payload.specs.length === 0;
  }
  const content = resultsRoot.querySelector<HTMLElement>("[data-specs-results-content]");
  if (!content) return;

  if (payload.specs.length === 0) {
    const empty = doc.createElement("p");
    empty.className = "muted";
    empty.setAttribute("data-specs-results-empty", "");
    empty.textContent = specsEmptyMessage(payload.query);
    content.replaceChildren(empty);
    return;
  }

  let tbody = content.querySelector<HTMLTableSectionElement>("[data-specs-results-body]");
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

export interface SpecsSearchOptions {
  fetchImpl?: SpecsFetch;
  debounceMs?: number;
}

/** Wire focus-on-load and debounced live search for the Spec Butler page. */
export function initSpecsSearch(
  doc: Document = document,
  options: SpecsSearchOptions = {},
): () => void {
  const form = doc.querySelector<HTMLFormElement>("[data-specs-search]");
  if (!form) return () => {};
  const input = form.querySelector<HTMLInputElement>('input[name="q"]');
  if (!input) return () => {};

  const releaseSelect = form.querySelector<HTMLSelectElement>('select[name="release"]');
  const latestCheckbox = form.querySelector<HTMLInputElement>('input[name="latest"]');
  const resultsRoot = doc.querySelector<HTMLElement>("[data-specs-results]");
  const endpoint = form.getAttribute("data-specs-search-url") || "/api/search";
  const fetchImpl: SpecsFetch =
    options.fetchImpl ?? ((url, init) => globalThis.fetch(url, init));
  const debounceMs = options.debounceMs ?? 200;

  // Keep the cursor in the search field when the page opens.
  if (doc.activeElement !== input && typeof input.focus === "function") {
    input.focus();
  }

  const disposers: Array<() => void> = [];
  let timer: ReturnType<typeof setTimeout> | undefined;
  let controller: AbortController | undefined;
  let requestSeq = 0;

  const clearTimer = (): void => {
    if (timer !== undefined) {
      clearTimeout(timer);
      timer = undefined;
    }
  };

  const abortInFlight = (): void => {
    controller?.abort();
    controller = undefined;
  };

  const runSearch = async (): Promise<void> => {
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
      latestCheckbox?.checked ?? false,
    );
    try {
      const response = await fetchImpl(url, {
        headers: { Accept: "application/json" },
        cache: "no-store",
        signal: current.signal,
      });
      if (!response.ok) return;
      const payload = (await response.json()) as SpecSearchResponse;
      if (seq !== requestSeq || current.signal.aborted) return;
      renderSpecsResults(doc, resultsRoot, payload);
    } catch (error) {
      if ((error as { name?: string } | null)?.name === "AbortError") return;
    }
  };

  const scheduleSearch = (): void => {
    clearTimer();
    if (!shouldLiveSearch(input.value)) {
      abortInFlight();
      return;
    }
    timer = setTimeout(() => {
      timer = undefined;
      void runSearch();
    }, debounceMs);
  };

  const onInput = (): void => scheduleSearch();
  const onFilterChange = (): void => {
    if (shouldLiveSearch(input.value)) scheduleSearch();
  };
  const onSubmit = (): void => {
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
