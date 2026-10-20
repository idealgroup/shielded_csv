// Page fixes for the published book.

// The imported spec keeps HackMD's `[toc]` marker (see spec/README.md). mdBook
// has no equivalent, so drop the marker and its heading; the sidebar lists the
// sections instead.
for (const p of document.querySelectorAll("main p")) {
  if (p.textContent.trim() === "[toc]") {
    const prev = p.previousElementSibling;
    if (prev && prev.textContent.trim() === "Table of contents") prev.remove();
    p.remove();
  }
}

// The guides link to files outside docs/ (API.md, CONTRIBUTING.md, source
// files). Those resolve on GitHub but are not part of the public book, so show
// them as plain text instead of links that 404.
// This script sits at the book root, so its URL gives the root of every page.
const bookRoot = new URL(".", document.currentScript.src).href;
for (const a of document.querySelectorAll("main a[href]")) {
  const href = a.getAttribute("href");
  if (/^[a-z][a-z0-9+.-]*:|^#|^\//i.test(href)) continue;
  if (!new URL(href, location.href).href.startsWith(bookRoot)) {
    a.replaceWith(...a.childNodes);
  }
}
