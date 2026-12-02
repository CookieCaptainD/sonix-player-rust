# Rust-Port von sonix-player – Machbarkeit und Plan

Stand: Stufe 2 läuft. Eigenes Repo `C:\t\git\sonix-player-rust`, eigenständig: der C-Code, der bleibt
(SQLite, stb, Decoder, Gearboy, `lv_conf.h`, `glibc_compat.h`), liegt unter `third_party/sonix-c`, das
Toolchain-Skript unter `third_party/rockboxdev`, Fonts und Sprachdateien unter `assets/`
(Herkunft: `third_party/README.md`). Das C-Repo ist nur noch Referenz für den Port, nicht für den Build.

## 1. Was der C-Build heute tut (Makefile)

| | Host (`make host`) | R1 (`make target`) |
|---|---|---|
| Compiler | gcc/g++ (Linux) | Rockbox-Toolchain `mipsel-rockbox-linux-gnu-gcc` (GCC 9, glibc 2.27), via `rockboxdev/rockboxdev.sh` gebaut |
| Flags | `-O3 -DHOST_BUILD` | `-march=mips32r2 -mno-madd4 -mplt -ffunction-sections`, `-O2` / `-O3` für Audio, Decoder, GB-Core, LVGL-Renderer |
| Libs | SDL2, freetype, opusfile, wavpack (System), alsa | statisch: freetype 2.13.3, ogg 1.3.5, opus 1.4 (fixed-point), opusfile 0.12, wavpack 5.6.0; dynamisch: libasound, pthread, m, dl; `-static-libstdc++ -static-libgcc` |
| Mitgebaut | LVGL 9.6.0 (git clone), SQLite-Amalgamation, Gearboy (C++), miniz, tjpgd, ALAC/APE-Decoder | dto. |
| Nachkontrolle | – | `check-abi`: kein Symbol über GLIBC_2.22; `glibc_compat.h` biegt `powf/expf/logf/exp2f/log2f` (+double) per `.symver` zurück |
| Extra | | `sonix_launch` (freestanding, `-nostdlib`) |

Umfang `src/`: 238 `.c`, 40 `.cpp`, 305 `.h` (davon GUI ~206 Dateien, Gearboy ~94, System ~280).

## 2. Was für Rust auf dem R1 realistisch ist

* **Target:** `mipsel-unknown-linux-gnu` existiert, ist aber seit Rust 1.72 **Tier 3**: kein vorgebautes `std`, also **nightly + `rust-src` + `-Zbuild-std`**. Das LLVM-MIPS-Backend ist gepflegt; Kompilieren klappt, nur ohne Garantie/CI von Rust.
* **glibc:** Rust-`std` braucht glibc ≥ 2.17, das Gerät hat 2.22 → passt. Neuere Funktionen (statx, getrandom, copy_file_range) bindet `std` schwach/über `syscall` → unkritisch.
* **Das eigentliche Risiko ist dasselbe wie in C:** gelinkt wird gegen die glibc 2.27 der Toolchain. Rust ruft für `f32::powf/exp/ln/…` die libm auf → genau die Symbole, die `glibc_compat.h` heute zurückbiegt. Lösung: Mathe über das reine Rust-Crate `libm` (keine glibc-Symbole) und den `check-abi`-Schritt als Skript beibehalten (readelf aus der Toolchain).
* **Linker:** die Rockbox-gcc als Linker (`.cargo/config.toml`); `-C target-cpu=mips32r2`, `+nomadd4`, `-static-libgcc`, `--gc-sections` sind eingetragen. `-mplt`/non-PIC hat in Rust kein 1:1-Gegenstück (`-C relocation-model=static` + Nicht-PIE prüfen, wenn der erste Gerätebuild steht).
* **musl statt glibc?** Nein: libasound/bluealsa kommen dynamisch vom Gerät; ein statisches musl-Binary kann sie nicht laden.
* **mips32 hat keine 64-Bit-Atomics** → `AtomicU64` gibt es nicht; Crates, die das voraussetzen, scheiden aus (bei Abhängigkeiten darauf achten).
* **Kein Big-Bang möglich:** LVGL ist C. Solange die GUI LVGL nutzt, muss ein C-Cross-Compiler im Build sein (`cc`-Crate mit der Rockbox-gcc). Ein Rust-only-Binary gäbe es nur mit Ersatz für LVGL (z. B. Slint) – das wäre ein Neuschreiben der GUI, kein Port.

