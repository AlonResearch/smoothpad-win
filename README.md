# smoothpad-win

Zero-driver Windows utility that targets a single HID (Human Interface Device), such as a Bluetooth keyboard touchpad, to make it scroll smoothly and stop randomly zooming mid-scroll. Your built-in laptop trackpad, keyboard, and regular physical mouse stay completely untouched unless you want to change them.

## The problem

If you buy a compact or foldable Bluetooth keyboard with a built-in touchpad, the typing is usually fine. The touchpad is miserable on Windows:

- **Choppy, runaway scrolling.** A tiny two-finger swipe jumps half a page, or rockets past what you were reading in huge 100 to 900 pixel leaps with zero fine control and zero inertia.
- **Wrong scroll direction.** Windows treats it like a desktop mouse wheel, not a touchpad, so flipping it in Settings affects the wrong devices or misses horizontal scroll.
- **Random zooming while you scroll.** You try to scroll down a webpage or PDF, and the screen suddenly zooms to 50% or 250% because the firmware misread your fingers as a pinch gesture.
- **Fixing one breaks the rest.** Global scroll-smoothing apps slow down your regular mouse wheel and fight with your built-in laptop Precision Touchpad.

## Why this happens

Most budget Bluetooth keyboard touchpads do not implement the Windows Precision Touchpad (PTP) protocol. Instead, they pretend to be a legacy wired mouse:

1. They emit coarse discrete wheel ticks (multiples of `120`, often spiked up to `480`, `960`, or `1440` in a single packet) with no fractional deltas and no inertia.
2. They fake pinch-to-zoom by pressing `LCtrl`, sending a wheel tick, and releasing `LCtrl` ~60 ms later. When the firmware misreads a two-finger scroll as a pinch, your browser receives `Ctrl + Wheel` right in the middle of a swipe and zooms violently.
3. On Windows, a standard `WH_MOUSE_LL` hook can intercept and reshape wheel events, but it does not tell you which physical device sent them. Raw Input (`WM_INPUT`) tells you which device sent them, but it cannot block events.

## How smoothpad-win solves it (v0)

This is a single-file, zero-dependency, zero-driver Rust binary (~220 KB, 0% CPU when idle, no kernel drivers like Interception that trigger game anti-cheat):

1. **Per-device targeting without drivers.** A hidden message-only window listens to Raw Input for both Mouse (`0x01/0x02`) and Keyboard (`0x01/0x06`) to track the active physical device by VID/PID or HID path substring. Your built-in laptop Precision Touchpad (fractional deltas) and your regular mouse wheel (`±120` discrete ticks) pass straight through untouched.
2. **Smooth nonlinear scroll + inertia.** Small slow ticks stay gentle and precise, fast flicks scale up cleanly with a power curve instead of hitting a flat clamp, and a dedicated ~125 Hz worker thread drains a velocity-smoothed buffer (requesting `timeBeginPeriod(1)` only while actively scrolling) so the result matches a native Precision Touchpad.
3. **Mid-scroll zoom protection.** Raw Input Keyboard separates your real laptop keyboard `Ctrl` from the touchpad's fake `Ctrl`. Real keyboard `Ctrl + scroll` always zooms immediately (un-inverted to counteract `FlipFlopWheel`). Fake touchpad `Ctrl + Wheel` packets that fire during active scrolling, during inertia coasting, within an 800 ms cooldown, on horizontal scroll, or above `±240` raw are routed cleanly back into normal scroll without breaking momentum.
4. **Safety guards built in.** No `SendInput()` calls inside `WH_MOUSE_LL` (avoids Windows hook stalls and Bluetooth audio glitches), a worker-liveness fallback that stops swallowing input if the worker ever exits, an RAII timer guard, a non-blocking log queue, and a single-instance mutex so hooks never stack.

## v0 setup: point your coding agent at this repo

There is no GUI or config file yet in v0, on purpose. Before designing an interface, we are locking down the core input, timing, and gesture logic first.

To use this on your own Bluetooth touchpad right now, open this repo in your coding agent (Claude Code, Codex, Cursor, Gemini CLI, etc.) and ask it:

> "Help me configure `smoothpad-win` for my Bluetooth keyboard touchpad. Follow `AGENTS.md`: build it, run `--log` with me to find my device's HID/VID/PID substrings, update `src/main.rs`, run `--self-test`, and tune the scroll feel with me using `tools/scroll_tester.html` without touching my laptop touchpad or regular mouse."

Because every cheap touchpad has slightly different packet sizes and firmware quirks, testing it live with an agent takes a few minutes and skips guessing config values blind.

### Default calibration curve (and how to change it)

Out of the box, `src/main.rs` ships with a good-enough default curve tuned to feel close to a laptop Precision Touchpad (gentle slow movement, smooth multi-page flicks, and a ~2 to 3 second inertia tail):

| Raw wheel packet | Vertical output (~Chrome px) | Horizontal output (~Chrome px) |
| ---: | ---: | ---: |
| `120` | `24.0u` (`~20 px`) | `19.2u` (`~16 px`) |
| `240` | `83.6u` (`~70 px`) | `66.9u` (`~56 px`) |
| `360` | `173.4u` (`~145 px`) | `138.7u` (`~116 px`) |
| `480` | `291.0u` (`~243 px`) | `232.8u` (`~194 px`) |
| `600` | `434.9u` (`~362 px`) | `347.9u` (`~290 px`) |
| `720` | `603.8u` (`~503 px`) | `483.0u` (`~403 px`) |
| `960` | `1013.4u` (`~845 px`) | `810.7u` (`~676 px`) |
| `1080` | `1252.7u` (`~1044 px`) | `1002.2u` (`~835 px`) |

