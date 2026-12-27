"use strict";

// Screenshot tabs and full-screen viewer
const views = {
  display: { image: "display-controls.png", name: "Display controls" },
  overview: { image: "overview.png", name: "Overview" },
  cooling: { image: "cooling.png", name: "Cooling" },
  battery: { image: "battery-light.png", name: "Battery and automation" },
};
const dialog = $("#lightbox");
const shot = $("#shot");

function currentView() {
  return views[$('[data-view][aria-selected="true"]').dataset.view];
}

function syncLightbox() {
  $("#lightbox-image").src = shot.src;
  $("#lightbox-image").alt = shot.alt;
  $("#lightbox-caption").textContent = currentView().name;
}

const gallery = tabs("button[data-view]", (b) => {
  const v = views[b.dataset.view];
  $("#product-panel").setAttribute("aria-labelledby", b.id);
  shot.src = "assets/" + v.image;
  shot.alt = "Zervelith " + v.name.toLowerCase() + " screenshot";
  $("#shot-button").setAttribute(
    "aria-label",
    "Enlarge " + v.name.toLowerCase() + " screenshot",
  );
  if (dialog.open) syncLightbox();
});

function stepGallery(delta) {
  const { list, choose } = gallery;
  const i = list.findIndex((b) => b.getAttribute("aria-selected") === "true");
  choose(list[(i + delta + list.length) % list.length]);
}

$("#shot-button").addEventListener("click", () => {
  syncLightbox();
  dialog.showModal();
  document.body.style.overflow = "hidden";
  $("#close").focus();
});
$("#lightbox-prev").addEventListener("click", () => stepGallery(-1));
$("#lightbox-next").addEventListener("click", () => stepGallery(1));
$("#close").addEventListener("click", () => dialog.close());
dialog.addEventListener("click", (e) => {
  if (e.target === dialog) dialog.close();
});
dialog.addEventListener("keydown", (e) => {
  if (e.key !== "ArrowLeft" && e.key !== "ArrowRight") return;
  e.preventDefault();
  stepGallery(e.key === "ArrowLeft" ? -1 : 1);
});
dialog.addEventListener("close", () => {
  document.body.style.overflow = "";
  $("#shot-button").focus();
});

// Brightness demo: the same slider-to-backlight mapping the app uses, with no hardware access
const ext = $("#external");
const int = $("#internal");
const floor = $("#floor");
const toggle = $("#link-toggle");
let linked = true;

function render() {
  const f = +floor.value;
  const backlight = Math.round(f + (+ext.value * (100 - f)) / 100);
  const desk = $("#demo");
  desk.style.setProperty("--ext", backlight / 100);
  desk.style.setProperty("--int", int.value / 100);
  for (const [el, max] of [
    [ext, 100],
    [int, 100],
    [floor, 80],
  ]) {
    el.style.setProperty("--fill", (el.value / max) * 100 + "%");
    $("#" + el.id + "-value").value = el.value + "%";
  }
  $("#external-screen-value").textContent = backlight + "%";
  $("#internal-screen-value").textContent = int.value + "%";
  $("#normalized-value").textContent = ext.value + "%";
  $("#hardware-value").textContent = backlight + "%";
  toggle.setAttribute("aria-checked", String(linked));
}

floor.addEventListener("input", render);
ext.addEventListener("input", () => {
  if (linked) int.value = ext.value;
  render();
});
int.addEventListener("input", () => {
  if (linked) ext.value = int.value;
  render();
});
toggle.addEventListener("click", () => {
  linked = !linked;
  if (linked) int.value = ext.value;
  render();
});
$("#reset-demo").addEventListener("click", () => {
  linked = true;
  ext.value = int.value = 80;
  floor.value = 0;
  render();
});
render();

// Install commands
const oldName =
  "Version 0.3.0 still uses the app’s old name, tuf-gui, in the terminal.";
const install = {
  deb: {
    note: $("#install-note").textContent,
    code: $("#install-code").textContent,
    run: "tuf-gui --diagnose",
    runNote: oldName,
  },
  portable: {
    note: "Runs from its own folder without installing. This downloads the archive, checks it, then starts the app.",
    code: `base=https://github.com/nishantharkut/zervelith/releases/download/v0.3.0
curl -fLO "$base/zervelith-0.3.0-linux-x86_64.tar.gz" &&
  curl -fLO "$base/SHA256SUMS" &&
  sha256sum --check --ignore-missing SHA256SUMS &&
  tar -xzf zervelith-0.3.0-linux-x86_64.tar.gz &&
  cd zervelith-0.3.0-linux-x86_64 &&
  ./tuf-gui`,
    run: "./tuf-gui --diagnose",
    runNote: oldName,
  },
  source: {
    note: "Builds the newest development version, not 0.3.0. Install the build tools listed in the README first.",
    code: "git clone https://github.com/nishantharkut/zervelith.git\ncd zervelith\n./scripts/install.sh",
    run: "zervelith --diagnose",
    runNote: "",
  },
};
const copy = $("#copy");
let copyTimer;
let copySequence = 0;

function resetCopy() {
  clearTimeout(copyTimer);
  copy.textContent = "Copy";
  $("#copy-status").textContent = "";
}

tabs("[data-install]", (b) => {
  const v = install[b.dataset.install];
  $("#install-note").textContent = v.note;
  $("#install-code").textContent = v.code;
  $("#run-command").textContent = v.run;
  $("#run-note").textContent = v.runNote;
  $("#install-panel").setAttribute("aria-labelledby", b.id);
  copySequence++;
  resetCopy();
});

copy.addEventListener("click", async () => {
  const seq = ++copySequence;
  let ok = true;
  try {
    await navigator.clipboard.writeText($("#install-code").textContent);
  } catch {
    ok = false;
    getSelection().selectAllChildren($("#install-code"));
  }
  if (seq !== copySequence) return;
  resetCopy();
  copy.textContent = ok ? "Copied" : "Press Ctrl+C";
  $("#copy-status").textContent = ok
    ? "Commands copied."
    : "Commands selected. Press Control and C to copy.";
  copyTimer = setTimeout(resetCopy, 2500);
});

if ("requestIdleCallback" in window) {
  requestIdleCallback(() => {
    for (const v of Object.values(views)) new Image().src = "assets/" + v.image;
  });
}
