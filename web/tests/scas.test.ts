import assert from "node:assert/strict";
import { describe, it } from "node:test";

import { scasDiffNavForHash, type ScasDiffAnchor } from "../src/scas.js";

const anchors: ScasDiffAnchor[] = [
  { id: "change_0", prev: "#change_2", next: "#change_1" },
  { id: "change_1", prev: "#change_0", next: "#change_2" },
  { id: "change_2", prev: "#change_1", next: "#change_0" },
];
const fallback = { prev: "#change_2", next: "#change_0" };

describe("SCAS compare change navigation", () => {
  it("casts the single arrow pair to the surrounded change", () => {
    assert.deepEqual(scasDiffNavForHash("#change_0", anchors, fallback), {
      prev: "#change_2",
      next: "#change_1",
    });
    assert.deepEqual(scasDiffNavForHash("#change_1", anchors, fallback), {
      prev: "#change_0",
      next: "#change_2",
    });
    assert.deepEqual(scasDiffNavForHash("#change_2", anchors, fallback), {
      prev: "#change_1",
      next: "#change_0",
    });
  });

  it("falls back to last/first for empty or non-change targets", () => {
    assert.deepEqual(scasDiffNavForHash("", anchors, fallback), fallback);
    assert.deepEqual(scasDiffNavForHash("#1.1", anchors, fallback), fallback);
    assert.deepEqual(scasDiffNavForHash("#change_99", anchors, fallback), fallback);
  });
});
