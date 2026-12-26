import init, { Client, Clock, type Session, isValidCode } from "../client/pkg/nativecast_web.js";
import { Connection, type Path } from "./connection.ts";
import { AudioPlayer, Speaker, VideoPlayer, now } from "./player.ts";

/** The elements of index.html that are more than plain ones. */
interface Elements {
  join: HTMLFormElement;
  code: HTMLInputElement;
  name: HTMLInputElement;
  volume: HTMLInputElement;
  picture: HTMLCanvasElement;
}

function $<K extends keyof Elements>(id: K): Elements[K];
function $(id: string): HTMLElement;
function $(id: string): HTMLElement {
  const element = document.getElementById(id);
  if (!element) throw new Error(`#${id} fehlt in index.html`);
  return element;
}

const RETRY = 3000;
const OWN_RELAY_TIMEOUT = 4000;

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
} satisfies Record<string, [text: string, hint: string]>;
type Reason = keyof typeof REASONS;

declare global {
  interface Window {
    /** For looking into problems from the browser's console. */
    nativecast?: Record<string, unknown>;
  }
}

const NOTICES = {
  blocked: "Dein Browser oder ein VPN sperrt direkte Verbindungen (WebRTC). Der Stream nimmt deshalb einen Umweg. ",
  relay: "Das Bild kommt über ein langsames öffentliches Relay und ist deshalb unscharf. In einem anderen Netz oder mit der nativecast-App klappt es meist besser. ",
};
const PATHS: Record<Path, string> = {
  direct: "direkt",
  "own-relay": "über eigenes Relay",
  relay: "über öffentliches Relay",
};
const FINAL: Reason[] = ["denied", "invalid", "outdated", "unsupported", "insecure"];

// Everything after /t/ or #, so the code can also be kept from the server.
function codeFrom(text: string): string | null {
  return text.match(/nc1[a-z2-7]{20,}/i)?.[0] ?? null;
}

function load(key: string): string | null {
  try {
    return localStorage.getItem(key);
  } catch {
    return null;
  }
}

function save(key: string, value: string): void {
  try {
    localStorage.setItem(key, value);
  } catch {
    // Not allowed in some private windows.
  }
}

function say(text: string | null, hint = "", { busy = false, retry = false } = {}): void {
  $("message").hidden = !text;
  $("text").textContent = text ?? "";
  $("hint").textContent = hint;
  $("spinner").hidden = !busy;
  $("retry").hidden = !retry;
}

let viewer = load("name")?.trim() ?? "";

/** Shows the form and calls `next` with the name saved. */
function showForm(next: () => void): void {
  $("home").hidden = false;
  $("name").value = viewer;
  $("join").onsubmit = (e) => {
    e.preventDefault();
    const name = $("name").value.trim();
    if (!name) return void ($("join-error").textContent = "Gib einen Namen ein.");
    viewer = name;
    save("name", name);
    next();
  };
}

function showHome(): void {
  showForm(() => {
    const code = codeFrom($("code").value);
    if (!code || !isValidCode(code)) {
      $("join-error").textContent = "Dieser Code ist unvollständig. Kopiere ihn noch einmal ganz.";
      return;
    }
    location.href = "/t/" + code;
  });
  $("code").focus();
}

/** Asks somebody who opened a link for the first time. */
function askName(): Promise<void> {
  $("intro").textContent = "Wie heißt du? Der Name wird dem Streamer angezeigt.";
  $("code-field").hidden = true;
  return new Promise((resolve) => {
    showForm(() => {
      $("home").hidden = true;
      resolve();
    });
    $("name").focus();
  });
}

function setUpControls(speaker: Speaker): void {
  $("volume").value = load("volume") ?? "100";
  const apply = () => (speaker.volume.gain.value = ($("volume").valueAsNumber / 100) ** 2);
  apply();
  $("volume").oninput = () => {
    apply();
    save("volume", $("volume").value);
  };
  const refresh = () => ($("unmute").hidden = !speaker.blocked || !playing);
  speaker.context.onstatechange = refresh;
  setInterval(refresh, 500);
  $("dismiss").onclick = () => {
    dismissed = $("notice").hidden = true;
    if ($("notice-text").textContent.startsWith(NOTICES.blocked)) save("blocked-known", "1");
  };
  $("unmute").onclick = () => speaker.context.resume();

  const watch = $("watch");
  const toggle = () => (document.fullscreenElement ? document.exitFullscreen() : watch.requestFullscreen?.());
  $("fullscreen").onclick = toggle;
  $("picture").ondblclick = toggle;
  document.onfullscreenchange = () => {
    $("fullscreen").textContent = document.fullscreenElement ? "Vollbild beenden" : "Vollbild";
  };
  let idle: number | undefined;
  const wake = () => {
    watch.classList.remove("idle");
    clearTimeout(idle);
    idle = setTimeout(() => {
      if (playing) watch.classList.add("idle");
    }, 3000);
  };
  for (const event of ["pointermove", "pointerdown", "keydown"]) watch.addEventListener(event, wake);
  document.addEventListener("keydown", (e) => {
    if (e.key === "f" && !e.ctrlKey && !e.metaKey) toggle();
  });
  wake();
}

