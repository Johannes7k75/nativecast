// Shows the pictures of a stream side by side, or one of them alone.

import type { Clock } from "../client/pkg/nativecast_web.js";
import type { Packet, Picture } from "./connection.ts";
import { VideoPlayer } from "./player.ts";

/** What the view needs from the rest of the page. */
interface Surroundings {
  want(picture: number, wanted: boolean): void;
  requestKey(picture: number): void;
  /** Some devices cannot decode several pictures at once. One is left then. */
  tooMany(): void;
  /** Not even a single picture can be decoded. */
  giveUp(): void;
}

interface Tile {
  picture: Picture;
  element: HTMLElement;
  name: HTMLElement;
  canvas: HTMLCanvasElement;
  button: HTMLButtonElement;
  player: VideoPlayer;
}

export interface Stats extends Picture {
  width: number;
  height: number;
  fps: number;
  codec: string | null;
  error: string | null;
}

export class View {
  private tiles: Tile[] = [];
  /** Number of the only picture that is shown, or all of them. */
  private only: number | null = null;
  /** Slow connections carry one picture at a time. */
  private single = false;
  private readonly all = button("Alle", () => this.show(null));
  private readonly sizes = new ResizeObserver(() => this.arrange());

  /** `choice` gets buttons to switch between the pictures. */
  constructor(
    private readonly area: HTMLElement,
    private readonly choice: HTMLElement,
    private readonly clock: Clock,
    private readonly page: Surroundings,
  ) {
    this.sizes.observe(area);
  }

  /** Follows the list of the host, who may know nothing about our wishes yet. */
  update(pictures: Picture[]): void {
    const old = this.tiles;
    this.tiles = pictures.map((picture) => {
      const tile = old.find((t) => t.picture.number === picture.number) ?? this.open(picture);
      tile.picture = picture;
      tile.name.textContent = tile.button.textContent = tile.button.title = picture.name;
      tile.canvas.setAttribute("aria-label", picture.name || "Übertragenes Bild");
      return tile;
    });
    old.filter((t) => !this.tiles.includes(t)).forEach((t) => t.player.close());
    this.area.replaceChildren(...this.tiles.map((t) => t.element));
    this.choice.replaceChildren(this.all, ...this.tiles.map((t) => t.button));
    this.refresh(true);
  }

  /** Whether the connection is too slow for several pictures. */
  setSingle(single: boolean): void {
    this.single = single;
    this.refresh();
  }

  push(picture: number, packet: Packet): void {
    // Some may still be on the way after the picture was hidden.
    this.visible().find((t) => t.picture.number === picture)?.player.push(packet);
  }

  /** Continues with new keyframes. */
  restart(): void {
    this.visible().forEach((t) => t.player.restart());
  }

  /** Whether anything has been shown yet. */
  get started(): boolean {
    return this.tiles.some((t) => t.canvas.width > 0);
  }

  /** What is shown, with the frame rate since the last call. */
  measure(seconds: number): Stats[] {
    return this.visible().map(({ picture, canvas: { width, height }, player }) => {
      const fps = player.shown / seconds;
      player.shown = 0;
      return { ...picture, width, height, fps, codec: player.codec, error: player.error };
    });
  }

  close(): void {
    this.sizes.disconnect();
    this.tiles.forEach((t) => t.player.close());
    this.area.replaceChildren();
    this.choice.replaceChildren();
    this.choice.hidden = true;
  }

  private open(picture: Picture): Tile {
    const element = document.createElement("div");
    const canvas = document.createElement("canvas");
    const name = document.createElement("span");
    element.className = "picture";
    name.className = "name";
    element.append(canvas, name);
    canvas.width = canvas.height = 0;
    // Hidden until the host knows that it is wanted.
    element.hidden = true;
    const { number } = picture;
    const player = new VideoPlayer(
      canvas,
      this.clock,
      () => this.page.requestKey(number),
      () => this.failed(tile),
      () => this.arrange(),
    );
    const tile: Tile = { picture, element, name, canvas, player, button: button("", () => this.show(number)) };
    element.onclick = (e) => {
      // The second one belongs to a double click.
      if (e.detail < 2 && this.tiles.length > 1 && !this.single) this.show(this.only === null ? number : null);
    };
    return tile;
  }

  private failed(tile: Tile): void {
    const other = this.visible().find((t) => t !== tile);
    if (!other) return this.page.giveUp();
    this.page.tooMany();
    this.show(other.picture.number);
  }

  private show(picture: number | null): void {
    this.only = picture;
    this.refresh();
  }

  private visible(): Tile[] {
    const only = this.tiles.filter((t) => t.picture.number === this.only);
    if (only.length) return only;
    return this.single ? this.tiles.slice(0, 1) : this.tiles;
  }

  private refresh(tellAll = false): void {
    if (!this.tiles.some((t) => t.picture.number === this.only)) this.only = null;
    const visible = this.visible();
    const several = this.tiles.length > 1;
    for (const t of this.tiles) {
      const shown = visible.includes(t);
      if (tellAll || shown === t.element.hidden) this.page.want(t.picture.number, shown);
      if (!shown) t.player.pause();
      t.element.hidden = !shown;
      t.name.hidden = !several;
      t.button.setAttribute("aria-pressed", String(shown && visible.length === 1));
    }
    this.all.setAttribute("aria-pressed", String(visible.length > 1));
    this.all.hidden = this.single;
    this.choice.hidden = !several;
    this.area.classList.toggle("several", several && !this.single);
    this.arrange();
  }

  /**
   * Makes the pictures as large as possible. Monitors usually stand side by
   * side, so that wins if it costs little.
   */
  private arrange(): void {
    const visible = this.visible();
    const area = this.area.getBoundingClientRect();
    const rows = (columns: number) => Math.ceil(visible.length / columns);
    /** Space to the left of the picture and above it, and what it covers. */
    const place = ({ canvas }: Tile, columns: number) => {
      const [width, height] = canvas.width ? [canvas.width, canvas.height] : [16, 9];
      const [x, y] = [area.width / columns, area.height / rows(columns)];
      const scale = Math.min(x / width, y / height);
      return { left: (x - width * scale) / 2, top: (y - height * scale) / 2, covered: width * height * scale ** 2 };
    };
    const covered = (columns: number) => visible.reduce((sum, t) => sum + place(t, columns).covered, 0);
    const options = visible.map((_, i) => visible.length - i);
    const most = Math.max(...options.map(covered));
    const columns = options.find((c) => covered(c) >= most * 0.75) ?? 1;
    this.area.style.setProperty("--columns", String(columns));
    this.area.style.setProperty("--rows", String(rows(columns)));
    // The names belong to the pictures, not to the black space around them.
    for (const t of visible) {
      const { left, top } = place(t, columns);
      t.element.style.setProperty("--left", `${left}px`);
      t.element.style.setProperty("--top", `${top}px`);
    }
  }
}

function button(text: string, onclick: () => void): HTMLButtonElement {
  return Object.assign(document.createElement("button"), { type: "button", textContent: text, onclick });
}
