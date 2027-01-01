// Shared Glue UI shell entry point.
// Every behavior is an opt-in progressive enhancement driven by data attributes;
// pages stay usable without this bundle.

import {
  formatLocalTimestamp,
  initConfirmForms,
  initLivePolling,
  initSse,
} from "./helpers.js";
import {
  initMirko,
  initMirkoFilterMenus,
  initMirkoNotifications,
  initMirkoTabBadges,
} from "./mirko.js";
import { initSa3 } from "./sa3.js";
import { initScasCompareNav } from "./scas.js";
import { initAnalyticsGallery } from "./analytics.js";
import { initSpecsSearch } from "./specs.js";

export * from "./helpers.js";
export * from "./mirko.js";
export * from "./sa3.js";
export * from "./scas.js";
export * from "./analytics.js";
export * from "./specs.js";

/** Enhance `<time data-timestamp="...">` elements with deterministic local 24h text. */
function initTimestamps(doc: Document = document): void {
  const nodes = Array.from(doc.querySelectorAll<HTMLTimeElement>("time[data-timestamp]"));
  for (const node of nodes) {
    const raw = node.getAttribute("data-timestamp") ?? node.getAttribute("datetime") ?? "";
    const formatted = formatLocalTimestamp(raw);
    if (!formatted) continue;
    node.textContent = formatted;
    node.setAttribute("datetime", raw);
  }
}

function boot(doc: Document = document): () => void {
  initTimestamps(doc);
  const stopConfirm = initConfirmForms(doc);
  const stopPolling = initLivePolling(doc);
  const stopSse = initSse(doc);
  const stopSa3 = initSa3(doc);
  const stopMirko = initMirko(doc);
  const stopMirkoFilters = initMirkoFilterMenus(doc);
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
    stopMirkoFilters();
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