### Stand R1-Build (2026-11-18, WSL Ubuntu 20.04)

* In WSL installiert: build-essential, texinfo, bison, flex, libtool(-bin), autotools, pkg-config, gmp/mpfr/mpc-dev; rustup mit nightly + rust-src.
* Rockbox-Toolchain nach `/opt/rockbox-toolchain` (Linux-Dateisystem, nicht `/mnt/c`). Stolpersteine beim Bauen:
  `rockboxdev.sh` ist im Windows-Checkout CRLF → aus einer LF-Kopie bauen; `libtool` steckt in `libtool-bin`;
  für `glib` braucht `pkg-config` `PKG_CONFIG_LIBDIR`/`PKG_CONFIG_SYSROOT_DIR` auf den Sysroot;
  `--restart=…` wendet die Patches erneut an und bricht ab (Kopie mit `patch -N`); nach dem ersten
  glib-Fehlschlag musste `glib-2.46.2/` neu entpackt werden. Danach vollständig: gcc/g++ 9.5, glibc 2.27,
  alsa-lib, zlib, libffi, glib, expat, dbus.
  Der C-Makefile erwartet die Toolchain unter `sonix-player/rockbox-toolchain`; für den C-Build dort
  `ROCKBOX_TOOLCHAIN_DIR=/opt/rockbox-toolchain` übergeben (oder `CROSS_CC`/`CROSS_CXX`).
* `tools/build-r1.sh` (mit `ROCKBOX_TOOLCHAIN=/opt/rockbox-toolchain CARGO_TARGET_DIR=/root/sonix-rust-target`):
  **baut**, `check-abi` **ok** (höchstes Symbol GLIBC_2.16), ELF `o32, mips32r2`, gestrippt 380 KB.
* Offen:
  * Das Binary braucht `libgcc_s.so.1` dynamisch (Rusts `unwind`-Crate linkt es trotz `-static-libgcc`), nur Symbole GCC_3.0/3.3 → auf dem Gerät vorhanden prüfen (`ls /lib/libgcc_s.so.1`); der C-Build vermeidet es.
  * Code ist PIC (`pic, cpic`); Gegenstück zu `-mplt` (non-PIC + PLT) erst bei Performance-Arbeit angehen.
  * Noch nicht auf dem Gerät gestartet.
* `+nomadd4` gestrichen: rustc fusioniert nie `a*b+c` (kein fp-contract), `-mno-madd4`-Semantik gilt ohnehin.

### Weitere Hinweise zur Umgebung

1. **Host-Build unter Windows:** reine Rust-Teile bauen und testen (siehe unten). Der Host-Build des *ganzen* Players (C-Teile per FFI: POSIX, ALSA, pthread) läuft wie der C-`host` nur unter Linux. Der Rust-Host-Build sollte daher ebenfalls in WSL laufen, sobald dort ein gcc ist; unter Windows bleiben Unit-Tests.
2. Hinweis: auf dieser Maschine zeigt `link.exe` im PATH auf uutils-coreutils, und VS 18 hat keine C++-Libs. Gebaut wird daher in der VS-2019-BuildTools-Umgebung:
   `cmd /c "\"C:\Program Files (x86)\Microsoft Visual Studio\2019\BuildTools\VC\Auxiliary\Build\vcvars64.bat\" && cargo test --workspace"`

## 3. Architektur

```
sonix-player-rust/
  crates/sonix-system   Port von src/system (reines Rust, plattformneutral testbar)
  crates/sonix-player   Binary: Feature `host` (+ `sdl`) bzw. `target`
  (später) crates/sonix-ffi   build.rs mit cc-Crate: LVGL, SQLite, Gearboy, Decoder-Libs, freetype
  (später) crates/sonix-gui   Port von src/gui gegen LVGL-Bindings
```

