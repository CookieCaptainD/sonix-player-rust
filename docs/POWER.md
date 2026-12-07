# Stromverbrauch (Branch `feature-power`)

Ziel: weniger Akkuverbrauch ohne Funktionsverlust. Dieses Dokument fasst die
Analyse, die Änderungen im Rust-Player und Empfehlungen für Kernel/Gerät
(HiBy R1, Ingenic X1600) zusammen. Alle Zahlen zu Wakeups sind aus dem Code
abgeleitet (Perioden der Timer/Threads); auf dem Gerät gemessen wurde noch
nichts – siehe „Messen“.

## 1. Neue Anzeige: Stromaufnahme (Einstellungen › Energie)

Ganz oben auf der Power-Seite: Momentanwert in mA (beim Laden „xxx mA (lädt)“),
darunter der gleitende Mittelwert (Zeitkonstante ≈ 1 min). Antippen der Zeile
setzt den Mittelwert zurück – praktisch, um zwei Einstellungen zu vergleichen.

* Gelesen wird nur alle 2 s, nur solange die Seite sichtbar **und** das
  Display an ist (`pagetimer` + `power::screen_is_on()`): keine Kosten sonst.
* Quelle (`sonix-system/src/device/system/current.rs`), in dieser Reihenfolge
  unter allen `power_supply` mit `type = Battery`:
  1. `current_now` (bzw. `current_avg`), ABI: µA. Werte < 5000 gelten als mA
     (manche Vendor-Treiber). Vorzeichen ist zwischen Treibern uneinheitlich,
     daher entscheidet `status`: Entladen positiv, Laden negativ; ohne
     `status` gilt die Kernel-ABI (negativ = Entladen).
  2. `power_now` (µW) / `voltage_now` (µV).
  3. **Schätzung**: `time_to_empty_now|avg` (s) gegen die Restladung –
     `charge_now`, sonst `capacity` % von `charge_full(_design)`, sonst von
     `[power] battery_mah` in der Konfiguration. Die Seite schreibt dann
     „geschätzt … folgt Änderungen nur langsam“ dazu.
* **R1:** Die Gauges sind AXP2101 (PMIC) und CW2015. Beide messen laut
  Datenblatt nur Spannung, keinen Strom; der CW2015 liefert eine
  Restlaufzeit. Erwartet ist also Weg 3. Was der Kernel tatsächlich anbietet,
  steht ab jetzt einmalig im Log (`current: /sys/class/power_supply/… Supply {…}`
  beim ersten Öffnen der Seite). Falls der Treiber kein `charge_full*`
  meldet, bitte `[power] battery_mah = <Nennkapazität>` in der Konfiguration
  setzen. Ohne Laufzeit/Strom zeigt die Seite „–“ und „Diese Firmware meldet
  keinen Akkustrom“.
* Für echte mA-Werte auf dem R1 bleibt nur ein externes USB-Messgerät
  (bei vollem Akku und Ladelimit, siehe 5.) oder ein Kernel-Treiber, der den
  Strom aus dem Coulomb-Counter/ADC liefert (der AXP2101 hat keinen
  Batterie-Strom-ADC).

## 2. Größte Verbraucher (Rangliste, R1)

| # | Verbraucher | Wann | Bewertung |
|---|---|---|---|
| 1 | **Display: Backlight + Panel + Touch** | Display an | Größter Einzelposten (typ. zig mA). Abschalten nach Zeit ist im Player vorhanden (`[power] screen_off_seconds`), **Standard aber aus**. |
| 2 | **CPU aktiv** (Dekodieren, EQ/DSP, Resampling, LVGL-Rendering) | Wiedergabe, Display an | Kein cpufreq-Handling im Player; welcher Governor läuft, entscheidet die Firmware (siehe 5.). |
| 3 | **DAC/Verstärker (CS43131)** | PCM offen | Bei Pause nach 5 s geschlossen (`PAUSED_DEVICE_CLOSE_MS`), bei BT sofort – bereits gut. |
| 4 | **WLAN/BT-Chip (BCM)** | eingeschaltet | Funk wird bei Nichtbenutzung automatisch geparkt, BT beim Booten aus, wenn der Schalter aus ist – bereits gut. Offen: WLAN-Power-Save (Kernel). |
| 5 | **Wakeups/Idle-Tiefe** | Display aus | Jeder Wakeup hält den Kern aus dem Idle-Zustand. Vor den Änderungen ≈ 17/s (Pause, Display aus) bzw. ≈ 25/s (Wiedergabe, davon ~11 Audio), ≈ 80/s bei Display an & idle (davon ~62 Touch-Abfrage). |
| 6 | Standby (Suspend-to-RAM) | Pause + Display aus | Standard an; beendet alle Wakeups oben. Wirkt nur, wenn nicht gespielt wird. |
| 7 | SD-Zugriffe | periodisch | Log-`fsync` höchstens 1/s und nur nach einer Logzeile; Position in SQLite alle 10 s bei Wiedergabe; Karten-Supervisor `read_dir` alle 4 s. Klein. |

