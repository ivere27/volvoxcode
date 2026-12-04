# Browser & Web Provider Architecture

VolvoxCode drives web AI providers (`gemini-web`, `claude-web`, `chatgpt-web`, custom providers) and external browsing (`/browser`, `vxc browser`, agent browser tools) through real Chrome instances over CDP.

To keep automation reliable **and** let humans step in for CAPTCHAs or sign-in without losing state, the browser subsystem separates **where Chrome renders** from **what the user sees on their desktop**.

---

## 1. Core Design Invariants

1. **Always `visible` to JavaScript**: Every active worker opens in its own unminimized Chrome window (`newWindow: true`), so `document.visibilityState === "visible"` across all concurrent workers with zero 5-second background tab throttling.
2. **Zero-restart `/account view` ↔ `/account hide`**: Toggling visibility never restarts Chrome; open tabs, logins, and active CAPTCHA challenges remain intact.
3. **1 Account = 1 Profile = 1 Port = 1 Login**: Each web account owns an isolated `--user-data-dir` (`<VOLVOXCODE_HOME>/profiles/<account_id>/`) and dedicated CDP port.
4. **Cross-Platform Unified 2-Tier Browser Hub (Linux, Windows, macOS)**: All active accounts **plus** `/browser` sessions appear under a single 2-tier tab bar (`Accounts` on Row 1, open `Windows` on Row 2) powered by `vxc __browser-viewer` with zero external GUI toolkit dependencies. Closing the Hub (`X`) or running `/account hide` only hides all managed Chrome windows without restarting them.
5. **Memory-Efficient Unlimited Scaling & Anti-Bot Cleanliness**:
   - **Linux (`Xvfb`)**: Chrome runs on a **1×1 fixed canvas (`1280×900`, 4.4 MiB framebuffer)** with stacked `newWindow: true` windows (`XRaiseWindow` per worker).
   - **Windows / macOS**: Chrome runs as real top-level desktop windows with **native GPU, native IME, and native clipboard** (never reparented into `WS_CHILD` and never moved off-screen to negative coordinates), keeping all inactive workers `visible` via `--disable-features=CalculateNativeWinOcclusion`.
6. **Security Isolation for `/browser`**: External browsing runs in a separate `PublicBrowser` process with its own ephemeral `0o700` profile, local HTTP proxy, and WebRTC non-proxied UDP disabled—while still appearing as a `[ browser ]` tab in the Hub when human intervention is needed.

---

## 2. System Architecture

```mermaid
flowchart TB
    TUI["CLI / TUI / Agent / MCP"] --> Account["account.rs & service.rs"]
    Account --> Pool["tab_pool.rs (Master + Worker Pool)"]
    Account --> Control["browser_control/ (/browser & agent tool)"]

    Pool --> Host["browser_host.rs (Chrome & CDP Lifecycle)"]
    Control --> Public["PublicBrowser (Isolated Proxy + Ephemeral Profile)"]
    Public --> Host

    Host --> Surface["browser_surface.rs (Display Surface, Shared 2-Tier Hub Model & Capture/Input API)"]
    Surface --> Linux["Linux: browser_x11.rs (XvfbDriver) + browser_bridge.rs"]
    Surface --> Win["Windows: browser_hub_win.rs (Win32 Docked Hub + Cloaking)"]
    Surface --> Mac["macOS: browser_hub_macos.rs (AppKit Docked Hub + CDP Stack)"]

    Linux --> HubL["Singleton vxc __browser-viewer (X11 2-Tier Hub)"]
    Win --> HubW["Singleton vxc __browser-viewer (Win32 2-Tier Header + Active Chrome)"]
    Mac --> HubM["Singleton vxc __browser-viewer (AppKit 2-Tier Header + Stacked Chrome)"]

    HubL --> XvfbA["Xvfb :99..N (1280x900 Window Stacks)"]
    HubW --> WinChrome["Native Top-Level Chrome Windows (1 Uncloaked + N Cloaked)"]
    HubM --> MacChrome["Native Top-Level Chrome Windows (Active Account Stacked + Inactive Hidden)"]
```

