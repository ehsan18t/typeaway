# Typeaway — Spec

> Draft v4 · 2026-12-04 · Facts, model IDs and versions were checked against official docs on this
> date (sources at the end).
>
> A small tray app for Windows and Linux. Hold a key and speak. A remote speech API turns it into
> text, and the text is pasted where your cursor is.

---

## 1. Rules

1. **No local models.** All speech recognition and translation happen through remote APIs. Nothing
   ships or runs model weights.
2. **Bring your own key.** Users add their own API keys and pick the provider and model. Gemini
   (Google AI Studio) is the first and default provider. Others can be added later without
   touching the rest of the app.
3. **No silent failures.** Every failure (no key, bad key, rate limit, network, microphone, paste)
   shows a clear message. A failed dictation is never lost: its recording is kept in History (when
   History saves recordings) so the user can retry it.
4. **Privacy.** Keys live only in the OS credential store. Transcripts and recordings are written
   only to the local history folder, as History settings allow: "Save transcripts" (default on),
   "Save recordings" (never / only when transcription fails (default) / always), kept 30 days by
   default, clearable. Removing an entry deletes its recording. No telemetry. Logs never contain
   keys, audio or transcripts.
5. **Free-tier honesty.** Under Google's current terms (effective 2026-03-23), content sent on the
   unpaid tier is used by Google to improve its products. Paid use (a project with active
   billing) is not. The user marks each key as free or paid when adding it. First run opens the
   app window on **Home** (showing the provider, model, free/paid tier badge, and an **Add API
   key** button), while Settings shows a warning banner at the top of the Speech service page
   whenever a key is marked free.
6. **Connected only while talking.** The WebSocket opens when a session starts and closes when it
   ends. Sessions are capped at 10 minutes, which is also the API's limit.
7. **Native UI only.** No WebView. The UI is drawn natively in Rust.

---

## 2. Scope

### Milestones
| # | What | Done when |
|---|------|-----------|
| M0 | **Spike** (1 week): GPUI tray app with overlay pill + global hotkey + paste on Windows, X11, GNOME Wayland, KDE Wayland | Each platform's hotkey, paste and overlay approach is confirmed or replaced |
| M1 | **MVP on Windows + Linux X11**: push-to-talk and toggle, Gemini live transcription, key storage, tray, overlay, errors, retry / paste-last | Usable every day on Windows and X11 |
| M2 | **Wayland**: CLI trigger first, then the GlobalShortcuts portal, plus Wayland paste tools | Works on current GNOME and KDE, with limits documented |
| M3 | **Translate-to-type + second provider** (OpenAI-compatible batch endpoint) | Both work end to end |
| M4 | **Ship**: installers, code signing, autostart, first-run setup | Installable release |

### Not doing
Local recognition, macOS (for now), mobile, file or meeting transcription, voice commands that
control the OS, playing translated audio, cloud sync, telemetry.

---

## 3. Framework Decision: GPUI + gpui-kit

