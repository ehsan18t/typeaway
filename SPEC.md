# Typeaway — Spec

> Draft v5 · 2026-12-05 · Facts, model IDs and versions were checked against official docs on this
> date (sources at the end).
>
> A small tray app for Windows and Linux. Hold a key to dictate at your cursor, or toggle live
> captions to follow system audio in real time.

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
5. **Connected only while active.** The WebSocket opens when dictation or live captions start and
   closes when they stop. Dictation sessions are capped at 10 minutes (the API's per-connection
   limit). Live captions roll over cleanly across the 10-minute WebSocket boundary and are bounded
   by a configurable max session duration (default 1 hour) and auto-stop after continuous silence
   (default 5 minutes).
6. **Native UI only.** No WebView. The UI is drawn natively in Rust.

---

## 2. Scope

### Milestones
| # | What | Done when |
|---|------|-----------|
| M0 | **Spike** (1 week): GPUI tray app with overlay pill + global hotkey + paste on Windows, X11, GNOME Wayland, KDE Wayland | Each platform's hotkey, paste and overlay approach is confirmed or replaced |
| M1 | **MVP on Windows + Linux X11**: push-to-talk and toggle, Gemini live transcription, key storage, tray, overlay, errors, retry / paste-last | Usable every day on Windows and X11 |
| M1b | **Live captions (Windows)**: WASAPI system audio loopback, auto-VAD streaming & live translation with sequential WebSocket rollover, spacious 3–4 line draggable caption overlay, max duration & silence guardrails, saved transcript | Live subtitles work continuously across multi-hour meetings on Windows |
| M2 | **Linux & Wayland**: X11 verification, Wayland GlobalShortcuts portal & paste tools, Linux PipeWire sink-monitor loopback (implemented; keeps microphones on ALSA and restores `Ctrl+Alt+K`), plain PulseAudio loopback (open item) | Works on current GNOME and KDE, with limits documented |
| M3 | **Translate-to-type + second provider** (OpenAI-compatible batch endpoint) | Both work end to end |
| M4 | **Ship**: installers, code signing, autostart, first-run setup | Installable release |

### Not doing
Local recognition, macOS (for now), mobile, pre-recorded file transcription, speaker diarization,
voice commands that control the OS, playing translated audio, cloud sync, telemetry.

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
- **Build requirements:** Rust 1.95+.
  - Windows: Visual Studio 2022 Build Tools (C++), the MSVC toolchain and CMake.
  - Linux: dev packages for ALSA, PipeWire (`libpipewire-0.3-dev`), `libclang-dev` (for `pipewire-sys` bindings), D-Bus, fontconfig, wayland, xkbcommon-x11, x11-xcb, vulkan. At runtime the binary needs the PipeWire client library (`libpipewire-0.3-0`), even when only dictation is used.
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
| Dictation (default) & live captions | `gemini-3.5-transcribe-live` | Live API, WebSocket (`BidiGenerateContent`, `v1beta`) | GA. Input: raw 16-bit PCM, 16 kHz, mono, little-endian (`audio/pcm;rate=16000`), sent in ~100 ms chunks. Interim text arrives in `interimInputTranscription`, final text in `inputTranscription`. Up to 10 minutes of streaming per WebSocket connection (server sends `GoAway` ~60 s before closing). |
| Dictation (batch & Retry) | `gemini-3.5-transcribe` | `POST /v1beta/models/{model}:generateContent`, key in `x-goog-api-key` | Stable. The whole recording is sent as inline `audio/wav` once the user stops. Settings go in `generationConfig.audioTranscriptionConfig` (`mode`, `languageCodes`, `customVocabulary`), the same as the Live model's. 7 s of speech took about 5 s. |
| Dictation, other models | `gemini-3.5-flash-lite`, `gemini-3.6-flash`, `gemini-3.8-flash`, `gemini-4-hydrogen` | `generateContent` with a transcription prompt | Stable general models. Smart/verbatim/custom formatting, language and vocabulary go in the prompt, and `thinkingConfig.thinkingLevel` is set to their lowest supported level (`minimal` for Flash-Lite / 3.6 Flash, `low` for 3.8 Flash / 4 Hydrogen). Flash-Lite took about 4 s for the same 7 s clip, while the Flash models took 45-50 s even at their lowest level, so Settings labels them slow. |
| Translate-to-type & translated live captions | `gemini-4-live-translate` | Live API, WebSocket | Stable, released 2026-12-02. Speech-to-speech across 70+ languages (including Arabic, Bengali, English) with automatic source detection and code-switching support. Config goes in `setup.generationConfig.translationConfig` (`targetLanguageCode`, `echoTargetLanguage: true`) alongside `outputAudioTranscription: {}`. `outputTranscription` arrives as incremental text chunks (we discard `modelTurn` audio). |

