import assert from "node:assert/strict";
import { describe, it } from "node:test";

import {
  buildSpecsSearchUrl,
  shouldLiveSearch,
  specsEmptyMessage,
} from "../src/specs.js";

describe("Spec Butler live search helpers", () => {
  it("only triggers live search when more than three characters are typed", () => {
    assert.equal(shouldLiveSearch(""), false);
    assert.equal(shouldLiveSearch("33"), false);
    assert.equal(shouldLiveSearch("333"), false);
    assert.equal(shouldLiveSearch("3332"), true);
    assert.equal(shouldLiveSearch("  33.328  "), true);
    assert.equal(shouldLiveSearch("  33  "), false);
  });

  it("builds the API search query with release and latest filters", () => {
    assert.equal(buildSpecsSearchUrl("/api/search", " 33.328 ", "", false), "/api/search?q=33.328");
    assert.equal(
      buildSpecsSearchUrl("/api/search", "33.328", "17", true),
      "/api/search?q=33.328&release=17&latest=1",
    );
  });

  it("formats empty result messages consistently with the server", () => {
    assert.equal(specsEmptyMessage(""), "No specifications are indexed yet.");
    assert.equal(specsEmptyMessage("nevermatchzzz"), "No specifications match “nevermatchzzz”.");
  });
});
