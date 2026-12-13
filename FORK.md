# gpui-pre-windows fork (rustyfiles hybrid renderer)

Copy of crates.io `gpui-pre-windows` 0.3.11 (zed@f816e1f, crate `gpui_windows`); rustyfiles pulls it in
with `[patch.crates-io]` pointing at this repository. Registry `Cargo.lock` / `.cargo-ok` were dropped.
Goal of the fork: **the UI keeps drawing when the GPU or the CPU is saturated** by hot-swapping the whole
window between a hardware D3D11 device ("GPU") and Direct3D 11 WARP ("CPU", Microsoft's software
rasterizer running the same HLSL shaders).

## Changes vs upstream

| File | Change |
|---|---|
| `src/hybrid.rs` (new, `pub mod hybrid`) | Public API, load monitor, switching policy, hand-off slot for pre-warmed devices. |
| `src/directx_devices.rs` | `DirectXDevices` gains `backend`, `graceful_switch`, `prewarmed`. `create(backend)`; WARP creation (`EnumWarpAdapter`, fallback `D3D11CreateDevice(None, D3D_DRIVER_TYPE_WARP)` + `IDXGIDevice::GetAdapter`); hardware enumeration skips software adapters; **no more `unreachable!()`**: if no hardware adapter works, WARP is used. |
| `src/directx_renderer.rs` | `begin_switch()` / `finish_switch()` (hot swap), `commit_pending`, frame timing hook in `draw()`, `wait_for_gpu()`, device-independent DirectComposition device, pipelines/globals made `pub(crate)` so they can be prebuilt. |
| `src/events.rs` | `WM_GPUI_GPU_DEVICE_LOST` with `graceful_switch` runs `begin_switch` instead of the destructive device-lost path. |
| `src/platform.rs` | Vsync thread picks up a pre-warmed device and runs `switch_backend()`; monitor started in `attach_gpu()`. |
| `src/events.rs`, `src/window.rs` (closing) | The OLE drop target is revoked in `WM_DESTROY`, while the HWND is still valid. Upstream revokes it in `WindowsWindow::drop`, after a user-closed window is already destroyed: `RevokeDragDrop` failed, the drop target kept its `Rc<WindowsWindowInner>` and every closed window leaked its state and GPU buffers (~28 MB, rustyfiles issue #3). `drop` only hides/destroys a window that still exists. Live windows are counted (`windows alive`, debug log). |
| `src/direct_write.rs` (fallback faces) | A glyph run drawn with a face the text system did not create (font fallback) is rasterized with that face. Upstream turns the face into a family name and looks the name up, which finds another file when two fonts share the name: with Windows Terminal installed, its newer Cascadia Mono (with Hebrew and Arabic) draws a fallback run, and the glyph ids were rasterized with `C:\Windows\Fonts\CascadiaMono.ttf` (without them), so Hebrew and Arabic came out as other glyphs. |

## Public API (`gpui_windows::hybrid`)

```rust
hybrid::current_backend() -> Option<RendererBackend>   // Gpu | Cpu
hybrid::current_backend_label() -> &'static str         // "GPU" | "CPU" | "?"  (status bar)
hybrid::mode() / hybrid::set_mode(RendererMode)         // Auto | Gpu | Cpu
hybrid::switch_count() -> u32
hybrid::load_snapshot() -> LoadSnapshot { gpu_percent, cpu_percent, last_frame_ms }
```

Env vars (read once at startup):
* `RUSTYFILES_RENDERER=auto|gpu|cpu` (default `auto`)
* `RUSTYFILES_FRAME_LOG=1|<file>` debug: frame-time histogram log every 2 s (frame time includes GPU completion); file = raw samples.
* `RUSTYFILES_RENDERER_FLIP_SECS=N` debug: while in `auto`, force a switch every N seconds.
* `RUST_LOG=gpui_windows=debug` prints the monitor's load line every 5 s.

`set_mode(Gpu|Cpu)` triggers a hot swap within ~500 ms. The app needs a direct dependency on
`gpui-pre-windows` to call these (rf-app already has it).

## How a switch works (v1: whole window)

1. **Decide** (monitor thread `RendererMonitor`, tick 500 ms): see policy below.
2. **Pre-warm** (still on the monitor thread, old device keeps drawing): create the other
   `DirectXDevices` (hardware ~220 ms, WARP ~150 ms in a debug build) *and* its
   `DirectXRenderPipelines` + `DirectXGlobalElements` (in debug builds this includes the runtime HLSL compile).
3. **Hand-off**: the device goes into a slot that the vsync thread polls every vsync.
4. **Build on the UI thread** (`begin_switch`, ~1 ms with prewarmed pipelines): new swap chain
   (`CreateSwapChainForComposition`), render-target/path textures, atlas reset onto the new device. All fallible
   work happens *before* any state is replaced, so a failure leaves the old backend untouched (window message
   result `1` -> `switch_backend` returns `None`, monitor retries later, with the dwell cooldown).
   The DirectComposition visual still points at the **old swap chain**, so the last frame stays on screen.
5. **Render the first frame on the new device** (platform sends `WM_GPUI_FORCE_UPDATE_WINDOW`; GPUI re-rasterizes
   glyphs/images into the fresh atlas). Present on the new, not-yet-visible swap chain.
6. **Commit** (`finish_switch`): flush + wait on a `D3D11_QUERY_EVENT` (<= 250 ms) so the frame is complete, then
   `IDCompositionVisual::SetContent(new swap chain)` + `Commit()`: DWM swaps atomically. The old swap chain,
   device and context are released afterwards (the DComp device is device-independent, so it does not pin the old
   D3D device). If the commit fails it is retried on the next frame.
7. The text system (DirectWrite color glyph rasterizer) and platform-level device state are moved to the new device
   (same calls as the device-lost path), without its 350 + 200 ms sleeps.

If DirectComposition is disabled (`GPUI_DISABLE_DIRECT_COMPOSITION`), the HWND-bound swap chain cannot coexist
with a second one; `begin_switch` then falls back to the upstream destructive device-lost path (may flicker).

## Policy (`hybrid::Policy`, tuned in `PolicyConfig`)

Samples every 500 ms. GPU = busiest `\GPU Engine(*engtype_3D)\Utilization Percentage` engine (instances of the
same engine summed, capped at 100, own process excluded, max across engines/adapters). CPU = `GetSystemTimes` delta.
Frame time = draw + `Present` of the renderer's own frames (the first frame after a switch is excluded).

* GPU -> WARP when GPU >= 90 % held >= 1.5 s **and** CPU <= 70 %; or >= 3 consecutive frames > 50 ms (seen in the
  last 2 s) while CPU <= 85 %.
* WARP -> GPU when GPU <= 60 % held >= 3 s; or CPU >= 90 % held >= 2 s while GPU < 80 %; or >= 3 slow frames on WARP
  while GPU < 80 %.
* Never switch more often than every 5 s (`min_dwell`); hysteresis windows reset on every switch.
* If PDH is unavailable only the frame-time rules apply. If no hardware device exists, the app stays on WARP.
* The unit tests in `hybrid.rs` (`cargo test -p gpui-pre-windows --lib hybrid`) cover the policy.

Thresholds were checked under real GPU load, see `docs/HYBRID-RENDER-TEST.md` (unchanged).

## Known gaps

* Whole-window only (per-region layers come later). The seams for that: `DirectXRenderer` already owns its
  devices/resources/DComp visual separately from the shared `DirectXDevices`.
* Pre-warm covers device + pipelines but not the swap chain/atlas, which are per window and built on the UI thread
  (~1 ms). The glyph atlas is rebuilt by the forced redraw: that frame costs one full re-rasterization (54 ms on
  GPU->WARP, 20 ms on WARP->GPU in a debug build, measured around the whole message round trip).
* Multi-window: each window switches in the same vsync-thread pass, but a failure in one window leaves windows
  inconsistent (all stay drawable; they just run on different backends until the next switch). Single window tested.
* Not verified under real GPU/CPU saturation (no game was run unattended); verified with the forced-flip switch.
  The "no flicker" claim is checked with `PrintWindow` captures (400 captures across 3 switches, identical pixel
  statistics), not with a high-speed camera/DWM frame trace.
* WARP uses CPU: at 4K / high refresh it may be slow; the slow-frame rule moves back to hardware when possible.
* Device-lost recovery keeps the current backend (`desired_backend_for_new_devices`); a hardware device that can't be
  recreated falls back to WARP via `create()`.


## Drop effect hint (`src/dnd_hint.rs`)
Upstream reports `DROPEFFECT_COPY` for every drag over the window. The fork lets the app choose the
effect shown while hovering (`gpui_windows::dnd_hint::set(MOVE|COPY|LINK|NONE)`), with Ctrl/Shift/Alt
overriding like Explorer. `Drop` still returns COPY so a source never deletes originals; the app
performs the transfer itself.

## Drop paths read again at drop time (`src/window.rs`)
Upstream reads `CF_HDROP` once, in `DragEnter`. Some sources hand out final paths only after the
mouse button is up: WinRAR gives a bare file name during the drag and extracts into
`%TEMP%\Rar$DRa…\` only when `CF_HDROP` is read at drop. `Drop` reads `CF_HDROP` again; when the
paths differ from those of `DragEnter`, it sends `Exited` and a new `Entered` with the fresh paths
before `Submit` (GPUI keeps the first drag's paths on a second `Entered`). Drags whose paths don't
change (Explorer) take the same path as before.

## Demand-driven frames (`src/demand.rs`)
Upstream invalidates every window on every vsync, waking the UI thread 60–240×/s even when idle.
The fork implements GPUI core's `PlatformWindow::frame_waker` / `schedule_frame` for Windows:
the vsync thread only invalidates when GPUI signals a dirty window / animation frame, and parks
(250 ms ticks for device-lost + hybrid switch servicing) after 1 s of no demand.
Measured (debug build, idle window): 203 ms CPU per 10 s → 31 ms per 10 s.
`RUSTYFILES_CONTINUOUS_FRAMES=1` restores upstream behaviour for comparison.

## Fast start (hybrid.rs) — a new form since 2026-11-16, asked for by the app
The app asks for it with `hybrid::set_fast_start(true)` before the platform is created
(`RUSTYFILES_FAST_START=1|0` overrides); an app that says nothing opens on the GPU as before.
rustyfiles asks for it where the GPU device took 60 ms or more the last time (`gpu_device_ms()`,
remembered between starts). With it, Auto's first device is WARP (ready in a millisecond; the NVIDIA
device takes about 110 ms), and the monitor thread makes the GPU device the moment it starts and
offers it at once, so WARP draws for about a tenth of a second.

Measured on one machine (Ryzen 7 9800X3D, RTX 5070 Ti, a build without LTO, medians of four cold
starts): first window 310 ms -> 199 ms after the process started; CPU time 1.8 s after the start
0.74 s -> 1.25 s; private memory 87 -> 89 MB; the switch takes about 20 ms on the message loop and
leaves no difference in the window's picture.

History: the first form (2026-11-05) waited for the monitor's first tick, half a second in, and for
a GPU that was not busy. WARP drew every frame of the first second on every core: ~4 s of CPU time
at launch against ~0.8 s when Auto opens straight on the GPU (rustyfiles' speed test showed it as a
CPU column worse than Explorer's), so it was off by default from 2026-11-09 to 2026-11-16. The text
below describes that first form's switch; the swap itself is the same.

When enabled: in Auto mode the first device is WARP (ready ~190 ms sooner than the NVIDIA device). The monitor's
first tick hot-swaps to the GPU if it is not busy (pre-warmed off-thread, ~13 ms on the message
loop); if the GPU is saturated at launch (game, render) the app stays on the CPU and never touches
it. The old device is `ClearState`/`Flush`/`Trim`med on every switch so WARP heaps are returned
(private bytes after the startup switch: 166 MB → 106 MB).
Measured (release): window visible 465 ms → ~300 ms.

## GPU latency probe (hybrid policy input)
`Present` is asynchronous, so draw+present time cannot see a saturated GPU. Each frame now issues
a `D3D11_QUERY_EVENT` right before `Present` (which flushes it) and later draws poll it with
`D3D11_ASYNC_GETDATA_DONOTFLUSH`, never waiting. The frame time fed to the policy is
`max(draw time, how long the previous probed frame has been unfinished)`. One probe in flight at
a time; reset on device switch / device lost. Measured: idle 0 slow frames; under 100 ms GPU
packets 34 of ~80 interactive frames flagged slow (53–65 ms), so the "3 consecutive frames > 50 ms"
rule is now a real signal. Slow frames are logged at debug level (`gpui_windows::hybrid`).

## Acrylic popups (2026-11-05)
- `WindowBackgroundAppearance::Blurred` → Windows 11 system Acrylic (`DWMSBT_TRANSIENTWINDOW`) with `DWMWCP_ROUNDSMALL` corners on build ≥ 22621; legacy blur otherwise (window.rs `dwm_acrylic`).
- `KEEP_ACTIVE_LOOK` (exported): while set, `WM_NCACTIVATE(FALSE)` is answered as active, so the owner keeps its active frame / Mica while an app popup menu has focus (events.rs).

## Right-to-left glyph runs (`src/direct_write.rs`, 2026-11-17)
Contributed by ialhabbal (rustyfiles PR 58, issue 39: Persian, Arabic and Hebrew names read backwards). DirectWrite hands a
glyph run of a right-to-left bidi level (`bidiLevel` odd) with its origin on the RIGHT, and its glyphs advance toward the
LEFT. The run callback placed every glyph at `width + advanceOffset`, left to right, so the letters of an RTL word came out
in reverse order. Now an RTL run keeps a pen at the baseline origin and moves it left by each glyph's advance, placing the
glyph at `pen - advance - advanceOffset`; an LTR run is placed as before. The line's measured width is unchanged (it adds
the advances either way).

## A lost device while windows open or close (`src/platform.rs`, 2026-11-25)
- The recovery from a lost device and the renderer switch both send messages from the vsync thread to every window. They held the window list's lock across those sends; the UI thread takes that lock for writing when it opens or closes a window, so a window opened or closed in that moment stopped both threads for good. Seen when a display driver was updated while the rustyfiles dock was up (the monitors came back under new names and the dock closed and opened its windows). The handles are now copied first (`window_handles`) and the lock is let go before anything is sent.
- `GPUI_TEST_DEVICE_LOST_MS=<ms>` runs that recovery every so many milliseconds without a lost device, for tests. With it and a menu opened and closed in a loop, the old code hung within ten rounds; the new code ran 120.

## A finger's swipe scrolls (`src/touch_pan.rs`, `src/events.rs`, 2026-11-25)
- Windows turns a finger on a touch screen into mouse messages for a window that handles no touch input, so a swipe was a drag of the mouse: over a file list it drew a selection box, elsewhere it did nothing (rustyfiles issue 336). The left press of a finger (the messages carry `MI_WP_SIGNATURE` with the touch bit, `touch_pan::from_touch`) is now held back until it is known what it is: lifted within 8 px it is a tap (press and release are given to the app then); moved, and not clearly sideways, it is a swipe (the app gets `ScrollEvent`s in pixels and never the press, and a swipe lifted while moving runs out by itself); moved more than twice as far sideways as up or down it is the drag it was (the held press is given first). Mouse, touchpad and pen are untouched.
- The rule is `touch_pan::Pan`, without a window or a clock, with tests. `GPUI_TEST_TOUCH=1` makes every left press count as a finger's.
- Tried with posted mouse messages under that variable (swipe, fling, tap, double tap, sideways drag, a swipe over a sidebar). NOT tried on a touch screen: there is none here.

## A frame asked for while one is being drawn is no longer lost (`src/events.rs`, 2026-11-30)
- `draw_window` validated the window at its END. A frame that takes longer than a refresh period (a maximized rustyfiles window at 180 Hz: about 7 ms against 5.6 ms) is still being drawn when the vsync thread invalidates the window for the next one; that trailing `ValidateRect` wiped the invalidation, the demand behind it (`demand.rs`) was already used up, and no frame came until the next input. A smooth wheel scroll then moved once per notch: frames 60-120 ms apart, at the wheel's pace.
- The window is now validated before it is drawn, so an invalidation that arrives during the draw is kept and the next frame follows. A draw deferred because another window was drawing asks for a frame again (with demand-driven frames the vsync thread no longer re-invalidates every window on every vsync, as the comment there assumed).
- Measured with PresentMon on a 2560x1440 180 Hz display, a maximized window scrolled with posted wheel notches (60 ms apart) over `C:\Windows\System32`, the same build without and with this change: 28-45 frames a second with gaps of 60-80 ms before, 181-182 frames a second after, with a 99th-percentile interval between displayed frames of 5.7-11.2 ms (111-244 ms before).

## Each vblank shows one frame (`src/directx_renderer.rs`, `src/vsync.rs`, `src/events.rs`, 2026-11-30)
- Frames were presented with sync interval 0 and the compositor showed whichever was newest when it composed. Drawn just after a vblank, they came in late or two at a time: while scrolling at 180 Hz 11-40 % of presented frames were never shown (PresentMon), and the ones shown stayed up for one to four vblanks, which reads as stutter even at a high frame rate.
- Swap chains are now made (and resized) with `DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT` and a maximum frame latency of 1. `present` waits on that object for at most a little over one refresh period, then presents with sync interval 1, so the frame is shown at the next vblank. Without room in that time (a window that is not being composed, a frame out of turn) it presents with sync interval 0 as before, so the UI thread never waits longer than that.
- The smooth wheel scroll steps by the time of the vblank the vsync thread woke for (`vsync::last_vsync`), not by when `WM_PAINT` arrived, and a wheel notch no longer invalidates the window itself (that drew an extra frame between two vblanks for every notch); `demand::request` gets the next vblank to draw it.
- Measured with PresentMon, a 1296x808 window scrolled with posted wheel notches over `C:\Windows\System32`, same build without and with this change: frames presented but never shown 55-85 of ~487 -> 0-1 of 449; display intervals longer than 1.5 refresh periods 15-47 -> 3-6. Maximized (where the previous change already removed the stalls): never shown 20-52 -> 0-37 of ~455. Cost: present-to-display latency 12.4-12.7 ms -> 16.5-16.6 ms (about one refresh period more) and ~1.5 ms more per frame on the UI thread spent waiting for room. Idle CPU unchanged.
- Not tried: 60 Hz displays, several windows at once, WARP, touchpad scrolling, a display that sleeps while a window is drawing.

## A window made while the renderer switches devices moves too (`src/platform.rs`, `src/events.rs`, 2026-11-30)
- With the fast start, the first window was made on WARP while the monitor thread was already handing the card's device to the vsync thread. `switch_backend` moves the windows in the window list, and `open_window` adds a window to that list only after the window (and its renderer, on the device of that moment) exists. A window made during the switch was therefore never moved: it drew on WARP for the rest of the run, while the platform, the text system and `hybrid::current_backend()` said GPU, so nothing tried again. In rustyfiles at 2560x1440 that was 45-80 ms a frame. The log of such a run has "renderer switched CPU -> GPU" but no "new GPU device ready" or "new swap chain committed".
- `open_window` now compares the device the window was made with against the platform's device once the window is in the list, and moves the window (the same graceful switch as `switch_backend`) when they differ. `switch_backend` looks at the list again after the platform has the new device, and moves windows that were not in its first look, which covers the other order. A window asked twice to move to the device it already uses does nothing (`DirectXRenderer::uses_device`).
- Measured in rustyfiles with `RUSTYFILES_FAST_START=1`, a maximized 2560x1440 window, posted wheel notches, the same build without and with this change, three launches each. 90th-percentile time to draw a frame: 4, 42 and 75 ms before (it depends on the timing of each launch), 3.9-4.3 ms after (max 5.5 ms). In all three launches the window was caught by `open_window`; the second look in `switch_backend` was not seen to fire. With the fast start off nothing changes (4.5 vs 4.4 ms), and idle CPU is the same (0.6-1.1 % of a core either way).

## Fonts without hinting are hinted here (`src/autohint.rs`, `src/direct_write.rs`, 2026-12-13)
- DirectWrite grid-fits a TrueType font only with the font's own instructions, and a CFF font only with each glyph's own stem hints. Many CFF fonts have none (Bricolage Grotesque) or have them on some glyphs only (Cal Sans UI: none on `H` and `E`), and the round letters' overshoots are left below the baseline. At 12-14 px the x-height, cap height and horizontal stems of such fonts fall on fractional pixels and differ from letter to letter: in Cal Sans UI "ozero" read "oZero". A ttfautohint-ed TrueType copy of the font drew evenly, so the cause is the missing hinting.
- A face is looked at once, at its first glyph (`FontInfo::autohint`). DirectWrite keeps a TrueType face with a non-empty `fpgm` or with instructions on any of `oHnxezaE`, a color font, a face with simulated bold or oblique, and a font that needs its instructions to draw (`require_interpreter`); emoji always stay with it. Every other TrueType face, and every CFF/CFF2 face, is drawn with skrifa's automatic hinter in its light mode (FreeType's `FT_LOAD_TARGET_LIGHT`: points move only vertically; blue zones and horizontal stems snap to the grid; horizontal shape, spacing and the four horizontal subpixel variants are unchanged). The font file comes from the face (`GetFiles` and the file's stream, memory fonts too), at the face's variation location. The hinted outline is filled by zeno into the mask DirectWrite's path returns: one byte of coverage (grayscale), or red, green, blue and a zero (ClearType; each channel is the coverage of a one-pixel window centred on its subpixel). Bounds and origin follow DirectWrite's (pen at the integer origin, y down, subpixel offset added); gamma and contrast are the renderer's, as for DirectWrite's masks. Any failure falls back to DirectWrite.
- `GPUI_AUTOHINT=0` (read once) leaves every font to DirectWrite.
- Crates: `skrifa` 0.50 (MIT OR Apache-2.0, with `read-fonts`/`font-types`), `zeno` 0.3.3 (Apache-2.0 OR MIT).
- Checked in inalterm with the UI font Cal Sans UI at 13 px, solid backdrop (ClearType) and Mica (grayscale): x-height, baseline and cap height are even, overshoots no longer hang below the baseline. Inalterm's own Inal Sans (ttfautohint-ed) and Cascadia Mono are pixel-identical to the build before this change (whole window), and `GPUI_AUTOHINT=0` is pixel-identical to it everywhere. CFF text comes out lighter than before: DirectWrite darkens CFF stems at small sizes (15-35 % more ink at 13 px), the hinter does not, like the ttfautohint-ed copy.
- Cost of a glyph-atlas miss (bounds + mask, release, 94 ASCII glyphs x 4 variants x 20 sizes): Cal Sans UI 7.3 us (ClearType 8.9) against DirectWrite's 11.5; Bricolage Grotesque 4.5 us (6.0) against 2.7 (3.2). First glyph of a font (file read, hinter analysis) 0.3-0.5 ms; first glyph of a new size 0.01 ms. Frames whose glyphs are already in the atlas do not rasterize at all.
- Tests: `cargo test --lib autohint` (the unhinted cases need Cal Sans UI installed, or `AUTOHINT_TEST_FONTS=<file>;<file>` to add fonts); `autohint_probe` prints both paths' masks, `autohint_timing` the costs above (both `--ignored`).
- Not tried: a display at 150 % (bounds at scale 1.5 are covered by a test), large CJK CFF fonts (the hinter's first analysis of a font with tens of thousands of glyphs was not timed), vertical text.
