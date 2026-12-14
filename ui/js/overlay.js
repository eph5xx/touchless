import { $, invoke, listen, formatDuration, shake } from "./util.js";

const DELIVERY_LABELS = {
  pasted: "Pasted",
  copied: "Copied",
  saved: "Saved",
};

let state = null;
let finished = null;
let stoppedAt = null;
let timerHandle = null;

const minimal = () => document.body.dataset.style === "minimal";

function setStyle(preferences) {
  document.body.dataset.style = preferences.overlay;
  render();
}

function render() {
  renderContent();
  if (minimal()) return;
  // Right-align overflowing text so the newest words stay visible.
  const textBox = $("pill").querySelector(".text");
  textBox.classList.add("short");
  textBox.classList.toggle("short", $("text").offsetWidth <= textBox.clientWidth);
}

function renderContent() {
  const pill = $("pill");

  if (finished?.cancelled && !finished.error) {
    const saved = finished.transcript_id != null;
    pill.className = "pill cancelled";
    $("committed").textContent = finished.text || "Cancelled";
    $("committed").className = finished.text ? "" : "placeholder";
    $("partial").textContent = "";
    if (minimal()) $("meta").textContent = saved ? "Saved" : "Cancelled";
    else $("meta").textContent = saved ? "Saved to History" : "";
    return;
  }

  if (finished?.delivery === "needs_accessibility" && !finished.error) {
    pill.className = "pill blocked";
    $("committed").textContent = "Can't paste. Press ⌘V";
    $("committed").className = "";
    $("partial").textContent = "";
    $("meta").textContent = minimal() ? "Press ⌘V" : "Copied";
    return;
  }

  if (finished) {
    const kind = finished.error ? "failed" : finished.text ? "done" : "empty";
    pill.className = `pill ${kind}`;
    $("committed").textContent = finished.error ?? (finished.text || "Nothing heard");
    $("committed").className = finished.text || finished.error ? "" : "placeholder";
    $("partial").textContent = "";
    const delivery = [DELIVERY_LABELS[finished.delivery], finished.used_fallback && "Whisper"]
      .filter(Boolean)
      .join(" · ");
    if (!minimal()) $("meta").textContent = finished.error ? "" : delivery;
    else if (kind === "failed") $("meta").textContent = "Failed";
    else if (kind === "empty") $("meta").textContent = "Nothing heard";
    else $("meta").textContent = delivery || "Done";
    return;
  }

  const status = state?.status ?? "idle";
  pill.className = `pill ${status}`;
  const committed = state?.committed ?? "";
  const partial = state?.partial ?? "";
  const hasText = Boolean(committed || partial);

  $("committed").className = hasText ? "" : "placeholder";
  $("committed").textContent = hasText
    ? committed
    : status === "connecting"
      ? "Connecting…"
      : "Listening…";
  $("partial").textContent = committed && partial ? ` ${partial}` : partial;

  const end = stoppedAt ?? Date.now();
  $("meta").textContent =
    status === "finalizing"
      ? state.cancelled
        ? "Cancelled"
        : "Finalizing"
      : state?.started_at
        ? formatDuration(end - state.started_at)
        : "";
}

function onState(next) {
  if (next.status === "connecting" && state?.status !== "connecting") finished = null;
  if (next.status === "finalizing" && state?.status !== "finalizing") stoppedAt = Date.now();
  if (next.status === "connecting") stoppedAt = null;
  state = next;

  const running = state.status === "connecting" || state.status === "listening";
  if (running && !timerHandle) timerHandle = setInterval(render, 250);
  if (!running) {
    clearInterval(timerHandle);
    timerHandle = null;
  }
  render();
}

await listen("recorder-state", ({ payload }) => onState(payload));
await listen("dictation-finished", ({ payload }) => {
  finished = payload;
  render();
});
await listen("toggle-ignored", () => shake($("pill")));
await listen("preferences-changed", ({ payload }) => setStyle(payload));

setStyle((await invoke("get_settings")).preferences);
onState(await invoke("get_state"));
