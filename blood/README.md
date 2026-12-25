# Wisp Blood

`wisp-blood` is an offline terminal conversation prototype. Type a message and
press **Enter** to see a simulated reply arrive one word at a time. Try `help`
for a tour of the keys. You can edit the next draft while a reply streams.
Enter keeps that draft in place until the reply finishes or you stop it.

| Keys | Action |
| --- | --- |
| Left / Right, Home / End | Move within the single-line draft. |
| Backspace / Delete | Remove the previous or next grapheme. |
| Up / Down, Page Up / Page Down | Scroll by row or page. Return to the bottom to follow new text. |
| Esc or Ctrl+C | Stop the current reply and keep the partial text. Ctrl+C quits when idle. |
| Ctrl+G | Toggle terminal dimensions and color depth. |
| Ctrl+D | Quit at any time. |

Bracketed paste inserts text as one edit. Line feeds become spaces; escape
sequences and bidi controls are stripped. Blood 0.0.22 discards an entire
bracketed paste containing Ctrl+C or exceeding 1 MiB.

The default accent is red (`#ff5058` in truecolor), with indexed red fallbacks.
The Pearl + Mist logo plays once at startup and adapts to the terminal size.
Set `WISP_TUI_MOTION=off` to skip the animation or `NO_COLOR=1` for a monochrome still.

The transcript lives only in memory. The preview runs without Python, credentials,
providers or a Wisp session. It has no RPC connection. The stable `wisp` command
and its build remain independent of Blood.

## Build the preview

Use Git, an interactive terminal and the [Blood 0.0.22 release](https://github.com/anomalyco/blood/releases/tag/v0.0.22).
On Apple Silicon, use macOS 15+ and Xcode Command Line Tools. On Linux, Blood
requires glibc 2.27+ and Clang 16+ on a supported x86-64 or arm64 CPU.
The first fetch needs access to GitHub. Run `sh prepare-logo.sh` on a fresh checkout
and whenever the shared artwork in `rust/wisp-tui/src/startup_logo/` changes.
It uses `awk` to embed all three sizes in the binary.

From the repository root, with the pinned `blood` compiler on your PATH:

```sh
cd blood
blood --version
blood pkg fetch
sh prepare-logo.sh
blood check
blood lint
blood test
blood build wisp.main -o ./wisp-blood
./wisp-blood
```

With [Expect](https://core.tcl-lang.org/expect/) available, run `expect smoke.exp`
from `blood/` after building. It resizes a pseudo-terminal, pastes Unicode
and control sequences, edits during streaming, interrupts and scrolls. It
checks terminal title safety and verifies cursor, bracketed paste, screen and
shell input restoration on startup quit, idle Ctrl+C and SIGINT during a reply.

The UI owns the draft, transcript and simulated reply. A worker sleeps for
125 ms per requested frame, then wakes the host. Only the logo and active
reply request frames. Stopping a reply leaves no queued text to drain.

The [feasibility probes](probes/README.md) exercise terminal input, JSON
decoding and child processes with synthetic data. `blood test` includes the
JSON and subprocess tests; the interactive probe has a separate entry point.

For a worktree-local setup, verify the release archive against its published
SHA-256 and extract it into `blood/.local/`, keeping `blood` and `std-store/`
together. From `blood/`, define this shell function before the commands above
to keep the compiler and its package cache in the worktree:

```sh
blood() {
    HOME="$PWD/.local" XDG_CACHE_HOME="$PWD/.local/.cache" "$PWD/.local/blood" "$@"
}
```

## Update Blood

The `toolchain` field in `package.blood` pins the compiler. The `tui` package
and its transitive dependencies come from the corresponding Blood release tag.
The terminal host needs native access for input, output and terminal restoration.

1. Verify the new compiler release and update `toolchain` and the release link above.
2. Run `blood pkg update`, then `blood pkg lock`. Review the changes to commits,
   hashes and capability grants. Keep `package.blood` and `package.lock` together.
3. Repeat the build steps from a fresh directory. Check both the red and
   monochrome previews and confirm that quitting restores the terminal.
