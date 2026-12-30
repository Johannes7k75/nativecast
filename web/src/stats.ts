// The page about the relay at /stats. The current numbers come from the relay
// itself, the history from what server/record-stats.sh wrote down.

const LIVE_INTERVAL = 5000;
const HISTORY_INTERVAL = 60_000;
/** The chart shows averages over this time, in seconds. */
const STEP = 300;
const DAY = 86_400;
const DAYS = 30;
/** Space for the labels of the charts. */
const LEFT = 64;
const TOP = 12;
const BOTTOM = 28;

const $ = (id: string) => document.getElementById(id)!;
const number = (value: number, digits: number) => value.toLocaleString("de-DE", { minimumFractionDigits: digits, maximumFractionDigits: digits });
const rate = (bits: number) => (bits >= 1e6 ? `${number(bits / 1e6, bits < 1e8 ? 1 : 0)} Mbit/s` : `${number(bits / 1e3, 0)} kbit/s`);

function size(bytes: number): string {
  if (bytes >= 1e12) return `${number(bytes / 1e12, 2)} TB`;
  if (bytes >= 1e9) return `${number(bytes / 1e9, bytes < 1e10 ? 2 : 1)} GB`;
  return `${number(bytes / 1e6, 0)} MB`;
}

interface Counters {
  time: number;
  received: number;
  sent: number;
  connections: number;
}

interface Minute {
  /** Time at the end, in seconds. */
  time: number;
  seconds: number;
  received: number;
  sent: number;
}

interface Day {
  start: Date;
  received: number;
  sent: number;
}

async function text(path: string): Promise<string> {
  const response = await fetch(path, { cache: "no-store", signal: AbortSignal.timeout(LIVE_INTERVAL) });
  // There is no history yet in the first minutes.
  if (response.status === 404) return "";
  if (!response.ok) throw new Error(`${path}: ${response.status}`);
  return response.text();
}

const rows = (content: string) => content.split("\n").filter(Boolean).map((line) => line.split(" ").map(Number));

async function readCounters(): Promise<Counters> {
  const values = new Map((await text("/stats/live")).split("\n").map((line) => line.split(" ") as [string, string]));
  const get = (name: string) => {
    const value = Number(values.get(`relayserver_${name}_total`));
    if (Number.isNaN(value)) throw new Error(`${name} fehlt`);
    return value;
  };
  return { time: performance.now(), received: get("bytes_recv"), sent: get("bytes_sent"), connections: get("accepts") - get("disconnects") };
}

let last: Counters | null = null;

async function updateLive(): Promise<void> {
  try {
    const now = await readCounters();
    $("connections").textContent = number(now.connections, 0);
    // Smaller numbers than before mean that the relay started again.
    if (last && now.sent >= last.sent && now.received >= last.received) {
      const seconds = (now.time - last.time) / 1000;
      $("rate").textContent = rate(((now.sent - last.sent) * 8) / seconds);
      $("incoming").textContent = `${rate(((now.received - last.received) * 8) / seconds)} kommen von Streamern`;
    }
    last = now;
    say("Relay läuft", false);
  } catch (e) {
    console.warn(e);
    last = null;
    $("rate").textContent = $("connections").textContent = "–";
    $("incoming").textContent = "";
    say("Relay nicht erreichbar", true);
  }
}

function say(state: string, bad: boolean): void {
  if ($("state").textContent !== state) $("state").textContent = state;
  $("state").classList.toggle("bad", bad);
}

let minutes: Minute[] = [];
let days: Day[] = [];

async function updateHistory(): Promise<void> {
  const [recent, older] = await Promise.all([text("/stats/data/minutes.txt"), text("/stats/data/hours.txt")]);
  minutes = rows(recent).map(([time = 0, seconds = 1, received = 0, sent = 0]) => ({ time, seconds, received, sent }));
  const hours = rows(older);
  // The current hour is only in the minutes so far.
  const complete = (hours.at(-1)?.[0] ?? -3600) + 3600;
  const parts = [
    ...hours.map(([time = 0, received = 0, sent = 0]) => ({ time, received, sent })),
    ...minutes.filter((m) => m.time >= complete),
  ];
  const today = new Date();
  days = Array.from({ length: DAYS }, (_, i) => ({
    start: new Date(today.getFullYear(), today.getMonth(), today.getDate() - (DAYS - 1 - i)),
    received: 0,
    sent: 0,
  }));
  let month = 0;
  for (const { time, received, sent } of parts) {
    const date = new Date(time * 1000);
    if (date.getMonth() === today.getMonth() && date.getFullYear() === today.getFullYear()) month += received + sent;
    const day = days.findLast((d) => d.start <= date);
    if (!day) continue;
    day.received += received;
    day.sent += sent;
  }
  const current = days.at(-1)!;
  $("today").textContent = size(current.received + current.sent);
  $("month").textContent = size(month);
  $("month-name").textContent = today.toLocaleDateString("de-DE", { month: "long" });
  $("table").replaceChildren(
    ...days.filter((d) => d.received + d.sent > 0).reverse().map((d) => {
      const row = document.createElement("tr");
      for (const value of [dayName(d.start), size(d.received), size(d.sent), size(d.received + d.sent)]) {
        row.insertCell().textContent = value;
      }
      return row;
    }),
  );
  draw();
}

