"use strict";

const $ = (s) => document.querySelector(s);
const $$ = (s) => [...document.querySelectorAll(s)];
const reduce = matchMedia("(prefers-reduced-motion: reduce)");

function tabs(sel, callback) {
  const list = $$(sel);
  function choose(b) {
    if (b.getAttribute("aria-selected") === "true") return;
    for (const x of list) {
      x.setAttribute("aria-selected", String(x === b));
      x.tabIndex = x === b ? 0 : -1;
    }
    callback(b);
  }
  list.forEach((b, i) => {
    b.addEventListener("click", () => choose(b));
    b.addEventListener("keydown", (e) => {
      let j;
      if (e.key === "ArrowRight") j = (i + 1) % list.length;
      else if (e.key === "ArrowLeft") j = (i + list.length - 1) % list.length;
      else if (e.key === "Home") j = 0;
      else if (e.key === "End") j = list.length - 1;
      else return;
      e.preventDefault();
      list[j].focus();
      choose(list[j]);
    });
  });
  return { list, choose };
}