**Bleibt zunächst C/C++ hinter FFI** (fremder Code, gut getestet, Port bringt nichts):
LVGL 9.6, freetype, ogg/opus/opusfile, wavpack, SQLite-Amalgamation, Gearboy-Core (C++), miniz, tjpgd.
Später ersetzbar durch Rust-Crates, wo es sich lohnt: `rusqlite` (bundled, baut SQLite selbst), `miniz_oxide`, `jpeg-decoder`/`zune-jpeg`, ALAC/APE ggf. via `symphonia`.

**Wird nach Rust portiert** (eigener Code): `src/system/*`, `src/gui/*` (gegen LVGL-FFI), `main.c`, `launcher/sonix_launch.c` (als `#![no_std]`, eigenes Crate).

**Übergangsphase:** Damit der Player jederzeit lauffähig bleibt, kann das Rust-Crate auch als `staticlib` in den C-Build gelinkt werden und Module einzeln ersetzen (C ruft `#[no_mangle] extern "C"`-Funktionen). Das ist der sicherste Weg, Verhalten auf dem Gerät modulweise zu vergleichen.

## 4. Reihenfolge

1. ✅ `system/core/config`, `system/input/hookclicks`, `system/input/keymap` (+ 17 Tests)
2. ✅ `system/core` komplett: base64, md5, sha1, sha256, utils (aufgeteilt in `utils`, `thread`, `mem`, `crumb`), json,
   respath, lang, logging. Tests auf Windows und Linux (`tools/test-linux.sh`).
   * `lang`: das Umbeschriften der LVGL-Objekte ist ein Hook (`set_relabel_hook`) für den GUI-Port.
   * `logging`: Rust-Code druckt über `log_info!`/`log_err!` (Zeitstempel + Schreib-Queue wie in C);
     `println!` würde an der Stempelung vorbeigehen. Die glibc-`stdout`/`stderr` der noch gelinkten C-Teile
     (fopencookie wie in C) werden erst mit dem FFI-Crate umgehängt. Queue-Lock ohne Prioritätsvererbung.
   * Der Crash-Handler steckt in `main.c` und kommt mit `main`.
3. ✅ `system/input` komplett: hookclicks, keymap, kana, kblayout, jpdict (Daten per `tools/gen_jpdict_rs.py`
   aus `jpdict_data.c` erzeugt, byte-identisch, GPL-3-Hinweis übernommen); 50 Tests.
   `kblayout` bekommt die Oberflächensprache als Parameter statt `lang_current()`.
4. **Toolchain-Meilenstein:** ✅ Toolchain + nightly + `tools/build-r1.sh` + `check-abi`; ⏳ Start auf dem R1
5. `sonix-ffi`: Fremdcode per `cc`, aus `third_party/sonix-c` (aus dem C-Repo kopiert, Pfade wie dort),
   mit den Optionen des Makefiles (R1: `-march=mips32r2 -mno-madd4 -ffunction-sections`, `-include glibc_compat.h`;
   Decoder `-O3`, SQLite `-O2`). Bindings von Hand (kein bindgen → kein libclang nötig). Nur für Unix-Ziele;
   unter Windows bleibt das Crate leer, der C-Code ist Linux-only (z. B. `alac.c`).
   * 5a ✅ ohne externe Abhängigkeiten: SQLite (`sqlite3_impl.c`), stb_image (+ `jpeg_planes_decode`, braucht stb-Interna,
     bleibt C), stb_image_write, miniz/tinfl, TJpgDec (`sonix_jd_*`), dr_mp3, dr_flac, stb_vorbis, ALAC, APE-Core.
     Was die C-Dateien per `#include` in eigenen Code einbetten, kompilieren Shims in `crates/sonix-ffi/csrc`.
     5 Smoke-Tests (Linux); R1-Build mit check-abi ok.
   * 5b ✅ freetype 2.13.3, ogg 1.3.5, opus 1.4 (Festkomma), opusfile 0.12, wavpack 5.6.0: `tools/build-deps.sh r1|host`
     lädt die Tarballs (Adressen wie im Makefile) und baut sie mit denselben configure-Optionen statisch nach
     `$SONIX_DEPS/<r1|host>` (WSL: `/root/sonix-deps`); `-fPIC` statt `-mplt`, weil Rust PIE linkt. Der Host nimmt
     dieselben Versionen/Optionen statt der System-Pakete. Mit allen Libs gelinkt: R1 1,06 MB gestrippt, check-abi ok,
     zusätzlich `libm.so.6`.
   * 5c ✅ LVGL 9.6.0: `build-deps.sh` klont das Tag nach `$SONIX_DEPS/lvgl` (wie der Selbst-Bootstrap im Makefile,
     Versionsprüfung per `git describe`); gebaut werden alle `src/**/*.c` mit `third_party/sonix-c/lv_conf.h`,
     `draw/sw` und `misc/lv_color*` mit `-O3`. Ohne `HOST_BUILD` (sonst will `lv_conf.h` SDL2-Header): der Host bekommt
     die Gerätetreiber fbdev/evdev; der SDL-Simulator kommt mit dem GUI-Port. `csrc/lvgl_glue.c` hält den Speicher der
     `font_ui_*` (LVGL selbst verweist über `LV_FONT_DEFAULT` darauf) und die Versionsnummer.
   * 5d ✅ Gearboy: Kern + Fassade `gbcore.cpp` (bleibt C++, sie *ist* die C-Schnittstelle) + `gb/miniz/miniz.c`, mit
     `GB_CFLAGS`, `-O3`. Auf dem R1 libstdc++ statisch (Gerät hat GLIBCXX_3.4.21), auf dem Host dynamisch.
   * Stand mit allem: 8 FFI-Tests (Linux); R1 2,77 MB gestrippt, check-abi ok, NEEDED + `libm.so.6`, `ld.so.1`.
