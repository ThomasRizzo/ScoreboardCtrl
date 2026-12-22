# ScoreboardCtrl

Web UI for a GameCraft [SK2229R](https://www.amazon.com/BSN-Multisport-Indoor-Tabletop-Scoreboard/dp/B003SFP4CI) tabletop scoreboard. The included remote cannot reset the clock; this Pico W firmware can, and it drives start/stop and home/away scores from a phone.

Embassy firmware: the Pico broadcasts an open **Scoreboard** AP and serves the UI itself.

Join **Scoreboard**, then open **`http://192.168.0.1/`**. That IP always stays on the Pico, even if the phone still has mobile data. `http://scoreboard.local/` (mDNS) and `http://scoreboard.com/` (DNS hijack) also work when the phone uses the AP’s DNS.

Default period clock is **7:30** (polo).

![Phone UI with Buzzer and Foul buttons](docs/web-ui.png)

## Modes

| Build | What it does |
|---|---|
| **hardware** (`just` default, `--no-default-features`) | 50 ms pulses on GP1–GP11 / GP13 through a CD74HCT4066 (set-timer min/sec trains use 100 ms on / 100 ms off), time from UART1 GP21 RX at 38400. |
| **simulate** (`just …-sim`, cargo feature `simulate`) | Software timer and scores, onboard LED. Use when the SK2229R is not wired. |

`cargo build` still enables `simulate` unless you pass `--no-default-features`. `just` recipes pass that flag for you.

Do not use GP1 as a blinky: that pin is the start/stop pulse. GP0 is unused.

## Phone UI

- Compact two-column home/away scores, timer, set-clock; **Dev** reveals onboard LED and OTA file upload
- Optimistic +/- so taps feel instant; 280 ms lockout so one tap is +1
- Set-clock presets **6:00** and **7:30** fill the minutes/seconds fields and set the clock. Manual set and both presets go to `/api/timer/set`, which stops the clock first if it is running
- **Reset** (clock) and **Reset score** need a press-and-hold of 700 ms. A fill sweeps across the button while it is held; lifting early or sliding more than 10 px cancels. A short tap only changes the label to "Hold to reset" for about 1 s
- **Buzzer** (bottom row) pulses AUX (GP13), as before. **Foul**, beside it, plays a loud referee whistle on the phone: a real recording, embedded as a 5 KB mono MP3 (CC0; WHISTLE_SOURCE = 'synth' in index.html switches to a synthesized fallback), stops the clock, and sounds the buzzer: the page sends `/api/ctrl/stop`, then `/api/ctrl/aux`. Stop only acts on a running clock, so Foul on a stopped clock does not start it
- If the event stream is refused with 503 (4 streams already open) or drops, the page polls `/api/status` and retries the stream after 3–5 s, with jitter. It closes the stream while the page is hidden and reconnects when the page is visible again
- iOS captive-portal sheet usually opens the UI on join
- Android often will not pop a sign-in sheet; type `http://192.168.0.1` (include `http://`)
- The circular-arrow **Refresh** icon, inset in the panel's upper right corner, reloads `http://192.168.0.1/` and spins briefly when tapped

## Watchdog

The hardware watchdog is 8 s. `watchdog_task` feeds it once a second only while every required task has checked in within the last 5 s. If a required task stops checking in, the feeder logs `watchdog: stale <task>, letting the watchdog reset` and stops feeding, and the hardware watchdog resets the Pico about 8 s after the last feed. The next boot logs `watchdog timeout` as the reset reason.

| Required check-in | How it keeps checking in |
|---|---|
| `board_task` | Each loop. Its idle wait for a command times out after 500 ms. |
| `heartbeat_task` | Each loop, about once a second. |
| `read_serial` (hardware) | Each loop. The UART read times out after 1 s, so a silent or switched-off scoreboard still checks in. |
| `timer_task` (simulate) | Each loop, once a second. |

`wifi_task`, `net_task`, the HTTP workers, and DHCP/DNS/mDNS are not checked: they block while idle, so requiring them would cause false resets. Check-ins start at boot time, so a task that has not run yet is not stale. OTA flash writes feed the watchdog themselves, so an upload does not trip it.

## Limits

| Layer | Limit |
|---|---|
| Wi-Fi stations (CYW43439 AP) | 4 |
| DHCP pool | 192.168.0.10–.17 (8) |
| HTTP at once | 12 TCP workers |
| Clock event streams | 4 (`GET /api/events`); a fifth gets 503 and the page polls |
| Idle TCP | socket timeout 60 s |
| Each HTTP request | `Connection: close`; OTA body reads allowed 30 s |

## Hardware

- [GameCraft SK2229R](https://www.amazon.com/BSN-Multisport-Indoor-Tabletop-Scoreboard/dp/B003SFP4CI) scoreboard
- [Raspberry Pi Pico W](https://www.raspberrypi.com/documentation/microcontrollers/raspberry-pi-pico.html#raspberry-pi-pico-w) — AP, UI, button pulses, UART time
- [CD74HCT4066](https://www.ti.com/lit/ds/symlink/cd74hct4066.pdf) analog switch (scoreboard buttons are 5 V, originally CD4066BE)
- [MAX3232](https://www.ti.com/lit/ds/symlink/max3232.pdf) RS-232 (scoreboard) to Pico TTL UART1 (GP20 TX / GP21 RX)
- Custom PCB: [ScoreBoardPcb](https://github.com/ThomasRizzo/ScoreBoardPcb)

| Pin | Function |
|---|---|
| GP0 | unused |
| GP1 | Start / stop |
| GP2 | Home + |
| GP3 | Home − |
| GP4 | Away + |
| GP5 | Away − |
| GP6 | Reset (time) |
| GP7 | Min + |
| GP8 | Min − |
| GP9 | Sec + |
| GP10 | Sec − |
| GP11 | Clear (score) |
| GP13 | AUX (buzzer) |
| GP20 | UART1 TX → MAX3232 (idle in hardware build; TX used by `just uart-test`) |
| GP21 | UART1 RX ← SK2229R TX, 38400 (hardware build) |
| USB CDC | `--features usb-log` only: VSP logs + `ENTERBOOTLOADER` (`just logs`); uart-test console (`just uart-console`) |
| SWD / Pico Debug Probe | defmt RTT (`just program`, `just attach-ota`) |
| Onboard LED | CYW43 gpio 0 (not GP0); UI under **Dev** |

SK2229R packet (6 bytes, UART 38400): `60 | chk | unk0 | minutes | seconds | unk1`. Minutes and seconds are raw binary. Frames start with `0x60`; minutes ≤ 99 / seconds ≤ 59. `chk` / `unk0` / `unk1` are still being reverse-engineered. At `DEFMT_LOG=debug`, hardware builds dump UART1 bytes as hex on the log facade (defmt RTT, or USB CDC with `--features usb-log`) so unused fields (shot clock, CRC) and any other traffic are visible. The SK2229R’s own buttons can change time and start/stop at any time. Hardware `time` and `running` follow UART only: stopped if MM:SS is `00:00` or unchanged for ≥2 s; otherwise running. Start/stop GPIO is a toggle and is pulsed only when that UART flag (or a pending desired state from a recent pulse) disagrees with the request — it does not write `running`. Duplicate `/start` or `/stop` before UART confirms (next tick, or up to 2 s freeze) does not pulse again. Hardware `/api/timer/set` stops a running clock before min/sec pulses so the several-second GPIO train cannot race the countdown. Stop is idempotent (GP1 is pulsed only if the clock is running). During the train the firmware keeps "stopped" as the desired run state, because the set pulses themselves change UART MM:SS and would otherwise look like a running clock; it re-stops only after a `/start` arrives mid-train. Set-timer min/sec pulses are 100 ms on / 100 ms off; all other pulses are 50 ms on / 50 ms off. Scores are 0–99 and exist only on the Pico (UART does not carry home/away; a score change on the board cannot be mirrored).

The AP is open (no password). Anyone on **Scoreboard** can change the clock and scores.

## Build and flash

Nightly Rust and `thumbv6m-none-eabi` (`rust-toolchain.toml`). Default firmware is a standalone image (BOOT2 at `0x10000000`). Dev flashes go through a **Pico Debug Probe** (CMSIS-DAP) with **defmt RTT**.

```bash
just setup              # toolchain, RP2040 target, elf2uf2-rs, probe-rs
just test               # check + clippy (hw/sim/ota) + bootloader + host tests
just uart-test          # SK2229R RS-232 probe (USB CDC + UART1 TX/RX; no Wi-Fi)
just uart-console       # type `tx <hex>` / `probe` / `replay` on the Pico VSP
just program            # standalone hardware: probe-rs flash + defmt RTT
just program-ota        # bootloader + hardware ACTIVE, boot through embassy-boot, defmt
just attach-ota         # re-attach defmt (no flash)
just ota                # HTTP POST hardware ACTIVE .bin (AP must be up)
just flash              # hardware standalone UF2 via ENTERBOOTLOADER
just program-sim        # software clock (no SK2229R)
just --list
```

### UART probe (RS-232 TX)

Standalone image in `examples/uart-test.rs`: USB CDC + UART1 only (no AP, OTA, or GPIO). Use it to send bytes on GP20 and watch GP21.

```bash
just uart-test          # probe-rs download + reset (overwrites bootloader)
just uart-console       # another terminal: type tx / blast / hunt / listen / replay
```

| Command | Action |
|---|---|
| `tx 60 7a 00 02 06 00` | Send those bytes on UART1 TX |
| `blast <hex>` | Repeat that payload for 500 ms |
| `replay` | Resend the last captured `0x60` clock frame |
| `probe` | Canned bursts (replay + checksum variants, `00`/`ff`/`55`/`aa`/`60`, `AT`, a `07:30` frame) |
| `hunt` | Framed commands in RX gaps; log stray (non-clock) RX |
| `listen` | 20 s stray watch (press wireless remote / buttons) |
| `help` | Print the table |
| `ENTERBOOTLOADER` | UF2 BOOTSEL |

Re-flash production with `just program-ota` when finished.

Pico Debug Probe udev (once): `sudo cp scripts/69-probe-rs.rules /etc/udev/rules.d/` then reload udev. Probe selector is `2e8a:000c`.

embassy-boot HTTP OTA is `--features ota` (ACTIVE image at `0x10009000`). Use `just program-ota`, not a combined UF2, for first bring-up.

Release ELF: `target/thumbv6m-none-eabi/release/scoreboard-ctrl`.  
OTA artifact: `target/thumbv6m-none-eabi/release/scoreboard-ctrl.bin` (`just ota-artifact`).

### Flash map (Pico W 2 MiB)

| Region | Origin | Size | Role |
|---|---|---|---|
| BOOT2 + bootloader | `0x10000000` | 32 KiB | stage2 + embassy-boot |
| STATE | `0x10008000` | 4 KiB | swap / trial-boot state |
| ACTIVE | `0x10009000` | 896 KiB | running app |
| DFU | `0x100E9000` | 900 KiB | staged OTA image (ACTIVE + 4 KiB swap scratch; max POST is 896 KiB) |

Measured release ACTIVE image (cyw43 firmware + UI) is roughly **~446 KiB**; ACTIVE leaves ~450 KiB headroom. Re-check with `just size` / `just ota-artifact` after dependency bumps. Max HTTP OTA body is **896 KiB** (`ACTIVE_CAPACITY`); larger POSTs are `413`.

### First-time OTA flash (probe-rs)

1. `just doctor` — Debug Probe listed and accessible
2. `just program-ota` — chip-erase, bootloader, ACTIVE app, reset, defmt
3. Expect `AP up ssid=Scoreboard` then `embassy-boot: mark_booted ok`
4. Ctrl-C detaches; firmware keeps running. Re-attach with `just attach-ota`

`just program` (no `-ota`) is the standalone image and **overwrites** the bootloader. Use `just program-ota` again before HTTP OTA.

### First-time USB flash (BOOTSEL, no probe)

1. Hold **BOOTSEL**, plug USB, `just flash-bringup` (bootloader + app in one UF2)
2. Prefer probe-rs for OTA bring-up; a combined UF2 has hung this chip before

Bootloader-only (`just flash-bootloader`) does **not** start WiFi.

### OTA (after the app is running)

On a WiFi-only Linux host with NetworkManager (`nmcli`), `just ota` will:

1. Remember the current WiFi connection/SSID
2. Join the open **Scoreboard** AP
3. Wait for `http://192.168.0.1/`
4. `POST` the `.bin` to `/api/ota`
5. Switch back to the previous WiFi (even if the upload fails)

```bash
just ota                 # hardware image + WiFi hop
just ota-sim             # simulator image + WiFi hop
OTA_SKIP_WIFI=1 just ota # already on Scoreboard / skip hopping
```

Phone / UI: stay on **Scoreboard**, open `http://192.168.0.1/`, tap **Dev**, use the OTA file upload (`just ota-artifact`).

Requires `nmcli` and `curl`. Pico must already be running (AP up). Defmt (`just attach-ota`) still works while the laptop is on Scoreboard.

Progress is logged over defmt (or USB CDC with `usb-log`). On success the device `mark_updated`s and soft-resets; embassy-boot swaps DFU→ACTIVE. The new image calls `mark_booted` only after the Scoreboard AP and HTTP workers are up; if it hangs before that, the next watchdog or power-cycle rolls back.

Concurrent OTAs are rejected (`503`). Truncated uploads and bodies larger than ACTIVE (896 KiB) do **not** call `mark_updated`, so the running image stays Booted and will not swap.


### Recovery

- Soft brick / bad trial image: power-cycle; embassy-boot rolls back if `mark_booted` never ran.
- USB BOOTSEL still works: hold BOOTSEL (or `ENTERBOOTLOADER` on CDC if built with `usb-log`), then reflash bootloader and/or app UF2s. Default probe-rs images have no CDC command.
- Do not flash a pre-embassy-boot UF2 without restoring the bootloader first — a whole-flash image can overwrite the boot partitions.

## HTTP API

```
GET  /                         UI
GET  /api/status               JSON: time, running, home, away, led, sim, ver, git, date, age_ms
GET  /api/events               SSE (`event: status`, same JSON). One event per visible change. 503 if 4 streams are open.
POST /api/ctrl/start
POST /api/ctrl/stop
POST /api/ctrl/start-stop
POST /api/ctrl/reset
POST /api/ctrl/home-inc
POST /api/ctrl/home-dec
POST /api/ctrl/away-inc
POST /api/ctrl/away-dec
POST /api/ctrl/scores-zero        (hardware: one pulse on GP11 clear)
POST /api/ctrl/aux                 (hardware: pulse GP13)
POST /api/timer/set/{min}/{sec}   (hardware: stop if running, then GP7–GP10 pulses at 100 ms on / 100 ms off from frozen UART time; simulate: set software clock and stop)
POST /api/ota                     (--features ota) raw ACTIVE .bin, max 896 KiB
POST /led/on
POST /led/off
```

Unknown GETs (captive-portal probes such as `/generate_204`) 302 to `http://192.168.0.1/`. After the UI has been served, Apple hotspot-detect probes return the Success page so the iOS sheet can show Done.

`GET /api/status` example:

```json
{"time":"07:30","running":false,"home":0,"away":0,"led":false,"sim":false,"ver":"0.6.0","git":"abc1234","date":"2026-09-10","age_ms":120}
```

The phone keeps a `GET /api/events` stream so the clock digit updates when the UART frame (or the simulate tick) changes MM:SS. The same event carries scores, running, and the LED. While the stream is down, the page polls `GET /api/status` every 350 ms. The path is drawn in [`docs/architecture.html`](docs/architecture.html).

## Debugging with the probe

Probe logs go over defmt RTT. Attach with the Pico Debug Probe:

```
just program-ota          # flash bootloader + ACTIVE app, reset, attach
just attach-ota           # attach to the running app, no flash
probe-rs reset --chip RP2040 --probe 2e8a:000c && just attach-ota   # recapture boot
just attach-bootloader    # bootloader logs, for a failed jump
```

**Log level.** `DEFMT_LOG` is set at compile time. Every probe recipe defaults to `info`. To see more, build and flash with `DEFMT_LOG=debug just program-ota` (or `trace`). For an OTA image, use `DEFMT_LOG=debug just release-ota`. The level is baked into the image, so attaching with a different `DEFMT_LOG` doesn't change anything unless you rebuild. At `debug` the cyw43 driver's own debug and trace lines are dropped so the log stays readable. A panic prints its message and location over defmt (`panic-probe` with `print-defmt`).

**Prefixes.** Each line starts with its subsystem:

| Prefix | What it covers | Level |
|---|---|---|
| `boot:` | version, git hash, date, `fw=hardware/simulate`, `ota=`, reset reason, embassy-boot state (`Boot` normal, `Swap` trial boot of a new image, `Revert` rolled back) | info |
| `wifi:` | AP up | info (init steps at debug) |
| `dhcp:` | DHCP OFFER/ACK/NAK per phone, the closest thing to station join | info |
| `dns:` `mdns:` `net:` | name lookups, socket binds | debug |
| `http:` | worker connect/disconnect with live worker count, each request except `/api/status` | debug |
| `sse:` | `open n/4`, `close n/4`, `rejected 503 busy` | info / warn |
| `uart:` | start line, rejected frames with the reason, errors, 10 s summary | info / warn |
| `uart:` | raw bytes, skipped bytes, each changed frame, valid frames held for jump confirmation | debug |
| `gpio:` | LED, score pulses, reset, aux/buzzer, start/stop pulse decision | info |
| `timer:` | set requested time, starting UART time, pulse deltas, done line with pulses per direction and UART readback | info |
| `clock:` | clock unchanged for 2 s, so marked stopped | info |
| `ota:` | upload start, bytes written, `mark_updated`, soft reset, `mark_booted`, rejections and errors | info / warn / error |

**UART summary.** Every 10 s, if bytes are arriving:

```
uart: summary ok=250 rejected=0 skipped=0 errors=0 interval_ms last=40 min=38 max=43
```

- `ok`, `rejected`, `skipped` and `errors` are totals since boot. `skipped` counts bytes seen while hunting for a `0x60` start byte. `rejected` counts frames that failed the range check; the framer rescans them for a later start byte. A valid frame held until the next frame confirms a time jump is not a reject.
- `interval_ms last/min/max` is the gap between consecutive good frames: the most recent gap, and the smallest and largest gap in that 10 s window. The UART is read one byte at a time, so each frame is timed as soon as its last byte arrives. This is how to measure the scoreboard's frame rate and jitter. The min and max reset every window; all three read 0 until two good frames have arrived.

At the default `info` level, a running clock logs nothing per frame. Raise to `debug` to see each changed frame.

## Host emulator

```
just emulate                                   # http://127.0.0.1:8080/, opens your browser
just emulate --no-open                         # same, without opening a browser
just emulate --port 9000 --host 0.0.0.0
just emulate --html /tmp/other-branch-index.html   # serve a page from another branch
python3 scripts/emulator.py --max-streams 4    # run it directly
```

`scripts/emulator.py` serves the web page from this computer with a simulated scoreboard, so you can try UI changes without a Pico. It uses only the Python 3 standard library.

It behaves like the firmware's simulate build: the clock starts at 07:30, counts down once a second while running, and stops at 00:00. Scores, the LED, `/api/events` (with the 10 s keepalive), and the 4-stream limit with `503 busy` all match the firmware. It reads `index.html` fresh on every request, so edits show up after a reload. Each control action is logged to stdout. `POST /api/ota` returns `501`, because the emulator has no flash.

`just emulate` passes `--open`, which opens the page in your default browser once the server is listening. It skips opening the browser when `--no-open` is given, or when `DISPLAY` and `WAYLAND_DISPLAY` are both empty, so it also works headless on a build server.

## Layout

- `src/main.rs` — Embassy tasks, GPIO/LED, HTTP routes
- `src/ota.rs` — embassy-boot `mark_booted` + `POST /api/ota`
- `src/defmt_log.rs` — `log` facade → defmt RTT (default; not used with `usb-log`)
- `bootloader/` — embassy-boot-rp bootloader workspace member
- `memory-app.x` — OTA ACTIVE flash map (copied via `build.rs` when `--features ota`)
- `memory-standalone.x` — whole-flash map for `just program` (no bootloader)
- `src/net_services.rs` — DHCP, DNS hijack, mDNS (`scoreboard.local` / `sb.local`)
- `src/ap_log.rs` — AP/captive trace via `log`
- `src/lib.rs` / `src/decode.rs` / `src/net_proto.rs` / `src/watchdog.rs` — host-tested clock decode, DHCP/DNS helpers, and the watchdog stale check
- `index.html` — phone UI (compiled into the firmware)
- `docs/architecture.html` — tasks and the clock/event flow
- `justfile` — setup, flash, OTA, probe-rs
- `scripts/` — probe udev rules, UF2 merge, host emulator (`emulator.py`)
- `cyw43-firmware/` — CYW43439 firmware + Pico W NVRAM

## Network

Pico is `192.168.0.1/24`. DHCP hands out `.10`–`.17`, DNS and gateway point at the Pico, and A records hijack to `192.168.0.1`. DHCP option 114/160 advertise `http://192.168.0.1/` as the captive portal URL.

## References

- [Embassy](https://embassy.dev/)
- [picoserve](https://github.com/sammhicks/picoserve)
- [Pico W](https://www.raspberrypi.com/documentation/microcontrollers/raspberry-pi-pico.html)
- [cyw43](https://github.com/embassy-rs/embassy/tree/main/cyw43)
- [embassy-boot](https://github.com/embassy-rs/embassy/tree/main/embassy-boot) (RP example bootloader/application)

## Release builds (CI)

`.github/workflows/release-ota.yml` builds the bootloader and OTA images (`just ota-artifact`, `just ota-artifact-sim`) and publishes `scoreboard-ctrl-ota.bin` (hardware), `scoreboard-ctrl-ota-sim.bin`, UF2/ELF files and `SHA256SUMS`. It runs on every push to `main` and on `v*` tags, and both create a GitHub Release (tagged `main-<version>-<sha>` for main, so merging to main publishes an OTA release). Run it manually (workflow_dispatch) to get the files as a workflow artifact only.