### Unified 2-Tier Browser Hub UI (Linux / Windows / macOS)

```text
┌──────────────────────────────────────────────────────────────────────┐
│                     VolvoxCode Browser Hub                           │
│  Row 1 (Accounts): [● 1: gemini] [ 2: claude ] [ 3: browser ]        │
│  Row 2 (Windows):  [ 1: Main ] [ 2: Worker ] [ 3: Worker ] ...       │
├──────────────────────────────────────────────────────────────────────┤
│                                                                      │
│    Live Chrome Viewport (1280x900 — SHM on Linux / Native on Win&Mac)│
│                                                                      │
└──────────────────────────────────────────────────────────────────────┘
```

- **Switch accounts**: Click Row 1 tab or press `Ctrl+1..9` (`Cmd+1..9` also supported on macOS).
- **Switch windows**: Click Row 2 tab or press `Alt+1..9` (dynamically lists every open Chrome window for the active account).
  - *Note*: On Linux, the Hub is a single X11 window so keyboard shortcuts work anywhere inside it. On Windows/macOS, Chrome is a separate native top-level window underneath the 60px Hub header bar, so `Ctrl+1..9` / `Alt+1..9` work when the Hub header bar has focus (while Chrome has focus, Chrome receives keys natively).
- **Hide safely**: Click window `X` button or run `/account hide` (Chrome keeps running in background with all tabs `visible`).

---

## 3. Cross-Platform Display Surface ([src/browser_surface.rs](../src/browser_surface.rs))

| Platform | `SurfaceKind` | `TargetWindowPolicy` | Chrome Flags | 2-Tier Hub & Hide / Show Mechanism |
|---|---|---|---|---|
| **Linux (GNOME / KDE / X11 / XWayland)** | `LinuxXvfbBridge` | `SeparateVisibleWindows` (1×1 `Xvfb` window stack) | `--ozone-platform=x11`, `--window-position=0,0`, `--disable-backgrounding-occluded-windows`, `--ignore-gpu-blocklist` (`llvmpipe`) | Singleton `vxc __browser-viewer` ([browser_bridge.rs](../src/browser_bridge.rs)): `XDamage` + `MIT-SHM` 60fps blit + `XRaiseWindow` per worker |
| **Linux (Hyprland / Sway / i3)** | `LinuxTilingScratchpad` | `SingleWindowTabs` | *(native)* | Native WM scratchpad workspace (`hyprctl` / `swaymsg` / `i3-msg`) |
| **Linux (no `Xvfb`)** | `LinuxNativeFallback` | `SingleWindowTabs` | `--start-minimized` (when hidden) | `xdotool` / `wmctrl` or CDP minimize + 1-time install hint |
| **Windows** | `WindowsCloakedVisible` | `SeparateVisibleWindows` (`newWindow: true`) | `--disable-features=CalculateNativeWinOcclusion`, `--disable-backgrounding-occluded-windows`, `--disable-background-timer-throttling`, `--disable-renderer-backgrounding` | Singleton `vxc __browser-viewer` ([browser_hub_win.rs](../src/browser_hub_win.rs)): 60px Win32 GDI docked 2-tier header bar; uncloaks & docks only the active `[Account × Worker]` `Chrome_WidgetWin_1`, keeping all other windows cloaked (`WS_EX_TOOLWINDOW` + `WS_EX_LAYERED` `alpha=0` + `WS_EX_TRANSPARENT`) |
| **macOS** | `MacOsOcclusionDisabled` | `SeparateVisibleWindows` (`newWindow: true`) | `--disable-features=CalculateNativeWinOcclusion`, `--disable-backgrounding-occluded-windows`, `--disable-background-timer-throttling`, `--disable-renderer-backgrounding` | Singleton `vxc __browser-viewer` ([browser_hub_macos.rs](../src/browser_hub_macos.rs)): 60px AppKit docked 2-tier header bar (`libobjc` FFI, zero OS permissions); hides inactive accounts via `NSRunningApplication.hide()`, stacks active account's worker windows at identical docked bounds via CDP `Browser.setWindowBounds`, and raises the selected worker via `Target.activateTarget` |
| **Headless Server / Container** | `Headless` | `SingleWindowTabs` | `--headless=new` | N/A |