const dayName = (date: Date) => date.toLocaleDateString("de-DE", { weekday: "short", day: "numeric", month: "numeric" });

function shape(parent: Element, name: string, attributes: Record<string, string | number>, content = ""): SVGElement {
  const element = document.createElementNS("http://www.w3.org/2000/svg", name);
  for (const [key, value] of Object.entries(attributes)) element.setAttribute(key, String(value));
  element.textContent = content;
  parent.append(element);
  return element;
}

/** A round number that is at least as large, and nice to divide by four. */
function ceiling(value: number): number {
  const power = 10 ** Math.floor(Math.log10(value));
  return [1, 2, 4, 6, 8, 10].map((n) => n * power).find((n) => n >= value)!;
}

/** Prepares an empty chart with a scale up to `most`. */
function frame(id: string, most: number, label: (value: number) => string) {
  const box = $(id);
  const width = box.clientWidth;
  const height = box.clientHeight;
  box.replaceChildren();
  const svg = shape(box, "svg", { viewBox: `0 0 ${width} ${height}`, "aria-hidden": "true" });
  const y = (value: number) => TOP + (1 - value / most) * (height - TOP - BOTTOM);
  for (const part of [0, 0.5, 1]) {
    shape(svg, "line", { class: "grid", x1: LEFT, x2: width, y1: y(most * part), y2: y(most * part) });
    shape(svg, "text", { x: LEFT - 8, y: y(most * part) + 4, "text-anchor": "end" }, label(most * part));
  }
  return { box, svg, width, height, y };
}

/** Lets the pointer and the arrow keys go through the values. `x` tells where they are. */
function explore(box: HTMLElement, count: number, x: (index: number) => number, show: (index: number | null) => [string, number] | null): void {
  let index: number | null = null;
  const go = (to: number | null) => {
    index = to;
    const tip = $("tip");
    const shown = show(to);
    tip.hidden = !shown;
    if (!shown || to === null) return;
    tip.textContent = shown[0];
    const place = box.getBoundingClientRect();
    const left = Math.min(Math.max(place.left + x(to) - tip.offsetWidth / 2, 8), document.documentElement.clientWidth - tip.offsetWidth - 8);
    tip.style.transform = `translate(${left}px, ${Math.max(place.top + shown[1] - tip.offsetHeight - 12, 8)}px)`;
  };
  box.onpointermove = box.onpointerdown = (e) => {
    const at = e.clientX - box.getBoundingClientRect().left;
    let nearest = 0;
    for (let i = 1; i < count; i++) if (Math.abs(x(i) - at) < Math.abs(x(nearest) - at)) nearest = i;
    go(nearest);
  };
  box.onpointerleave = box.onblur = () => go(null);
  box.onkeydown = (e) => {
    const step = { ArrowLeft: -1, ArrowRight: 1 }[e.key];
    if (!step) return;
    e.preventDefault();
    go(index === null ? count - 1 : Math.min(Math.max(index + step, 0), count - 1));
  };
}

function empty(id: string): void {
  const p = document.createElement("p");
  p.className = "empty";
  p.textContent = "Noch keine Aufzeichnung. Der erste Wert kommt nach ein bis zwei Minuten.";
  const box = $(id);
  box.replaceChildren(p);
  box.onpointermove = box.onpointerdown = box.onkeydown = null;
  box.setAttribute("aria-label", p.textContent);
}

