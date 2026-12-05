<p align="center">
  <img src="assets/icon.svg" width="96" height="96" alt="Typeaway logo" />
</p>

<h1 align="center">Typeaway</h1>

<p align="center">
  <strong>A native voice dictation and live captions app for Windows and Linux.</strong><br />
  Hold a shortcut to dictate at your cursor, or toggle live subtitles for system audio using your own API key.
</p>

<p align="center">
  <img src="https://img.shields.io/badge/platform-Windows%20%7C%20Linux-informational" alt="Platforms: Windows and Linux" />
  <img src="https://img.shields.io/badge/built%20with-Rust-orange" alt="Built with Rust" />
</p>

<p align="center">
  <a href="#highlights">Highlights</a> ·
  <a href="#features">Features</a> ·
  <a href="#models">Models</a> ·
  <a href="#privacy">Privacy</a> ·
  <a href="#get-typeaway">Get Typeaway</a>
</p>

<p align="center">
  <img src="docs/screenshots/home.png" alt="Typeaway Home screen showing the hold-to-talk shortcut, daily word count, recent dictations, and microphone and model selectors." />
</p>

## Highlights

- **Paste into any app.** Text is inserted through the clipboard rather than simulated typing, so it works across keyboard layouts, stays out of clipboard history, and restores your previous clipboard afterwards. A direct typing option is also available for apps that block paste.
- **Hold to talk or hands-free.** Hold <kbd>Ctrl</kbd> + <kbd>Win</kbd> (<kbd>Super</kbd> on Linux) while speaking, or press <kbd>Ctrl</kbd> + <kbd>Alt</kbd> + <kbd>J</kbd> to start and stop. Press <kbd>Esc</kbd> to cancel. Every shortcut can be changed.
- **Live dictation and translation.** Watch your words appear in a compact overlay pill as you speak, transcribe the full recording once you stop, or translate speech directly into another language at the cursor.
- **Live captions & translation for meetings and media.** Tap <kbd>Ctrl</kbd> + <kbd>Alt</kbd> + <kbd>K</kbd> to capture system audio and show rolling subtitles on screen without pasting — in the original language or translated live into 70+ languages — with seamless rollover across multi-hour calls and built-in duration and silence guardrails.
- **Smart formatting, multi-language dictation, and vocabulary.** Removes filler words and false starts, resolves self-corrections, and formats punctuation, numbers, and lists, or transcribes verbatim when turned off. Supports Auto-detect or multiple selected languages for mixed-language speech, plus custom vocabulary.
- **Nothing lost on errors or focus changes.** If the network drops or the API rejects a request, the recording is kept so you can retry it later. If you switch windows before text arrives, it waits on your clipboard instead of landing in the wrong place.
- **Bring your own key, no telemetry.** Connects directly to Google Gemini or an OpenAI-compatible speech endpoint using your own API key, with no account, subscription, or relay server. Keys live in the OS credential store, and audio is sent only while dictating.

## Features

<details>
<summary><strong>Dictation and pasting</strong>: shortcuts, live overlay, clipboard handling, and focus checks</summary>

- Hold-to-talk (<kbd>Ctrl</kbd> + <kbd>Win</kbd> / <kbd>Super</kbd>) for short bursts, toggle (<kbd>Ctrl</kbd> + <kbd>Alt</kbd> + <kbd>J</kbd>) for longer thoughts, and <kbd>Esc</kbd> to discard an active dictation.
- Waits for held modifier keys to be released before sending the paste shortcut, so a lingering key never triggers the wrong command.
- Excludes pasted transcripts from clipboard history and clipboard managers, then restores the previous clipboard text after pasting.
- Optional direct typing mode for applications that block paste, plus <kbd>Shift</kbd> + <kbd>Insert</kbd> support for Linux terminals.
- Tracks the window that had focus when you started speaking. If focus moves elsewhere, or if the target app is running as administrator on Windows, the text is copied to the clipboard with a notice instead of pasting into the wrong window.
- Non-focus-stealing overlay pill at the bottom of the screen shows live words as you speak, status only, or nothing at all, paired with optional start, stop, and error cues.
- Sessions are capped at 10 minutes; reaching the limit finishes cleanly and pastes what was captured.

</details>

<details>
<summary><strong>Live captions</strong>: system audio subtitles, multi-hour rollover, and cost guardrails</summary>