Features we get from the API instead of building them:
- **Cleanup:** Dictation Smart Correction supports **Off** (`VERBATIM`), **Auto** (`SMART` on
  dedicated transcribe models, or the immutable built-in rewrite/grammar/list rules on general batch
  models — unaffected by any Custom edits), and **Custom** (editable copy seeded from the built-in
  rules: dedicated transcribe models run in `VERBATIM` followed by a second text-only
  `gemini-3.5-flash-lite` request with `systemInstruction` guardrails — using Flash-Lite's own
  per-model quota and keeping the verbatim text with a pill notice if that pass fails; general
  batch models apply the custom rules directly in their single prompt).
- **Custom vocabulary:** `customVocabulary`, up to 1,000 terms (best around 100).
- **Languages:** `languageCodes` accepts one or more BCP-47 codes (e.g. `["bn-BD", "en-US"]` for
  mixed-language / code-switching speech), or empty (`[]`) for automatic detection across 85+
  languages. Settings uses `gpui-kit`'s searchable multi-select `Combobox` with an explicit
  **Auto-detect** option at the top (default; selecting any language deselects Auto-detect, and
  clicking Auto-detect or clearing all languages restores Auto-detect). Every Settings select box
  is that searchable `Combobox`; a list opens without the last search. The two language pickers
  show the last five languages picked under **Recent** (starting with the ones already picked),
  above **All languages**.
- **Push-to-talk:** turn off automatic voice detection and send `activityStart` / `activityEnd`
  on key down / key up.