6. `system/device`, `audio`, `decode`, `playback`, `library/db` (Hot Paths: Audio/Decoder mit `opt-level=3` pro Paket)
   * `decode` ✅ komplett: growfile, sndfile, aacdec (beide per `core::dynlib` zur Laufzeit), dsd, alacdec, wavpackdec,
     opusdec (inkl. Öffnen ohne Kommentarblock über Rust-Callbacks), apedec (inkl. APE-Tags/Cover), mp4 (reines
     Rust), und `decode.c` aufgeteilt in `format` (Erkennung nach Name und Inhalt), `adts`, `mp3index` (Frame-Index mit
     Reservoir-Arithmetik, Hintergrund-Thread mit Idle-I/O und `posix_fadvise`, CBR-/Xing-Schnellsuche, aufbewahrte
     Tabellen) und `decoder` (alle Formate, CUE-Fenster, wachsende Dateien, Gapless bei AAC).
     dr_mp3/dr_flac/stb_vorbis über C-Shims in `csrc/drlibs.c` (Heap-Handles, Info-Abfragen, die statischen
     Header-Helfer von dr_mp3) statt nachgebauter Struct-Layouts. Wrapper über sonix-ffi sind `cfg(unix)`.
   * `library`: ✅ cue (Sheets, WAV-Marker, virtuelle `?track=N`-Pfade); Rest s. Punkt 7.
   * `audio` (läuft): ✅ decimate, speed (WSOLA), readahead, headset, eq (Grafik-EQ, PEQ mit APO-Presets, MSEB,
     Soundfield, Balance, Mono, Crossfeed; aufgeteilt in `eq`, `eq::apo`, `eq::engine`, `eq::effects`).
     ✅ replaygain, swvolume, metronome, waveform, alsa_controls, usbaudio, usbdac. ALSA über `sonix_ffi::alsa`
     (dynamisch gelinkt wie im C-Build; Host braucht `libasound2-dev`). Was in noch nicht portierten Modulen
     liegt (bluetooth, device/power|usb|sysinfo|system, playlist, radio, audio.c selbst), kommt über Hooks
     (`set_hooks`, `set_route_query`, `set_quiet_query`, Trait `metronome::ExternalPcm`), die der Port von
     audio.c bzw. der jeweiligen Module registriert. Keine 64-Bit-Atomics (mips32).
     ✅ audio.c, aufgeteilt in `player` (Befehle, Status, Fade, Puffergrößen; alle Plattformen), `wav`,
     und nur Linux: `pcm` (Öffnen mit Retries/Jack-Fallback/BT-Plug, Schreiben mit Recovery, RT-Priorität,
     Gapless, BT-Proben, Health-Zeile), `playback` (Thread, WAV- und Decoder-Schleife, Rebuffering,
     Route-Reinit um mem), `external` (AirPlay/Emulator/Metronom/USB-DAC). `playback::init()` registriert
     die Hooks von alsa_controls, usbaudio, swvolume, waveform, metronome und usbdac. Bluetooth kommt über
     `player::set_hooks`. Noch nicht auf dem Gerät gelaufen.
   * Abweichung vom C-Original: Beim Unpause wird das Gerät ohne gehaltenen Status-Mutex neu geöffnet
     (C hielt `audio_mutex` über `snd_pcm_open`); der Watchdog liest ohnehin lock-frei.
   * Abweichung vom C-Original: `growfile` liest nach dem Ende des Downloads noch einmal von der Karte; C gab
     einen kurzen Read zurück, wenn `finish` in dieselbe Wartescheibe fiel (Track endete zu früh).
   * `device` (läuft): ✅ sysinfo, led, axpcharge (I2C nur auf MIPS), sysserver, tzrules (aus der C-Tabelle
     generiert), clock (RTC-ioctl mit MIPS-Kodierung, ntpdate, Zonen-Ortung über Hook `set_http_get`), adb,
     firmware. Hooks für usb/system/power (`adb::set_hooks`, `firmware::set_hooks`); `device::register_hooks()`
     beantwortet `alsa_controls`' Board-Frage. ✅ ota (Trait `ota::Net` für http/wifi), bootlogo,
     screensaverpics, screenshot (GUI-Hälfte über Hooks), factoryreset, usb (Massenspeicher, ADB-Composite,
     DAC-Modus; registriert sich bei adb, usbaudio, usbdac). `device::set_sd_root_query` bis system.c portiert ist.
     Dafür vorgezogen: `image` (jpeg_scaled/png_scaled über C-Shims für TJpgDec und tinfl, art_shrink,
     png_write mit libz zur Laufzeit) und `library::jpeginfo`.
     Offen: power, system, chargescreen. Bewusst zurückgestellt: power.c und system.c sind die
     Integrationsknoten (Wi-Fi, Bluetooth, alle Streaming-Caches, AirPlay/DLNA/SonixLink, Gearboy, Library,
     Radio, Last.fm, LVGL-Timer/Display) -- sinnvoll erst nach net/bluetooth/streaming bzw. mit der GUI.
