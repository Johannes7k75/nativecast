// Decodes and presents video and sound. Times are in µs like the host's
// timestamps; `clock` maps those to our own time.

const DECODE_LEAD = 40_000;
const MAX_QUEUED = 30;

export const now = () => performance.now() * 1000;

export class VideoPlayer {
  constructor(canvas, clock, requestKey) {
    this.canvas = canvas;
    this.context = canvas.getContext("2d", { alpha: false, desynchronized: true });
    this.clock = clock;
    this.requestKey = requestKey;
    this.packets = [];
    this.frames = [];
    this.needKey = true;
    this.shown = 0;
    this.closed = false;
    this.timer = setInterval(() => this.decodeDue(), 8);
    const draw = () => {
      if (this.closed) return;
      this.decodeDue();
      this.present();
      requestAnimationFrame(draw);
    };
    requestAnimationFrame(draw);
  }

  push(packet) {
    // Nobody sees the picture in a hidden tab, and nothing would present it.
    if (document.hidden) return this.restart(false);
    this.packets.push(packet);
  }

  /** Continues with the next keyframe. */
  restart(ask = true) {
    this.packets.length = 0;
    this.needKey = true;
    if (ask) this.requestKey();
  }

  decodeDue() {
    while (this.packets.length) {
      const due = this.clock.due(this.packets[0].pts);
      if (due === undefined || due > now() + DECODE_LEAD) return;
      this.decode(this.packets.shift());
    }
  }

  decode(packet) {
    if (this.needKey) {
      if (!packet.key) return this.askAgain();
      const codec = codecOf(packet.data);
      if (!codec) return;
      this.configure(codec);
      this.needKey = false;
    } else if (packet.key) {
      // The host may change the resolution or encoder in between.
      const codec = codecOf(packet.data);
      if (codec && codec !== this.codec) this.configure(codec);
    }
    if (this.decoder.decodeQueueSize > MAX_QUEUED) return this.restart();
    try {
      const type = packet.key ? "key" : "delta";
      this.decoder.decode(new EncodedVideoChunk({ type, timestamp: packet.pts, data: packet.data }));
    } catch (e) {
      this.fail(e);
    }
  }

  askAgain() {
    if (now() - (this.asked ?? 0) < 1e6) return;
    this.asked = now();
    this.requestKey();
  }

  configure(codec) {
    this.codec = codec;
    if (this.decoder?.state !== "configured") {
      const decoder = new VideoDecoder({
        output: (frame) => this.frames.push(frame),
        error: (e) => decoder === this.decoder && this.fail(e),
      });
      this.decoder = decoder;
    } else {
      this.decoder.reset();
    }
    this.decoder.configure({ codec, optimizeForLatency: true });
  }

  fail(e) {
    console.warn("Video:", e.message);
    this.error = e.message;
    if (this.decoder && this.decoder.state !== "closed") this.decoder.close();
    this.decoder = null;
    this.restart();
  }

  present() {
    let current = null;
    while (this.frames.length && (this.clock.due(this.frames[0].timestamp) ?? 0) <= now()) {
      current?.close();
      current = this.frames.shift();
    }
    // Decoders stop when too many of their pictures are kept.
    while (this.frames.length > 8) this.frames.shift().close();
    if (!current) return;
    const { displayWidth: width, displayHeight: height } = current;
    if (this.canvas.width !== width || this.canvas.height !== height) {
      this.canvas.width = width;
      this.canvas.height = height;
    }
    this.context.drawImage(current, 0, 0);
    current.close();
    this.shown++;
    this.error = null;
  }

  close() {
    this.closed = true;
    clearInterval(this.timer);
    if (this.decoder && this.decoder.state !== "closed") this.decoder.close();
    this.frames.forEach((f) => f.close());
    this.frames.length = 0;
  }
}

/** Codec string from the parameter set (NAL type 7) in front of a keyframe. */
export function codecOf(data) {
  for (let i = 0; i + 6 < Math.min(data.length, 256); i++) {
    if (data[i] === 0 && data[i + 1] === 0 && data[i + 2] === 1 && (data[i + 3] & 31) === 7) {
      return "avc1." + [4, 5, 6].map((n) => data[i + n].toString(16).padStart(2, "0")).join("");
    }
  }
  return null;
}

/** One for the whole page, because browsers want a click before the first sound. */
export class Speaker {
  constructor() {
    this.context = new AudioContext({ latencyHint: "interactive", sampleRate: 48_000 });
    this.volume = this.context.createGain();
    this.volume.connect(this.context.destination);
  }

  get blocked() {
    return this.context.state !== "running";
  }
}

export class AudioPlayer {
  constructor(speaker, clock) {
    this.speaker = speaker;
    this.clock = clock;
    this.next = 0;
    this.drift = 0;
    this.packets = 0;
    this.peak = 0;
    this.supported = "AudioDecoder" in window;
    if (this.supported) this.configure();
  }

  configure() {
    this.decoder = new AudioDecoder({
      output: (data) => this.play(data),
      error: (e) => {
        console.warn("Ton:", e.message);
        this.decoder = null;
      },
    });
    this.decoder.configure({ codec: "opus", sampleRate: 48_000, numberOfChannels: 2 });
  }

  push(packet) {
    this.packets++;
    if (!this.supported) return;
    if (!this.decoder) this.configure();
    this.decoder.decode(new EncodedAudioChunk({ type: "key", timestamp: packet.pts, data: packet.data }));
  }

  play(data) {
    const { context, volume } = this.speaker;
    const { numberOfFrames: frames, numberOfChannels: channels, sampleRate, timestamp } = data;
    const buffer = context.createBuffer(channels, frames, sampleRate);
    for (let c = 0; c < channels; c++) {
      data.copyTo(buffer.getChannelData(c), { planeIndex: c, format: "f32-planar" });
    }
    data.close();
    for (const s of buffer.getChannelData(0)) this.peak = Math.max(this.peak, Math.abs(s));
    const due = this.clock.due(timestamp);
    if (this.speaker.blocked || due === undefined) return void (this.next = 0);

    const latency = context.outputLatency || context.baseLatency || 0;
    const wanted = context.currentTime + (due - now()) / 1e6 - latency;
    // The clocks of page and sound card differ, so single readings are noisy.
    this.drift = this.next ? this.drift * 0.95 + (wanted - this.next) * 0.05 : 0;
    if (!this.next || Math.abs(wanted - this.next) > 0.25 || Math.abs(this.drift) > 0.06 || this.next < context.currentTime) {
      this.next = Math.max(wanted, context.currentTime);
      this.drift = 0;
    }
    const source = context.createBufferSource();
    source.buffer = buffer;
    // Inaudible, but keeps sound and picture together.
    const rate = 1 - Math.max(-0.004, Math.min(0.004, Math.abs(this.drift) < 0.004 ? 0 : this.drift * 0.2));
    source.playbackRate.value = rate;
    source.connect(volume);
    source.start(this.next);
    this.next += buffer.duration / rate;
  }

  close() {
    if (this.decoder && this.decoder.state !== "closed") this.decoder.close();
    this.decoder = null;
    this.supported = false;
  }
}