Key constants in `ScrollConfig` inside `src/main.rs` if you want to tweak the feel:
- `scale_y` (`0.20`) and `scale_x` (`0.16`): slow-scroll precision on `120` ticks.
- `accel_pow` (`1.80`): how aggressively fast flicks scale up.
- `omega` (`9.0`): decay rate for slow, crisp nudges.
- Flick glide decay (`2.1`, latched when `rem.abs() >= 350.0`): how long fast flicks keep coasting after your fingers lift. Higher stops sooner; lower coasts longer.
- `max_event` (`2500.0`) and `max_buf` (`14000.0`): caps for runaway packets and stacked momentum.

### Benchmark one touchpad against the other

If the default feels too slow, too fast, or too floaty for your keyboard, open `tools/scroll_tester.html` in any browser:

1. Click **Record Reference Touchpad** and do a few slow movements and fast bottom-to-top flicks on a touchpad you already like (such as your laptop's built-in pad).
2. Click **Record Target Trackpad** and repeat the same motions on the Bluetooth keyboard touchpad.
3. Click **Copy benchmark summary** to grab the JSON (event rate, fractional ratio, min/median/p95/max step size, burst distance, velocity, and coast duration for both).
4. Compare the two numbers side by side, or paste the JSON straight into your coding agent so it can solve the exact `scale`, `accel_pow`, and flick decay tweaks for you.

### Quick manual commands

Requires Rust (`rustc` 64-bit Windows, zero external crates):

```powershell
rustc -O src/main.rs -o smoothpad.exe
.\smoothpad.exe --self-test
.\smoothpad.exe --log
```

Useful flags:
- `--log`: non-blocking trace of Raw Input device paths, active device switches, incoming wheel/zoom events, and emitted `SendInput` counts.
- `--no-pinch`: disables the target touchpad's firmware pinch gesture completely while keeping your real laptop keyboard `Ctrl + scroll` zoom working.
- `--force-target`: applies the profile to all discrete wheel input (useful for troubleshooting).
- `--replay <file>`: replays a captured log through the gesture filter and prints a before-vs-after zoom and inertia report.
- `--tune-remote` / `--invert-remote`: opt-in handling for injected remote-desktop scroll (`LLMHF_INJECTED`).
- `Ctrl + Alt + B`: silently toggles force mode at runtime.

### Note on scroll inversion (`FlipFlopWheel`)

If your touchpad scrolls backwards, Windows supports per-device inversion in the Registry via `FlipFlopWheel = 1` and `FlipFlopHScroll = 1` under that specific device's `HID` `Device Parameters` key (no third-party app required). Because that flips `Ctrl + Wheel` too, `smoothpad-win` automatically un-inverts intentional pinch-zoom back to the natural direction.

## Limitations in v0

- Requires editing two placeholder constants (`TARGET_MATCH_A`, `TARGET_MATCH_B`) in `src/main.rs` and recompiling.
- On Windows without a kernel driver, switching straight from a regular mouse to a single slow `±120` tick on the target touchpad without moving the cursor first lets tick #1 pass through before Raw Input updates the active device (tick #2 onward are tuned).
- No system tray icon or GUI yet.

## Future GUI features (roadmap)

Once the core engine settles after daily driving, the plan is to wrap it in a lightweight, configurable app with:

- **Device picker.** List every connected mouse and touchpad (name, Bluetooth vs USB, VID/PID, Precision Touchpad vs legacy HID) so you pick devices by clicking instead of hunting HID paths.
- **Scoping modes.**
  - Tune **one specific touchpad** and leave everything else untouched.
  - Tune **all legacy trackpads** together while skipping native Precision Touchpads.
  - Apply **globally** across all discrete scroll devices (with per-device overrides).
- **Per-device profiles.** Independent vertical/horizontal scale, acceleration curve, flick inertia coast duration, natural-scroll toggle (`FlipFlopWheel` / `FlipFlopHScroll`), and pinch-zoom mode (`smart filter`, `allow`, or `disable`).
- **Built-in calibration tester.** Side-by-side reference vs target scroll benchmark inside the app to fit your curve automatically.
- **Tray icon and startup toggle.** Pause/resume, switch profiles, view live device activity, and launch silently on Windows login.
- **JSON/TOML config file.** Exportable, shareable community profiles for popular budget Bluetooth keyboard models (without leaking personal instance IDs or MAC addresses).

## Privacy and security

Because this tool listens to Raw Input for both mouse and keyboard on Windows, it is fair to be skeptical of any input utility. Here is exactly what `src/main.rs` does and does not do:

- **Not a keylogger.** It checks only whether `Ctrl` (`VK_CONTROL`, `VK_LCONTROL`, `VK_RCONTROL`) is down and whether it came from the target touchpad's keyboard interface or a real keyboard. Every other key exits immediately and is never stored, logged, or forwarded.
- **No internet connections.** Zero sockets, HTTP clients, DNS calls, or telemetry. It links only `user32`, `kernel32`, and `winmm`, with zero external crates.
- **No hidden writes or persistence.** It does not write files to disk, modify the Windows Registry, spawn subprocesses, or install kernel drivers.
- **Single file, easy to audit.** Everything lives in `src/main.rs` (about 2,200 lines of plain Rust including tests and replay). Before compiling or running it, read it yourself or ask your own coding agent to scan it for network calls, file writes, or unexpected key handling.

## License

MIT.
