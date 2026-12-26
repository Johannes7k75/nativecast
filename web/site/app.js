import init, { Client, Clock, isValidCode } from "/wasm/nativecast_web.js";
import { Connection } from "/connection.js";
import { AudioPlayer, Speaker, VideoPlayer, now } from "/player.js";

const $ = (id) => document.getElementById(id);
const RETRY = 3000;

const REASONS = {
  offline: ["Der Stream ist gerade offline", "Es geht von selbst los, sobald er startet."],
  ended: ["Der Stream wurde beendet", "Es geht von selbst weiter, wenn er wieder startet."],
  unreachable: ["Der Streamer ist nicht erreichbar", "Läuft nativecast dort? Ich versuche es weiter."],
  lost: ["Verbindung verloren", "Ich verbinde neu."],
  denied: ["Dieser Link ist nicht mehr gültig", "Lass dir einen neuen schicken."],
  invalid: ["Dieser Link ist unvollständig", "Lass ihn dir noch einmal schicken."],
  outdated: ["Der Streamer nutzt eine ältere Version", "Zum Zuschauen im Browser braucht er eine neuere von nativecast."],
  network: ["Keine Verbindung zum Netzwerk", "Ich versuche es weiter."],
  unsupported: ["Dieser Browser kann den Stream nicht abspielen", "Nimm eine aktuelle Version von Chrome, Edge, Firefox oder Safari."],
  insecure: ["Diese Seite braucht HTTPS", "Ohne verschlüsselte Verbindung sperrt der Browser das Abspielen von Video."],
};
const FINAL = ["denied", "invalid", "outdated", "unsupported", "insecure"];

// Everything after /t/ or #, so the code can also be kept from the server.
function codeFrom(text) {
  return text.match(/nc1[a-z2-7]{20,}/i)?.[0] ?? null;
}

function load(key) {
  try {
    return localStorage.getItem(key);
  } catch {
    return null;
  }
}

function save(key, value) {
  try {
    localStorage.setItem(key, value);
  } catch {
    // Not allowed in some private windows.
  }
}

function say(text, hint = "", { busy = false, retry = false } = {}) {
  $("message").hidden = !text;
  $("text").textContent = text ?? "";
  $("hint").textContent = hint;
  $("spinner").hidden = !busy;
  $("retry").hidden = !retry;
}

function showHome() {
  $("home").hidden = false;
  $("name").value = load("name") ?? "";
  $("code").focus();
  $("join").onsubmit = (e) => {
    e.preventDefault();
    const code = codeFrom($("code").value);
    if (!code || !isValidCode(code)) {
      $("join-error").textContent = "Dieser Code ist unvollständig. Kopiere ihn noch einmal ganz.";
      return;
    }
    save("name", $("name").value.trim());
    location.href = "/t/" + code;
  };
}

function setUpControls(speaker) {
  $("volume").value = load("volume") ?? 100;
  const apply = () => (speaker.volume.gain.value = ($("volume").value / 100) ** 2);
  apply();
  $("volume").oninput = () => {
    apply();
    save("volume", $("volume").value);
  };
  const refresh = () => ($("unmute").hidden = !speaker.blocked || !playing);
  speaker.context.onstatechange = refresh;
  setInterval(refresh, 500);
  $("dismiss").onclick = () => (dismissed = $("notice").hidden = true);
  $("unmute").onclick = () => speaker.context.resume();

  const watch = $("watch");
  const toggle = () => (document.fullscreenElement ? document.exitFullscreen() : watch.requestFullscreen?.());
  $("fullscreen").onclick = toggle;
  $("picture").ondblclick = toggle;
  document.onfullscreenchange = () => {
    $("fullscreen").textContent = document.fullscreenElement ? "Vollbild beenden" : "Vollbild";
  };
  let idle;
  const wake = () => {
    watch.classList.remove("idle");
    clearTimeout(idle);
    idle = setTimeout(() => playing && watch.classList.add("idle"), 3000);
  };
  for (const event of ["pointermove", "pointerdown", "keydown"]) watch.addEventListener(event, wake);
  document.addEventListener("keydown", (e) => {
    if (e.key === "f" && !e.ctrlKey && !e.metaKey) toggle();
  });
  wake();
}