### Capture & Input Abstraction
- `SurfaceCapture` (`capture_rect`) and `SurfaceInput` (`move_mouse`, `mouse_button`, `click`, `key_event`, `key_tap`) define an OS-level pixel/input contract decoupled from CDP.
- **Linux default (`HumanPace::Os`)**: Because `Xvfb` is completely isolated from the host cursor, Linux defaults to `/pace os`, bringing the target window to front inside `Xvfb` (`Page.bringToFront` under `input_lock`) and injecting pointer moves/clicks via `XvfbDriver` (`XTEST`), falling back to CDP when `Xvfb` is unavailable.
- **Windows / macOS default (`HumanPace::High`)**: Defaults to CDP-based curved mouse, typing bursts, file-picker pause, and inter-turn cooldown so the user's physical cursor is untouched; opt-in `/pace os` / `--pace os` enables Win32 `SendInput` / CoreGraphics `CGEvent` for dedicated `vxc server` (`mstsc`) hosts.

---

## 4. Platform Hub Implementations

### Linux: `Xvfb` Window Stack + Pure X11 Bridge ([src/browser_x11.rs](../src/browser_x11.rs), [src/browser_bridge.rs](../src/browser_bridge.rs))
- `spawn_xvfb(width, height)` allocates a free display (`:99..=:299`) and runs `Xvfb` directly at exact viewport size (`1280×900`, 4.4 MiB) with `-nolisten tcp -noreset`.
- `apply_xvfb_chrome_env` preserves user locale, timezone, fonts, proxies, certs, and keyring while stripping host compositor/auth, focus/session tokens, and host IME variables so background `Xvfb` Chrome never steals terminal IME focus.
- `vxc __browser-viewer` uses pure `x11rb` core drawing, `XDamage` + `MIT-SHM` zero-copy frame blitting, `XTEST` input forwarding, `XFixes` bidirectional clipboard sync, and `XvfbDriver::list_open_windows` + `raise_window` for dynamic Row 2 worker tabs.

### Windows: Win32 Docked 2-Tier Header + Cloaked-Visible Stack ([src/browser_hub_win.rs](../src/browser_hub_win.rs))
- Pure `windows-sys` Win32/GDI 60px docked header bar (`W × 60`, zero external GUI crates) sharing the exact same dark theme palette, tab geometry (`hub_header_hit_test`), and shortcuts (`Ctrl+1..9`, `Alt+1..9`) as Linux.
- Avoids cross-process `SetParent` (`WS_CHILD`) so Chrome remains a genuine top-level window with native Direct3D GPU, native IME, native clipboard, and normal `outerWidth`/`innerWidth` geometry.
- Keeps only the active `[Account × Worker]` window uncloaked and docked directly beneath the header bar (bi-directional drag sync via `WM_MOVE` + `GetWindowRect`), while all inactive accounts and workers stay Win32-cloaked (`alpha=0`, hidden from Taskbar/Alt+Tab) and `visible` to JS.