7. `system/net` (läuft): ✅ http (HTTP/1.0, Redirects über http/https, chunked/Länge/Close, Stream mit ICY,
   Waker zum Abbrechen; DNS folgt /etc/resolv.conf über `__res_init`), tls (OpenSSL 1.1 per dlopen wie im C,
   Zertifikat- und Hostnamenprüfung; gegen example.com getestet, `cargo test -- --ignored`), wifi
   (sys_server/wpa_cli ohne Shell, Worker, Join mit Fehlergrund). `net::register_hooks()` versorgt `ota` und
   die Zonen-Ortung von `clock`. ✅ hls (Manifest/Varianten, TS-Demux, ID3, fMP4 erkannt und abgelehnt;
   `Hls::abort_handle` statt `hls_abort`), mdns (A-Record-Responder), webcgi (`sonix-list`, von `main`
   vor allem anderen geprüft), wifitransfer (thttpd/udp_server/Bind-Mount/Seite). Die Seite liegt als
   `crates/sonix-system/assets/wifitransfer.html`: aus dem C-String in `webpage.h` dekodiert (Ausgabe von
   tools/web_to_c.py im C-Original) -- bei Änderungen an dessen web/index.html neu übernehmen.
   `system/bluetooth` (nur Linux): ✅ dbuslite (eigener D-Bus-Client, gegen einen echten dbus-daemon
   getestet), btstack (bluez/bluealsa-Cache), airpods, btvolume, btlog, btplayer (MPRIS), bluetooth
   (Bring-up UART/bluetoothd/bluealsa ohne Shell, HCI-ioctls mit MIPS-Kodierung, Jobs, Pairing, Reconnect,
   Codec-Wahl, Empfänger-Seite), btreceiver (ALSA-Capture → `audio::external`). `bluetooth::register_hooks()`
   versorgt player, alsa_controls, usbaudio, btplayer und btlog. Hooks für noch Fehlendes:
   `bluetooth::set_hooks` (power: Bildschirm an, sonixlink: Fernbedienungs-Peer), `btplayer::set_hooks`
   (Now-Playing, Tasten). Noch nicht auf dem Gerät gelaufen.
   `system/streaming` (läuft): ✅ `db` (sicherer SQLite-Wrapper, ohne unix gestubbt), streamturn, streamkeys
   (Schlüssel per build.rs aus `$SONIX_STREAMKEYS_KEY` bzw. streaming-keys.key im Repo-Wurzelverzeichnis, nicht in git),
   Podcasts (podcast, podcastrss, podcastsubs, podcaststate, podcastcache, podcastdl, opml), Qobuz (qobuz,
   qobuzcache, qobuzsync), Tidal (tidal mit Device-Code-Login und BTS/DASH, tidalcache, tidalsync) und dafür
   `library::mp4flac`. Gemeinsames statt dreifach kopiert: `cachecore::Cache` (Download, Prebuffer, Prune,
   Sweep) und `accountsync::AccountSync` (Favoriten-/Playlist-Spiegel). ✅ Radio: `radio::{directory, store, transport}` (radio-browser.info, radio.db und
   radio.txt, Puffer-Thread mit MP3 über minimp3-Shim, AAC, FLAC/Ogg-FLAC über `radioflac`, HLS, Playlists,
   Favicon), `onair`. Transport nur Linux.
   ✅ `lastfm` (Scrobble-Regel, Queue-Datei, signierter POST, Worker mit Backoff; Hook
   `set_card_writable_query`). ✅ `remote` (nur Linux): `airplay` (shairport-Sockets, Ring mit Rückstau,
   external-Ausgabe), `dlna` (dmrd-Sockets, Download in den Karten-Cache über growfile), `sonixlink` (HTTP-API,
   Fingerprints, Thumbs, Art-Thread, Browse, UDP-Beacon + mDNS) und `sonixlink_bt` (bluez Profile1, RFCOMM 22).
   `remote::register_hooks` setzt
   `bluetooth::set_sonixlink_is_peer`. ✅ device `power` (Zustandsmaschine `power::tick` alle 250 ms vom
   GUI-Thread, Screen an/aus mit Fade, Funk-Parken, Suspend-to-RAM mit RTC-Wecker, Ladelimit, Shutdown;
   LVGL-Teile über `power::set_ui`), `system` als
   `system::{battery, storage, input}` (Akku aus sysfs, Karte mounten/Hotplug/Supervisor/Release, Tasten-Threads
   mit Repeat, Long-Press, Seek, Doppelklick, Combos, Kabel- und BT/USB-Fernbedienungen; GUI/device_state/
   library über `system::set_hooks`), `chargescreen` (Framebuffer + FreeType über `csrc/ft_glue.c`),
   `linuxio` (fb/evdev-ioctls, MIPS-Nummern). `usb::start(device, mount)` ruft später main. Offen: Host-
   Tastatur-Pipe (`input_host_button`), PEQ-Presets-Verzeichnis. ✅ `ebook` (zip mit tinfl, xml-Scanner, css,
   opf/nav/ncx, xhtml → Blöcke/Spans, bookmarks; Arenen = eigene Vecs; zwei Skip-Zählfehler der C-Version
   behoben, s. xhtml.rs). ✅ `gearboy` (Emulator-Thread mit Audio-Takt, 3x-Upscale/Shader im UI-Thread,
   Frame-Übergabe per kurzem Lock statt Seqcount; `gbdb` Katalog/CRC/Cache; `gbinput` Multitouch Typ A/B mit
   hyn_ts-Halten, Hooks für panel/rotation). ✅ `library` komplett: Blätter (metadata, albumart, oggtags,
   flacmeta, id3chap, vorbischap, lyrics, lrclib), `library::library` aus library.c in `collate`
   (listorder-Kollation, Sortschlüssel, Album-Schlüssel), Kern (`mod.rs`: Schema, Listen, Index-Handles,
   Suche, Favoriten, Verlauf), `scan` (Scan-Thread, Detect changes, Neu-Ablegen, Artist-/Genre-Split, Join
   albums, forget_deleted), `playlists` (M3U_-Tabellen), `state` (Queue, Wiedergabezustand, Playlist-Zähler,
   Mount-Serial); dazu folderorder, playcount, playlists (M3U-Import/Backup/Migration), audiobookdb (Index,
   Scan, Positions-Writer-Thread, Lesezeichen). ✅ `playback`: playlist (Queue mit Order-Schicht, Shuffle-Deals,
   Index-gestützte Queues, Ordner-Walk), playhistory, sleeptimer, audiobook, device_state (Snapshot,
   Remember-Track, Queue-Spiegel, Album-/Ordner-Ketten, Zufallsalben, Scrub). Die Hooks dafür sind entfallen:
   power, storage, Tasten-Scrub, sonixlink, podcaststate und Radio rufen jetzt direkt. Abweichung: der Scan
   bereitet seine INSERT-Statements pro Datei unter dem Lock vor (C hielt sie über die Lock-Pausen hinweg).
   Unter Windows liefern APE-Header und die EXTINF-Länge nichts (Decoder nur `cfg(unix)`). Noch nicht auf dem
   Gerät gelaufen. Verbleibende Hooks gehören zu main.c/GUI (Cover-Cache, Screensaver, Benachrichtigungen,
   btplayer-Now-Playing, usb card_release/card_returned).
