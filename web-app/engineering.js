"use strict";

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

// Play the first diagram once, when it comes into view.
if ("IntersectionObserver" in window) {
  const seen = new IntersectionObserver(
    ([entry]) => {
      if (!entry.isIntersecting) return;
      replayLab($("#lab-target"));
      seen.disconnect();
    },
    { threshold: 0.2 },
  );
  seen.observe($("#engine-lab"));
}