let playing = false;
let dismissed = false;

const clients: { own?: Client; public?: Client } = {};

/** Reaches the host over the relay next to this page (true), or else over a public one. */
async function connect(code: string): Promise<[Session, ownRelay: boolean]> {
  const own = await fetch("/ping", { cache: "no-store" }).then((r) => r.ok, () => false);
  if (own && !new URLSearchParams(location.search).has("public")) {
    clients.own ??= await Client.start(location.origin);
    const attempt = clients.own.connect(code, viewer);
    const late = new Promise<never>((_, reject) => setTimeout(reject, OWN_RELAY_TIMEOUT, "unreachable"));
    try {
      return [await Promise.race([attempt, late]), true];
    } catch (e) {
      attempt.then((session) => session.close(), () => {});
      // Hosts without the address of this page in their settings are not there.
      if (e !== "unreachable") throw e;
    }
  }
  clients.public ??= await Client.start();
  return [await clients.public.connect(code, viewer), false];
}

/** Plays until the connection ends and returns the reason. */
async function play(code: string, speaker: Speaker): Promise<string> {
  const [session, ownRelay] = await connect(code);
  $("host").textContent = session.hostName;
  say("Verbinde direkt…", "", { busy: true });

  const clock = new Clock();
  const video = new VideoPlayer($("picture"), clock, () => connection.send("K"));
  const audio = new AudioPlayer(speaker, clock);
  let bytes = 0;
  const connection: Connection = new Connection(session, ownRelay, (packet) => {
    bytes += packet.data.length;
    clock.arrived(packet.pts, now());
    (packet.video ? video : audio).push(packet);
  });
  const visible = () => {
    if (!document.hidden) video.restart();
  };
  document.addEventListener("visibilitychange", visible);
  // Otherwise the host keeps sending for a while and lowers the quality for all.
  const leave = () => connection.close();
  window.addEventListener("pagehide", leave);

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
    const relay = connection.path !== "direct";
    $("path").className = connection.path;
    $("path").textContent = PATHS[connection.path] + (rtt == null ? "" : `, ${Math.round(rtt)} ms`);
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
    opened.then((path) => {
      const blocked = connection.blocked && !load("blocked-known");
      const text = (blocked ? NOTICES.blocked : "") + (path === "relay" ? NOTICES.relay : "");
      $("notice-text").textContent = text;
      $("notice").hidden = !text || dismissed;
    });
    opened.then(() => hadPicture || say("Warte auf das Bild…", "", { busy: true })).catch(() => {});
    return await connection.ended;
  } finally {
    clearInterval(measure);
    clearInterval(waiting);
    document.removeEventListener("visibilitychange", visible);
    window.removeEventListener("pagehide", leave);
    playing = false;
    $("notice").hidden = true;
    connection.close();
    video.close();
    audio.close();
    $("path").textContent = $("stats").textContent = "";
    $("picture").width = $("picture").height = 0;
  }
}

function known(reason: string): Reason {
  return reason in REASONS ? (reason as Reason) : "lost";
}

async function watch(code: string | null): Promise<void> {
  const fail = (reason: Reason) => {
    $("watch").hidden = false;
    const [text, hint] = REASONS[reason];
    say(text, hint);
  };
  if (!window.isSecureContext) return fail("insecure");
  if (!("VideoDecoder" in window)) return fail("unsupported");
  if (!code || !isValidCode(code)) return fail("invalid");
  $("retry").onclick = () => location.reload();
  if (!viewer) await askName();
  $("watch").hidden = false;
  const speaker = new Speaker();
  setUpControls(speaker);
  say("Verbinde…", "", { busy: true });
  for (;;) {
    let reason: Reason;
    try {
      reason = known(await play(code, speaker));
    } catch (e) {
      if (typeof e !== "string") console.error(e);
      reason = typeof e === "string" ? known(e) : "network";
    }
    const [text, hint] = REASONS[reason];
    const final = FINAL.includes(reason);
    say(text, hint, { busy: !final, retry: final && reason !== "invalid" });
    if (final) return;
    await new Promise((resolve) => setTimeout(resolve, RETRY));
  }
}

await init({ module_or_path: "/nativecast_web_bg.wasm" });
const path = location.pathname + location.hash;
if (path === "/" || path === "/t/") showHome();
else await watch(codeFrom(path));