## 3. Umgesetzt (nur Rust-Player)

| Änderung | Datei | Vorher | Nachher (Schätzung) |
|---|---|---|---|
| Pause-Zustand des Playback-Threads wartet auf ein Wecksignal statt zu pollen; jeder Befehl (play/resume/pause/stop/seek/Resume nach Suspend/Freigabe fürs Metronom) weckt sofort | `audio/playback.rs`, `audio/player.rs`, `audio/external.rs` | 20/s für 5 s, danach **5/s für die ganze Pause** | ≤ 1/s solange das Gerät offen ist, danach **0,5/s** (Sicherheitsnetz 2 s) |
| SonixLink-Worker schläft bei ausgeschaltetem Dienst auf einer Condvar | `remote/sonixlink.rs` | 3,3/s immer (Dienst standardmäßig aus!) | ~0 (Sicherheitsnetz 30 s) |
| Power-Tick bei dunklem Display 1 s statt 250 ms; das „kürzlich bedient“-Fenster folgt der Periode, damit kein Tastendruck verloren geht | `device/power.rs`, `shell/powerui.rs` | 4/s | 1/s |
| Main-Loop-Obergrenze bei dunklem Display 1 s statt 250 ms (alles Eilige kommt über die eventfd-Klingel) | `sonix-player/src/run.rs` | 4/s | 1/s (deckt sich mit Power-Tick) |
| Post-Sicherheitsnetz im Dunkeln 10 s statt 1 s (eventfd weckt ohnehin) | `shell/gui.rs` | 1/s | 0,1/s |
| Touch-Lesetimer adaptiv: 16 ms bei Benutzung, 33 ms nach 1 s ohne Eingabe (max. 1 Frame mehr Latenz beim ersten Berühren) | `shell/display.rs`, `run.rs` | ~62/s | ~30/s |
| Standby-Timerliste 16 → 24 Plätze (zwei neue Einträge, vorher 13 belegt) | `standby.rs` | – | – |

**Summe (geschätzt):**

* Display aus, pausiert (ohne Suspend): ≈ 17/s → **≈ 5/s**
* Display aus, Wiedergabe: ≈ 25/s → **≈ 19/s** (Rest überwiegend Audio-DMA-Perioden)
* Display an, idle: ≈ 80/s → **≈ 48/s**

Bei einem X1600 im Idle sind das eher einstellige mA bis wenige mA – der Effekt
ist bei Display aus am deutlichsten, bei Display an dominiert die Beleuchtung.

Nicht geändert, weil riskanter oder kleiner: Audio-Puffer (4096 Frames × 8,
~11 Wakeups/s – größere Perioden bei Display aus würden Latenz bei EQ/Lautstärke
erhöhen), Watchdog 1 s (Sicherheit), Input-Scanner alle 3 s (sollte auf
netlink-uevents umgestellt werden), Karten-Supervisor 4 s, SQLite-Position
alle 10 s.

### 3a. Stromsparmodus (Schalter „Stromsparmodus“, `[power] saver`, Standard aus)

Alles hier wirkt **nur** mit eingeschaltetem Schalter (`device/saver.rs`):

