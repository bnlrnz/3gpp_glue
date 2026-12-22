// Thin progressive-enhancement island for the SA3 Document Manager page.
//
// The server remains authoritative: filtering, AST evaluation, tables and
// downloads all work without JavaScript. This module only makes the structured
// filter builder ergonomic, previews the legacy filter text, keeps optional
// advanced text in sync on request, and maintains the select-all/count state
// for TDoc download checkboxes.

// ---------------------------------------------------------------------------
// Legacy filter text helpers (mirror glue-sa3 / glue-web rendering)
// ---------------------------------------------------------------------------

export type Sa3BoolOp = "&" | "|";

/** Known structured-filter field keys (matches `Field::from_legacy_key`). */
export const SA3_FILTER_FIELDS = [
  "title",
  "agenda_desc",
  "source",
  "agenda",
  "spec",
  "type",
  "release",
  "wi",
  "status",
] as const;

const SA3_FILTER_FIELD_SET = new Set<string>(SA3_FILTER_FIELDS);

export interface Sa3Condition {
  field: string;
  values: readonly string[];
  negated: boolean;
}

export interface Sa3StructuredRow {
  field: string;
  value: string;
  negate: boolean;
  /**
   * Operator shown on this row, used between this row and the next condition.
   * Missing/empty defaults to `&`, matching the server form parser.
   */
  opAfter?: string | null;
}

export interface Sa3StructuredFilterResult {
  text: string;
  error: string | null;
}

/**
 * Quote-aware comma splitting, mirroring legacy `parse_filter_keywords`.
 * Values may be separated by commas; a comma inside a double-quoted phrase is
 * preserved, and surrounding whitespace/empty keywords are dropped.
 */
export function parseSa3FilterKeywords(raw: string): string[] {
  const keywords: string[] = [];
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

/**
 * POSIX shell single-quote a token so the legacy `shlex.split` yields the
 * token verbatim. Single quotes use the standard `'\''` escape sequence.
 */
export function shellQuoteSa3(token: string): string {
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

/**
 * Legacy keyword representation: a literal double-quoted value. The Rust
 * builder uses the same wrapping for every canonicalized keyword.
 */
export function quoteSa3Keyword(value: string): string {
  return `"${value.trim()}"`;
}

/** Render `field="v1","v2"` as a shell-quoted legacy condition token. */
export function renderSa3ConditionToken(condition: Sa3Condition): string {
  const values = condition.values
    .map((value) => value.trim())
    .filter((value) => value.length > 0)
    .map((value) => quoteSa3Keyword(value));
  const token = `${condition.field}=${values.join(",")}`;
  return shellQuoteSa3(token);
}

/** Render one condition, including the legacy `~ ` negation prefix. */
export function renderSa3Condition(condition: Sa3Condition): string {
  const token = renderSa3ConditionToken(condition);
  return condition.negated ? `~ ${token}` : token;
}

/** True when legacy parsing would select the boolean path. */
export function usesSa3BooleanPath(text: string): boolean {
  for (const ch of text) {
    if (ch === "&" || ch === "|" || ch === "~") return true;
  }
  return false;
}

/**
 * Render conditions joined with `&`/`|` in left-to-right order, matching
 * `render_boolean_filter` in `glue-sa3`.
 *
 * A lone unnegated condition gets a trailing ` &` (ignored by legacy
 * evaluation) so the raw text selects the boolean path instead of the legacy
 * simple fallback path.
 *
 * Limitation inherited from the legacy tokenizer: it inserts spaces around
 * `&`, `|` and `~` before shell tokenization, even inside quotes. A value
 * containing one of those characters is quoted safely here, but the legacy
 * parser splits it around the operator character (for example `R&D` becomes
 * `R & D`). The server remains authoritative for evaluation.
 */
export function renderSa3BooleanFilter(
  conditions: readonly Sa3Condition[],
  operators: readonly Sa3BoolOp[] = [],
): string {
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

/**
 * Build the informational legacy filter preview from structured rows,
 * matching `build_structured_filter` in `crates/glue-web/src/sa3.rs`:
 * empty rows are skipped; each non-empty row needs a known field and at
 * least one value; operators come from the immediately preceding row (as the
 * server reads `op_0..op_n`); negation renders with `~ `.
 *
 * Returns `{text: "", error: ...}` for invalid/empty input rather than
 * throwing. The preview never replaces server validation.
 */
export function buildSa3StructuredFilter(
  rows: readonly Sa3StructuredRow[],
): Sa3StructuredFilterResult {
  const operators: Array<Sa3BoolOp | null> = [];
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
          error: `Operator after condition ${index + 1} must be '&' or '|', got ${JSON.stringify(raw)}`,
        };
      }
    } else {
      operators.push(null);
    }
  }

  const conditions: Sa3Condition[] = [];
  const conditionOperators: Sa3BoolOp[] = [];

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
        error: `Condition ${index + 1}: unknown field ${JSON.stringify(field)}`,
      };
    }
    const values = parseSa3FilterKeywords(value);
    if (values.length === 0) {
      return {
        text: "",
        error: `Condition ${index + 1}: enter at least one value`,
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
    error: null,
  };
}