let playing = false;
let dismissed = false;

/** Plays until the connection ends and returns the reason. */
async function play(client, code, speaker) {
  const session = await client.connect(code, load("name") || "Web-Zuschauer");
  $("host").textContent = session.hostName;
  say("Verbinde direkt…", "", { busy: true });

  const clock = new Clock();
  let connection;
  const video = new VideoPlayer($("picture"), clock, () => connection.send("K"));
  const audio = new AudioPlayer(speaker, clock);
  let bytes = 0;
  connection = new Connection(session, (packet) => {
    bytes += packet.data.length;
    clock.arrived(packet.pts, now());
    (packet.video ? video : audio).push(packet);
  });
  const visible = () => document.hidden || video.restart();
  document.addEventListener("visibilitychange", visible);

  let last = now();
  let hadPicture = false;
  const measure = setInterval(async () => {
    const seconds = (now() - last) / 1e6;
    last = now();
    const fps = video.shown / seconds;
    const mbps = (bytes * 8e-6) / seconds;
    video.shown = bytes = 0;
    if (!connection.path) return;
    const rtt = await connection.roundTrip().catch(() => null);
    const relay = connection.path === "relay";
    $("path").className = connection.path;
    $("path").textContent = (relay ? "über Relay" : "direkt") + (rtt == null ? "" : `, ${Math.round(rtt)} ms`);
    $("path").title = relay ? "Es gibt keinen direkten Weg zum Streamer. Bild und Ton sind trotzdem Ende zu Ende verschlüsselt." : "";
    const { width, height } = $("picture");
    $("stats").textContent = hadPicture ? `${width}×${height}, ${fps.toFixed(0)} fps, ${mbps.toFixed(1)} Mbit/s` : "";
    window.nativecast = {
      path: connection.path, rtt, width, height, fps, mbps, delay: clock.delayMs,
      audioPackets: audio.packets, peak: audio.peak, codec: video.codec, error: video.error,
      audioAhead: audio.next ? audio.next - speaker.context.currentTime : null, drift: audio.drift,
    };
    audio.peak = 0;
  }, 1000);
  const waiting = setInterval(() => {
    if (!video.shown || hadPicture) return;
    hadPicture = playing = true;
    say(null);
  }, 50);

  try {
    const opened = connection.open(!new URLSearchParams(location.search).has("relay"));
    opened.then((path) => ($("notice").hidden = path === "direct" || dismissed));
    opened.then(() => hadPicture || say("Warte auf das Bild…", "", { busy: true })).catch(() => {});
    return await connection.ended;
  } finally {
    clearInterval(measure);
    clearInterval(waiting);
    document.removeEventListener("visibilitychange", visible);
    playing = false;
    $("notice").hidden = true;
    connection.close();
    video.close();
    audio.close();
    $("path").textContent = $("stats").textContent = "";
    $("picture").width = $("picture").height = 0;
  }
}

async function watch(code) {
  $("watch").hidden = false;
  const fail = (reason) => say(...REASONS[reason]);
  if (!window.isSecureContext) return fail("insecure");
  if (!("VideoDecoder" in window)) return fail("unsupported");
  if (!code || !isValidCode(code)) return fail("invalid");
  $("retry").onclick = () => location.reload();
  const speaker = new Speaker();
  setUpControls(speaker);
  say("Verbinde…", "", { busy: true });
  let client;
  for (;;) {
    let reason;
    try {
      client ??= await Client.start();
      reason = await play(client, code, speaker);
    } catch (e) {
      if (typeof e !== "string") console.error(e);
      reason = typeof e === "string" ? e : "network";
    }
    const [text, hint] = REASONS[reason] ?? REASONS.lost;
    const final = FINAL.includes(reason);
    say(text, hint, { busy: !final, retry: final && reason !== "invalid" });
    if (final) return;
    await new Promise((resolve) => setTimeout(resolve, RETRY));
  }
}

await init();
const path = location.pathname + location.hash;
if (path === "/" || path === "/t/") showHome();
else await watch(codeFrom(path));
