"use strict";

const $ = (s) => document.querySelector(s);
const $$ = (s) => [...document.querySelectorAll(s)];
const reduce = matchMedia("(prefers-reduced-motion: reduce)");

const views = {
  display: {
    title: "Display and monitor controls",
    desc: "Change the actual backlight on compatible external monitors over DDC/CI. Link brightness across displays, calibrate colour or switch refresh rates.",
    image: "display-controls.png",
    name: "Display controls",
    link: "Try linked brightness",
    href: "#demo",
  },
  overview: {
    title: "System overview",
    desc: "Check temperatures, fan speeds, GPU state and the active power profile. Zervelith avoids waking a suspended discrete GPU just to read its temperature.",
    image: "overview.png",
    name: "Overview",
    link: "Check hardware support",
    href: "#compatibility",
  },
  cooling: {
    title: "Cooling and fan curves",
    desc: "Edit eight-point CPU and GPU fan curves on supported ASUS laptops, with validation and daemon readback. Switch back to automatic cooling when needed.",
    image: "cooling.png",
    name: "Cooling",
    link: "Check hardware support",
    href: "#compatibility",
  },
  battery: {
    title: "Charging and power automation",
    desc: "Set charge limits and automate power profiles or display refresh rates depending on whether the charger is connected.",
    image: "battery-light.png",
    name: "Battery and automation",
    link: "Check hardware support",
    href: "#compatibility",
  },
};

const viewHighlights = {
  display: [
    "Physical backlight and RGB gain",
    "Linked brightness with individual floors",
    "Refresh rates, input and rotation",
  ],
  overview: [
    "Live temperature and fan readings",
    "Power profiles and GPU runtime state",
    "Adaptive controls for detected hardware",
  ],
  cooling: [
    "Eight-point CPU and GPU fan curves",
    "Automatic BIOS mode and responsive preset",
    "Thermal history and readback checks",
  ],
  battery: [
    "Charge thresholds and one-time full charge",
    "Battery condition and cycle count",
    "Charger-based power and refresh automation",
  ],
};

function animate(el) {
  if (reduce.matches || !el) return;
  el.classList.remove("enter");
  void el.offsetWidth;
  el.classList.add("enter");
}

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

// Product screenshot gallery & lightbox
const gallery = tabs("button[data-view]", (b) => {
  const v = views[b.dataset.view];
  const panel = $("#product-panel");
  panel.dataset.view = b.dataset.view;
  panel.setAttribute("aria-labelledby", b.id);
  $("#view-title").textContent = v.title;
  $("#view-description").textContent = v.desc;
  $("#view-highlights").replaceChildren(
    ...viewHighlights[b.dataset.view].map((t) =>
      Object.assign(document.createElement("li"), { textContent: t }),
    ),
  );
  $("#view-link").href = v.href;
  $("#view-link").replaceChildren(
    document.createTextNode(v.link + " "),
    Object.assign(document.createElement("span"), { textContent: "↓" }),
  );
  $("#shot").src = "assets/" + v.image;
  $("#shot").alt = "Zervelith " + v.name.toLowerCase() + " screenshot";
  $("#shot-button").setAttribute(
    "aria-label",
    "Enlarge " + v.name.toLowerCase() + " screenshot",
  );
  $("#stage-caption").textContent = v.name;
  $("#gallery-count").textContent =
    gallery.list.indexOf(b) + 1 + " / " + gallery.list.length;
  if ($("#lightbox").open) {
    $("#lightbox-image").src = $("#shot").src;
    $("#lightbox-image").alt = $("#shot").alt;
    $("#lightbox-caption").textContent = v.name;
  }
  animate($("#shot"));
  animate($("#product-copy"));
});

function stepGallery(delta) {
  const i = gallery.list.findIndex(
    (b) => b.getAttribute("aria-selected") === "true",
  );
  gallery.choose(
    gallery.list[(i + delta + gallery.list.length) % gallery.list.length],
  );
}

$("#prev-shot").addEventListener("click", () => stepGallery(-1));
$("#next-shot").addEventListener("click", () => stepGallery(1));
$("#lightbox-prev").addEventListener("click", () => stepGallery(-1));
$("#lightbox-next").addEventListener("click", () => stepGallery(1));