**Choice: `gpui-kit` 0.12.0** (Apache-2.0, released 2026-11-30, about one release a week). It
brings in GPUI (Zed's GPU-rendered UI framework) and a full set of ready-made components. It's
used in production by Longbridge Pro.

Why it fits:
- **Native, GPU-drawn UI.** Direct3D 11 on Windows, Vulkan on Linux. Supports both X11 and
  Wayland, both on by default.
- **Settings screen comes mostly ready-made.** Input, Select/Combobox, Switch, Checkbox,
  RadioGroup, Slider, Tabs, Form/Field, Notification, plus `SettingSection` / `SettingsState`
  (added in 0.12). Includes light and dark themes and Lucide icons.
- **The overlay pill is covered by GPUI's own window kinds**, with no extra crates:
  - Windows: `WindowKind::PopUp` creates a topmost, frameless tool window (`WS_EX_TOPMOST |
    WS_EX_TOOLWINDOW`). With `focus: false` it is shown without activating.
  - X11: `PopUp` is an override-redirect notification window, so the window manager doesn't
    focus it.
  - Wayland: `WindowKind::LayerShell` with `Layer::Overlay` and
    `KeyboardInteractivity::None`. Built in, so no `gtk-layer-shell` needed. Works on compositors
    with layer-shell (KDE, Hyprland, Sway, niri). **GNOME has no layer-shell.**
  - `window_background: Transparent` for the rounded pill look.
- **Tray apps are supported:** `App::set_quit_mode(QuitMode::Explicit)` keeps the app running with
  no windows open.

What GPUI does *not* include, so we add small crates (§9): tray icon, global hotkeys, clipboard,
paste/keystrokes, autostart, single instance, notifications, key storage.

Things to know:
- **Pin the version.** `gpui-kit` pins an exact GPUI snapshot (`gpui-pre =0.3.15`). Don't add the
  crates.io `gpui` 0.2.2 crate; it's a different, older line. Add only `gpui-kit = "=0.12.0"` and
  upgrade on purpose.
- **Build requirements:** Rust 1.92+.
  - Windows: Visual Studio 2022 Build Tools (C++), the MSVC toolchain and CMake.
  - Linux: dev packages for fontconfig, wayland, xkbcommon-x11, x11-xcb, vulkan.
- **GPU requirement:**
  - Windows needs a Direct3D 11 GPU with compute-shader support.
  - Linux needs a working Vulkan driver.
  - No software-rendering fallback was found, so some VMs and very old machines won't run it.

Rejected: **Tauri** (WebView-based), **egui** (no plumbing, and its "don't take focus" option
doesn't work on Linux), **Slint / iced** (no advantage here over gpui-kit's components).

---

## 4. Gemini Models (verified)

| Use | Model ID | API | Notes |
|---|---|---|---|
| Dictation, text as you speak | `gemini-3.5-transcribe-live` | Live API, WebSocket (`BidiGenerateContent`, `v1beta`) | GA. Input: raw 16-bit PCM, 16 kHz, mono, little-endian (`audio/pcm;rate=16000`), sent in ~100 ms chunks. Interim text arrives in `interimInputTranscription`, final text in `inputTranscription`. Up to 10 minutes of streaming per session. |
| Dictation (default) | `gemini-3.5-transcribe` | `POST /v1beta/models/{model}:generateContent`, key in `x-goog-api-key` | Stable. The whole recording is sent as inline `audio/wav` once the user stops. Settings go in `generationConfig.audioTranscriptionConfig` (`mode`, `languageCodes`, `customVocabulary`), the same as the Live model's. 7 s of speech took about 5 s. |
| Dictation, other models | `gemini-3.5-flash-lite`, `gemini-3.6-flash`, `gemini-3.8-flash` | `generateContent` with a transcription prompt | Stable general models. Smart/verbatim, language and vocabulary go in the prompt, and `thinkingConfig.thinkingLevel` is set to their lowest level. Flash-Lite took about 4 s for the same 7 s clip, while the Flash models took 45-50 s even at their lowest level, so Settings labels them slow. |
| Translate-to-type | `gemini-4-live-translate` | Live API, WebSocket | Stable, released 2026-12-02. Speech-to-speech: it always produces translated audio. We turn on `outputAudioTranscription` and use only the text. Target language: `translationConfig.targetLanguageCode`. Source language is detected automatically. |

Features we get from the API instead of building them:
- **Cleanup:** `inputAudioTranscription.mode = "SMART"` removes filler words and false starts,
  handles self-corrections, and formats punctuation, numbers, dates and lists. The default is
  `VERBATIM`.
- **Custom vocabulary:** `customVocabulary`, up to 1,000 terms (best around 100).
- **Language:** `languageCodes` hint, or leave empty for auto-detect.
- **Push-to-talk:** turn off automatic voice detection and send `activityStart` / `activityEnd`
  on key down / key up.

Details that shape the design:
- In SMART mode, each `inputTranscription` message is the **whole session's text so far**, which
  can change as the model handles corrections. So we **show live text in the overlay and paste
  only once, when the session ends.**
- **End of turn (observed on Windows, M1):** `gemini-3.5-transcribe-live` never sends
  `turnComplete`. After `activityEnd` it sends the final `inputTranscription`, then
  `generationComplete` (not in VERBATIM mode on silence), then `voiceActivity: ACTIVITY_END`, which
  always came last. We finish on `ACTIVITY_END`. Waiting for `turnComplete` hangs until the server
  closes the session about 60 s later with "The operation was aborted."
- **SMART mode on silence** returns a chatbot-style reply ("I'm ready to help! …") as the final
  transcript, with no interim transcript before it. Real speech always produced interim text
  first, in both modes, so a final transcript only counts once interim text was heard.
- **Inline payload limit:** Gemini `generateContent` accepts up to 100 MB inline payloads, so a
  10-minute 16 kHz mono WAV (~19 MB, ~26 MB base64) fits inline without a separate file upload.
- Translate output includes audio we throw away but still pay for on the paid tier. Paid prices
  listed per minute: translate about $0.037, transcribe-live about $0.009. All five dictation
  models (and `gemini-4-live-translate`) are listed as free of charge on the free tier.

Desktop apps with the user's own key connect directly using that key. Ephemeral tokens are meant
for apps that hand a developer's key to clients, so we don't need them.

---

## 5. How It Works

### Modes
- **Hold to talk:** hold the hotkey, speak, release. Text is pasted.
- **Toggle:** press once to start, press again to stop.
- **Translate:** either of the above, using the translate model and target language.
- **Cancel:** `Esc` during a session discards it.

### Session flow
`Idle → Recording (mic open, streaming) → Finishing (wait for final text) → Pasting → Idle`.
Any failure goes to `Error`. The overlay shows the message, and the recording is kept in History
(when it saves recordings) for **Retry** there.

### Overlay, sounds, tray
- **Overlay:** a small pill at the bottom of the screen, shown only while the user speaks. Setting:
  Off, Status only ("Listening…"), or Live text (with a live model; otherwise like Status). While
  listening it shows a waveform of the microphone level, then the live text with an orange cursor
  (long text loses its start). Once speaking stops it says "Writing it out" with the icon's wave
  until the text is pasted. Errors and "Didn't catch anything" show in it either way: an orange
  dot, what happened, and quieter, what to do (a failed dictation with a saved recording says to
  click the tray icon to retry). It must never take focus, or the paste lands in the wrong place.
- **Sounds:** short start, stop and error sounds, on by default.
- **Tray:** the app icon. Left click opens the window; right click opens the app's own menu
  rising from the pointer, as Windows places one, drawn in its colours: Open Typeaway, Microphone › and Model › (hovering either opens
  its list beside the menu, always on its right (near the screen's edge the whole menu moves left to make room), the one in use ticked; a list longer than eight scrolls), a Free tier
  key switch, and Quit. The menu and its list share one transparent window, because a second
  window would take focus and close the first; a click on the empty part closes it. It closes when anything else is clicked
  or on Esc. The microphones are listed afresh as it opens. Windows' own menus can only be grey
  in the system font, so this replaces it there; Linux reports no tray clicks and keeps the
  system menu with the same items as submenus. While the newest dictation failed and its recording is saved, the icon's cursor becomes an
  orange dot and the tooltip says a dictation is waiting.

### App window
One window, created the first time it opens and then reused: closing or minimizing hides it in the
tray (GPUI keeps working for minimized windows and leaks memory for destroyed ones; see §11a).
Three screens, Home, History and Settings, switched by plain text tabs centred in the title bar,
the current one underlined in orange. The window
follows the controller's `Activity` global (idle, holding, toggled, writing, with the microphone
level).
- **Home** (opens first), centred: the icon's wave drawn large with its orange cursor (grey at
  rest; while recording it turns light, grows and settles with the voice, and the cursor blinks;
  while writing it pulses), "Hold [Ctrl] [Win] and talk" with keycaps that light up while held,
  a line on the toggle shortcut, then today's words, time spoken and typing saved (at 40 words a
  minute). Then a notice when the newest dictation failed (Retry, Dismiss), and Recent: the three
  latest dictations on hairline-separated rows, with View all. A footer line holds a microphone
  dropdown and a model dropdown on the left; on the right, a dot and a few words on what
  dictation is doing (Ready to dictate, Listening, Writing it out, Last dictation failed, Add an
  API key) and a Free tier switch.
