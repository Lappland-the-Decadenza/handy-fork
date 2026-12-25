# Handy fork: adaptive device choice, pending transcript buffer, fast direct paste

This is a personal fork of [Handy](https://github.com/cjpais/Handy) v0.10.3 (MIT).
It keeps upstream behaviour and layout as close to upstream as possible: all fork logic lives
under [`src-tauri/src/fork/`](src-tauri/src/fork), and upstream files only carry a
handful of call sites.

## What the fork adds

| Feature | Enabled by | Upstream touch point |
| --- | --- | --- |
| Adaptive ASR device choice: idle NVIDIA -> idle CPU -> integrated GPU (with persisted setting as fallback) | `HANDY_ADAPTIVE_DEVICE=1` | `managers/transcription.rs` calls `fork::adaptive_device::load_for_settings`; two existing helpers became `pub(crate)` |
| In-memory buffer for a transcript that could not be pasted, inserted later with **Ctrl+Insert** (waits for Ctrl/Alt/Shift/Win/Insert to be released; never touches the clipboard or disk) | Always on (binding `paste_pending`; debug builds accept `HANDY_TEST_PENDING_TEXT` for tests) | `actions.rs` (capture/restore/save hooks + one action-map entry), `settings.rs` (one `bindings.extend` line) |
| Batched Unicode `SendInput` for the Direct paste method on Windows (much faster than enigo's one keystroke per character) | Always on (Windows) | `input.rs` dispatches `paste_text_direct` to `fork::win_input` |
| Trailing space is not doubled when the transcript already ends with whitespace | `append_trailing_space` setting | `clipboard.rs` (condition tweak) |
| WebView2 UI on the integrated GPU (`--force_low_power_gpu`), hidden tray start | Launcher script (`start-handy.vbs`), not code | none (`main.rs` is unchanged from upstream) |

Runtime settings that matter for the portable installation live in the local
`Data/settings_store.json` (not in this repository): `paste_method: direct`,
`append_trailing_space: true`, `model_unload_timeout: immediately`, `log_level: info`,
`selected_language: ru`, bindings `transcribe: insert`, `cancel: escape`,
`paste_pending: ctrl+insert`.

Autostart (Windows): the installed app is started at logon by a shortcut in the
user's Startup folder (`Handy.lnk`), which runs
`wscript.exe //nologo "D:\Apps\Handy\start-handy.vbs"`. The launcher sets
`HANDY_ADAPTIVE_DEVICE=1` and `WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=--force_low_power_gpu`
and starts `handy.exe --start-hidden`. Handy's own `autostart_enabled` setting
stays `false` on purpose: the built-in autostart would launch `handy.exe`
directly, without the two environment variables.

## Why the diff is small

`git log --oneline upstream-v0.10.3..main` shows one commit per feature. Against
upstream v0.10.3, only six upstream files are modified (+79 / -47 lines = 126
changed lines); everything else is new files under `src-tauri/src/fork/`:

- `fork/adaptive_device.rs`: NVML/CPU probes, candidate ordering, load loop and fallback.
- `fork/pending_paste.rs`: buffer, target-window capture/restore, `Ctrl+Insert` action, binding metadata.
- `fork/win_input.rs`: Windows `SendInput` text injection.
- `fork/mod.rs`: module root.

Cargo manifests, Tauri config, `package.json` and the frontend are untouched.

## Git and upstream sync

The upstream release commit is tagged `upstream-v0.10.3`. To sync manually:

```powershell
git fetch --no-tags https://github.com/cjpais/Handy.git "+refs/tags/vX.Y.Z:refs/tags/upstream-vX.Y.Z"
git merge --no-ff --no-edit -m "Merge upstream vX.Y.Z into fork" upstream-vX.Y.Z
bun install
bun run build
Set-Location src-tauri
cargo test --lib --features tauri/custom-protocol
cargo build --release --features tauri/custom-protocol
```

If a merge conflicts, it will almost always be at one of the small call sites in
`actions.rs`, `managers/transcription.rs`, `input.rs`, `settings.rs` or `clipboard.rs`;
the fork logic itself lives in files upstream does not have.

## Automated sync on GitHub

`.github/workflows/sync-upstream.yml` runs daily (or manually):

1. Resolves the latest upstream release tag (`cjpais/Handy`); stops if it matches
   `src-tauri/tauri.conf.json`.
2. Fetches the upstream tag as `upstream-vX.Y.Z` and merges it into `main`.
3. Builds and tests on `windows-latest`: frontend build, `cargo test --lib`,
   `cargo build --release --features tauri/custom-protocol`, then runs
   `handy.exe --list-devices` / `--help` as a headless smoke test.
4. Green: pushes `main` + the upstream tag, creates a GitHub release with
   `handy.exe`, `handy.exe.sha256` and `BUILD_INFO.txt`.
5. Merge conflict or failed build/tests: nothing is pushed; the
   `notify-failure` job opens (or comments on) an issue titled
   `Fork sync failed for upstream <tag>` assigned to the repository owner, with
   the workflow run link.

`workflow_dispatch` accepts `tag` (to test a specific upstream tag) and `publish`
(`false` for a dry run that builds/uploads the artifact but does not push or
release).

### What CI does and does not prove

CI proves the merge compiles, the Rust unit tests pass, the frontend builds and
the executable starts headlessly. It cannot exercise a real microphone, global
hotkeys, focus return, the tray, or GPU selection under load. After a release is
installed, do one short live dictation check; the in-app updater is not used
(the portable install does not self-update and its update button only opens a
download link).

### Optional AI repair hook (not enabled)

The failure path is deliberately a plain GitHub issue with the marker
`<!-- handy-fork-ai-hook -->`. Nothing calls an AI automatically yet. To connect
one later, add a step to the `notify-failure` job in `sync-upstream.yml` (or
assign the issue to a coding agent / run a local agent from the issue) that
reads the failed run URL, prepares a fix and opens a pull request; CI
(`.github/workflows/ci.yml`) validates the PR before merge. No AI credentials or
paid services are configured in this repository.

## Local build and install (Windows x64)

Requirements mirror upstream: Rust stable with the MSVC toolchain, Bun, the
Vulkan SDK, `vcpkg` with `spirv-headers:x64-windows` (`CMAKE_PREFIX_PATH` pointing
at its installed prefix), and the WebView2 runtime.

```powershell
bun install
bun run build
Set-Location src-tauri
$env:CARGO_BUILD_JOBS = '6'
cargo test --lib -j 6 --features tauri/custom-protocol
cargo build --release -j 6 --features tauri/custom-protocol
```

The portable install (`handy.exe` + `portable` marker + `Data/` + official
runtime DLLs) is updated by copying only `target/release/handy.exe` over
`handy.exe` while Handy is stopped, then launching `start-handy.vbs` again.
Never commit `Data/`, recordings, logs, settings or API keys.
