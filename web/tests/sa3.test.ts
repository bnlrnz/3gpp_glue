import assert from "node:assert/strict";
import { describe, it } from "node:test";

import {
  applyTdocSelectAll,
  buildSa3StructuredFilter,
  initSa3,
  parseSa3FilterKeywords,
  quoteSa3Keyword,
  renderSa3BooleanFilter,
  renderSa3Condition,
  renderSa3ConditionToken,
  shellQuoteSa3,
  summarizeTdocSelection,
  usesSa3BooleanPath,
  type Sa3StructuredRow,
} from "../src/sa3.js";

const row = (
  field: string,
  value: string,
  opAfter: string = "&",
  negate = false,
): Sa3StructuredRow => ({ field, value, negate, opAfter });

describe("SA3 legacy filter text helpers", () => {
  it("splits keywords with legacy quote-aware commas", () => {
    assert.deepEqual(parseSa3FilterKeywords("SCAS, Nokia"), ["SCAS", "Nokia"]);
    assert.deepEqual(
      parseSa3FilterKeywords('"Other security title", "SCAS Security"'),
      ["Other security title", "SCAS Security"],
    );
    assert.deepEqual(parseSa3FilterKeywords('"a,b", c'), ["a,b", "c"]);
    assert.deepEqual(parseSa3FilterKeywords('"unclosed, phrase'), ["unclosed,phrase"]);
    assert.deepEqual(parseSa3FilterKeywords('"" ,  , SCAS'), ["SCAS"]);
    assert.deepEqual(parseSa3FilterKeywords("   "), []);
  });

  it("quotes shell tokens and legacy keywords safely", () => {
    assert.equal(shellQuoteSa3('title="SCAS"'), `'title="SCAS"'`);
    assert.equal(shellQuoteSa3("O'Reilly"), `'O'\\''Reilly'`);
    assert.equal(shellQuoteSa3("a b,c\\d"), "'a b,c\\d'");
    assert.equal(quoteSa3Keyword("  post quantum  "), '"post quantum"');
    assert.equal(renderSa3ConditionToken({ field: "title", values: ["SCAS"], negated: false }), `'title="SCAS"'`);
    assert.equal(
      renderSa3Condition({ field: "source", values: ["BSI"], negated: true }),
      `~ 'source="BSI"'`,
    );
    assert.equal(usesSa3BooleanPath(`'title="SCAS"'`), false);
    assert.equal(usesSa3BooleanPath(`'source="BSI"' | 'title="A"'`), true);
    assert.equal(
      renderSa3BooleanFilter(
        [
          { field: "title", values: ["A"], negated: false },
          { field: "source", values: ["BSI"], negated: false },
        ],
        ["|"],
      ),
      `'title="A"' | 'source="BSI"'`,
    );
    assert.equal(renderSa3BooleanFilter([]), "");
  });

  it("builds AND/OR/negated expressions with trailing legacy boolean marker", () => {
    assert.equal(
      buildSa3StructuredFilter([row("title", "SCAS"), row("source", "Nokia")]).text,
      `'title="SCAS"' & 'source="Nokia"'`,
    );
    assert.equal(
      buildSa3StructuredFilter([row("title", "SCAS", "|"), row("source", "Nokia")]).text,
      `'title="SCAS"' | 'source="Nokia"'`,
    );
    assert.equal(
      buildSa3StructuredFilter([row("title", "SCAS")]).text,
      `'title="SCAS"' &`,
    );
    assert.equal(
      buildSa3StructuredFilter([row("source", "BSI", "&", true)]).text,
      `~ 'source="BSI"'`,
    );
    assert.equal(
      buildSa3StructuredFilter([row("title", "SCAS"), row("source", "BSI", "&", true)]).text,
      `'title="SCAS"' & ~ 'source="BSI"'`,
    );
    assert.equal(
      buildSa3StructuredFilter([row("title", "SCAS", "|"), row("source", "BSI")]).error,
      null,
    );
  });

  it("canonicalizes values with spaces, commas, quotes and apostrophes", () => {
    assert.equal(
      buildSa3StructuredFilter([row("title", "SCAS, Nokia")]).text,
      `'title="SCAS","Nokia"' &`,
    );
    assert.equal(
      buildSa3StructuredFilter([
        row("title", '"Other security title", "SCAS Security"'),
      ]).text,
      `'title="Other security title","SCAS Security"' &`,
    );
    assert.equal(
      buildSa3StructuredFilter([row("title", '"post quantum"')]).text,
      `'title="post quantum"' &`,
    );
    assert.equal(
      buildSa3StructuredFilter([row("title", 'a"b')]).text,
      `'title="a"b"' &`,
    );
    assert.equal(
      buildSa3StructuredFilter([row("title", "O'Reilly")]).text,
      `'title="O'\\''Reilly"' &`,
    );
  });

  it("keeps quoted operator characters while documenting the legacy tokenizer limitation", () => {
    // The builder still quotes safely, but legacy tokenization inserts spaces
    // around & | ~ even inside quotes. The text is not lossless for these
    // values; the server remains authoritative.
    assert.equal(buildSa3StructuredFilter([row("title", "R&D")]).text, `'title="R&D"'`);
    assert.equal(buildSa3StructuredFilter([row("title", "a|b")]).text, `'title="a|b"'`);
    assert.equal(buildSa3StructuredFilter([row("title", "a~b")]).text, `'title="a~b"'`);
    assert.equal(usesSa3BooleanPath(`'title="R&D"'`), true);
  });

  it("skips empty rows and uses operators around non-empty conditions", () => {
    assert.equal(
      buildSa3StructuredFilter([
        row("", "", "&"),
        row("title", "A", "|"),
        row("source", "B"),
      ]).text,
      `'title="A"' | 'source="B"'`,
    );
    assert.equal(
      buildSa3StructuredFilter([
        row("title", "A", "|"),
        row("source", "B", "&"),
        row("", "", "|"),
      ]).text,
      `'title="A"' | 'source="B"'`,
    );
    // Matches server extraction: the operator is read from op_(index-1) on
    // the immediately preceding row, even when that row is blank.
    assert.equal(
      buildSa3StructuredFilter([
        row("title", "A", "|"),
        row("", "", "&"),
        row("source", "B"),
      ]).text,
      `'title="A"' & 'source="B"'`,
    );
    // Trailing row operator is ignored (Rust parser pushes None for the last row).
    assert.equal(
      buildSa3StructuredFilter([
        row("title", "A", "|"),
        row("source", "B", "xor"),
      ]).text,
      `'title="A"' | 'source="B"'`,
    );
  });

  it("reports invalid structured rows without throwing", () => {
    assert.equal(
      buildSa3StructuredFilter([row("", "", "&")]).error,
      "Please enter at least one structured filter condition",
    );
    assert.equal(
      buildSa3StructuredFilter([{ field: "", value: "x", negate: false }]).error,
      "Condition 1: select a field",
    );
    assert.equal(
      buildSa3StructuredFilter([row("bogus", "x")]).error,
      'Condition 1: unknown field "bogus"',
    );
    assert.equal(
      buildSa3StructuredFilter([row("title", "   ")]).error,
      "Condition 1: enter at least one value",
    );
    assert.equal(
      buildSa3StructuredFilter([{ field: "", value: "", negate: true }]).error,
      "Condition 1: select a field",
    );
    const invalidOp = buildSa3StructuredFilter([row("title", "A", "xor"), row("source", "B")]);
    assert.equal(invalidOp.text, "");
    assert.match(invalidOp.error ?? "", /Operator after condition 1/);
  });
});