- **First-run setup** replaces Home's content until it's done, and comes back whenever there's no
  key. Three steps with a progress bar: connect the key (a link to get a free one, the masked key
  field, and Check key, which asks the provider whether it takes the key without sending audio),
  meet the shortcut (lit keycaps, Change shortcut), and try it in a box on the page (Done, or
  Skip).
- **History:** search (Ctrl+F from anywhere in the window) and a ⋯ menu with Clear all
  dictations, then every kept dictation by day on hairline-separated rows. Clicking one copies it ("Copied"
  shows for a moment); long ones fold to two lines with Show all. Copy and Remove show on
  hover; a failed one keeps its Retry visible. With history off it says so, with a switch to
  turn it on. Usage totals are kept even with history off, as numbers only.
- **Settings:** a slim menu, General first (start with Windows, what shows while you talk;
  diagnostics), then Speech (provider, model, key, free tier with a one-line note on what it
  means; smart formatting, language, vocabulary), Input (shortcuts, microphone), History (keep
  dictations, save recordings, how long, open folder, clear). Rows sit on soft panels, without
  outlines or a search box. Still to add: paste method.
- **Theme:** always dark, `assets/theme.json` on top of gpui-kit's dark defaults, in the icon's
  colours: ink background, warm off-white text, and its orange-red only for the main action,
  focus, the text caret and errors.

