// Gets media packets from the host: directly through WebRTC if there is a way,
// otherwise through the relay that also carried the handshake.

import type { Session } from "../client/pkg/nativecast_web.js";
import { ICE_SERVERS } from "./config.ts";

const DIRECT_TIMEOUT = 8000;
// With a fast relay of our own, waiting is not worth it.
const DIRECT_TIMEOUT_OWN_RELAY = 4000;
/** If the host is ready just then, it has to hear about the relay before its end closes. */
const CLOSE_DELAY = 5000;
const MEDIA_HEADER = 13;

/** An encoded picture or piece of sound. `pts` is in µs. */
export interface Packet {
  pts: number;
  key: boolean;
  data: Uint8Array<ArrayBuffer>;
}

export interface MediaPacket extends Packet {
  video: boolean;
}

export type Path = "direct" | "own-relay" | "relay";

/**
 * Messages to the host: offer, address, use the relay (with a report for its
 * log), send a keyframe, round-trip time, new name of the viewer.
 */
type Kind = "O" | "C" | "R" | "K" | "T" | "M";

export class Connection {
  path: Path | null = null;
  /** Whether this browser allows no direct connections at all. */
  blocked = false;
  /** Resolves with a keyword that tells why the connection ended. */
  readonly ended: Promise<string>;
  end!: (reason: string) => void;
  private over = false;
  private pc: RTCPeerConnection | null = null;
  private own: string[] = [];
  private theirs: string[] = [];
  private sending: Promise<void> = Promise.resolve();

  constructor(
    private readonly session: Session,
    private readonly ownRelay: boolean,
    private readonly onPacket: (packet: MediaPacket) => void,
  ) {
    this.ended = new Promise((resolve) => (this.end = resolve));
    this.ended.then(() => (this.over = true));
    session.closed().then(this.end);
  }

  send(kind: Kind, body = ""): void {
    this.sending = this.sending.then(() => this.session.send(kind, body)).catch(() => {});
  }

  /** Finds a way for the media. Returns `null` if the connection ended before that. */
  async open(allowDirect = true): Promise<Path | null> {
    const ended = this.ended.then(() => false);
    const direct = allowDirect && (await Promise.race([this.openDirect(), ended]).catch((e) => console.warn("WebRTC:", e?.message ?? e)));
    if (this.over) return null;
    if (!direct) {
      setTimeout(() => this.pc?.close(), CLOSE_DELAY);
      this.session.receive((video: boolean, pts: number, key: boolean, data: Uint8Array<ArrayBuffer>) => this.onPacket({ video, pts, key, data }));
      this.send("R", this.report());
    }
    this.path = direct ? "direct" : this.ownRelay ? "own-relay" : "relay";
    return this.path;
  }

  /** What was tried, for the log of the host. */
  private report(): string {
    const kinds = (list: string[]) => (list.length ? [...new Set(list)].join(" ") : "keine");
    return `Adressen Browser: ${this.blocked ? "WebRTC gesperrt" : kinds(this.own)}, Host: ${kinds(this.theirs)}`;
  }

  private async openDirect(): Promise<true> {
    if (!("RTCPeerConnection" in window)) {
      this.blocked = true;
      throw new Error("vom Browser abgeschaltet");
    }
    const pc = (this.pc = new RTCPeerConnection({ iceServers: ICE_SERVERS }));
    let blocked!: (reason: Error) => void;
    const failed = new Promise<never>((_, reject) => {
      blocked = reject;
      setTimeout(() => reject(new Error("keine direkte Verbindung")), this.ownRelay ? DIRECT_TIMEOUT_OWN_RELAY : DIRECT_TIMEOUT);
      pc.addEventListener("connectionstatechange", () => {
        if (pc.connectionState === "failed") {
          reject(new Error("keine direkte Verbindung"));
          // After the start only a new connection helps.
          if (this.path === "direct") this.end("lost");
        }
      });
      this.session.listen((kind: string, body: string) => {
        if (kind === "A") this.theirs = body.split("\n").filter((l) => l.startsWith("a=candidate")).map(kindOf);
        if (kind === "A") pc.setRemoteDescription({ type: "answer", sdp: body }).catch(reject);
        if (kind === "N") reject(new Error("Host kann keine direkte Verbindung aufbauen"));
      });
    });
    failed.catch(() => {});
    const opened = ["video", "audio"].map((name) => {
      const channel = pc.createDataChannel(name);
      channel.binaryType = "arraybuffer";
      const parts = new Assembler((packet) => this.onPacket({ video: name === "video", ...packet }));
      channel.onmessage = (e: MessageEvent<ArrayBuffer>) => parts.push(new Uint8Array(e.data));
      return new Promise<unknown>((resolve) => (channel.onopen = resolve));
    });
    pc.onicegatheringstatechange = () => {
      // Some browsers and VPNs switch WebRTC off this way.
      if (pc.iceGatheringState === "complete" && !this.own.length) {
        this.blocked = true;
        blocked(new Error("vom Browser gesperrt"));
      }
    };
    // The offer has to arrive before the addresses.
    const waiting: string[] = [];
    let offered = false;
    pc.onicecandidate = ({ candidate }) => {
      if (!candidate?.candidate) return;
      this.own.push(kindOf(candidate.candidate));
      if (offered) this.send("C", candidate.candidate);
      else waiting.push(candidate.candidate);
    };
    await pc.setLocalDescription();
    this.send("O", pc.localDescription!.sdp);
    offered = true;
    waiting.forEach((c) => this.send("C", c));
    await Promise.race([Promise.all(opened), failed]);
    return true;
  }

  /** Round-trip time in ms on the path in use. */
  async roundTrip(): Promise<number | null> {
    if (this.path !== "direct" || !this.pc) return this.session.rtt;
    for (const s of (await this.pc.getStats()).values()) {
      if (s.type === "candidate-pair" && s.nominated && s.state === "succeeded" && s.currentRoundTripTime != null) {
        const ms = Math.round(s.currentRoundTripTime * 1000);
        this.send("T", String(ms));
        return ms;
      }
    }
    return null;
  }

  close(): void {
    this.end("lost");
    this.pc?.close();
    this.session.close();
  }
}

/** For example "srflx/v4" for a public address. */
function kindOf(candidate: string): string {
  const parts = candidate.trim().split(" ");
  const address = parts[4] ?? "";
  return `${parts[7]}/${address.endsWith(".local") ? "verdeckt" : address.includes(":") ? "v6" : "v4"}`;
}

/** Puts packets together again that were cut into messages. */
class Assembler {
  private packet: Packet | null = null;
  private filled = 0;

  constructor(private readonly emit: (packet: Packet) => void) {}

  push(message: Uint8Array): void {
    let content = message.subarray(1);
    if (message[0] === 1) {
      // An unfinished packet before this one was given up by the host.
      const head = new DataView(content.buffer, content.byteOffset, MEDIA_HEADER);
      this.packet = {
        pts: Number(head.getBigUint64(4, true)),
        key: head.getUint8(12) !== 0,
        data: new Uint8Array(head.getUint32(0, true)),
      };
      this.filled = 0;
      content = content.subarray(MEDIA_HEADER);
    }
    if (!this.packet) return;
    this.packet.data.set(content, this.filled);
    this.filled += content.length;
    if (this.filled === this.packet.data.length) {
      const done = this.packet;
      this.packet = null;
      this.emit(done);
    }
  }
}