const dialog = $("#lightbox");
dialog.addEventListener("keydown", (e) => {
  if (e.key === "ArrowLeft" || e.key === "ArrowRight") {
    e.preventDefault();
    stepGallery(e.key === "ArrowLeft" ? -1 : 1);
  }
});

let lastFocus;
function openShot() {
  lastFocus = document.activeElement;
  $("#lightbox-image").src = $("#shot").src;
  $("#lightbox-image").alt = $("#shot").alt;
  $("#lightbox-caption").textContent = $("#stage-caption").textContent;
  dialog.showModal();
  document.body.style.overflow = "hidden";
  $("#close").focus();
}

$("#shot-button").addEventListener("click", openShot);
$("#expand").addEventListener("click", openShot);
$("#close").addEventListener("click", () => dialog.close());
dialog.addEventListener("click", (e) => {
  if (e.target === dialog) dialog.close();
});
dialog.addEventListener("close", () => {
  document.body.style.overflow = "";
  lastFocus?.focus();
});

// Interactive linked-brightness & floor calibration simulator
const ext = $("#external");
const int = $("#internal");
const toggle = $("#link-toggle");
const floor = $("#floor");
let linked = false;

function render() {
  const f = +floor.value;
  const raw = Math.round(f + (+ext.value * (100 - f)) / 100);
  for (const [k, el] of [
    ["external", ext],
    ["internal", int],
  ]) {
    const n = +el.value;
    const hw = k === "external" ? raw : n;
    el.style.setProperty("--fill", n + "%");
    $("#" + k + "-value").value = n + "%";
    const screen = $("#" + k + "-screen");
    screen.style.setProperty("--brightness", 0.1 + (0.9 * hw) / 100);
    screen.style.setProperty("--glow", (0.14 * hw) / 100);
  }
  floor.style.setProperty("--fill", (f / 80) * 100 + "%");
  $("#floor-value").value = f + "%";
  $("#normalized-value").textContent = ext.value + "%";
  $("#hardware-value").textContent = raw + "%";
  $("#external-screen-value").textContent = raw + "%";
  $("#internal-screen-value").textContent = int.value + "%";
  toggle.setAttribute("aria-checked", String(linked));
  const simStatus = $("#sim-status");
  simStatus.textContent = linked ? "Linked" : "Independent";
  simStatus.classList.toggle("is-linked", linked);
  $("#map-ui-dot").style.left = ext.value + "%";
  $("#map-hw-dot").style.left = raw + "%";
  $("#map-floor-fill").style.left = f + "%";
  $("#map-floor-dead").style.width = f + "%";
  $("#map-range").textContent = f + "–100%";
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
  linked = false;
  ext.value = 70;
  int.value = 45;
  floor.value = 0;
  render();
  animate($(".devices"));
});
const demoPresets = {
  daylight: { ext: 85, int: 85, floor: 0, linked: true },
  evening: { ext: 25, int: 25, floor: 15, linked: true },
  floor: { ext: 40, int: 55, floor: 35, linked: false },
};
for (const btn of $$(".preset-chip")) {
  btn.addEventListener("click", () => {
    const p = demoPresets[btn.dataset.preset];
    if (!p) return;
    linked = p.linked;
    ext.value = p.ext;
    int.value = p.int;
    floor.value = p.floor;
    render();
    animate($(".devices"));
  });
}
render();

// Installation command tabs & copy action
const install = {
  deb: {
    note: $("#install-note").textContent,
    code: $("#install-code").textContent,
  },
  portable: {
    note: "Download the v0.3.0 archive and SHA256SUMS (v0.3.0 shipped ./tuf-gui; source builds & upcoming releases use ./zervelith).",
    code: `artifact='zervelith-0.3.0-linux-x86_64.tar.gz'
awk -v file="$artifact" '$2 == file' SHA256SUMS |
  sha256sum --check --strict &&
  tar -xzf "$artifact" &&
  cd -- "\${artifact%.tar.gz}" &&
  ./tuf-gui`,
  },
  arch: {
    note: "Build the Arch package using the repository recipe.",
    code: "git clone https://github.com/nishantharkut/zervelith.git\ncd zervelith/packaging/aur\nmakepkg -si",
  },
  source: {
    note: "Install the prerequisites listed in the README first.",
    code: "git clone https://github.com/nishantharkut/zervelith.git\ncd zervelith\n./scripts/install.sh",
  },
};