describe("SA3 TDoc select-all helpers", () => {
  it("computes checked, indeterminate, selected and selectable counts", () => {
    assert.deepEqual(summarizeTdocSelection([]), {
      checked: false,
      indeterminate: false,
      selectedCount: 0,
      selectableCount: 0,
      totalCount: 0,
    });
    assert.deepEqual(
      summarizeTdocSelection([{ checked: false }, { checked: false }, { checked: false }]),
      {
        checked: false,
        indeterminate: false,
        selectedCount: 0,
        selectableCount: 3,
        totalCount: 3,
      },
    );
    assert.deepEqual(
      summarizeTdocSelection([{ checked: true }, { checked: false }, { checked: false }]),
      {
        checked: false,
        indeterminate: true,
        selectedCount: 1,
        selectableCount: 3,
        totalCount: 3,
      },
    );
    assert.deepEqual(
      summarizeTdocSelection([{ checked: true }, { checked: true }, { checked: true }]),
      {
        checked: true,
        indeterminate: false,
        selectedCount: 3,
        selectableCount: 3,
        totalCount: 3,
      },
    );
  });

  it("ignores disabled rows for select-all state and toggling", () => {
    const items = [
      { checked: false, disabled: false },
      { checked: true, disabled: true },
      { checked: true, disabled: false },
    ];
    assert.deepEqual(summarizeTdocSelection(items), {
      checked: false,
      indeterminate: true,
      selectedCount: 1,
      selectableCount: 2,
      totalCount: 3,
    });
    assert.deepEqual(applyTdocSelectAll(items, true), [
      { checked: true, disabled: false },
      { checked: true, disabled: true },
      { checked: true, disabled: false },
    ]);
    assert.deepEqual(applyTdocSelectAll(items, false), [
      { checked: false, disabled: false },
      { checked: true, disabled: true },
      { checked: false, disabled: false },
    ]);
  });
});

describe("SA3 DOM guard", () => {
  it("initSa3 is a no-op when SA3 hooks are absent", () => {
    const doc = {
      querySelectorAll: (_selector: string) => [],
    } as unknown as Document;
    const dispose = initSa3(doc);
    assert.equal(typeof dispose, "function");
    dispose();
  });
});
