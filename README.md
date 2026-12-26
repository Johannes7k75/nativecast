# nativecast

Desktop-Streaming unter Freunden in nativer Auflösung, bis 60 fps, mit Ton. Für Windows und Linux.

- **Direkt**: Bild und Ton gehen verschlüsselt von PC zu PC (QUIC über [iroh](https://iroh.computer)). Kein Account, kein Port-Forwarding, kein eigener Server. Kommt keine direkte Verbindung zustande, läuft der Stream über öffentliche Relays; das zeigt die App an („über Relay“) und kann langsamer sein.
- **Sparsam**: Aufnahme, Farbumwandlung und H.264-Encoding laufen auf der Grafikkarte. Der Encoder arbeitet nur, solange jemand zuschaut.
- **Ohne Discord-Echo**: Übertragen wird der Ton aller Programme außer Discord, oder nur der eines einzelnen Programms. Wie laut deine eigenen Lautsprecher gestellt sind, spielt für die Zuschauer keine Rolle.

## Benutzen

1. `nativecast` starten, Bild und Ton auswählen, **Stream starten**.
2. Code kopieren und verschicken. Er bleibt immer gleich. Wer ihn hat, kann zuschauen, solange du streamst.
3. Zuschauer fügen den Code ein und klicken **Verbinden**. Danach steht der Host unter „Zuletzt“.

Man kann gleichzeitig streamen und einen oder mehrere Streams anschauen. F11 oder Doppelklick schaltet auf Vollbild.

Upload-Bedarf beim Host: eingestellte Qualität × Zuschauer. 15 Mbit/s sehen bei 1080p60 gut aus, für Serien reichen meist 8. Bei Engpässen senkt die App die Bitrate selbst.

Kopiergeschützte Dienste wie Netflix liefern beim Aufnehmen meist nur ein schwarzes Bild.

## Installieren

Fertige Programme hängen an jedem Lauf unter **Actions → build → Artifacts**, bei Versionen unter **Releases**.

**Windows 10 (2004) oder neuer**: `nativecast.exe` starten, sonst nichts.

**Arch / CachyOS**:

```sh
sudo pacman -S --needed gst-plugins-base gst-plugins-good gst-plugins-bad gst-plugins-ugly gst-libav gst-plugin-pipewire gst-plugin-va pipewire-alsa xdg-desktop-portal
chmod +x nativecast
./nativecast
```

Dazu gehört das Portal des Desktops, unter KDE `xdg-desktop-portal-kde`. Encoder werden in dieser Reihenfolge probiert: VA-API (AMD, Intel), NVENC (NVIDIA), x264 (CPU).

## Selbst bauen

Rust 1.96 oder neuer und CMake.

- Windows: zusätzlich Visual Studio Build Tools mit C++.
- Arch: `sudo pacman -S --needed base-devel rust clang cmake pipewire alsa-lib gstreamer gst-plugins-base gst-plugins-bad`

```sh
cargo build --release
```

Ohne Fenster, zum Testen: `nativecast --help`.

## Aufbau

| Datei | Aufgabe |
| --- | --- |
| `src/share.rs` | Host: ein Encoder, Verteilung an alle Zuschauer, Bitrate anpassen |
| `src/watch.rs` | Zuschauer: empfangen, decodieren, anzeigen, abspielen |
| `src/sync.rs` | Wiedergabeuhr, hält Bild und Ton zusammen |
| `src/net.rs`, `src/proto.rs` | Verbindung, Code, Paketformat |
| `src/platform/windows` | Windows.Graphics.Capture, Media Foundation, WASAPI |
| `src/platform/linux` | Desktop-Portal, GStreamer, PipeWire |
| `src/ui.rs`, `src/render.rs` | Fenster (egui) und Videoausgabe (OpenGL) |