let timeout;
let copySequence = 0;
function resetCopy() {
  clearTimeout(timeout);
  $("#copy span").textContent = "Copy";
  $("#copy-status").textContent = "";
}

tabs("[data-install]", (b) => {
  const v = install[b.dataset.install];
  $("#install-note").textContent = v.note;
  $("#install-code").textContent = v.code;
  $("#install-panel").setAttribute("aria-labelledby", b.id);
  copySequence++;
  resetCopy();
  animate($("#install-panel"));
});

$("#copy").addEventListener("click", async () => {
  const seq = ++copySequence;
  let ok = false;
  const value = $("#install-code").textContent;
  try {
    await navigator.clipboard.writeText(value);
    ok = true;
  } catch {
    const t = document.createElement("textarea");
    t.value = value;
    t.style.position = "fixed";
    t.style.opacity = "0";
    document.body.append(t);
    t.select();
    try {
      ok = document.execCommand("copy");
    } catch {}
    t.remove();
    $("#copy").focus();
  }
  if (seq !== copySequence) return;
  resetCopy();
  $("#copy span").textContent = ok ? "Copied ✓" : "Copy manually";
  $("#copy-status").textContent = ok
    ? "Commands copied to clipboard."
    : "Select the commands and copy them manually.";
  timeout = setTimeout(resetCopy, 2500);
});

if ("requestIdleCallback" in window) {
  requestIdleCallback(
    () =>
      Object.values(views).forEach((v) => {
        const image = new Image();
        image.src = "assets/" + v.image;
      }),
    { timeout: 1500 },
  );
}

// Local feature directory search
const featureTools = $(".feature-tools");
const featureSearch = $("#feature-search");
const featureGroups = $$(".feature-directory details");
const featureCount = $("#feature-count");
const featureClear = $("#clear-search");
const featureExpand = $("#expand-features");
featureTools.hidden = false;
let previousOpen = null;

function syncFeatureButton() {
  const visible = featureGroups.filter((d) => !d.hidden);
  featureExpand.textContent =
    visible.length && visible.every((d) => d.open)
      ? "Collapse all"
      : "Expand all";
  featureExpand.disabled = !visible.length || !!featureSearch.value.trim();
}

function filterFeatures() {
  const query = featureSearch.value.trim().toLowerCase();
  const terms = query.split(/\s+/).filter(Boolean);
  if (query && !previousOpen) previousOpen = featureGroups.map((d) => d.open);
  let count = 0;
  featureGroups.forEach((d, i) => {
    const header = [...d.querySelectorAll("summary > span")]
      .map((s) => s.textContent)
      .join(" ")
      .toLowerCase();
    const items = [...d.querySelectorAll("li")];
    let matches = 0;
    items.forEach((li) => {
      const ok = terms.every((t) =>
        (header + " " + li.textContent.toLowerCase()).includes(t),
      );
      li.hidden = !ok;
      if (ok) matches++;
    });
    d.hidden = matches === 0;
    if (query && matches) d.open = true;
    else if (!query && previousOpen) d.open = previousOpen[i];
    count += matches;
  });
  if (!query) previousOpen = null;
  featureCount.textContent = count + " features";
  featureClear.hidden = !query;
  $("#feature-empty").hidden = count !== 0;
  syncFeatureButton();
}

featureSearch.addEventListener("input", filterFeatures);
featureClear.addEventListener("click", () => {
  featureSearch.value = "";
  filterFeatures();
  featureSearch.focus();
});
featureExpand.addEventListener("click", () => {
  const visible = featureGroups.filter((d) => !d.hidden);
  const open = !visible.every((d) => d.open);
  visible.forEach((d) => (d.open = open));
  syncFeatureButton();
});
featureGroups.forEach((d) => d.addEventListener("toggle", syncFeatureButton));
filterFeatures();

// Engineering exhibit: deterministic browser-only illustrations, never real hardware writes.
function replayLab(p) {
  if (!p) return;
  p.classList.remove("play");
  if (reduce.matches) return;
  void p.offsetWidth;
  p.classList.add("play");
}

tabs("[data-lab]", (b) => {
  for (const panel of $$(".lab-panel")) {
    panel.classList.remove("play");
    panel.hidden = panel.id !== "lab-" + b.dataset.lab;
  }
  replayLab($("#lab-" + b.dataset.lab));
});

