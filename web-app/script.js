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
  showShot(v);
  $("#shot-button").setAttribute(
    "aria-label",
    "Enlarge " + v.name.toLowerCase() + " screenshot",
  );
});

// Fade the new screenshot in over the old one, once it is ready to draw.
async function showShot(v) {
  const next = new Image();
  next.src = "assets/" + v.image;
  await next.decode().catch(() => {});
  if (currentView() !== v) return;
  $("#shot-button").style.backgroundImage = `url("${shot.src}")`;
  shot.src = next.src;
  shot.alt = "Zervelith " + v.name.toLowerCase() + " screenshot";
  if (dialog.open) syncLightbox();
  if (motionAllowed())
    shot.animate({ opacity: [0, 1] }, { duration: 500, easing: "ease-out" });
}

// The tabs advance when the bar above the current one fills, until someone picks a view.
const viewTabs = $(".view-tabs");
function stopAdvancing() {
  viewTabs.classList.remove("auto");
}
viewTabs.addEventListener("animationend", (e) => {
  if (e.pseudoElement === "::before") stepGallery(1);
});
viewTabs.addEventListener("click", stopAdvancing);
viewTabs.addEventListener("keydown", (e) => {
  if (e.key !== "Tab") stopAdvancing();
});

function stepGallery(delta) {
  const { list, choose } = gallery;
  const i = list.findIndex((b) => b.getAttribute("aria-selected") === "true");
  choose(list[(i + delta + list.length) % list.length]);
}

$("#shot-button").addEventListener("click", () => {
  stopAdvancing();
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
    $("#" + el.id + "-value").value = Math.round(el.value) + "%";
  }
  $("#external-screen-value").textContent = backlight + "%";
  $("#internal-screen-value").textContent = Math.round(int.value) + "%";
  $("#normalized-value").textContent = Math.round(ext.value) + "%";
  $("#hardware-value").textContent = backlight + "%";
  toggle.setAttribute("aria-checked", String(linked));
  drawPacket(backlight);
}

// The bytes build_set_vcp_packet() in ddcci-linux produces for brightness, after the
// monitor's write address, for a monitor with the usual 0-100 range.
let sentLevel = -1;
function drawPacket(level) {
  if (level === sentLevel) return;
  sentLevel = level;
  const packet = [0x6e, 0x51, 0x84, 0x03, 0x10, 0x00, level];
  packet.push(packet.reduce((sum, byte) => sum ^ byte));
  const hex = (n) => n.toString(16).padStart(2, "0");
  $("#byte-level").textContent = hex(level);
  $("#byte-check").textContent = hex(packet[7]);
  // Eight bits, then the monitor holds the line low to acknowledge each byte.
  const bits = packet.flatMap((byte) => [
    ...Array.from({ length: 8 }, (_, i) => (byte >> (7 - i)) & 1),
    0,
  ]);
  const line = bits.map((bit, i) => `V${bit ? 44 : 70}H${(i + 1) * 10}`);
  $("#wave-data").setAttribute("d", "M0 70" + line.join(""));
}
$("#wave-clock").setAttribute(
  "d",
  "M0 30" + Array.from({ length: 72 }, () => "h3v-24h4v24h3").join(""),
);

// Until someone takes over, both screens dim and brighten slowly together.
const TOUR_MS = 14_000;
const TOUR_START = Math.acos(20 / 35);
let touring = true;
let tourFrame = 0;
let tourLast = 0;
let tourPhase = TOUR_START;

function tourStep(now) {
  tourFrame = requestAnimationFrame(tourStep);
  if (now - tourLast < 32) return;
  // Pick up where it left off after time spent off screen.
  tourPhase += (Math.min(now - tourLast, 64) / TOUR_MS) * 2 * Math.PI;
  tourLast = now;
  ext.value = int.value = 60 + 35 * Math.cos(tourPhase);
  render();
}

function syncTour() {
  const run =
    touring && motionAllowed() && !!$("#demo.live, #rust.live");
  if (run && !tourFrame) {
    ext.step = int.step = 0.1;
    tourFrame = requestAnimationFrame(tourStep);
  } else if (!run && tourFrame) {
    cancelAnimationFrame(tourFrame);
    tourFrame = 0;
    ext.step = int.step = 1;
    render();
  }
}

function takeOver() {
  touring = false;
  syncTour();
}

document.addEventListener("motionchange", syncTour);
$(".desk-controls").addEventListener("pointerdown", takeOver);
$(".desk-controls").addEventListener("focusin", takeOver);

// Slide the laptop to the monitor's level when the two are linked.
let glideFrame = 0;
function glideToMonitor() {
  cancelAnimationFrame(glideFrame);
  const from = +int.value;
  const start = performance.now();
  const step = (now) => {
    const t = motionAllowed() ? Math.min((now - start) / 420, 1) : 1;
    int.value = from + (ext.value - from) * (1 - (1 - Math.max(t, 0)) ** 3);
    render();
    if (t < 1) glideFrame = requestAnimationFrame(step);
  };
  glideFrame = requestAnimationFrame(step);
}

floor.addEventListener("input", render);
ext.addEventListener("input", () => {
  cancelAnimationFrame(glideFrame);
  if (linked) int.value = ext.value;
  render();
});
int.addEventListener("input", () => {
  cancelAnimationFrame(glideFrame);
  if (linked) ext.value = int.value;
  render();
});
toggle.addEventListener("click", () => {
  linked = !linked;
  if (linked) glideToMonitor();
  else cancelAnimationFrame(glideFrame);
  render();
});
$("#reset-demo").addEventListener("click", () => {
  cancelAnimationFrame(glideFrame);
  linked = true;
  touring = true;
  tourPhase = TOUR_START;
  ext.value = int.value = 80;
  floor.value = 0;
  render();
  syncTour();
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
  copy.classList.remove("done");
  $("#copy-status").textContent = "";
}

// One bar slides between the installation methods.
const installTabs = $(".install-tabs");
function moveInstallBar() {
  const b = $('[data-install][aria-selected="true"]');
  installTabs.style.setProperty("--x", b.offsetLeft + "px");
  installTabs.style.setProperty("--y", b.offsetTop + b.offsetHeight - 3 + "px");
  installTabs.style.setProperty("--w", b.offsetWidth);
}
new ResizeObserver(moveInstallBar).observe(installTabs);
document.fonts?.ready.then(moveInstallBar);

tabs("[data-install]", (b) => {
  moveInstallBar();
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
  copy.classList.toggle("done", ok);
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
