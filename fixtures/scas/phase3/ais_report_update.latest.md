# BSI NESAS SCAS baseline update report

- Generated: test
- Verzeichnisse (old): `<TMP>/ais/Verzeichnisse.pdf`
- Verzeichnisse (new): not yet released — new versions taken from latest editions in scas.db / 3GPP archive
- New-version source: latest 3GPP edition in DB
- AIS N2: version 9.9

## 1. Summary: approved version changes

| Spec | Old approved | New | Status | Changed | Added | Removed | Unchanged |
|---|---|---|---|---|---|---|---|
| TS 33.999 | 19.1.0 | 19.2.0 | <span class="pill warn">updated</span> | 1 | 0 | 0 | 1 |
| TS 33.117 | 20.1.0 | - | no DB ingestion (version only) | 0 | 0 | 0 | 0 |

## 2. SCAS test-case changes per document

### TS 33.999: 19.1.0 → 19.2.0

1 changed, 0 added, 0 removed, 1 unchanged.

| Status | Section | Test | Changed fields |
|---|---|---|---|
| changed | 4.2.9.1 | TC_FANCY | Test purpose, Execution steps |

#### 4.2.9.1 Fancy things (TC_FANCY)
- **Test purpose**
  - old: Verify the old thing works and the extra thing helps.
  - new: Verify the extra thing helps after refinement.
- **Execution steps**
  - old: 1) Do the step.
  - new: 1) Do the refined step.

## 3. AIS N2 refinement impact

| Refinement | Test | Valid as of | Baseline | Baseline changed? | Verdict | Spans not unaffected |
|---|---|---|---|---|---|---|
| R_33.999_4.2.9.1 | TC_FANCY | 19.1.0 | 19.1.0 → 19.2.0 | <span class="pill warn">yes</span> | <span class="pill warn">covered_identical</span> | 1/2 |

Verdicts: `covered_identical` = new baseline adopted the underlined replacement (refinement can be dropped); `covered_different` = new baseline changed the refined region but differently (refinement needs rework); `KEEP_AS_IS` = refinement still needed (keep it as is); `unaffected` = no-op clarification.

### R_33.999_4.2.9.1 — TC_FANCY

- Baseline: 33999-j10 → 33999-j20; changed fields: Test purpose, Execution steps
- Verdict: <span class="pill warn">covered_identical</span>
- [strike] (Test purpose) “old thing” → <span class="pill warn">covered_identical</span>
- [underline] (Test purpose) “extra thing” → <span class="pill">unaffected</span>

## 4. Non-SCAS specifications (one-shot full-text diff)

### TS 33.117: 20.1.0 → -

- Version change only (no local files supplied via --extra-old-dir/--extra-new-dir).

## 5. Warnings

- None.