- **Continuous live captions:** leave server-side automatic voice activity detection (VAD) enabled
  so the model filters silence and commits finalized utterances whenever a speaker pauses.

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
  transcript, with no interim transcript before it. However, short real dictations (≤ ~1.4 s) can
  also finish before Gemini sends its first interim text, so a SMART final transcript is accepted
  whenever **either** interim text arrived **or** the recording contains speech (`audio::has_speech`,
  at least ~200 ms that is both above level 0.08, about -46 dBFS, and 0.10, about 5 dB, above the
  recording's background, its quietest tenth of 100 ms windows). Measuring against the
  recording's own floor keeps a fan from counting as speech: with simulated fan noise mixed into
  real quiet-laptop-mic dictations, a fixed 0.08 counted every silent hold as speech from a
  -45 dBFS fan up, while floor + 0.10 counted none. The floor is the quietest tenth rather than the
  single quietest window because one 100 ms dropout to silence (Bluetooth, noise suppression)
  made a minimum-based floor count every silent hold under a fan as speech again; the tenth-based
  floor still counted none, and found 96% of speech with no fan, 87–93% under a -45 dBFS fan and
  71–76% under a -42 dBFS one. An empty result is kept as "Didn't catch anything" with Retry
  whenever the check found speech, or the hold lasted a second or more and History will save its
  recording, so speech the check misses is never lost; silent taps, and silent holds whose
  recording wouldn't be kept, are dropped. Retrying a saved recording always uses the batch
  transcribe model, which needs neither check. Live captions in SMART mode use per-utterance
  evidence instead of the relative-level floor check: a final is accepted when its utterance had a
  nonempty interim, an explicit `ACTIVITY_START`, or at least 200 ms of pre-gain audible input
  since the previous final or `ACTIVITY_END`, carrying that evidence for a 2 s window after
  `ACTIVITY_END` so delayed finals survive (including past `ACTIVITY_END` during stop/rollover
  drain) and resetting evidence at rollover so earlier speech never authorizes a silence reply.
- **Inline payload limit:** Gemini `generateContent` accepts up to 100 MB inline payloads, so a
  10-minute 16 kHz mono WAV (~19 MB, ~26 MB base64) fits inline without a separate file upload.
- **Sequential WebSocket rollover (>10 min live captions):** `gemini-3.5-transcribe-live` caps each
  WebSocket at 10 minutes and sends `GoAway` ~60 s before closing. Rather than keeping two live
  sockets open at once, `provider/gemini/captions.rs` uses a 9-minute rollover constant (plus
  `GoAway`) with a hard
  deadline reserving ~2 s for drain (`min(now + 30 s, go_away_deadline - 2 s)`): wait for the next
  natural boundary (`ACTIVITY_END` for transcribe, `turnComplete`/`generationComplete` or ~700 ms
  silence for translate) or until that hard deadline hits, send `audioStreamEnd: true`, drain final
  text for ~1 s, buffer only chunks arriving *after* `audioStreamEnd` (so nothing is captioned
  twice), close the socket, and open a fresh socket replaying that buffer. On unexpected transient
  drops, commit the last non-empty interim text so half-finished sentences aren't lost, then buffer
  chunks arriving during backoff/reconnect (capped at ~10 s; show a notice if audio had to be
  skipped so failures are never silent). Permanent `1008` policy rejections fail fast instead of
  looping. Keeps max concurrent Live sessions at 2 even while dictating during captions.
- **Idle close (observed on Windows, M1b):** Gemini closes a Live session two minutes after its
  last audio with `1008` "Session closed due to client inactivity". WASAPI loopback sends nothing
  while nothing plays, so a quiet stretch in a meeting triggers it. That close maps to
  `Error::Idle`, not a rejection: captions keep their text, wait for the next sound, and reconnect
  then, with no notice and no traffic in between. The 5-minute silence auto-stop still applies.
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
- **Live captions:** tap a dedicated toggle hotkey (default `Ctrl+Alt+K`, optional & configurable;
  left unset on upgrade if it collides with existing dictation shortcuts) to capture system audio
  and display rolling live subtitles on screen without pasting. Tap again to stop.
- **Cancel:** `Esc` during a dictation session discards it.

### Live captions
- **Audio source & leveling:** system output loopback via WASAPI on Windows and PipeWire sink
  monitors on Linux (while keeping Linux microphones explicitly on ALSA so existing ALSA mic IDs
  and routing stay unchanged; plain PulseAudio capture remains an open M2 item, and Linux shows an
  actionable warning when PipeWire isn't running). **Settings → Captions → Audio output** defaults
  to **Follow system default** (following route changes via `StreamInvalidated`) or pins a specific
  output device by CPAL ID; if a pinned device disappears (at startup or mid-session), capture
  pauses without ending the session or timers, temporarily suspends click-through, and offers
  **Retry** and **Use default output** while monotonic recorder generations ignore stale events.
  Before i16 quantization, 16 kHz mono system audio passes through a loudness leveler (−20 dBFS
  target, −12 to +30 dB gain, 100 ms attack / 1.5 s release, 0.9 soft peak limiter; starting
  values pending calibration). The first block above the −60 dBFS gate sets the gain directly;
  below the gate the gain estimate is held and applied gain eases back to unity over ~200 ms, then
  returns within one block when sound resumes, so neither a session's opening nor the first words
  after a pause stay quiet. Each chunk's pre-gain RMS in dBFS (padding reads as silence) drives
  inactivity timeouts and device-named overlay statuses: `Waiting for audio on <device>` after 5 s
  at or below −80 dBFS; `Audio on <device> is quiet` after 5 s with nothing at or above −50 dBFS
  (the quietest level the leveler fully raises); `Hearing audio, waiting for captions` after 10 s
  of audio at or above −50 dBFS whose loud chunks are never more than 2 s apart. New caption text
  clears a status and restarts its clock. Real-vs-padded frame counts go to session-end debug
  telemetry only. When loopback
  callbacks pause during silence, up to ~1.5 s of zero frames flush through `Converter` at 100 ms
  intervals so buffered tail samples drain and server-side VAD commits the final utterance.
- **Model & translation:**
  - **Original language (default, `Translate to = Off`):** always uses `gemini-3.5-transcribe-live`
    in `SMART` mode with automatic VAD, automatic language detection (`languageCodes: []`), and
    vocabulary, independent of dictation's model and language hints.
  - **Translate to [language]:** searchable single-select `Combobox` (`Off` plus Gemini Live
    Translate's distinct 70+ target languages). When a target language is chosen, live captions use
    the selected **Translation model** (`responseModalities: ["AUDIO"]`,
    `generationConfig.translationConfig` with `echoTargetLanguage: true`, and
    `outputAudioTranscription: {}`; returned audio is discarded) so mixed-language meetings (e.g.
    Arabic + Bengali + English) stream cleanly in one target language.
  - **Translation model:** selectable dropdown backed by the provider's translation model list so
    future translation models can be added with one entry. Currently ships with **Gemini 4 Live
    Translate** (`gemini-4-live-translate`) as the default and sole option.
- **Caption overlay:** a dedicated, reusable floating window (kept hidden when off, like the pill,
  so GPUI doesn't leak memory):
  - Compact and readable: `480–640 px` wide (`50%` of display width, clamped), `108 px` tall
    (2–3 wrapped lines at `14 px` text), positioned bottom-center at the same `48 px` bottom
    offset as the dictation pill so it stays unobtrusive.
  - Finalized lines appear in the active theme's foreground colour above the softer in-progress
    live line with the accent caret, anchored to the bottom so older lines scroll upward smoothly
    (clearing interim on each finalization so finished text never renders twice).
  - A slim status strip shows the live waveform/dot, optional translation target badge, elapsed/max
    timer (e.g. `24:10 / 1h`), a quiet stop-shortcut hint, and a clickable `×` stop button kept out
    of the drag region.
  - Opens without stealing focus (`SW_SHOWNOACTIVATE` + `WS_EX_NOACTIVATE` / `MA_NOACTIVATE` on
    Windows) and uses GPUI's native `WindowControlArea::Drag` (`HTCAPTION`) so Windows handles
    multi-monitor and mixed-DPI dragging natively; `observe_window_bounds` persists the physical
    position and size (clamped to the nearest connected monitor's work area on restore).
  - **Resizable** from any edge or corner, down to `320 × 76 px`. GPUI resizes only titled
    windows, so a window subclass answers `WM_NCHITTEST` with the edge codes in an 8 px band and
    hands presses and cursors there to `DefWindowProc`, which runs Windows' native resize loop.
    Up to 2,000 characters of the tail are rendered, enough to fill a large window.
  - **Click-through:** a pointer-off button in the header, or the tray menu's **Click-through
    captions** switch, lets clicks pass to the app underneath (`WS_EX_LAYERED` +
    `WS_EX_TRANSPARENT`, fully opaque). The background fades to 60% and the border to 40% so the
    app shows through, while the text keeps full strength. The window's own buttons give way to a
    muted pointer-off icon; the tray switch turns it back off. The choice is remembered.
- **Coexistence with dictation:** live captions run in their own independent state/controller
  separate from dictation, so holding `Ctrl+Win` to dictate a chat reply still works while captions
  are running (when the caption box overlaps bottom-center, the dictation pill repositions cleanly
  above it). `Esc` only cancels an active dictation and never stops live captions.
- **Transcript saving:** when stopped (including on Quit or fatal error), any non-empty session
  transcript is saved in History with `kind = Captions` (when History is enabled) so it can be
  searched and copied. `Captions` entries carry a quiet `Captions` label in History, are **excluded
  from Home's Recent list, failed-dictation retry banner, and dictation scoreboard**, and never
  save audio recordings.
- **Setting changes while running:** changing the provider, **Translate to**, or (while
  translating) the **Translation model** restarts live captions immediately in the new mode while
  preserving the current session's transcript and elapsed timer. Changes to **Languages**,
  **Vocabulary**, or the API key apply at the next session (clearing the API key stops captions
  immediately).
- **Ordered stop, quit, and mode-switch drain:** stopping, quitting, or restarting for a mode
  switch drops the loopback `Recorder` first (flushing residual PCM into the channel and closing
  it), lets the stream task consume remaining PCM, send `audioStreamEnd: true`, and drain the final
  server response (~1 s timeout), and commits/saves (or carries forward) that final text before
  quitting or starting the replacement session.
- **Guardrails (Settings):**
  - **Max session duration:** `30 min`, `1 hour` (default), `2 hours`, or `4 hours`. Shows a
    1-minute warning before stopping cleanly and closing the WebSocket.
  - **Auto-stop after silence:** `5 min` (default), `15 min`, or `Off`, tracked by **wall-clock
    time** since the last real pre-gain audible audio (`>= -47.5 dBFS`) or genuinely new nonempty
    caption text (ignoring repeated cumulative text, cleared interims, rollover archiving, and
    inserted silence padding).
  - **Platform availability:** live captions are enabled on both Windows (WASAPI loopback) and
    Linux (PipeWire sink monitors, keeping microphones on ALSA). The Linux binary links
    `libpipewire-0.3` dynamically (via `pipewire-sys`), so the PipeWire client library must be
    installed for Typeaway to start at all, dictation included; current GNOME and KDE distributions
    ship it. When the library is present but no PipeWire daemon is running (e.g. plain
    PulseAudio), Settings → Captions shows an actionable warning and starting captions reports
    that PipeWire is required.
  - Tray icon shows an active state while live captions are running, and idle working-set memory
    trimming is suppressed while captions are active.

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
  rising from the pointer, as Windows places one, drawn in its colours: Open, a live captions
  section (**Live captions** and **Click-through captions** switches, Translate captions ›), a
  dictation section (Microphone ›, Model ›, Smart Correction ›, and Dictation languages › —
  hovering opens a submenu beside the menu, always on its right; near the screen's edge the whole
  menu moves left to make room; the current choice is ticked; a list longer than eight scrolls;
  Dictation languages › and Translate captions › list every language in the same searchable list
  as the Settings select box with the search box focused, recent picks first, arrow keys and Enter;
  Dictation languages › ticks and unticks languages and stays open like the Settings picker, while
  picking a translation closes the menu), and Exit. The menu and its list share one transparent
  window, because a second window would take focus and close the first; a click on the empty part
  closes it. It closes when anything else is clicked or on Esc. The microphones are listed afresh
  as it opens. Windows' own menus can only be grey in the system font, so this replaces it there;
  Linux reports no tray clicks and keeps the system menu with the same items as submenus. While
  live captions are active, the tray icon shows an active state; while the newest dictation failed
  and its recording is saved, the icon's cursor becomes an orange dot and the tooltip says a
  dictation is waiting.

### App window
One window, created the first time it opens and then reused: closing or minimizing hides it in the
tray (GPUI keeps working for minimized windows and leaks memory for destroyed ones; see §11a).
Three screens, Home, History and Settings, switched by plain text tabs centred in the title bar,
the current one underlined in the accent colour. The window
follows the controller's `Activity` global (idle, holding, toggled, writing, with the microphone
level).
- **Home** (opens first), centred: a compact appearance popover button (palette and accent color)
  next to an animated sun/moon theme toggle in the top right, the icon's wave drawn large
  with its accent cursor (grey at
  rest; while recording it turns light, grows and settles with the voice, and the cursor blinks;
  while writing it pulses), "Hold [Ctrl] [Win] and talk" with keycaps that light up while held,
  a line on the toggle shortcut, then usage totals (words, time spoken, and average words per
  minute) switchable between Today, 7 days, 30 days, and All time. Then a notice when the newest dictation failed (Retry, Dismiss), and Recent: the three
  latest dictations on hairline-separated rows, with View all. A footer line holds a microphone
  dropdown and a model dropdown on the left; on the right, a dot and a few words on what
  dictation is doing (Ready to dictate, Listening, Writing it out, Last dictation failed, Add an
  API key).
- **First-run setup** replaces Home's content until it's done, and comes back whenever there's no
  key. Three steps with a progress bar: connect the key (a link to get a free one, the masked key
  field, and Check key, which asks the provider whether it takes the key without sending audio),
  meet the shortcut (lit keycaps, Change shortcut), and try it in a box on the page (Done, or
  Skip).
- **History:** search (Ctrl+F from anywhere in the window) and a ⋯ menu with Clear all
  history, then every kept dictation and caption transcript by day on hairline-separated rows. Clicking one copies it ("Copied"
  shows for a moment); long ones fold to two lines with Show all. Copy and Remove show on
  hover; a failed one keeps its Retry visible. With history off it says so, with a switch to
  turn it on. Usage totals are kept even with history off, as numbers only.
- **Settings:** a slim menu, General first (start with Windows, theme, palette, accent color,
  what shows while you talk;
  diagnostics), then Speech (provider, model, key; Smart Correction, searchable multi-select languages, vocabulary), Captions (translate-to
  language, translation model, max duration, silence timeout), Input (shortcuts, microphone),
  History (keep dictations, save recordings, how long, open folder, clear). Rows sit on soft
  panels, without outlines or a search box. Still to add: paste method.
- **Theme:** System (default, follows OS light/dark changes live), Light, or Dark via
  `assets/theme.json` on top of gpui-kit's defaults, applied consistently across the main window,
  tray menu, dictation pill, and live captions overlay. Five selectable palette families — Graphite
  (default), Warm Stone, Neutral, Slate, and Mineral — each include paired Light and Dark surface
  variants plus a preset accent color (Ember, Amber, Coral, Indigo, Emerald); switching palettes
  preserves the current Light/Dark mode and applies that palette's preset accent, which can then be
  customized to any of six accent colors (adding Sky) for the main action, focus, the text caret,
  and errors.

---

## 6. Platform Notes

| | Windows | Linux X11 | Linux Wayland |
|---|---|---|---|
| Global hotkey (press + release) | `keytap`: an observe-only `WH_KEYBOARD_LL` hook on its own thread. Keys are never blocked, so none can get stuck, and modifier-only shortcuts like Ctrl+Win work. While a shortcut with Win fires, an unassigned key (0xE8, AutoHotkey's menu mask) is sent so releasing Win doesn't open the Start menu. The shortcut also reaches the focused app. | `keytap` reads `/dev/input` (evdev), so X11 and Wayland behave the same. Needs read access to keyboard devices: a udev `uaccess` rule in the package (M4), or the `input` group. Without it Settings shows keytap's error. Flatpak can't see `/dev/input`; it would need the GlobalShortcuts portal. Whether GNOME/KDE open their overview on Super release is still to check. | same as X11 |
| Paste | Clipboard (`arboard`) + `Ctrl+V` via `enigo` | Same, with a `Shift+Insert` option for terminals | Clipboard + paste key via the first tool that works: `wtype` → `dotool` → `ydotool`; then `enigo`'s experimental libei backend; else leave the text on the clipboard and notify. |
| Clipboard | `arboard` | `arboard` | `arboard` with `wayland-data-control`. It needs the compositor's data-control protocol, which **GNOME/Mutter doesn't provide** as far as we could find. Check in M0. |
| System audio (loopback) | `cpal` WASAPI loopback: open an input stream on the default or pinned output device using `default_output_config()` (`AUDCLNT_STREAMFLAGS_LOOPBACK` is enabled automatically). | `cpal` PipeWire host (`pipewire` feature): capture the synthetic `sink_default` monitor or a pinned input-capable sink (`STREAM_CAPTURE_SINK`), keeping microphones explicitly on ALSA. Plain PulseAudio remains open in M2. | same as X11 |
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
| System audio (loopback) | "System audio unavailable: reason" | Check output device |
| Live captions max duration | "Live captions stopped after N h" | Adjust max duration in Settings or start again |
| Live captions silence timeout | "Live captions stopped after silence" | Start again when audio resumes |
| Nothing heard | "Didn't catch anything" | Saved as a failed dictation for Retry when speech was audible; silent taps just show the message |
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
| Microphone & system loopback | `cpal` (Windows WASAPI loopback; Linux ALSA mics + `pipewire` sink-monitor loopback) | `0.18` |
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
cpal thread    mic/loopback callback → raw samples → `audio-convert`/`audio-loopback` thread (downmix → rubato → 100 ms PCM chunks) over an unbounded mpsc channel
short threads  paste (waits for modifier release, then restores the clipboard)
```
The session controller owns all state and lives on the GPUI thread; hotkey, tray and network events
reach it over one mpsc channel. The UI only renders state and sends events back. So hotkeys and pasting keep working when no window is open.

### Rough layout
```
src/
  main.rs              startup and bundled icon/SVG assets
  app/
    mod.rs             session controller shell: event loop, tray, pill, and hotkey glue
    dictation.rs       dictation and retry job lifecycle
    captions.rs        live captions session lifecycle, drain, restart, and guardrails
  session.rs           dictation state machine (pure, unit-tested)
  audio.rs             cpal mic (WASAPI/ALSA) & loopback (WASAPI/PipeWire) → rubato → leveler → 16 kHz PCM + speech check
  provider/
    mod.rs             Provider trait, provider list, audio kept for Retry
    gemini/
      mod.rs           Gemini provider wiring, model tables, shared config helpers
      batch.rs         generateContent batch transcription and key check
      live.rs          single-turn live dictation WebSocket
      captions.rs      continuous captions & live translate stream, rollover, reconnect
      ws.rs            shared WebSocket transport and wire message structs
      errors.rs        HTTP and WebSocket close-frame error mapping
  hotkeys/             global shortcuts, matching, and recording (per-platform helpers)
  tray/
    mod.rs             tray icon/tooltip state and platform menu dispatch
    menu.rs            custom GPUI right-click tray menu (Windows)
    windows.rs         no-op native menu (Windows uses tray/menu.rs)
    linux.rs           native tray menu (Linux)
  paste/               clipboard + paste (per-platform helpers)
  os_window/           hide/show, no-activate, drag/resize, and placement (per-platform)
  keys.rs              keyring-core store and ApiKey
  config.rs            serde + toml settings file
  languages.rs         built-in BCP-47 dictation and Live Translate language catalogs
  choice.rs            shared searchable list options and recent-language helpers
  logging.rs           structured file logging and crash writer
  pill.rs              dictation overlay window
  captions.rs          live captions floating window (resizable, draggable, click-through)
  history.rs           history folder: dictations, caption transcripts, WAV recordings, usage totals
  autostart.rs         start with the OS session (auto-launch)
  instance.rs          one running copy; a second launch opens the first copy's window
  ui/
    mod.rs             app window: screens, title bar
    theme.rs           bundled light/dark palettes, accent overrides, shared accent swatch control
    segmented.rs       reusable 4 px-grid spring-animated segmented pill control
    home.rs            dashboard
    history.rs         history screen and entry rows
    setup.rs           first-run setup wizard
    settings/
      mod.rs           settings pages (General, Speech, Captions, Input, History)
      key_saver.rs     debounced API key input and keychain persistence
      shortcuts.rs     global keyboard tap shortcut recorder and 3-way validation
      pickers.rs       searchable select and multi-select language pickers
```
Each provider implements one trait: id, name, key hint, dictation model list, translation model
list (currently `gemini-4-live-translate` on Gemini), and `transcribe` / live caption streaming.
`provider::ALL` lists them, and Settings, keys (one keychain entry per provider id) and the
controller all work from that list. So the M3 OpenAI-compatible provider is a new module plus one
line in `ALL`, and a new dictation or translation model is one line in its provider's list.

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

## 11b. M1b Live Captions Spike Results (Windows 11, 2026-12-05) — passed
- **WASAPI loopback (`cpal 0.18.2`):** Opening an input stream on `default_output_device()` using
  `default_output_config()` captured `48 kHz` stereo `F32` (even through virtual audio devices like
  FxSound) and resampled cleanly to `16 kHz` mono PCM. **Zero chunks arrive during complete
  silence** (`before=0`, `playing=7`, `after=1`), so:
  - silence auto-stop must track wall-clock time since the last audible chunk;
  - after audio goes silent, emit ~1.5 s of zero-PCM trailing silence so Gemini's server-side VAD
    sees the pause and commits the final utterance.
- **`gemini-3.5-transcribe-live` auto-VAD + multi-language `["bn-BD", "en-US"]`:** Accepted
  natively, zero chatbot replies on initial silence, and `ACTIVITY_START`/`ACTIVITY_END` fired
  cleanly ~0.55 s after pauses. `interimInputTranscription` resets per utterance, whereas
  `inputTranscription` (in `SMART` mode) is **cumulative for the whole WebSocket session**
  (10 words after utterance 1, 21 words after utterance 2) — so each `inputTranscription` replaces
  the current socket's finalized text rather than appending, and rolling handoff commits it before
  starting the next socket.
- **`gemini-4-live-translate`:**
  - `translationConfig` must be nested inside `setup.generationConfig` (top-level `setup` is
    rejected with `Unknown name "translationConfig"`).
  - `outputTranscription` emits **incremental word-chunk deltas** every ~1 s (unlike
    `transcribe-live`'s cumulative `inputTranscription`), so translated captions append deltas.
  - **`echoTargetLanguage: true` is required** for mixed-language meetings: with `true`, English
    speech into `targetLanguageCode: "en"` emits all words in `outputTranscription`; with `false`,
    `outputTranscription` emits no text (only `{"languageCode":"en"}`).

## 12. Open Risks

| Risk | Plan |
|---|---|
| Clicking/dragging floating overlays on Windows would steal focus (GPUI's `WndProc` returns `MA_ACTIVATE` for `WM_MOUSEACTIVATE`) | Set `WS_EX_NOACTIVATE` and subclass `WM_MOUSEACTIVATE` → `MA_NOACTIVATE` in `os_window::no_activate` for both pill and caption overlay |
| GNOME Wayland: no layer-shell, no data-control clipboard | Overlay off; check clipboard; XWayland fallback |
| GPU requirement (D3D11 / Vulkan, no software fallback) | Document; check on a VM |
| gpui-kit releases weekly and GPUI's API is still changing | Pin exact version; upgrade on purpose |
| Unsigned Windows builds that register hotkeys and send keystrokes get flagged by antivirus | Code signing in M4 |
| Free-tier rate limits for the Live models aren't published per model | Handle 429 cleanly; show the message; sequential rollover keeps max concurrent sessions at 2 |
| WASAPI loopback pauses callbacks on silence, and output devices can switch mid-meeting | Track silence by wall-clock time; flush ~1.5 s zero frames through `Converter`; reopen loopback immediately on `StreamInvalidated` |
| Live-translate `targetLanguageCode` regional variants vs 2-letter ISO codes & `GoAway` rollover under real 10-min runtime | Map each language to an explicit `translate_code: Option<&'static str>`; cover `GoAway` rollover in fake-WS tests and verify on a real 10+ min session |
| `history.json` is rewritten in full on every save, and an in-progress caption transcript is saved only on stop/quit (lost on a hard crash or OS shutdown/sign-out) | Acceptable for M1b; revisit separate transcript files or periodic checkpointing only if real-world usage makes either a problem |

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
