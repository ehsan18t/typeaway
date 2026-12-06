# AGENTS.md

Rules for anyone (human or AI) writing code in this repository. Read [SPEC.md](SPEC.md) for what we
are building; this file is about **how** we build it.

## Goal

Ship fast, with the least code possible, at production quality. Every line we write has to earn its
place. If a crate or a framework feature already does it, we use it.

## 1. Reuse first

- Before writing anything non-trivial, check whether our dependencies already do it: gpui-kit
  components, GPUI window kinds, the crates in SPEC.md §9. Use them as designed. Don't wrap them
  in our own abstractions "just in case".
- Need something new? Look for a well-maintained crate first (recent releases, real users,
  sensible license). Check the latest version on docs.rs and add it with `cargo add`.
- Enable only the features we use (`default-features = false` where it matters, e.g.
  `tray-icon`).
- Pin `gpui-kit` exactly (`=x.y.z`) and upgrade on purpose. Never add the crates.io `gpui` crate
  alongside it.
- Don't copy-paste code from crates or examples to "customise" it unless there's no other way.
  Say why in a comment if you do.

## 2. Less code

- Write the simplest thing that is correct. No speculative generality: no traits, generics,
  builders or config options until a second real use exists. The one planned exception is the
  provider trait (SPEC.md §9).
- No pass-through wrapper functions, no `utils.rs` / `helpers.rs` grab bags, no manager-of-managers.
- No dead code, no commented-out code, no unused parameters "for later".
- Delete code when a dependency or a simpler design makes it unnecessary.
- **Not defensive.**
  - Don't guard against states the types or our own code already rule out.
  - Don't re-validate what a crate or the caller already checked.
  - No fallback chains for failures that don't happen in practice. No retries, timeouts or
    "just in case" branches without a real failure mode behind them.
  - Handle the errors that actually occur (SPEC.md §8) and let the rest propagate.

## 3. Rust practices

- **Edition 2024**, `rust-version = "1.95"`. Stable toolchain only.
- **Errors:**
  - Each module that can fail exposes one `thiserror` enum with variants the caller acts on
    (they map to the user-facing errors in SPEC.md §8).
  - `anyhow` only at the binary edge (startup, `main`).
  - No `Box<dyn Error>` in our APIs. No stringly-typed errors.
- **Panics:**
  - No `unwrap()` outside tests.
  - `expect("why this can't fail")` only for real invariants.
  - Recoverable failures return `Result`.
- **Visibility:** private by default, `pub(crate)` when needed. Nothing is `pub` without a reason.
- **Types do the checking:** newtypes and enums over bools and loose strings (e.g. `enum Mode`,
  not `is_translate: bool`). Make invalid states unrepresentable instead of checking for them at
  runtime.
- **Ownership:**
  - Borrow when you can. Don't `.clone()` just to silence the borrow checker; restructure instead.
  - `Arc<Mutex<_>>` is a last resort. State lives in one owner (the session controller) and moves
    through channels.
- **Async:**
  - Never block inside async code. CPU or blocking I/O goes to `spawn_blocking` or its own thread.
  - The `cpal` callback never blocks: no locks, no I/O, no logging. Sending a chunk over an
    unbounded channel is fine.
- **Platform code:** `#[cfg(...)]` lives in per-platform modules (`paste/windows.rs`,
  `paste/linux.rs`) behind one shared function. Don't sprinkle `cfg` through business logic.
- **Module layout:** Multi-file modules use `foo/mod.rs` with sibling submodules (`foo/bar.rs`);
  single-file modules stay `foo.rs`.
- **Unsafe:**
  - Only for OS calls with no safe crate.
  - Allowed per-module with `#[allow(unsafe_code)]`.
  - Every `unsafe` block has a `// SAFETY:` comment.
- **Secrets:**
  - API keys live in a newtype whose `Debug` prints `***`.
  - Never log keys, audio or transcript text.
- **Logging:** `tracing` with structured fields. No `println!` / `eprintln!` / `dbg!`.
- **Naming:** follow the Rust API Guidelines (`as_` / `to_` / `into_`, no `get_` prefixes,
  `new` for the primary constructor).

## 4. Comments and docs

- Comments explain **why**, never **what**. If code needs a "what" comment, rename or restructure
  it instead.
- No banner comments, no `// Step 1:`, no restating the function name, no emoji.
- `///` doc comments on items other modules use, when the name alone isn't enough. Skip them on
  obvious items.
- `TODO` only with a concrete reason, e.g. `// TODO(M2): Wayland portal`.

## 5. UI copy & settings layout

- **Naming:** Use standard desktop terms (1–3 words, sentence case, US English)—no conversational
  phrases, invented labels, or jargon. Use one accurate term per concept everywhere, and keep both
  titles and option values concise rather than sentence-like.
- **Descriptions:** Omit on self-explanatory controls. Put non-obvious behavior, limits, or side
  effects in a one-sentence `?` hover tooltip (never restating the title). Use inline text only
  for dynamic selection state or instructions needed without hovering.
- **Layout:** Keep setting rows flex-safe (`min_w_0` on labels, non-shrinking controls) so nothing
  overflows its card at minimum window width.

## 6. Tests that earn their place

Write a test when a bug would be likely, costly or hard to see by hand:
- session state machine transitions (including cancel and error paths)
- audio conversion (downmix, resample, i16 framing)
- Gemini message parsing and error mapping
- paste rules (key release wait, focus-change handling) where they can be tested without a desktop

Don't write tests for: trivial getters, things the compiler already guarantees, UI layout, or
behaviour that just forwards to a crate. No mocking frameworks; use a small fake (e.g. a local
WebSocket server) when a boundary needs one. Tests live next to the code (`#[cfg(test)] mod tests`).

## 7. Cargo setup

Use this in `Cargo.toml` when the crate is created:

```toml
[package]
edition = "2024"
rust-version = "1.95"

[lints.rust]
unsafe_code = "deny"

[lints.clippy]
all = { level = "warn", priority = -1 }
pedantic = { level = "warn", priority = -1 }
unwrap_used = "warn"
dbg_macro = "warn"
print_stdout = "warn"
print_stderr = "warn"
todo = "warn"
module_name_repetitions = "allow"
missing_errors_doc = "allow"
missing_panics_doc = "allow"

[profile.release]
lto = true
codegen-units = 1
strip = true
```

Allow a pedantic lint locally (`#[allow(clippy::...)]`) only with a short reason. Don't loosen
the lints globally to make warnings go away.

## 8. Before calling a change done

```
cargo fmt --all
cargo clippy --all-targets -- -D warnings
cargo test
```

All three must pass. Then reread the diff and remove anything that isn't needed.
