// Gets media packets from the host: directly through WebRTC if there is a way,
// otherwise through the relay that also carried the handshake.

import { ICE_SERVERS } from "/config.js";

const DIRECT_TIMEOUT = 8000;
// With a fast relay of our own, waiting is not worth it.
const DIRECT_TIMEOUT_OWN_RELAY = 4000;
const MEDIA_HEADER = 13;

export class Connection {
  /** `onPacket({ video, pts, key, data })` is called for every packet. */
  constructor(session, ownRelay, onPacket) {
    this.session = session;
    this.ownRelay = ownRelay;
    this.onPacket = onPacket;
    this.path = null;
    // Whether this browser allows no direct connections at all.
    this.blocked = false;
    this.own = [];
    this.theirs = [];
    this.sending = Promise.resolve();
    // Resolves with a keyword that tells why the connection ended.
    this.ended = new Promise((resolve) => (this.end = resolve));
    session.closed().then(this.end);
  }

  send(kind, body = "") {
    this.sending = this.sending.then(() => this.session.send(kind, body)).catch(() => {});
  }

  /** Resolves with "direct", "own-relay" or "relay". */
  async open(allowDirect = true) {
    const direct = allowDirect && (await this.openDirect().catch((e) => console.warn("WebRTC:", e.message ?? e)));
    if (!direct) {
      this.pc?.close();
      this.pc = null;
      this.session.receive((video, pts, key, data) => this.onPacket({ video, pts, key, data }));
      this.send("R", this.report());
    }
    this.path = direct ? "direct" : this.ownRelay ? "own-relay" : "relay";
    return this.path;
  }

  /** What was tried, for the log of the host. */
  report() {
    const kinds = (list) => (list.length ? [...new Set(list)].join(" ") : "keine");
    return `Adressen Browser: ${this.blocked ? "WebRTC gesperrt" : kinds(this.own)}, Host: ${kinds(this.theirs)}`;
  }

  async openDirect() {
    const pc = (this.pc = new RTCPeerConnection({ iceServers: ICE_SERVERS }));
    let blocked;
    const failed = new Promise((_, reject) => {
      blocked = reject;
      setTimeout(() => reject(new Error("keine direkte Verbindung")), this.ownRelay ? DIRECT_TIMEOUT_OWN_RELAY : DIRECT_TIMEOUT);
      pc.addEventListener("connectionstatechange", () => {
        if (pc.connectionState === "failed") {
          reject(new Error("keine direkte Verbindung"));
          // After the start only a new connection helps.
          if (this.path === "direct") this.end("lost");
        }
      });
      this.session.listen((kind, body) => {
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
      channel.onmessage = (e) => parts.push(new Uint8Array(e.data));
      return new Promise((resolve) => (channel.onopen = resolve));
    });
    pc.onicegatheringstatechange = () => {
      // Some browsers and VPNs switch WebRTC off this way.
      if (pc.iceGatheringState === "complete" && !this.own.length) {
        this.blocked = true;
        blocked(new Error("vom Browser gesperrt"));
      }
    };
    // The offer has to arrive before the addresses.
    const waiting = [];
    let offered = false;
    pc.onicecandidate = ({ candidate }) => {
      if (!candidate?.candidate) return;
      this.own.push(kindOf(candidate.candidate));
      if (offered) this.send("C", candidate.candidate);
      else waiting.push(candidate.candidate);
    };
    await pc.setLocalDescription();
    this.send("O", pc.localDescription.sdp);
    offered = true;
    waiting.forEach((c) => this.send("C", c));
    await Promise.race([Promise.all(opened), failed]);
    return true;
  }

  /** Round-trip time in ms on the path in use. */
  async roundTrip() {
    if (this.path !== "direct") return this.session.rtt;
    for (const s of (await this.pc.getStats()).values()) {
      if (s.type === "candidate-pair" && s.nominated && s.state === "succeeded" && s.currentRoundTripTime != null) {
        const ms = Math.round(s.currentRoundTripTime * 1000);
        this.send("T", String(ms));
        return ms;
      }
    }
    return null;
  }

  close() {
    this.pc?.close();
    this.session.close();
  }
}

/** For example "srflx/v4" for a public address. */
function kindOf(candidate) {
  const parts = candidate.trim().split(" ");
  return `${parts[7]}/${parts[4].endsWith(".local") ? "verdeckt" : parts[4].includes(":") ? "v6" : "v4"}`;
}

/** Puts packets together again that were cut into messages. */
export class Assembler {
  constructor(emit) {
    this.emit = emit;
    this.packet = null;
  }

  push(message) {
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