---

## 6. Platform Notes

| | Windows | Linux X11 | Linux Wayland |
|---|---|---|---|
| Global hotkey (press + release) | `keytap`: an observe-only `WH_KEYBOARD_LL` hook on its own thread. Keys are never blocked, so none can get stuck, and modifier-only shortcuts like Ctrl+Win work. While a shortcut with Win fires, an unassigned key (0xE8, AutoHotkey's menu mask) is sent so releasing Win doesn't open the Start menu. The shortcut also reaches the focused app. | `keytap` reads `/dev/input` (evdev), so X11 and Wayland behave the same. Needs read access to keyboard devices: a udev `uaccess` rule in the package (M4), or the `input` group. Without it Settings shows keytap's error. Flatpak can't see `/dev/input`; it would need the GlobalShortcuts portal. Whether GNOME/KDE open their overview on Super release is still to check. | same as X11 |
| Paste | Clipboard (`arboard`) + `Ctrl+V` via `enigo` | Same, with a `Shift+Insert` option for terminals | Clipboard + paste key via the first tool that works: `wtype` → `dotool` → `ydotool`; then `enigo`'s experimental libei backend; else leave the text on the clipboard and notify. |
| Clipboard | `arboard` | `arboard` | `arboard` with `wayland-data-control`. It needs the compositor's data-control protocol, which **GNOME/Mutter doesn't provide** as far as we could find. Check in M0. |
| Overlay | `WindowKind::PopUp`, `focus: false`, transparent | `WindowKind::PopUp` (override-redirect) | `WindowKind::LayerShell` (Overlay layer, no keyboard) on KDE/wlroots. **GNOME: overlay off**; tray icon and sounds still show state. |
| Tray | `tray-icon`, created on GPUI's main thread | `tray-icon` with `ksni` feature (D-Bus on its own thread; no GTK needed) | same as X11 (GNOME needs the AppIndicator extension to show tray icons) |
| Known limits | Can't paste into apps running as administrator, and hotkeys don't fire while one is focused. Detect this and say so. | — | Paste tools may need installing and setup (e.g. the `ydotool` service). Document per desktop. |

---

## 7. Paste Rules

1. **Paste, don't type,** by default. It's fast and doesn't depend on the keyboard layout. "Type
   it out" via `enigo` is an option for apps that block paste.
2. **Wait for keys to be released** before sending the paste key. Otherwise a held Ctrl or Alt
   turns it into a different shortcut.
3. **Check focus.** If the active window changed since the session started, don't paste. Leave
   the text on the clipboard and say "Window changed — text copied".
4. **Restore the clipboard** after a short, configurable delay. Restoring too early makes some
   apps paste the old content.

---

## 8. Errors

| Error | User sees | What they can do |
|---|---|---|
| Can't watch the keyboard (Linux without input access) | "Can't watch the keyboard: …" | Add the udev rule or join the `input` group |
| No key | "Add an API key" | Open settings |
| Key rejected (401/403) | "Key rejected by Gemini" | Test / replace key |
| Rate limited / quota (429) | "Rate limited — try again in N s" or "Quota used up" | Retry later, or switch key |
| Network | "Can't reach Gemini" | Retry |
| Session hit 10 min | "Session limit reached" | Text so far is pasted |
| Microphone | "Microphone unavailable: reason" | Pick another device |
| Nothing heard | "Didn't catch anything" | — |
| Can't paste (admin window, no tool) | "Couldn't paste here — text copied" | Paste manually |
| Window changed | "Window changed — text copied" | Paste manually |

History persists transcripts and recordings to disk per History settings (§1, §5); a failed
dictation is retried from there.

---

## 9. Stack

| Area | Crate | Version (`Cargo.toml`) |
|---|---|---|
| UI + components | `gpui-kit` (brings GPUI `gpui-pre =0.3.15`) | `=0.12.0` (pin exactly) |
| Tray | `tray-icon` (`default-features = false`; `ksni` on Linux) | `0.28` |
| Global hotkeys | `keytap` (`default-features = false`, `serde` feature) | `0.4` |
| Global hotkeys (Wayland, M2) | `ashpd` (GlobalShortcuts portal) | planned (not yet in `Cargo.toml`) |
| Single instance | `interprocess` (`default-features = false`; CLI trigger in M2) | `2.4` |
| Clipboard | `arboard` (`default-features = false`; `wayland-data-control` on Linux) | `3.7` |
| Paste / typing | `enigo` | `0.6` |
| Linux active window & modifiers | `x11rb` | `0.13` |
| Windows Win32 APIs | `windows` (DWM, focus/elevation, keyboard, window show/hide) | `0.62` |
| Autostart | `auto-launch` | `0.6` |
| Notifications | `notify-rust` | planned (not yet in `Cargo.toml`) |
| Keys | `keyring-core` + `windows-native-keyring-store` / `dbus-secret-service-keyring-store` | `1` |
| Async runtime (network) | `tokio` | `1` |
| WebSocket | `tokio-tungstenite` (`rustls-tls-webpki-roots`) + `futures-util` | `0.30` / `0.3` |
| HTTP (batch transcription) | `reqwest` (`rustls-no-provider`, `json`), sharing `rustls` (`ring`) installed in `main` | `0.13` / `0.23` |
| Payload encoding | `base64` | `0.22` |
| Channels between threads | `tokio::sync::mpsc` (works from any thread, awaited by GPUI) | — |
| Microphone | `cpal` | `0.18` |
| Resample to 16 kHz | `rubato` | `5` |
| Sounds | `rodio` | planned (not yet in `Cargo.toml`) |
| Settings file | `serde` + `toml` + `directories` | `1` / `1` / `6` |
| History file, local dates | `serde_json` + `jiff` (`serde` feature) | `1` / `1.1` |
| Errors | `thiserror` + `anyhow` (binary edge) | `2` / `1` |
| Tray icon PNG | `image` (`png` only) | `0.25` |
| Exe icon | `embed-resource` (build dependency) | `3` |
| Native window handle (hide/show) | `raw-window-handle` | `0.6` |
| Logging | `tracing` + `tracing-subscriber` | `0.1` / `0.3` |

Notes:
- `keyring` 4.x now tells apps to use `keyring-core` plus a store crate per platform. If no Secret
  Service is running on Linux, show setup instructions. Never fall back to storing keys in
  plain text.
- `tray-icon` defaults to the GTK/AppIndicator backend on Linux. Turn that off and use `ksni` so we
  don't need a GTK event loop next to GPUI.
- If you already have a tray crate you like from your other apps, it can replace `tray-icon`.
  The only requirement is that it doesn't need its own GTK loop on Linux.

### Threads
```
main thread    GPUI (settings window, pill) + tray-icon + session controller
tokio thread   Gemini WebSocket, HTTP (one worker)
keytap thread  keyboard hook; a small thread turns its events into hold/toggle/cancel inputs
cpal thread    mic callback → downmix → rubato → 100 ms PCM chunks over an unbounded mpsc channel
short threads  paste (waits for modifier release, then restores the clipboard)
```
The session controller owns all state and lives on the GPUI thread; hotkey, tray and network events
reach it over one mpsc channel. The UI only renders state and sends events back. So hotkeys and pasting keep working when no window is open.

### Rough layout
```
src/
  main.rs        startup
  app.rs         session controller: hotkey, tray and network events → actions
  session.rs     state machine (pure, unit-tested)
  audio.rs       cpal → rubato → 16 kHz PCM
  provider.rs    Provider trait, the list of providers, audio kept for Retry
  provider/
    gemini.rs    Gemini Live API and generateContent client
  hotkeys.rs     shortcuts, matching and recording over a keytap keyboard tap
  tray.rs        tray menu
  paste.rs       clipboard + paste
  keys.rs        keyring-core store and ApiKey
  config.rs      serde + toml settings file
  pill.rs        overlay window
  history.rs     history folder: dictations, WAV recordings, usage totals
  autostart.rs   start with the OS session (auto-launch)
  instance.rs    one running copy; a second launch opens the first copy's window
  os_window.rs   hide/show native windows (per-platform modules)
  ui.rs          app window: screens, title bar, theme
  ui/
    home.rs      dashboard
    history.rs   history screen and entry rows
    settings.rs  settings pages and the shortcut recorder
```
Each provider implements one trait: id, name, key hint, model list, and `transcribe`, which takes
an audio stream and returns the final text. `provider::ALL` lists them, and Settings, keys (one
keychain entry per provider id) and the controller all work from that list. So the M3
OpenAI-compatible provider is a new module plus one line in `ALL`, and a new model is one line in
its provider's list.

---

## 10. Testing

- **Unit:** session state machine, audio conversion, error mapping.
- **Gemini client:** a local fake WebSocket server replaying recorded messages, including errors and
  the 10-minute cutoff. Real-key tests run only on demand.
- **Paste:** a tiny test app that records what it receives, used on Windows and X11. A manual
  checklist for GNOME, KDE and Hyprland.
- **Measure in M0:** hotkey-release-to-paste time, idle RAM, binary size. Set budgets from the
  numbers.

---

## 11. M0 Results

### Windows 11 (2026-12-04) — passed
- `global-hotkey` and `tray-icon` created on GPUI's main thread both work. GPUI's message loop
  delivers their events, so no extra thread is needed.
- Pill (`WindowKind::PopUp`, `focus: false`, transparent) appears on top without taking focus. The
  paste landed in Notepad while the pill was still on screen.
- Paste flow (wait for modifiers → clipboard → `Ctrl+V` → restore) works. Release to done: 325 ms,
  of which 300 ms is the restore delay; the text appears almost immediately.
- `QuitMode::Explicit` keeps the app alive with no windows; a startup failure quits cleanly.
- **Hotkey conflicts are real:** `Ctrl+Alt+Space` was already registered by another app on the test
  machine. Registration failure must be shown to the user with a way to pick another hotkey.
- Idle memory (debug build): ~53 MB with no windows; ~73 MB after the pill has been shown once.
- Memory (release build, 2026-12-05): 47 MB working set idle; the window adds about 20 MB that
  GPUI keeps while it's hidden (it can't free a window's graphics memory short of destroying it,
  which leaks more). So the app hands idle pages back to Windows (`EmptyWorkingSet`) when the
  window closes, and 30 s after starting in the tray or after a dictation; idle, it then shows a few MB in Task Manager.
  Repeated opening, the tray menu, the live pill and the microphone kept memory flat.
