"use strict";

const input = document.getElementById("doc-search");
if (input) {
  const collections = Array.from(document.querySelectorAll(".collection"));
  const status = document.getElementById("search-status");
  const initiallyOpen = collections.map(
    (section) => section.querySelector("details").open,
  );
  input.closest("label").hidden = false;
  function filter() {
    const terms = input.value
      .trim()
      .toLocaleLowerCase()
      .split(/\s+/)
      .filter(Boolean);
    let total = 0;
    collections.forEach((section, i) => {
      let matches = 0;
      for (const row of section.querySelectorAll("li")) {
        const text = row.dataset.keywords.toLocaleLowerCase();
        row.hidden = !terms.every((term) => text.includes(term));
        if (!row.hidden) matches += 1;
      }
      section.hidden = matches === 0;
      section.querySelector("details").open = terms.length
        ? matches > 0
        : initiallyOpen[i];
      total += matches;
    });
    status.textContent = terms.length
      ? total
        ? `找到 ${total} 篇文档`
        : "没有找到匹配项，试试 DHT、画质或配对。"
      : "";
  }
  input.addEventListener("input", filter);
  document.addEventListener("keydown", (event) => {
    if (
      event.key === "/" &&
      !event.altKey &&
      !event.ctrlKey &&
      !event.metaKey &&
      event.target !== input
    ) {
      event.preventDefault();
      input.focus();
    }
  });
  const group = collections.find(
    (section) => "#" + section.id === location.hash,
  );
  if (group) group.querySelector("details").open = true;
}

document.addEventListener("DOMContentLoaded", () => {
  if (window.mermaid && document.querySelector(".mermaid")) {
    window.mermaid.initialize({
      startOnLoad: false,
      securityLevel: "strict",
      theme: "neutral",
    });
    window.mermaid
      .run({ querySelector: "pre.mermaid" })
      .catch((error) => console.error("Diagram rendering", error));
  }
});