8. **GUI** (`src/gui`, ~77k Zeilen ohne icons.c) – freigegeben 2026-11-20, in Arbeit (`crates/sonix-gui`,
   nur unix). LVGL-Bindings per bindgen in sonix-ffi (`csrc/lvgl_bind.h`, inkl. der privaten Header, die die
   GUI nutzt; static-inline-Funktionen über bindgens Wrapper; Konstanten aus anonymen Enums/Makros über
   `enum sonix_lv_const`). Braucht libclang (`libclang-dev`, in build-all.sh). `lv/`: `Obj` als Copy-Handle
   wie der C-Zeiger, `Style` statisch, Event-Handler als Closures (nicht-capturende kosten nichts,
   capturende werden mit dem Objekt freigegeben), `Timer`, `Anim`, `Ui`/`UiRef`-Zellen für die Statics des
   UI-Threads (Borrows nie über LVGL-Aufrufe halten). Icons: `assets/icons.bin` + `icons_gen.rs` aus icons.c
   (`tools/gen_icons_rs.py`). Tests laufen gegen echtes LVGL mit Speicher-Display und den Fonts aus
   `assets/fonts` (`testutil::with_lvgl`). ✅ fonts, theme, gui-Kern (post-Bridge mit eventfd,
   Notice, Modal, obj_alive), pagetimer, animpark, spinner, clocklabel, confirm, popover, toast, tabbar,
   corners, lowbattery, scrolltext. Offen: switcher/settingsrow/topbar/quickpanel + Player-Sheet (zyklisch
   verflochten), danach die Seiten (library, nowplaying, settings, audio, bluetooth, wireless, streaming,
   ebook, gearboy, flappybird); `gui_init` zuletzt.
9. `main.c`, `sonix_launch`

## 5. Build

```
cargo test --workspace            # Host, Unit-Tests
cargo run                         # Host-Binary (Konsole)
cargo run --features sdl          # Host mit SDL-Fenster (braucht CMake + C-Compiler)
tools/build-all.sh [--yes] [--test]  # alles auf einem Linux-System: Pakete, nightly, Toolchain, Deps, Binary
tools/build-deps.sh host|r1       # einmalig: freetype + Audio-Libs + LVGL nach $SONIX_DEPS
tools/test-linux.sh               # Tests in WSL (SONIX_DEPS Standard ~/sonix-deps)
tools/build-r1.sh                 # R1 (Linux/WSL): cargo +nightly r1, strip, check-abi
```