- Debug builds log `0x887A002D` (DirectX debug layer not installed). Harmless.

### Still to run
Linux X11, KDE Wayland, GNOME Wayland.

## 11a. M1 Status

### Windows 11 (2026-12-04) — dictation works end to end
Hold-to-talk and toggle stream live text into the pill and paste the final text into Notepad.
Found while getting there:
- `tokio-tungstenite` 0.30 enables rustls without a crypto backend, and rustls panics on first
  connect. Fixed by depending on `rustls` with only the `ring` feature.
- The transcribe model never sends `turnComplete`, and SMART mode answers silence with chatbot
  text. See §4 for how each is handled.
- gpui-kit icons render blank unless the app registers `gpui_kit::assets::Assets`.
- GPUI logs "RefCell already borrowed" and "Invalid window handle" around opening and closing the
  pill. Harmless so far.

Added after the first working build: masked key field, microphone picker, focus check before
paste, free-tier banner in Settings.

UI pass: the app uses the always-dark `assets/theme.json` theme, draws its own title bar, and
organizes Settings into six pages (General, Speech service, Dictation, Microphone, Shortcuts,
History) with outlined cards. Shortcuts show as keycaps. Text fields sit under their label,
because the stock side-by-side layout pushes a field past the card edge once the description wraps.
The pill shows a pulsing dot while listening, a spinner while transcribing and a warning icon on
messages, and long live text loses its start rather than its newest words.