// ---------------------------------------------------------------------------
// TDoc select-all state helpers
// ---------------------------------------------------------------------------

export interface TdocCheckboxState {
  checked: boolean;
  disabled?: boolean;
}

export interface TdocSelectionSummary {
  checked: boolean;
  indeterminate: boolean;
  selectedCount: number;
  selectableCount: number;
  totalCount: number;
}

/** Compute select-all checked/indeterminate state for TDoc checkboxes. */
export function summarizeTdocSelection(
  items: readonly TdocCheckboxState[],
): TdocSelectionSummary {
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
    totalCount: items.length,
  };
}

/** Return new states with all selectable checkboxes set to `checked`. */
export function applyTdocSelectAll(
  items: readonly TdocCheckboxState[],
  checked: boolean,
): TdocCheckboxState[] {
  return items.map((item) => ({
    checked: item.disabled ? item.checked : checked,
    disabled: item.disabled,
  }));
}

// ---------------------------------------------------------------------------
// DOM progressive enhancement
// ---------------------------------------------------------------------------

/**
 * Maximum condition rows the builder UI will add.
 * Note: the current `/webui` form parser reads `field_0..2` (three rows), so
 * additional rows are a live preview until the server row capacity is raised.
 */
export const MAX_SA3_CONDITION_ROWS = 8;
/** Keep at least one row so field options remain visible. */
export const MIN_SA3_CONDITION_ROWS = 1;

interface FieldOption {
  value: string;
  label: string;
}

interface PreviewElements {
  code: HTMLElement;
  status: HTMLElement | null;
}

function bind(
  target: EventTarget,
  type: string,
  listener: EventListener,
  disposers: Array<() => void>,
): void {
  target.addEventListener(type, listener);
  disposers.push(() => target.removeEventListener(type, listener));
}

function conditionRows(builder: ParentNode): HTMLElement[] {
  return Array.from(builder.querySelectorAll<HTMLElement>("[data-sa3-condition]"));
}

function fieldSelectFor(row: HTMLElement): HTMLSelectElement | null {
  return (
    row.querySelector<HTMLSelectElement>('select[name^="field_"]') ??
    row.querySelector<HTMLSelectElement>("select")
  );
}

function valueInputFor(row: HTMLElement): HTMLInputElement | null {
  return (
    row.querySelector<HTMLInputElement>('input[name^="value_"]') ??
    row.querySelector<HTMLInputElement>('input[type="text"]')
  );
}

function negateInputFor(row: HTMLElement): HTMLInputElement | null {
  return (
    row.querySelector<HTMLInputElement>('input[name^="negate_"]') ??
    row.querySelector<HTMLInputElement>('input[type="checkbox"]')
  );
}

function operatorSelectFor(wrapper: HTMLElement): HTMLSelectElement | null {
  return (
    wrapper.querySelector<HTMLSelectElement>('select[name^="op_"]') ??
    wrapper.querySelector<HTMLSelectElement>("select")
  );
}

function rowOperatorWrapper(row: HTMLElement): HTMLElement | null {
  const next = row.nextElementSibling;
  if (next instanceof HTMLElement && next.hasAttribute("data-sa3-condition-op")) {
    return next;
  }
  return null;
}

function readFieldOptions(builder: ParentNode): FieldOption[] {
  const select = builder.querySelector<HTMLSelectElement>('select[name^="field_"]');
  if (!select) return [];
  return Array.from(select.options).map((option) => ({
    value: option.value,
    label: option.textContent ?? option.label ?? option.value,
  }));
}