| Maßnahme | Verhalten | Code |
|---|---|---|
| Tiefer Audiopuffer | Der PCM wird für 2,5 s geöffnet (`deepbuf::periods_for`, max. 64 Perioden; bei Ablehnung/ENOMEM die übliche Größe), aber nur bis zur bisherigen Tiefe (8 Perioden ≈ 0,74 s) gefüllt; dort startet der Stream auch. Ist das Display seit 30 s aus **und** 30 s keine Eingabe (Tasten, Kopfhörer, Touch): Puffer wird ganz gefüllt, der Thread schläft bis zur normalen Tiefe (≈ 1 Wakeup / 1,7 s statt ~11/s, Dekodieren in Schüben). Jede Eingabe/Display an: `snd_pcm_rewind` des Überschusses, Decoder springt zurück (wie bei Pause), also ohne Lücke; Lautstärke wirkt sofort. Nicht bei Bluetooth und `[audio] buffer_time_ms`. WAV: kein Rewind, läuft leer. | `audio/deepbuf.rs`, `pcm.rs` (`gate_wait`, `trim`), `playback.rs` |
| Karte lesen | `read_ahead_kb` aller `mmcblk*` auf 4096 KiB (Original wird gemerkt und beim Ausschalten zurückgeschrieben): ≈ 40 s CD-FLAC pro Kartenzugriff. | `saver::set_read_ahead` |
| Position schreiben | Bei dunklem Display alle 5 min statt alle 10 s (Pause, Trackwechsel, Ausschalten schreiben weiter sofort). Hörbücher ebenso. | `device_state.rs`, `audiobook.rs` |
| Karten-Supervisor | Dunkel: alle 30 s statt 4 s; Display an weckt sofort. Entfernen meldet weiter der uevent-Thread. | `storage.rs` |
| Remote-Scanner | Dunkel: alle 30 s statt 2–3 s; Display an weckt sofort. Power-Taste, Gehäusetasten und ein offenes Kabel-Remote haben eigene Reader (`md-gpio-keys`, `Reopen::Named`) und hängen **nicht** am Scanner – die Power-Taste weckt also zuverlässig. Nur ein im Dunkeln neu angestecktes USB/BT-Remote wird bis zu 30 s später erkannt. | `input.rs` |
| PMIC | Ohne Ladegerät (VBUS) werden REG64h/62h/01h nicht mehr per I²C gelesen/geschrieben (vorher alle 5 s je ~5 I²C-Opens). Beim Einstecken sofort, 30 s lang alle 5 s (Treiber setzt eigene Werte), dann jede Minute. | `axpcharge::reassert_every` |
| Statistik | Bei jedem Power-Tick wird die Situation bestimmt (Display, Wiedergabe + Format CD/Hi-Res/DSD, WLAN, BT, Tiefpuffer); hält sie ≥ 2 min, wird höchstens alle 30 s der Strom gelesen (wenige sysfs-Reads) und Min/Max/Mittel/Zeit je Situation gesammelt (max. 24). Gespeichert nur beim Ausschalten/Löschen in `powerstats.txt` neben der Config. Anzeige auf der Energie-Seite, sortiert nach Mittelwert; Antippen löscht. | `device/powerstats.rs` |

CPU-Takt und LED bleiben bewusst unverändert.

## 4. Messen

1. **Strom:** Einstellungen › Energie öffnen, Mittelwert antippen (Reset),
   ≥ 2 min warten. Für Display-aus-Szenarien ist die Anzeige selbst nicht
   ablesbar – dann vorher/nachher den Akkustand über eine definierte Zeit
   (z. B. 2 h Wiedergabe, Display aus) vergleichen oder ein USB-Messgerät
   nutzen.
2. **Wakeups/CPU:** `tools/wakeups.sh` aufs Gerät kopieren und
   `sh wakeups.sh 30` in den drei Zuständen (Display an/idle, aus/spielt,
   aus/Pause) ausführen, vor und nach diesem Branch. Liefert Kontextwechsel
   pro Thread und Sekunde sowie die CPU-Last des Players.
3. **Stromsparmodus prüfen** (per `adb shell`, Display aus, Musik läuft):
   * Log: `grep -E 'saver:|deep buffer|deep queue' <player.log>` – erwartet
     „deep buffer ready“ beim Trackstart, „deep audio buffer“ ≈ 30 s nach
     Display aus, „back to the usual“ + „deep queue cut back“ bei Tastendruck.
   * `cat /proc/asound/card0/pcm0p/sub0/hw_params` → `buffer_size` ≈ 2,5 s
     (z. B. 110592 bei 44,1 kHz); `status` zeigt `avail` springen.
   * `cat /sys/block/mmcblk0/queue/read_ahead_kb` → 4096.
   * `tools/wakeups.sh 30` mit/ohne Schalter: der Thread „playback“ sollte
     im Tiefpuffer < 1 Kontextwechsel/s zeigen.