function drawRates(): void {
  const end = Math.ceil(Date.now() / 1000 / STEP) * STEP;
  const start = end - DAY;
  const steps = new Map<number, { bytes: number; seconds: number }>();
  for (const m of minutes) {
    // After a break one line stands for a longer time.
    for (let from = Math.max(m.time - m.seconds, start); from < m.time; ) {
      const step = Math.floor(from / STEP) * STEP;
      const until = Math.min(m.time, step + STEP);
      const sum = steps.get(step) ?? { bytes: 0, seconds: 0 };
      sum.bytes += (m.sent * (until - from)) / m.seconds;
      sum.seconds += until - from;
      steps.set(step, sum);
      from = until;
    }
  }
  const points = [...steps].sort(([a], [b]) => a - b).map(([time, s]) => ({ time, bits: (s.bytes * 8) / s.seconds }));
  if (!points.length) return empty("rates");
  const peak = points.reduce((a, b) => (b.bits > a.bits ? b : a));
  const most = ceiling(Math.max(peak.bits, 1e6));
  const { box, svg, width, height, y } = frame("rates", most, (bits) => (bits ? `${number(bits / 1e6, most < 4e6 ? 1 : 0)} Mbit` : "0"));
  const x = (time: number) => LEFT + ((time - start) / DAY) * (width - LEFT);
  const clock = (time: number) => new Date(time * 1000).toLocaleTimeString("de-DE", { hour: "2-digit", minute: "2-digit" });
  box.setAttribute("aria-label", `Bitrate in den letzten 24 Stunden, höchster Wert ${rate(peak.bits)} um ${clock(peak.time)} Uhr`);

  const first = new Date(start * 1000);
  first.setHours(first.getHours() + 1, 0, 0, 0);
  const spacing = width < 560 ? 6 : 3;
  for (let time = first.getTime() / 1000; time < end; time += 3600) {
    const at = x(time);
    if (new Date(time * 1000).getHours() % spacing || at < LEFT + 20 || at > width - 20) continue;
    shape(svg, "text", { x: at, y: height - 6, "text-anchor": "middle" }, clock(time));
  }
  // Where nothing was recorded, the line has a gap.
  let part: typeof points = [];
  points.forEach((p, i) => {
    part.push(p);
    if (points[i + 1]?.time === p.time + STEP) return;
    const top = part.map((q) => `${x(q.time).toFixed(1)},${y(q.bits).toFixed(1)}`);
    const right = x(p.time + STEP).toFixed(1);
    const line = `M${top.join("L")}L${right},${y(p.bits).toFixed(1)}`;
    shape(svg, "path", { class: "area", d: `${line}V${y(0)}H${x(part[0]!.time).toFixed(1)}Z` });
    shape(svg, "path", { class: "line", d: line });
    part = [];
  });
  const cross = shape(svg, "line", { class: "cross", y1: TOP, y2: y(0), visibility: "hidden" });
  const dot = shape(svg, "circle", { class: "dot", r: 5, visibility: "hidden" });
  explore(box, points.length, (i) => x(points[i]!.time), (i) => {
    const p = i === null ? null : points[i]!;
    for (const mark of [cross, dot]) mark.setAttribute("visibility", p ? "visible" : "hidden");
    if (!p) return null;
    cross.setAttribute("x1", String(x(p.time)));
    cross.setAttribute("x2", String(x(p.time)));
    dot.setAttribute("cx", String(x(p.time)));
    dot.setAttribute("cy", String(y(p.bits)));
    return [`${clock(p.time)} Uhr\n${rate(p.bits)}`, y(p.bits)];
  });
}

function drawDays(): void {
  if (!minutes.length) return empty("days");
  const total = (d: Day) => d.received + d.sent;
  const most = ceiling(Math.max(...days.map(total), 1e8));
  const { box, svg, width, height, y } = frame("days", most, (bytes) => (bytes ? `${number(bytes / 1e9, most < 4e9 ? 1 : 0)} GB` : "0"));
  box.setAttribute("aria-label", `Datenmenge an den letzten ${DAYS} Tagen, heute ${size(total(days.at(-1)!))}`);
  const slot = (width - LEFT) / DAYS;
  const spacing = Math.ceil(56 / slot);
  const bars = days.map((d, i) => {
    const left = LEFT + i * slot + 1;
    const wide = Math.min(slot - 2, 24);
    if ((DAYS - 1 - i) % spacing === 0) {
      const label = d.start.toLocaleDateString("de-DE", { day: "numeric", month: "numeric" });
      const last = i === DAYS - 1;
      shape(svg, "text", { x: last ? width : left + wide / 2, y: height - 6, "text-anchor": last ? "end" : "middle" }, label);
    }
    const top = y(total(d));
    const round = Math.min(4, wide / 2, y(0) - top);
    return shape(svg, "path", {
      class: "bar",
      d: `M${left},${y(0)}V${top + round}q0,${-round} ${round},${-round}h${wide - 2 * round}q${round},0 ${round},${round}V${y(0)}Z`,
    });
  });
  explore(box, DAYS, (i) => LEFT + (i + 0.5) * slot, (i) => {
    bars.forEach((bar, k) => bar.classList.toggle("on", k === i));
    if (i === null) return null;
    const d = days[i]!;
    return [`${dayName(d.start)}\n${size(total(d))}`, y(total(d))];
  });
}

function draw(): void {
  $("tip").hidden = true;
  drawRates();
  drawDays();
}

/** Repeats something as long as somebody looks at the page. */
function repeat(update: () => Promise<void>, interval: number): void {
  let timer = 0;
  const run = async () => {
    clearTimeout(timer);
    if (document.hidden) return;
    await update().catch((e) => console.warn(e));
    clearTimeout(timer);
    timer = setTimeout(run, interval);
  };
  document.addEventListener("visibilitychange", run);
  void run();
}

repeat(updateLive, LIVE_INTERVAL);
repeat(updateHistory, HISTORY_INTERVAL);
window.addEventListener("resize", draw);
