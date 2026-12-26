# nativecast

[![build](https://github.com/gingerthighs/nativecast/actions/workflows/build.yml/badge.svg?branch=main)](https://github.com/gingerthighs/nativecast/actions/workflows/build.yml)

**Bildschirm mit Freunden teilen: native Auflösung, bis 240 fps, mit Ton. Für Windows und Linux.**

*Lightweight peer-to-peer desktop streaming for Windows and Linux, written in Rust. The app and this page are in German.*

<p align="center">
  <img src="docs/start.png" height="330" alt="Startfenster: Bild, Ton, Bildrate und Qualität wählen, Stream starten oder einen Code eingeben">
  <img src="docs/stream.png" height="330" alt="Laufender Stream mit Bedienleiste: Lautstärke, Auflösung, Bildrate, Bitrate und Verbindung">
</p>

- **Direkt von PC zu PC**: Ende-zu-Ende verschlüsselt, ohne Account, Port-Forwarding oder eigenen Server.
- **Sparsam**: Aufnahme und H.264-Encoding laufen auf der Grafikkarte, und nur solange jemand zuschaut. Beim Testen brauchte der Host für 1080p60 rund 12 % eines CPU-Kerns und 85 MB RAM (Windows, AMD-Grafikkarte).
- **Ton nach Wahl**: alles außer Discord, nur bestimmte Programme oder alles außer bestimmten Programmen, unter Linux auch einzelne Kanäle virtueller Mischpulte.
- **Profile**: Bild, Ton, Bildrate und Qualität unter einem eigenen Namen speichern.
- **Beides gleichzeitig**: selbst streamen und einen oder mehrere Streams anschauen.
- **Kurz übernehmen**: Zuschauer können um Maus und Tastatur bitten. Kopierter Text wandert dabei automatisch mit.

## Benutzen

1. **Streamen**: Bild und Ton auswählen, **Stream starten**, **Code kopieren** und verschicken.
2. **Zuschauen**: Code einfügen, **Verbinden**. Danach steht der Host unter „Zuletzt“.

F11 oder Doppelklick schaltet auf Vollbild.

Ohne Installation geht es im Browser, siehe [Zuschauen im Browser](#zuschauen-im-browser).

| Qualität | Passt für |
| --- | --- |
| 8 Mbit/s | Filme und Serien |
| 15 Mbit/s | 1080p mit 60 fps |

Der Host braucht so viel Upload wie Qualität × Zuschauer. Wird die Leitung knapp, senkt die App die Bitrate selbst.

**Gut zu wissen**

- Wer selbst streamt und zugleich zuschaut, wählt unter Windows beim Ton am besten nur bestimmte Programme. Sonst hören die anderen ein Echo. Unter Linux ist der eigene Ton von nativecast nur dann im Stream, wenn ein Kanal oder Ausgabegerät gewählt ist, auf dem er läuft.
- nativecast läuft nur einmal: Ein zweiter Start holt das offene Fenster nach vorne, `nativecast CODE` öffnet den Stream dort. Versionen bis 0.2.0 werden dabei nicht erkannt, also vorher schließen. Mit zwei offenen Fenstern sehen Zuschauer sonst womöglich „Stream ist gerade offline“.
- Mehr als 60 Bilder/s brauchen mehr Qualität (Mbit/s) und bei allen Zuschauern genug Rechenleistung.
- Kopiergeschützte Dienste wie Netflix liefern beim Aufnehmen meist nur ein schwarzes Bild.

### Während des Streams ändern

Ton, Bild, Auflösung, Bildrate und Qualität lassen sich im laufenden Stream ändern. Zuschauer bleiben verbunden, beim Umschalten kann es kurz haken. Unter Linux öffnet **Anderes Bild wählen** den Systemdialog; bis zur Auswahl läuft das bisherige Bild weiter.

### Auflösung

Der Host legt bei **Auflösung** fest, was höchstens übertragen wird. Jeder Zuschauer meldet außerdem, wie viel er braucht. Mit **Automatisch** ist das die Auflösung seines Bildschirms. Streamt jemand 2560×1440 und der einzige Zuschauer hat einen Bildschirm mit 1920×1080, werden also nur 1920×1080 übertragen.

Bei mehreren Zuschauern bekommen alle dasselbe Bild: so groß, wie es der Zuschauer mit dem größten Bedarf braucht, aber nie größer als das Maximum des Hosts. Kleinere Bildschirme verkleinern es selbst. Zuschauer im Browser oder mit älteren Versionen melden nichts und zählen als „Original“. Vergrößert wird nie, und das Seitenverhältnis bleibt.

### Ton auswählen

Ein Klick auf die Zeile **Ton** öffnet das Menü mit drei Möglichkeiten:

- **Ganzes System**: alles außer dem, was angehakt ist. Voreingestellt ist Discord.
- **Nur Auswahl**: nur, was angehakt ist.
- **Kein Ton**

Die Liste zeigt Programme, die gerade Ton abspielen. Spiele unter Wine und Proton stehen dort mit ihrem eigenen Namen. Andere Programme lassen sich eintippen, mit dem Namen ihrer Programmdatei (unter Windows ohne `.exe`). „Discord“ steht für alle bekannten Discord-Programme.

Unter Linux stehen darunter auch **Kanäle und Ausgabegeräte**, zum Beispiel die Kanäle von OpenXLR. Ein gewählter Kanal enthält alles, was dort läuft, auch Discord. Mischungen wie „OpenXLR Stream“ enthalten bereits andere Kanäle; wer zusätzlich deren Programme oder Kanäle wählt, überträgt sie doppelt. Beim ganzen System lässt ein angehakter Kanal die Programme aus, die direkt in ihn spielen.

### Zuschauen im Browser

Mit einer eigenen kleinen Webseite reicht zum Zuschauen ein Link wie `https://cast.example.com/t/nc1…`. Die Seite besteht nur aus Dateien. Der Stream läuft wenn möglich nicht über ihren Server, sondern vom Browser direkt zum Streamer (WebRTC, verschlüsselt).

1. Seite und Relay starten, zusammen mit einem Tunnel über den eigenen [Pangolin](https://github.com/fosrl/pangolin)-Server. Nötig sind Docker mit buildx (unter Arch das Paket `docker-buildx`), der Quelltext von `pangolin-route` und dessen Einrichtung mit `pangolin-route setup`:

   ```sh
   make up
   ```

   Die Adresse steht danach in der Ausgabe. Sie ist ohne Anmeldung erreichbar, solange die Container laufen. Name, Port und Pfade lassen sich in `web/.env` ändern, siehe `web/.env.example`.

   Ohne Tunnel startet `make up-local` beides unter `http://localhost:8080`. Davor gehört ein Reverse Proxy mit HTTPS, sonst sperren Browser die Wiedergabe. Ohne Docker baut `make web` die Dateien nach `web/dist`; nötig sind Node 20 oder neuer, clang und einmalig `make setup-web`. Jeder Webserver geht, wenn er für `/t/…` die `index.html` liefert.
2. In der App unter **Zuschauen im Browser** die Adresse eintragen. Beim Streamen gibt es dann **Link für den Browser kopieren**.

- Browser: aktuelle Versionen von Chrome, Edge und Firefox. Safari ist nicht getestet.
- Niemand muss sich anmelden oder einen Namen eingeben. Zuschauer heißen zuerst zum Beispiel „Gast 123“ und können ihren Namen unten links ändern, auch während des Streams.
- Der Link enthält den Code, und der bleibt immer gleich: Wer ihn hat, kann jeden Stream sehen. Der Webserver sieht ihn beim Aufruf. Mit `/t/#nc1…` bleibt er im Browser.
- Zum Verbindungsaufbau nutzen beide Seiten die öffentlichen Server von [iroh](https://www.iroh.computer) sowie STUN-Server von Cloudflare und Google. Diese sehen IP-Adressen, aber keine Inhalte.
- Gehen unterwegs Pakete verloren, etwa im WLAN, sinkt die Qualität. Im Test blieben bei 0,1 % Verlust noch etwa 5 bis 10 Mbit/s. Das gilt dann für alle, denn es gibt nur eine Bitrate für alle Zuschauer.
- Manche Netze lassen keine direkte Verbindung zu, zum Beispiel in Firmen oder im Mobilfunk. Dann läuft der Stream über das Relay neben der Webseite, weiterhin Ende zu Ende verschlüsselt. Seine Geschwindigkeit hängt vom Pangolin-Server ab. nativecast findet es über die eingetragene Adresse; am besten läuft beides auf demselben Rechner.
- Ohne eigenes Relay bleibt nur ein öffentliches von iroh. Das reicht für etwa 0,3 Mbit/s, das Bild ist dann sehr unscharf.
- Das Relay ist nicht auf nativecast beschränkt: Wer die Adresse kennt, könnte auch andere iroh-Verbindungen darüber leiten.

### Profile

**Profil → Neues Profil…** speichert die aktuellen Einstellungen unter einem eigenen Namen, zum Beispiel für Filmabende oder ein bestimmtes Spiel. Es gibt beliebig viele Profile, und jedes lässt sich ändern, umbenennen und löschen. Weichen die Einstellungen vom gewählten Profil ab, erscheinen **Profil speichern** und **Verwerfen**, auch während eines Streams.

- **Windows**: Das Profil merkt sich Monitor oder Fenster. Ist das Fenster nicht offen, fragt die App nach einem anderen Bild.
- **Linux**: Beim ersten Start mit einem Profil fragt der Systemdialog nach dem Bild. Erlaubt man dort das Merken, startet das Profil danach ohne Rückfrage. **Neu wählen** öffnet den Dialog beim nächsten Start wieder.

### Fernsteuern

1. Der Zuschauer klickt in der Leiste unter dem Bild auf **Steuern**.
2. Der Host sieht oben im Fenster, wer fragt, und klickt auf **Erlauben** oder **Ablehnen**.
3. **Steuerung beenden** oder Strg+Alt+X gibt die Steuerung zurück. Der Host kann sie jederzeit mit **Beenden** wegnehmen.

Es steuert immer nur eine Person. Solange sie steuert, wird kopierter Text in beide Richtungen abgeglichen: hier kopieren, dort einfügen und umgekehrt. Was der Zuschauer zuletzt kopiert hat, geht gleich zu Beginn an den Host. Bilder und Dateien werden nicht übertragen, Texte über 1 MB auch nicht.

**Ohne Rückfrage erlauben** überspringt die Frage. Dann kann jeder, der den Code hat, den PC sofort bedienen. Deshalb ist das ausgeschaltet. Nimmt der Host die Steuerung weg, wird bis zur nächsten Zusage wieder gefragt.

- **Windows**: Programme, die als Administrator laufen, nehmen keine Eingaben an, ebenso die Abfrage der Benutzerkontensteuerung. Ist nur ein Fenster geteilt, gelten Klicks und Tasten nur für dieses Programm. Ein sicherer Schutz ist das nicht, also nur Leuten erlauben, denen man vertraut.
- **Linux**: Steuern lässt sich nur ein ganzer Monitor, kein einzelnes Fenster. Unter niri, Sway und Hyprland geht es direkt. KDE und GNOME fragen den Host zusätzlich mit einem Systemdialog. Unter GNOME wird die Zwischenablage nicht abgeglichen.
- Tasten, die das eigene System abfängt, zum Beispiel die Windows-Taste oder Alt+Tab, wirken nur auf dem eigenen PC.

## Installieren

Fertige Programme gibt es unter [Releases](https://github.com/gingerthighs/nativecast/releases).

### Windows 10 (2004) oder neuer

`nativecast.exe` starten, mehr ist nicht nötig. Das Programm ist nicht signiert, deshalb kann Windows beim ersten Start warnen.

### Arch Linux und CachyOS

```sh
sudo pacman -S --needed gst-plugins-base gst-plugins-good gst-plugins-bad gst-plugins-ugly gst-libav gst-plugin-pipewire gst-plugin-va pipewire-alsa xdg-desktop-portal
chmod +x nativecast
./nativecast
```

Dazu gehört das Portal des Desktops, unter KDE zum Beispiel `xdg-desktop-portal-kde`. Andere Distributionen brauchen PipeWire und GStreamer 1.20 oder neuer; dort am besten selbst bauen.

### Getestet

| System | Grafik | Stand |
| --- | --- | --- |
| Windows 11 | AMD | läuft |
| Arch Linux mit niri (Wayland) | AMD | läuft |
| NVIDIA, Intel, KDE, GNOME | | vorgesehen, noch nicht ausprobiert |

Findet die App keinen Encoder auf der Grafikkarte, rechnet der Prozessor. Das kostet deutlich mehr Leistung.

## Verbindung und Privatsphäre

- Die Verbindung läuft über [iroh](https://iroh.computer) (QUIC). Klappt der direkte Weg nicht, geht der Stream über öffentliche Relays des iroh-Projekts. Die App zeigt dann „über Relay“ an.
- Relays können nicht mitlesen. Sie sind aber gedrosselt und werden mit vielen anderen geteilt, der Stream kann dort also langsamer sein.
- Wie bei jeder direkten Verbindung sehen Host und Zuschauer gegenseitig ihre IP-Adresse.
- **Der Code ist der Schlüssel zu deinem Stream.** Er bleibt immer gleich, und wer ihn hat, kann zuschauen und nach der Steuerung fragen, solange du streamst. Für einen neuen Code nativecast schließen und diese Datei löschen. Das setzt auch Einstellungen und „Zuletzt“ zurück:
  - Windows: `%APPDATA%\nativecast\config`
  - Linux: `~/.config/nativecast/config`

## Selbst bauen

Nötig sind Rust 1.96 oder neuer und CMake, dazu:

- **Windows**: Visual Studio Build Tools mit C++
- **Arch**: `sudo pacman -S --needed base-devel rust clang cmake pipewire alsa-lib gstreamer gst-plugins-base gst-plugins-bad`

```sh
git clone https://github.com/gingerthighs/nativecast
cd nativecast
cargo build --release
```

Unter Linux gibt es für alle Aufgaben auch ein Makefile. `make` zeigt, was es kann.

Das Programm liegt danach in `target/release`. Ohne Fenster lässt es sich auch bedienen, siehe `nativecast --help`.

<details>
<summary>Aufbau des Codes</summary>

| Datei | Aufgabe |
| --- | --- |
| `src/share.rs` | Host: ein Encoder, Verteilung an alle Zuschauer, Bitrate anpassen |
| `src/watch.rs` | Zuschauer: empfangen, decodieren, anzeigen, abspielen |
| `src/remote.rs`, `src/grab.rs` | Fernsteuerung: Regeln und Nachrichten, Eingaben des Zuschauers |
| `src/audio_select.rs`, `src/audio_mix.rs` | Auswahl der Programme, Mischer für Windows |
| `src/profile.rs`, `src/config.rs` | Profile und Einstellungen |
| `src/sync.rs` | Wiedergabeuhr, hält Bild und Ton zusammen |
| `src/instance.rs` | Findet ein schon offenes Fenster |
| `src/net.rs`, `src/proto.rs` | Verbindung, Code, Paketformat |
| `src/web.rs`, `web/` | Zuschauer im Browser: WebRTC im Host, Webseite aus TypeScript, WebAssembly und WebCodecs |
| `src/platform/windows` | Windows.Graphics.Capture, Media Foundation, WASAPI, SendInput |
| `src/platform/linux` | Desktop-Portal, GStreamer, PipeWire, virtuelle Eingabegeräte |
| `src/ui.rs`, `src/render.rs` | Fenster (egui) und Videoausgabe (OpenGL) |

Encoder unter Linux, in dieser Reihenfolge: VA-API (AMD, Intel), NVENC (NVIDIA), x264 und OpenH264 (Prozessor).

</details>

## Lizenz

[MIT](LICENSE). Die Lizenzen der enthaltenen Bibliotheken liegen jedem Release als `THIRD-PARTY-LICENSES.txt` bei.
