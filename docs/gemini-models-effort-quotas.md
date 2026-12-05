# Gemini model availability, effort, and quota feedback

> Draft · 2026-12-04 · Reviewed against the public Gemini API (`v1beta`) schema and documentation.
>
> Companion design note to [SPEC.md](../SPEC.md), following the scope and restraint rules in
> [AGENTS.md](../AGENTS.md).

## Release order

1. Add key checking, refreshable availability for tested models, and actionable quota errors.
   Show **Transcribing…** while a batch result is pending.
2. Add **Retry with…** when the recording is available. Consider **Test dictation** as a separate
   check for the selected model.
3. Add an advanced **Reasoning effort** control only if clip tests show a worthwhile tradeoff
   between transcript quality and the wait after speaking.

## Model availability and key checking

Keep the built-in model list for first run and for when the availability check cannot connect.
The app defines the supported model IDs and their request paths. Gemini's model list tells the
app which of those IDs it reports for the current key. This keeps the dedicated Live
transcription, dedicated batch transcription, and prompted batch paths explicit. The public
schema exposes `supportedGenerationMethods` and a `thinking` flag. It omits input and output
modalities, the supported effort levels, and the distinction between Live transcription and
other Live protocols. [Model schema](https://aistudio.google.com/api-reference/models) ·
[Live transcription guide](https://aistudio.google.com/docs/live-api/live-transcribe)

- **Save and check the key.** Commit the masked key field once the user submits the edit. Run
  one asynchronous `GET /v1beta/models?pageSize=100` with `x-goog-api-key` and follow
  `nextPageToken` for the full availability result. Offer **Refresh** in Speech service to rerun
  the same check. Apply a result only if it still belongs to the current key, so an older
  request cannot overwrite the status of a replacement key.
- **Report what was checked.** On success, show **Key accepted**. This confirms model listing
  access. Model execution and transcription quota are checked by a transcription request.
  A live probe with a deliberately invalid key returned `400 INVALID_ARGUMENT` with
  `ErrorInfo.reason = API_KEY_INVALID`. Handle that as a rejected key. Show permission errors
  and connectivity failures separately from an invalid key.
- **Preserve the selection.** Keep the built-in choices and the saved model ID if the refresh
  fails. After a complete successful refresh, mark a missing saved model as **Not listed for
  this key** and offer a compatible choice. Use the built-in default when no selection has been
  saved. Keep the picker and the request resolver in agreement so the app cannot send a
  dictation to a different model than the one shown.
- **Start with the models already supported by the app.** Place the two dedicated Transcribe
  options first and keep the tested general models available below them. Add a new model after
  checking its request path and transcription output. Leave Gemini 2.5 outside the initial
  list. Google now routes the 2.5 Flash and Pro aliases to newer models.
  [Model listing](https://aistudio.google.com/api-reference/models/list-models) ·
  [Gemini deprecations](https://aistudio.google.com/docs/deprecations)

Reuse the HTTP client for key checks and batch transcription. Keep availability checks in the
Gemini provider until another provider has a real use for the same interface.
[Gemini provider](../src/provider/gemini/mod.rs) · [Model lookup](../src/provider/mod.rs) ·
[Speech service settings](../src/ui/settings/mod.rs)

## Quota feedback and recovery

Gemini applies rate limits per project, so activity from other apps and keys can consume the
same quota. The public Gemini `v1beta` schema provides no endpoint for the app to read remaining
project quota. Add **View quotas in AI Studio** to Speech service and use the information Gemini
returns with each error. Keep local token counters and Google Cloud OAuth out of this release.
[Gemini rate limits](https://aistudio.google.com/docs/rate-limits) ·
[AI Studio quota dashboard](https://aistudio.google.com/rate-limit)

For an HTTP `429`, treat `error.details` as optional and use the most specific information
available.

| Response detail | What to show |
| --- | --- |
| `RetryInfo.retryDelay` for a short-term limit | **Rate limited. Try again in 16 s.** Use the supplied duration, rounded up to whole seconds for display. |
| `QuotaFailure` identifies an exhausted daily limit | **Daily quota reached.** Show a numeric limit only when the response supplies it and the unit is clear. |
| `QuotaFailure` explicitly reports a quota value of zero | **Gemini reports no quota for this model or operation.** Link to AI Studio for project details. |
| Details are missing or the limit is unrecognized | **Gemini rate limit reached.** Offer the quota dashboard and a manual retry when audio is available. |

Keep the user in control of retries. Preserve the recording under the existing retry and
retention rules and show a retry action only when audio is available. Map errors to concise
messages and keep raw response bodies out of logs. Start with the HTTP batch path. Treat Live
WebSocket upgrade failures and errors after connection according to the responses observed for
that path. [Google error details](https://github.com/googleapis/googleapis/blob/master/google/rpc/error_details.proto) ·
[Gemini response handling](../src/provider/gemini/mod.rs)

## Dictation feedback and retry

- **Transcribing… after Stop.** Reuse the pill's existing transcribing state for a pending batch
  request. Respect the overlay setting and hide the indicator when the request succeeds, fails,
  or is cancelled. The repo's sample measurements put some Flash requests at 45–50 s, so this
  state can explain a substantial wait. [Current model measurements](../SPEC.md#4-gemini-models-verified) ·
  [Pill states](../src/pill.rs)
- **Retry with…** In History, offer a tested compatible model for a saved recording when the
  original model is unavailable or rate-limited. The choice applies to that attempt and leaves
  the default model intact. On success, show the result in History. On failure, preserve any
  successful transcript already associated with the entry.
  [History retry](../src/history.rs) · [Session controller](../src/app/mod.rs)
- **Test dictation.** A separate explicit action in Speech service can send a short sample to
  the selected model and display the result in Settings. Keep it out of the normal paste and
  History flows. The key check itself only lists models and sends no audio.

## Reasoning effort

Keep the current request defaults while evaluating the feature. Dedicated Transcribe uses smart
or verbatim transcription through its transcription config. General models can also take a
`generationConfig.thinkingConfig.thinkingLevel`. Keep **Smart formatting** and **Reasoning effort**
as separate controls. [Gemini thinking levels](https://aistudio.google.com/docs/thinking#thinking-levels) ·
[Transcribe capabilities](https://aistudio.google.com/docs/models/gemini-3.5-transcribe)

| Tested model | App default | Documented controls |
| --- | --- | --- |
| Gemini 3.5 Transcribe and Transcribe Live | Omit `thinkingConfig` | Dedicated transcription with no effort control |
| Gemini 3.5 Flash-Lite and Gemini 3.6 Flash | `minimal` | `minimal`, `low`, `medium`, `high` |
| Gemini 3.8 Flash | `low` | `low`, `medium`, `high` |

If the evaluation supports exposing the control, put it under advanced Speech service settings
and offer only the supported levels for the selected model. **Lowest effort** uses the app
default in the table. An explicit **Model default** omits `thinkingConfig` and uses Google's
setting, which is currently `medium` for 3.6 and 3.8 Flash. Hide the control on dedicated
Transcribe. If the API explicitly rejects a selected level, show which level to change and keep
the recording eligible for manual retry.

## Validation

**Verified on 2026-12-04.** The public `v1beta` discovery schema confirmed the model fields and
API-wide thinking enum. A live request with a synthetic invalid key confirmed the `400` and
`API_KEY_INVALID` response. Per-project model access and live quota response variants still need
an authenticated smoke test. [Public discovery schema](https://generativelanguage.googleapis.com/$discovery/rest?version=v1beta)

- Test a paginated model list, a late refresh from a replaced key, an unavailable saved model,
  and a failed refresh that preserves the selection. Cover invalid key, permission error,
  timed and untimed rate limits, daily exhaustion, and zero quota with small response fixtures.
- Before adding new models or higher effort, run the same short clips at the lowest and
  next-higher supported levels. Include names, noisy speech, code-switching, and silence. Measure
  time from Stop to usable text and the corrections each transcript needs. Use those results to
  decide which models and effort options earn a place in Settings.
