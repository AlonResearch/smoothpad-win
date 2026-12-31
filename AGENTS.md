# AGENTS.md

Instructions for coding agents helping a user adapt `smoothpad-win` v0 to their own Bluetooth keyboard touchpad or legacy HID trackpad on Windows.

## Goal
Configure `src/main.rs` for the user's specific target touchpad without breaking their built-in laptop Precision Touchpad or regular mouse, compile cleanly with zero external crates, verify with the built-in self-test, and tune scroll feel side by side with `tools/scroll_tester.html`.

## Rules
- Never commit the user's real hardware IDs, Bluetooth MAC addresses, or personal log files back to a public repo.
- Keep `WH_MOUSE_LL` ultra-fast: never add `println!`, blocking I/O, or `SendInput()` directly inside the hook callback.
- Keep the executable silent (no `Beep()` or audio cues).
- Run `--self-test` after every edit to `src/main.rs`.

## Step-by-step workflow
1. **Build and verify baseline:**
   ```powershell
   rustc -O src/main.rs -o smoothpad.exe
   .\smoothpad.exe --self-test
   ```
2. **Discover the target device's Raw Input path:**
   Run `.\smoothpad.exe --log`, ask the user to move the cursor on their target touchpad and then on their regular mouse/laptop pad, and read the printed `[RAW] path=...` lines.
   Pick two stable substrings (typically the 4-hex-digit VID and PID, e.g., `abcd` and `1234`) that match both BT Classic and BLE instances of the target device without matching any other device.
3. **Update `TARGET_MATCH_A` and `TARGET_MATCH_B` at the top of `src/main.rs`.**
4. **Rebuild and test all four paths:**
   - Regular mouse wheel passes through untouched (`[PASS]` in `--log`).
   - Built-in laptop Precision Touchpad passes through untouched (fractional deltas skipped).
   - Target touchpad slow and fast scrolls feel smooth (`[WHEEL]` and `[EMIT]` in `--log`).
   - Target touchpad pinch-to-zoom works from rest without hijacking active scrolls (or pass `--no-pinch` if the firmware fires bogus `Ctrl` glitches from rest too).
5. **Tune against a reference touchpad (optional):**
   Open `tools/scroll_tester.html` in a browser, record 2-finger slow and fast flicks on both the reference touchpad and the target touchpad, copy the JSON summary, and adjust:
   - `scale_y` / `scale_x`: slow-scroll precision anchor (`120` raw units).
   - `accel_pow`: boost curve for fast flicks (`240..1320` raw units).
   - `eff_omega` (flick latch at `rem.abs() >= 350.0`): inertia coast duration after lifting fingers.
   - `max_event` / `max_buf`: headroom for multi-page flicks.
6. **Test against real logs (optional):**
   Pass `--replay path\to\captured.log` (or `--no-pinch --replay path\to\captured.log`) to compare bogus zooms before and after filtering.
