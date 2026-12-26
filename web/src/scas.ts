// Thin progressive-enhancement island for the SCAS compare page.
//
// The server renders a single previous/next change pair; this module updates
// its hrefs to follow the currently targeted change anchor. Without
// JavaScript the default pair still wraps between the last and first change.

export interface ScasDiffNavTarget {
  prev: string;
  next: string;
}

export interface ScasDiffAnchor {
  id: string;
  prev: string;
  next: string;
}

/** Resolve the previous/next change links for the current URL hash. */
export function scasDiffNavForHash(
  hash: string,
  anchors: readonly ScasDiffAnchor[],
  fallback: ScasDiffNavTarget,
): ScasDiffNavTarget {
  const id = hash.startsWith("#") ? hash.slice(1) : hash;
  if (!id) return fallback;
  const anchor = anchors.find((item) => item.id === id);
  if (!anchor) return fallback;
  return { prev: anchor.prev, next: anchor.next };
}

/** Keep the single SCAS compare previous/next pair in sync with `:target`. */
export function initScasCompareNav(doc: Document = document): () => void {
  const disposers: Array<() => void> = [];
  const roots = Array.from(doc.querySelectorAll<HTMLElement>("[data-diff-nav]"));
  for (const root of roots) {
    const prevLink = root.querySelector<HTMLAnchorElement>("[data-diff-prev-link]");
    const nextLink = root.querySelector<HTMLAnchorElement>("[data-diff-next-link]");
    if (!prevLink || !nextLink) continue;
    const anchors: ScasDiffAnchor[] = Array.from(
      root.querySelectorAll<HTMLElement>("[data-diff-anchor-id]"),
    )
      .map((node) => ({
        id: node.getAttribute("data-diff-anchor-id") ?? "",
        prev: node.getAttribute("data-diff-prev") ?? "",
        next: node.getAttribute("data-diff-next") ?? "",
      }))
      .filter((anchor) => anchor.id !== "" && anchor.prev !== "" && anchor.next !== "");
    const fallback: ScasDiffNavTarget = {
      prev: prevLink.getAttribute("href") ?? "",
      next: nextLink.getAttribute("href") ?? "",
    };
    const apply = (hash: string): void => {
      const target = scasDiffNavForHash(hash, anchors, fallback);
      if (!target.prev || !target.next) return;
      prevLink.setAttribute("href", target.prev);
      nextLink.setAttribute("href", target.next);
    };
    const win = doc.defaultView;
    const onHash = (): void => apply(win?.location.hash ?? "");
    apply(win?.location.hash ?? "");
    win?.addEventListener("hashchange", onHash);
    disposers.push(() => win?.removeEventListener("hashchange", onHash));
  }
  return () => {
    for (const dispose of disposers) dispose();
  };
}