- Tap <kbd>Ctrl</kbd> + <kbd>Alt</kbd> + <kbd>K</kbd> (customizable or clearable) to start or stop live captions for system audio from meetings, calls, or videos without pasting into your active app.
- Shows a compact, draggable 2–3 line rolling subtitle bar that stays on top without stealing focus, with a live waveform, optional translation badge, elapsed timer, and click-to-stop button.
- Optional **Translate to** mode streams mixed-language system audio into 70+ target languages via Gemini Live Translate, switchable directly from the tray menu or **Settings → Captions**.
- Automatically rolls over cleanly to a fresh WebSocket connection before the 10-minute Live API limit, keeping multi-hour meetings continuous without duplicating or dropping sentences.
- Configurable **Max session duration** (30 min, 1 hour default, 2 hours, or 4 hours) and **Auto-stop after silence** (5 minutes default) prevent accidental API spend or wasted quota if a session is left running.
- Captures system output natively via WASAPI loopback on Windows and PipeWire sink monitors on Linux (plain PulseAudio isn't supported yet), with automatic loudness leveling for quiet playback and an **Audio output** picker in **Settings → Captions** to follow the default device or pin a specific output.
- Saves the full session transcript to **History** when stopped (when history is enabled) so you can search and copy it later.

</details>

<details>
<summary><strong>Speech, translation, and providers</strong>: Gemini models, translate-to-type, OpenAI-compatible endpoints, and vocabulary</summary>

- Connects directly to **Google Gemini** (default) or any **OpenAI-compatible** speech endpoint using your own API key. First-run setup verifies your key without sending audio.
- Supports both live WebSocket streaming (words appear as you talk) and batch transcription (full recording sent on release).
- **Translate-to-type** detects the spoken language automatically and pastes the translated text in your chosen target language.
- **Smart formatting** removes filler words and false starts, handles mid-sentence corrections, and formats punctuation, numbers, and lists. Turn it off for word-for-word transcription.
- Searchable multi-select **Languages** picker (Auto-detect across 85+ languages, or pick multiple languages for mixed-language speech) and a custom vocabulary list for names, product terms, and technical jargon.

<p align="center">
  <img src="docs/screenshots/settings-speech.png" alt="Typeaway Speech settings showing provider, model, API key, and free-tier key switch." />
</p>

</details>

<details>
<summary><strong>History and recovery</strong>: searchable log, failed recording retry, and retention controls</summary>

- Past dictations are grouped by day on the **History** screen and searchable with <kbd>Ctrl</kbd> + <kbd>F</kbd>. Click any entry to copy it.
- Failed dictations keep their audio recording locally so you can hit **Retry** from Home or History instead of saying it again. The tray icon shows an orange dot while a failed dictation is waiting.
- Choose when recordings are saved (**Only when it fails** by default, **Always**, or **Never**) and how long history is kept (7, 30, or 90 days, or forever). Removing an entry deletes its recording too.
- Clear history at any time or turn it off completely. Daily word count, time spoken, and estimated typing time saved remain on Home as numbers only.

</details>

<details>
<summary><strong>Desktop app</strong>: native Rust UI, Windows and Linux support, system tray, and low idle footprint</summary>

- Native Rust application with a GPU-rendered interface (GPUI via `gpui-kit`), with no Electron or embedded browser.
- Supports Windows 11 and Linux (X11 and Wayland, including GNOME and KDE).
- Lives in the system tray. Right-click to switch microphones, change models, toggle the free-tier key setting, or open the window.
- Closing or minimizing hides the window to the tray while keeping shortcuts active. On Windows, idle working-set memory is released back to the OS while sitting in the tray.
- Single-instance behavior (launching a second copy opens the existing window) and optional start at login.

</details>

## Models

Switch providers or models at any time from the Home footer, the tray menu, or **Settings → Speech**.

| Model | Mode | Notes |
| --- | --- | --- |
| **Gemini 3.5 Transcribe** (default) | Batch | Fast, accurate dictation. Text appears shortly after you stop speaking. |
| **Gemini 3.5 Transcribe Live** | Live | Streams live dictation and continuous system-audio captions over a WebSocket connection. |
| **Gemini 4 Live Translate** | Translate | Detects the spoken language automatically and pastes translated text in your target language. |
| **Gemini 3.5 Flash-Lite** | Batch | General-purpose model with fast turnaround on short recordings. |
| **Gemini 3.6 Flash / 3.8 Flash** | Batch | Available, but significantly slower for dictation even at their lowest thinking level. |

You can also connect any OpenAI-compatible speech endpoint in **Settings → Speech**. Typeaway uses remote speech APIs by design and does not run local models, transcribe pre-recorded audio files, or support macOS.

## Privacy

- Audio is sent to your configured speech provider only while you are actively dictating or running live captions. Nothing listens in the background, and Typeaway has no analytics or telemetry.
- API keys are stored in the system credential store (Windows Credential Manager on Windows, Secret Service keyring on Linux) and are never written to plain-text files.
- Settings, transcripts, and recordings stay on your machine. By default, transcripts are kept for 30 days and audio is saved only when a transcription fails. Both can be changed or disabled in **Settings → History**.
- Logs never record API keys, audio, or transcript text.
- **Free tier vs. paid tier:** Under Google's [Gemini API terms](https://ai.google.dev/gemini-api/terms), content sent on the unpaid tier may be used by Google to improve its products, while paid usage (and usage in the EEA, Switzerland, and the UK) is excluded. Set **Free tier key** in Settings or the tray menu to match your key so Typeaway reminds you when it applies.

## Get Typeaway

Download the latest release from the **Releases** page:

- **Windows**: `.exe`
- **Linux**: `.deb`, `.rpm`, or `.AppImage`

### First run

1. Create a free API key at [Google AI Studio](https://aistudio.google.com/apikey) (or prepare your OpenAI-compatible endpoint key).
2. On first launch, Typeaway walks through setup: paste and verify your key (no audio is sent), review the shortcut, and test a sentence on the page.
3. Focus any text field and start talking.

| Action | Default shortcut | Behavior |
| --- | --- | --- |
| Dictate (hold) | <kbd>Ctrl</kbd> + <kbd>Win</kbd> | Hold while speaking; release either key to finish |
| Dictate (toggle) | <kbd>Ctrl</kbd> + <kbd>Alt</kbd> + <kbd>J</kbd> | Press once to start, press again to finish |
| Live captions (toggle) | <kbd>Ctrl</kbd> + <kbd>Alt</kbd> + <kbd>K</kbd> | Starts or stops live subtitles for system audio |
| Cancel | <kbd>Esc</kbd> | Discards the active dictation without pasting |

On Linux, <kbd>Win</kbd> is your <kbd>Super</kbd> key. Shortcuts and microphone selection live in **Settings → Input**.

### Requirements and platform notes

- **GPU:** Direct3D 11 on Windows, or a working Vulkan driver on Linux. Environments without hardware GPU acceleration (such as some VMs) are not supported.
- **Windows:** Windows blocks pasting into applications running **as administrator**, and global shortcuts do not fire while an elevated window has focus.
- **Linux:** Requires the PipeWire client library (`libpipewire-0.3`, installed by default on current GNOME and KDE distributions) to start, and a running Secret Service keyring (GNOME Keyring or KWallet) for API key storage. On GNOME Wayland, the floating overlay pill is unavailable because GNOME does not expose layer-shell; the tray icon and audio cues still show dictation state.

<details>
<summary><strong>Build from source</strong> (requires stable Rust 1.95 or newer)</summary>

**Windows:** Install [Visual Studio 2022 Build Tools](https://visualstudio.microsoft.com/downloads/) with the **Desktop development with C++** workload (includes the Windows SDK), plus CMake, and use the MSVC Rust toolchain.

```powershell
cargo build --release --locked
.\target\release\typeaway.exe
```

**Linux:** Install a C/C++ toolchain, `pkg-config`, `libclang-dev` (for PipeWire bindings), and development packages for ALSA, PipeWire (`libpipewire-0.3-dev`), D-Bus, Fontconfig, Wayland, `xkbcommon` (with its X11 library), X11/XCB, and Vulkan.

```sh
cargo build --release --locked
./target/release/typeaway
```

</details>

## Contributing

Bug reports, feature requests, and pull requests are welcome. Typeaway is written in Rust using GPUI through [gpui-kit](https://github.com/longbridge/gpui-kit). See [SPEC.md](SPEC.md) for architecture and design notes, and [AGENTS.md](AGENTS.md) for coding conventions.

Before opening a pull request, make sure these pass:

```sh
cargo fmt --all
cargo clippy --all-targets -- -D warnings
cargo test
```
