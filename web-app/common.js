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

// Animations: one switch for the page, and nothing runs while it is off screen
const root = document.documentElement;
const motionButtons = $$("[data-motion]");

function motionAllowed() {
  return !reduce.matches && !root.classList.contains("still");
}

function setStill(still) {
  root.classList.toggle("still", still);
  for (const b of motionButtons)
    b.textContent = still ? "Play animations" : "Pause animations";
  document.dispatchEvent(new Event("motionchange"));
}

function savedStill() {
  try {
    return localStorage.getItem("motion") === "still";
  } catch {
    return false;
  }
}

for (const b of motionButtons) {
  b.addEventListener("click", () => {
    const still = !root.classList.contains("still");
    try {
      localStorage.setItem("motion", still ? "still" : "play");
    } catch {}
    setStill(still);
  });
}
setStill(savedStill());
reduce.addEventListener("change", () =>
  document.dispatchEvent(new Event("motionchange")),
);

const liveObserver = new IntersectionObserver((entries) => {
  for (const e of entries) e.target.classList.toggle("live", e.isIntersecting);
  document.dispatchEvent(new Event("motionchange"));
}, { rootMargin: "-1px" });
$$("[data-live]").forEach((el) => liveObserver.observe(el));