function createOperatorWrapper(doc: Document, index: number): HTMLElement {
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

function createConditionRow(
  doc: Document,
  index: number,
  fieldOptions: readonly FieldOption[],
): HTMLElement {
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

function ensureRemoveButton(doc: Document, row: HTMLElement, index: number): HTMLButtonElement {
  let button = row.querySelector<HTMLButtonElement>("[data-sa3-remove-condition]");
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

function ensureAddButton(doc: Document, builder: HTMLElement): HTMLButtonElement {
  let button = builder.querySelector<HTMLButtonElement>("[data-sa3-add-condition]");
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

function ensurePreviewElement(
  doc: Document,
  form: HTMLElement,
  builder: HTMLElement,
): PreviewElements {
  let code =
    form.querySelector<HTMLElement>("[data-sa3-generated-filter]") ??
    doc.querySelector<HTMLElement>("[data-sa3-generated-filter]");

  if (!code) {
    const paragraph = doc.createElement("p");
    paragraph.className = "muted";
    paragraph.setAttribute("data-sa3-generated-filter-preview", "");
    const strong = doc.createElement("strong");
    strong.textContent = "Generated legacy filter:";
    code = doc.createElement("code");
    code.setAttribute("data-sa3-generated-filter", "");
    const status = doc.createElement("span");
    status.setAttribute("data-sa3-generated-filter-status", "");
    status.className = "muted";
    paragraph.append(strong, " ", code, status);
    builder.insertAdjacentElement("afterend", paragraph);
    return { code, status };
  }

  let status =
    code.parentElement?.querySelector<HTMLElement>("[data-sa3-generated-filter-status]") ??
    null;
  if (!status && code.parentElement) {
    status = doc.createElement("span");
    status.setAttribute("data-sa3-generated-filter-status", "");
    status.className = "muted";
    code.insertAdjacentElement("afterend", status);
  }
  return { code, status };
}

function ensureSyncControl(
  doc: Document,
  form: FormDataLikeRoot,
  advancedTextarea: HTMLTextAreaElement,
): HTMLInputElement {
  const existing = form.querySelector<HTMLInputElement>("[data-sa3-sync-advanced]");
  if (existing) return existing;

  const container =
    form.querySelector<HTMLElement>("[data-sa3-advanced]") ??
    advancedTextarea.parentElement ??
    null;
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

type FormDataLikeRoot = HTMLElement;

function updateBuilderPreview(
  builder: HTMLElement,
  preview: PreviewElements,
  syncCheckbox: HTMLInputElement | null,
  advancedTextarea: HTMLTextAreaElement | null,
): void {
  const rows: Sa3StructuredRow[] = conditionRows(builder).map((row) => {
    const fieldSelect = fieldSelectFor(row);
    const valueInput = valueInputFor(row);
    const negateInput = negateInputFor(row);
    const opWrapper = rowOperatorWrapper(row);
    const opSelect = opWrapper ? operatorSelectFor(opWrapper) : null;
    return {
      field: fieldSelect?.value ?? "",
      value: valueInput?.value ?? "",
      negate: negateInput?.checked ?? false,
      opAfter: opSelect?.value ?? "&",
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

function renumberConditionRows(doc: Document, builder: HTMLElement): void {
  const rows = conditionRows(builder);
  const usedOperators = new Set<Element>();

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

    const labels = row.querySelectorAll<HTMLLabelElement>("label");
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
      const opLabel = opWrapper.querySelector<HTMLLabelElement>("label");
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
    builder.querySelectorAll<HTMLElement>("[data-sa3-condition-op]"),
  );
  for (const wrapper of allOperators) {
    if (!usedOperators.has(wrapper)) wrapper.remove();
  }

  const addButton = ensureAddButton(doc, builder);
  addButton.disabled = rows.length >= MAX_SA3_CONDITION_ROWS;
}

function tagOperatorWrappers(builder: HTMLElement): void {
  for (const row of conditionRows(builder)) {
    const next = row.nextElementSibling;
    if (
      next instanceof HTMLElement &&
      !next.hasAttribute("data-sa3-condition") &&
      !next.hasAttribute("data-sa3-condition-op") &&
      next.querySelector('select[name^="op_"]')
    ) {
      next.setAttribute("data-sa3-condition-op", "");
    }
  }
}

function initFilterBuilders(doc: Document, disposers: Array<() => void>): void {
  const forms = Array.from(doc.querySelectorAll<HTMLFormElement>("[data-sa3-filter-form]"));
  for (const form of forms) {
    const builder = form.querySelector<HTMLElement>("[data-sa3-builder]");
    if (!builder) continue;
    if (conditionRows(builder).length === 0) continue;

    tagOperatorWrappers(builder);
    const fieldOptions = readFieldOptions(builder);
    const preview = ensurePreviewElement(doc, form, builder);

    const advancedTextarea =
      form.querySelector<HTMLTextAreaElement>('[data-sa3-advanced] textarea[name="filter"]') ??
      form.querySelector<HTMLTextAreaElement>('textarea[name="filter"]');
    const syncCheckbox = advancedTextarea
      ? ensureSyncControl(doc, form, advancedTextarea)
      : null;

    renumberConditionRows(doc, builder);

    const updatePreview = (): void => {
      updateBuilderPreview(builder, preview, syncCheckbox, advancedTextarea);
    };

    const onBuilderChange = (): void => {
      updatePreview();
    };
    bind(builder, "input", onBuilderChange, disposers);
    bind(builder, "change", onBuilderChange, disposers);

    const addButton = ensureAddButton(doc, builder);
    const onAddClick = (event: Event): void => {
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

    const onBuilderClick = (event: Event): void => {
      const target = event.target as Element | null;
      if (!target || typeof target.closest !== "function") return;
      const removeButton = target.closest<HTMLButtonElement>("[data-sa3-remove-condition]");
      if (!removeButton || !builder.contains(removeButton)) return;
      event.preventDefault();
      const rows = conditionRows(builder);
      if (rows.length <= MIN_SA3_CONDITION_ROWS) return;
      const row = removeButton.closest<HTMLElement>("[data-sa3-condition]");
      if (!row || !builder.contains(row)) return;
      const opWrapper = rowOperatorWrapper(row);
      opWrapper?.remove();
      row.remove();
      renumberConditionRows(doc, builder);
      updatePreview();
    };
    bind(builder, "click", onBuilderClick, disposers);

    if (syncCheckbox) {
      const onSyncChange = (): void => {
        if (syncCheckbox.checked) updatePreview();
      };
      bind(syncCheckbox, "change", onSyncChange, disposers);
    }

    updatePreview();
  }
}

function ensureDownloadCount(doc: Document, form: HTMLElement): HTMLElement {
  const existing = form.querySelector<HTMLElement>("[data-sa3-download-count]");
  if (existing) return existing;

  const count = doc.createElement("p");
  count.className = "muted";
  count.setAttribute("data-sa3-download-count", "");
  count.setAttribute("aria-live", "polite");
  const button = form.querySelector<HTMLElement>("#downloadBtn, button[type='submit']");
  const row = button?.parentElement ?? null;
  if (row && row.parentElement === form) {
    row.insertAdjacentElement("beforebegin", count);
  } else {
    form.append(count);
  }
  return count;
}

function initDownloadSelections(doc: Document, disposers: Array<() => void>): void {
  const forms = Array.from(doc.querySelectorAll<HTMLElement>("[data-sa3-download-form]"));
  for (const form of forms) {
    const selectAll = form.querySelector<HTMLInputElement>('[data-sa3-select-all="tdoc"]');
    const checkboxes = Array.from(form.querySelectorAll<HTMLInputElement>("[data-sa3-tdoc]"));
    if (!selectAll && checkboxes.length === 0) continue;

    const count = ensureDownloadCount(doc, form);

    const refresh = (): void => {
      const states = checkboxes.map((checkbox) => ({
        checked: checkbox.checked,
        disabled: checkbox.disabled,
      }));
      const summary = summarizeTdocSelection(states);
      if (selectAll) {
        selectAll.checked = summary.checked;
        selectAll.indeterminate = summary.indeterminate;
        selectAll.disabled = summary.selectableCount === 0;
      }
      count.textContent = `${summary.selectedCount} of ${summary.selectableCount} documents selected`;
    };

    const onChange = (event: Event): void => {
      const target = event.target as HTMLInputElement | null;
      if (!target) return;
      if (target === selectAll) {
        const states = checkboxes.map((checkbox) => ({
          checked: checkbox.checked,
          disabled: checkbox.disabled,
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

/**
 * Wire SA3 progressive enhancements within `doc`: structured filter builder
 * rows/preview/optional sync, and TDoc select-all/count state. Every hook is
 * optional and absent elements are ignored so non-SA3 pages and pages without
 * JavaScript keep working.
 */
export function initSa3(doc: Document = document): () => void {
  const disposers: Array<() => void> = [];
  initFilterBuilders(doc, disposers);
  initDownloadSelections(doc, disposers);
  return () => {
    while (disposers.length > 0) {
      const dispose = disposers.pop();
      dispose?.();
    }
  };
}
