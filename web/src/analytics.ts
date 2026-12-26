// Thin progressive-enhancement island for the Hub Analytics gallery.
//
// The server renders the grid, chips and preview dialog skeleton; without this
// module every tile is still a normal artifact link and the dialog stays
// unused. Filtering and preview are local enhancements only.

interface GalleryTile extends HTMLAnchorElement {
  readonly dataset: DOMStringMap;
}

const PREVIEW_TEXT_LIMIT = 2_000_000;

function parseSidecarHeader(text: string): Record<string, string> {
  const meta: Record<string, string> = {};
  for (const line of text.split("\n")) {
    if (line.trim() === "# ---") break;
    if (!line.startsWith("# ")) break;
    const body = line.slice(2).trim();
    const colon = body.indexOf(":");
    if (colon <= 0) continue;
    meta[body.slice(0, colon).trim().toLowerCase()] = body.slice(colon + 1).trim();
  }
  return meta;
}

function tileCategories(tile: HTMLElement): string[] {
  const raw = tile.dataset.categories ?? "";
  return raw.split(/\s+/).filter(Boolean);
}

function isImageTile(tile: HTMLElement): boolean {
  const kind = tile.dataset.kind ?? "";
  return kind === "png" || kind === "gif";
}

export function initAnalyticsGallery(doc: Document = document): () => void {
  const gallery = doc.querySelector<HTMLElement>("[data-analytics-gallery]");
  if (!gallery) return () => {};
  const tiles = Array.from(gallery.querySelectorAll<GalleryTile>("[data-gallery-tile]"));
  const chips = Array.from(doc.querySelectorAll<HTMLButtonElement>("[data-gallery-filter]"));
  const empty = doc.querySelector<HTMLElement>("[data-gallery-empty]");
  const dialog = doc.querySelector<HTMLDialogElement>("#analytics-preview");
  if (tiles.length === 0) return () => {};

  const disposers: Array<() => void> = [];
  let activeFilter = "all";
  let visibleTiles: GalleryTile[] = tiles.slice();
  let currentIndex = -1;
  let previewToken = 0;

  const titleEl = doc.querySelector<HTMLElement>("#analytics-preview-title");
  const metaEl = doc.querySelector<HTMLElement>("#analytics-preview-meta");
  const captionEl = doc.querySelector<HTMLElement>("#analytics-preview-caption");
  const bodyEl = doc.querySelector<HTMLElement>("#analytics-preview-body");
  const downloadEl = doc.querySelector<HTMLAnchorElement>("#analytics-preview-download");
  const sidecarEl = doc.querySelector<HTMLAnchorElement>("#analytics-preview-sidecar");
  const closeButton = dialog?.querySelector<HTMLButtonElement>("[data-preview-close]");
  const prevButton = dialog?.querySelector<HTMLButtonElement>("[data-preview-prev]");
  const nextButton = dialog?.querySelector<HTMLButtonElement>("[data-preview-next]");

  const applyFilter = (value: string): void => {
    activeFilter = value;
    visibleTiles = [];
    for (const tile of tiles) {
      const matches =
        value === "all" || tileCategories(tile).includes(value);
      tile.hidden = !matches;
      if (matches) visibleTiles.push(tile);
    }
    for (const chip of chips) {
      const active = (chip.dataset.galleryFilter ?? "all") === activeFilter;
      chip.classList.toggle("active", active);
      chip.setAttribute("aria-pressed", active ? "true" : "false");
    }
    if (empty) empty.hidden = visibleTiles.length > 0;
  };

  for (const chip of chips) {
    const onClick = (): void => applyFilter(chip.dataset.galleryFilter ?? "all");
    chip.addEventListener("click", onClick);
    disposers.push(() => chip.removeEventListener("click", onClick));
  }

  const closePreview = (): void => {
    if (!dialog) return;
    if (dialog.open) {
      if (typeof dialog.close === "function") dialog.close();
      else dialog.removeAttribute("open");
    }
  };

  const loadPreview = (index: number): void => {
    if (!dialog) return;
    const tile = visibleTiles[index];
    if (!tile) return;
    currentIndex = index;
    const token = ++previewToken;
    const title = tile.dataset.title || tile.dataset.download || "Artifact";
    const href = tile.getAttribute("href") ?? "#";
    const sidecarHref = tile.dataset.sidecarHref ?? "";
    const hasSidecar = tile.dataset.hasSidecar === "true" && sidecarHref !== "";

    if (titleEl) titleEl.textContent = title;
    if (metaEl) {
      metaEl.textContent = [tile.dataset.recipe, tile.dataset.created]
        .filter(Boolean)
        .join(" · ");
    }
    if (captionEl) captionEl.textContent = tile.dataset.caption ?? "";
    if (bodyEl) bodyEl.replaceChildren();
    if (downloadEl) {
      downloadEl.href = href;
      downloadEl.setAttribute("download", tile.dataset.download || "artifact");
      downloadEl.textContent = `Download ${tile.dataset.download || "artifact"}`;
    }
    if (sidecarEl) {
      if (hasSidecar) {
        sidecarEl.href = sidecarHref;
        sidecarEl.setAttribute(
          "download",
          tile.dataset.sidecarName || "data.txt",
        );
        sidecarEl.textContent = `Download data ${tile.dataset.sidecarName || "(.txt)"}`;
        sidecarEl.hidden = false;
      } else {
        sidecarEl.hidden = true;
        sidecarEl.removeAttribute("href");
      }
    }
    if (prevButton) prevButton.disabled = index <= 0;
    if (nextButton) nextButton.disabled = index >= visibleTiles.length - 1;

    if (!dialog.open) {
      if (typeof dialog.showModal === "function") {
        try {
          dialog.showModal();
        } catch {
          dialog.setAttribute("open", "");
        }
      } else {
        dialog.setAttribute("open", "");
      }
    }

    if (isImageTile(tile)) {
      if (bodyEl) {
        const image = doc.createElement("img");
        image.src = href;
        image.alt = title;
        bodyEl.append(image);
      }
      if (hasSidecar && captionEl) {
        fetch(sidecarHref, { cache: "no-store" })
          .then((response) => (response.ok ? response.text() : ""))
          .then((text) => {
            if (token !== previewToken || !text) return;
            const meta = parseSidecarHeader(text);
            if (meta.description) captionEl.textContent = meta.description;
          })
          .catch(() => {});
      }
      return;
    }

    if (captionEl) captionEl.textContent = tile.dataset.caption ?? "";
    fetch(href, { cache: "no-store" })
      .then((response) => {
        if (!response.ok) throw new Error(`HTTP ${response.status}`);
        return response.text();
      })
      .then((text) => {
        if (token !== previewToken || !bodyEl) return;
        const pre = doc.createElement("pre");
        pre.textContent =
          text.length > PREVIEW_TEXT_LIMIT
            ? `${text.slice(0, PREVIEW_TEXT_LIMIT)}\n\n… preview truncated`
            : text;
        bodyEl.replaceChildren(pre);
      })
      .catch((error: unknown) => {
        if (token !== previewToken || !bodyEl) return;
        const message = doc.createElement("p");
        message.className = "muted";
        message.textContent = `Could not load preview: ${String(error)}`;
        bodyEl.replaceChildren(message);
      });
  };

  const stepPreview = (delta: number): void => {
    const next = currentIndex + delta;
    if (next < 0 || next >= visibleTiles.length) return;
    loadPreview(next);
  };

  for (const tile of tiles) {
    const onClick = (event: MouseEvent): void => {
      if (event.defaultPrevented || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) {
        return;
      }
      if (event.button !== 0) return;
      const index = visibleTiles.indexOf(tile);
      if (index < 0) return;
      event.preventDefault();
      loadPreview(index);
    };
    tile.addEventListener("click", onClick);
    disposers.push(() => tile.removeEventListener("click", onClick));
  }

  if (dialog) {
    const onClose = (): void => {
      previewToken += 1;
      currentIndex = -1;
    };
    const onBackdrop = (event: MouseEvent): void => {
      if (event.target === dialog) closePreview();
    };
    const onKeydown = (event: KeyboardEvent): void => {
      if (event.key === "ArrowLeft") {
        event.preventDefault();
        stepPreview(-1);
      } else if (event.key === "ArrowRight") {
        event.preventDefault();
        stepPreview(1);
      }
    };
    dialog.addEventListener("close", onClose);
    dialog.addEventListener("click", onBackdrop);
    dialog.addEventListener("keydown", onKeydown);
    disposers.push(() => {
      dialog.removeEventListener("close", onClose);
      dialog.removeEventListener("click", onBackdrop);
      dialog.removeEventListener("keydown", onKeydown);
    });
  }
  if (closeButton) {
    const onClick = (): void => closePreview();
    closeButton.addEventListener("click", onClick);
    disposers.push(() => closeButton.removeEventListener("click", onClick));
  }
  if (prevButton) {
    const onClick = (): void => stepPreview(-1);
    prevButton.addEventListener("click", onClick);
    disposers.push(() => prevButton.removeEventListener("click", onClick));
  }
  if (nextButton) {
    const onClick = (): void => stepPreview(1);
    nextButton.addEventListener("click", onClick);
    disposers.push(() => nextButton.removeEventListener("click", onClick));
  }

  applyFilter(activeFilter);

  return () => {
    for (const dispose of disposers) dispose();
  };
}