App window (replaces the Settings dialog): Home and History are standalone screens (centered
scrollable column), while Settings opens its own gpui-kit Settings sidebar with a back button to
Home. The app has an icon (`assets/icon.svg`, a waveform turning into a text cursor), compiled
into the exe as resource 1, which GPUI uses for every window, and decoded for the tray. Hotkeys
now pause only while a shortcut field is recording, not whenever the window is focused.

Window lifecycle, measured on Windows 11 (debug build):
- Destroying and reopening the app window leaked 17–24 MB of private memory per open. Hiding it
  (`SW_HIDE`) and showing the same window kept memory flat over repeated opens. The pill is
  reused the same way.
- GPUI's vsync thread checks every window on every refresh. Idle CPU: 0.3% with the window
  hidden or never opened, about 1.4% visible, 2.3% minimized. So minimizing hides to the tray.
  Hide only on minimize, not on every "hidden" report: switching virtual desktops cloaks
  windows, and GPUI reports that as hidden too.
- Show and hide go through `ShowWindowAsync`. A synchronous `ShowWindow` runs the window's message
  handler while GPUI holds the app, and GPUI then drops those messages and frames ("RefCell
  already borrowed" in the log).
- Windows 11 draws a rounded outline, a shadow and a square backdrop around every window, which
  showed around the pill's own rounded shape. The pill turns off that frame drawing
  (`DWMWA_NCRENDERING_POLICY`).

### Still to run
Linux X11.

## 12. Open Risks

| Risk | Plan |
|---|---|
| Clicking the pill on Windows might activate it (we found `SW_SHOWNOACTIVATE`, not `WS_EX_NOACTIVATE`) | Make the pill click-free (no buttons); errors go to tray + notification |
| GNOME Wayland: no layer-shell, no data-control clipboard | Overlay off; check clipboard; XWayland fallback |
| GPU requirement (D3D11 / Vulkan, no software fallback) | Document; check on a VM |
| gpui-kit releases weekly and GPUI's API is still changing | Pin exact version; upgrade on purpose |
| Unsigned Windows builds that register hotkeys and send keystrokes get flagged by antivirus | Code signing in M4 |
| Free-tier rate limits for the Live models aren't published per model | Handle 429 cleanly; show the message |

---

## Sources

- Gemini 3.5 Transcribe model page: https://ai.google.dev/gemini-api/docs/models/gemini-3.5-transcribe
- Live transcription guide: https://ai.google.dev/gemini-api/docs/live-api/live-transcribe
- Transcribe guide: https://aistudio.google.com/docs/transcribe
- Gemini 4 Live Translate: https://aistudio.google.com/docs/models/gemini-4-live-translate
- Live translate guide: https://aistudio.google.com/docs/live-api/live-translate
- Live API session management: https://ai.google.dev/gemini-api/docs/live-api/session-management
- Ephemeral tokens: https://aistudio.google.com/docs/live-api/ephemeral-tokens
- Gemini API changelog: https://ai.google.dev/gemini-api/docs/changelog
- Gemini API terms (effective 2026-03-23): https://ai.google.dev/gemini-api/terms
- gpui-kit: https://github.com/longbridge/gpui-kit · https://docs.rs/crate/gpui-kit/latest
- GPUI snapshot used by gpui-kit (WindowKind, layer_shell, QuitMode): https://docs.rs/gpui-pre/0.3.15/gpui/
- global-hotkey (Linux X11 only; threading rules): https://docs.rs/global-hotkey/latest/global_hotkey/
- tray-icon (ksni backend): https://docs.rs/tray-icon/latest/tray_icon/
- arboard features: https://docs.rs/crate/arboard/latest/features
- enigo (libei / Wayland experimental): https://docs.rs/crate/enigo/latest
- keyring-core: https://docs.rs/crate/keyring-core/latest
- Handy (reference app, paste and Wayland lessons): https://github.com/cjpais/Handy
- GNOME 48 developer notes (global shortcuts): https://release.gnome.org/48/developers/index.html
- Mutter data-control issue: https://gitlab.gnome.org/GNOME/mutter/-/issues/524