### macOS: AppKit Docked 2-Tier Header + CDP Window Stack ([src/browser_hub_macos.rs](../src/browser_hub_macos.rs))
- Pure `libobjc` + `AppKit` FFI 60px docked header bar (zero external GUI crates, no Accessibility or Screen Recording permissions required).
- Hides inactive accounts via `NSRunningApplication.hide()` and discovers open worker windows of the active account via CDP (`list_cdp_windows`).
- Stacks all worker windows of the active account at identical docked coordinates directly below the header bar via `Browser.setWindowBounds` (converting AppKit bottom-left origin to CDP top-left origin) and raises the selected worker via `Target.activateTarget`, keeping covered workers `visible` via `--disable-features=CalculateNativeWinOcclusion`.

### Singleton Hub Coordination (All Desktop OSes)
- Uses `browser-hub-viewer.pid`, `browser-hub-focus.port`, and `browser-hub-stop` under `<VOLVOXCODE_HOME>` so `/account view` on any account focuses its tab in the single running Hub, and `/account hide` triggers graceful re-cloaking/hiding before exit.

---

## 5. External Browsing (`/browser` & Agent Tools)

`PublicBrowser` in [browser_host.rs](../src/browser_host.rs) isolates untrusted external web pages from provider accounts:
- Runs in a dedicated Chrome process with an ephemeral `0o700` temp profile, a local HTTP proxy (`browser_network.rs`), and WebRTC non-proxied UDP disabled.
- On GUI desktops (Linux, Windows, macOS), uses the same `browser_surface` strategy and registers a temporary `cdp-port-<port>.json` labeled `"browser"` so it appears as a Row 1 `[ browser ]` tab in the Hub.
- On `Drop`, closes Chrome, removes its temporary metadata (removing the `[ browser ]` tab), and cleans up any `Xvfb` / Hub helper safely.

---

## 6. Runtime State & Override

- **State files (`<VOLVOXCODE_HOME>`)**: `cdp-port-<port>.json` (`RunningCdpMeta` + `BrowserSurfaceMeta`), `browser-hub-viewer.pid`, `browser-hub-focus.port`, `browser-hub-stop`.
- **Override**: `VOLVOXCODE_BROWSER_WEBGL=off` (disables `--ignore-gpu-blocklist` / `llvmpipe` on Linux `Xvfb` if needed).

---

## 7. Code Map

| File | Role |
|---|---|
| [src/browser_surface.rs](../src/browser_surface.rs) | Cross-platform `SurfaceKind`, `TargetWindowPolicy`, `BrowserSurfaceMeta`, shared 2-tier Hub layout/hit-test/coordination API, `SurfaceCapture`/`SurfaceInput` traits, Windows Win32 cloaking helpers, macOS AppKit hide/show |
| [src/browser_x11.rs](../src/browser_x11.rs) | Linux `Xvfb` lifecycle, `apply_xvfb_chrome_env`, reusable `XvfbDriver` (`MIT-SHM` + `XTEST` + `list_open_windows` + `raise_window`), `ShmBuffer`, clipboard helpers |
| [src/browser_bridge.rs](../src/browser_bridge.rs) | Linux singleton 2-tier tabbed Browser Hub UI (`vxc __browser-viewer`) built on `XvfbDriver` |
| [src/browser_hub_win.rs](../src/browser_hub_win.rs) | Windows singleton 2-tier docked Browser Hub UI (`vxc __browser-viewer`) built on Win32/GDI + cloaking |
| [src/browser_hub_macos.rs](../src/browser_hub_macos.rs) | macOS singleton 2-tier docked Browser Hub UI (`vxc __browser-viewer`) built on AppKit FFI + CDP window stacking |
| [src/browser_host.rs](../src/browser_host.rs) | Chrome launch/shutdown, `PublicBrowser`, CDP client (`list_cdp_windows`, `cdp_set_window_bounds`, `cdp_focus_target`), `create_tab`, `set_browser_window_visible` |
| [src/tab_pool.rs](../src/tab_pool.rs) | Per-account 2-tier `Master` + `Worker` scheduling and preemption |
| [src/account.rs](../src/account.rs) | Account browser mode toggling (`try_set_browser_mode_in_place`, `set_browser_mode`, `login`) |