let swapped = false;
$("#swap-monitor").addEventListener("click", () => {
  swapped = !swapped;
  const p = $("#lab-target");
  p.classList.toggle("blocked", swapped);
  $("#target-monitor").textContent = swapped ? "Monitor B" : "Monitor A";
  $("#target-block").setAttribute("visibility", swapped ? "visible" : "hidden");
  $("#target-result").textContent = swapped
    ? "Identity changed · write rejected"
    : "Identity matches · write allowed";
  $("#swap-status").textContent = swapped
    ? "Monitor B replaced A. The queued write is rejected."
    : "Monitor A is still attached.";
  $("#swap-monitor").firstChild.textContent = swapped
    ? "Restore original monitor "
    : "Simulate monitor swap ";
  $("#mobile-monitor").textContent = swapped ? "Monitor B" : "Monitor A";
  $("#mobile-target-result").textContent = $("#target-result").textContent;
  replayLab(p);
});

$("#run-queue").addEventListener("click", () => {
  replayLab($("#lab-queue"));
  $("#queue-status").textContent =
    "Latest pending value: 75%. Earlier pending values coalesced.";
});

let gpuActive = false;
$("#gpu-toggle").addEventListener("click", () => {
  gpuActive = !gpuActive;
  const panel = $("#lab-gpu");
  panel.classList.toggle("gpu-active", gpuActive);
  $("#gpu-toggle").setAttribute("aria-pressed", String(gpuActive));
  $("#gpu-toggle").firstChild.textContent = gpuActive
    ? "Simulate suspended GPU "
    : "Simulate active GPU ";
  $("#gpu-state-label").textContent = gpuActive
    ? "Active"
    : "Suspended / D3cold";
  $("#gpu-reading").textContent = gpuActive ? "Query permitted" : "Not queried";
  $("#gpu-result").textContent = gpuActive
    ? "Active state · query sensor"
    : "Skip the query · avoid wakeup";
  $("#gpu-status").textContent = gpuActive
    ? "GPU is active. A temperature query may proceed."
    : "GPU is suspended; no sensor query.";
  $("#mobile-gpu-state").textContent = gpuActive
    ? "GPU active"
    : "GPU suspended / D3cold";
  $("#mobile-gpu-reading").textContent = gpuActive
    ? "Sensor query permitted"
    : "Sensor not queried";
  $("#mobile-gpu-result").textContent = gpuActive
    ? "Active state · query sensor"
    : "Skip query · avoid wakeup";
  replayLab(panel);
});

const fanDuty = $("#fan-duty");
function drawFan() {
  const v = Number(fanDuty.value);
  const y = 270 - v * 2.4;
  const points = `M55 240L115 222L175 202L245 170L325 132L405 126L455 ${y}L535 30`;
  $("#fan-line").setAttribute("d", points);
  $("#fan-fill").setAttribute("d", points + "V270H55Z");
  $("#fan-point").setAttribute("cy", y);
  $("#fan-point-glow").setAttribute("cy", y);
  $("#fan-duty-value").value = v + "%";
  fanDuty.style.setProperty("--fill", ((v - 65) / 35) * 100 + "%");
  $("#lab-fan").classList.toggle("fan-invalid", v < 88);
  $("#fan-status").textContent =
    v < 88
      ? "80°C duty check fails: at least 88% is required."
      : "80°C duty check passes. Other checks still required.";
}
fanDuty.addEventListener("input", drawFan);
drawFan();

// Scroll-reveal & initial lab playback
if ("IntersectionObserver" in window && !reduce.matches) {
  document.documentElement.classList.add("js");
  const labObs = new IntersectionObserver(
    (entries) => {
      for (const e of entries) {
        if (e.isIntersecting) {
          replayLab($("#lab-target"));
          labObs.disconnect();
        }
      }
    },
    { threshold: 0.2 },
  );
  labObs.observe($("#engine-lab"));

  const revealTargets = $$(".why-section, .section, .feature-section");
  const secObs = new IntersectionObserver(
    (entries) => {
      for (const e of entries) {
        if (e.isIntersecting) {
          e.target.classList.add("in");
          secObs.unobserve(e.target);
        }
      }
    },
    { threshold: 0.06 },
  );
  revealTargets.forEach((el) => {
    el.classList.add("reveal");
    secObs.observe(el);
  });
}