4. **WLAN/BT wirklich stromlos?**
   * `ps | grep -E 'wpa_supplicant|hostapd|bluetoothd|bluealsa|thttpd|wlbt'`
     → leer.
   * `cat /sys/class/rfkill/rfkill*/state` → 0 bzw. kein Eintrag;
     `ls /sys/class/net` → kein `wlan0` (oder `ip link` zeigt DOWN).
   * `lsmod | grep -iE 'bcmdhd|brcm|dhd'` → Treiber nicht geladen.
   * Falls vorhanden: `cat /sys/devices/platform/bcm_wlbt_power*/…/power*`
     bzw. die GPIO des Chips (`cat /sys/kernel/debug/gpio`) → aus.
   * Gegenprobe mit der Statistik: Situationen mit „WLAN“ vs. ohne.
5. Kernel-Seite: `cat /sys/kernel/debug/wakeup_sources` (falls debugfs),
   `cat /proc/interrupts` zweimal im Abstand, `powertop` ist auf dem Gerät
   nicht vorhanden.

## 5. Empfehlungen Kernel / Gerät (nur dokumentiert, nicht umgesetzt)

* **cpufreq (X1600):** Governor prüfen (`/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor`,
  `scaling_available_frequencies`). Läuft `performance`/`userspace` fest auf
  Maximaltakt, bringt `ondemand`/`schedutil` (oder `conservative`) bei
  Display aus deutlich etwas; Dekodieren von FLAC/MP3 braucht nur einen
  Bruchteil des Maximaltakts. Ggf. `scaling_max_freq` bei Display aus senken.
  Falls die Firmware den Governor nicht anbietet: im Kernel aktivieren.
* **cpuidle:** Prüfen, ob ein Idle-Treiber aktiv ist (`/sys/devices/system/cpu/cpu0/cpuidle`);
  ohne ihn bleibt es bei `wait`, und weniger Wakeups bringen weniger.
* **Suspend:** `mem` ist bereits im Einsatz. Wakeup-Quellen begrenzen
  (`/sys/devices/…/power/wakeup` nur für Power-Taste, RTC, USB-VBUS,
  Kopfhörer-Fernbedienung wenn gewünscht). `/sys/power/pm_test` zum Testen.
* **WLAN (brcmfmac):** Power-Save einschalten (`iw dev wlan0 set power_save on`
  bzw. `wl PM 2`), Beacon-Listen-Intervall erhöhen; den Chip bei aus
  geschaltetem WLAN über `bcm_wlbt_power` vollständig stromlos lassen.
* **BT:** Sniff-Mode zulassen; Controller bei ausgeschaltetem BT per rfkill
  bzw. Regulator abschalten (passiert schon über `power::bluetooth_off`).
* **Audio-Codec (CS43131):** Treiber sollte bei geschlossenem PCM in den
  Power-Down-Zustand gehen (DAPM, `idle_bias_off`); Verstärker-/Ladungspumpen-
  Rails (AXP2101-LDOs) bei geschlossenem PCM abschalten.
* **Display/Backlight:** PWM-Frequenz und minimale Helligkeit prüfen; Panel
  (`lcd_lg35583`) bei `fb0/blank` wirklich in Sleep-In, Touch (`cst8xx`) in
  Deep-Sleep (geschieht laut Player-Kommentar über den Blank-Knoten).
* **USB:** OTG-Controller/PHY bei abgezogenem Kabel suspendieren
  (Runtime-PM), Gadget-Funktionen nur bei Bedarf.
* **Unnötige Dienste/Treiber:** `thttpd`, `shairport`, `bluealsa`,
  `wlbt-wifi` nur starten, wenn die Funktion an ist; `zram` nur, wenn der
  Speicher es braucht (Kompression kostet CPU).
* **Regulatoren:** Ungenutzte AXP2101-Rails (DCDC/ALDO/BLDO/DLDO) im
  Device-Tree als `regulator-off-in-suspend` markieren bzw. ganz aus.
* **HZ / NO_HZ:** Kernel mit `CONFIG_NO_HZ_IDLE` (tickless) bauen, falls noch
  nicht – sonst weckt der Scheduler-Tick (100–1000 Hz) unabhängig vom Player.

## 6. Ideen für spätere Player-Änderungen

* Input-Scanner (`device/system/input.rs`, alle 2–3 s alle `/dev/input/event*`
  öffnen) auf netlink-uevents umstellen (wie in `storage.rs`).
* `sonixlink_bt` (2 s) und `btplayer` (3 s/500 ms) ereignisgesteuert.
* Bildschirm-Aus-Zeit als Standard vorschlagen (heute aus).
* Touch im LVGL-Event-Modus (poll auf das evdev-fd in der Hauptschleife);
  braucht aber Sorgfalt bei Long-Press/Scroll-Momentum.
