# Blood feasibility checks

For the live RPC schema decision and fixture checks, see
[Blood wire types (HY-689)](wire.md).

## Terminal, JSON and child I/O (HY-690)

**Continue with the offline conversation prototype (HY-691).** Blood 0.0.22
handled the terminal and pipe scenarios below on macOS 27.0.1 arm64.
These probes use synthetic data only.

### Reproduce

From `blood/`, follow the [package setup](../README.md#build-the-preview)
through `sh prepare-logo.sh`. The process test uses `/bin/sh`; the terminal
probe needs Expect and `stty`. Bypass cached verdicts when editing `child.sh`.

```sh
BLOOD_NO_VERDICT_CACHE=1 blood test probes/json_tests.blood probes/process_tests.blood --engine native --timeout 12
(
    set -eu
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    blood build wisp.probes.main -o "$tmp/terminal-probe"
    expect probes/terminal.exp "$tmp/terminal-probe"
)
```

### Findings

**Terminal.** `terminal.exp` resizes a live pseudo-terminal from 80×24 to
32×6, types `界`, then pastes a `q`, a wide character, a newline and a
combining accent as one bracketed paste. The probe checks the paste bytes
inside the event callback while the input buffer is valid. Drawing the
paste marker signals the worker after the loop's inbox drain. The worker
queues a message and wakes the host. Expect requires the paste marker and
its replacement in separate frames without sending more input, then quits
with a separate `q`. There is no periodic tick. The wake may be pending
when the host starts polling or arrive during the wait. Editing and
scrolling belong to HY-691.

**JSON.** `json_tests.blood` demonstrates why field lookup alone cannot
validate a Wisp frame:

| Input | Blood 0.0.22 result |
| --- | --- |
| `{"id":1,"id":2}` | `Cursor.field` reads 1, `Value.get` reads 2, and the derived `Reply` decoder rejects the duplicate. |
| `{"id":1,"items":[{"a":1,"\u0061":2}]}` | The derived decoder skips `items`. `next_field` and `key_str` expose both keys as `a`. |
| `{"id":1,"text":` | Looking up `id` succeeds despite the truncated suffix. Whole-document decoding fails. |
| Omitted, `null`, `0` | `patch_field<u64>` gives `Unchanged`, `Clear`, `Set(0)` respectively. `opt_field` collapses the first two. |

Require a complete JSON document per line. Check decoded keys for uniqueness
in every object, including objects in arrays and free-form payloads, before
selecting fields. Apply defaults only to omitted fields and reject unknown
fields where the schema requires it. Compare with Wisp's
[strict decoder](../../rust/wisp-protocol/src/strict_de.rs) and
[conformance cases](../../tests/fixtures/event_decoding_conformance.json)
when implementing HY-694.

**Child I/O.** `process_tests.blood` uses `spawn_io` with separate pipes.
The fixture writes 1 MiB to stderr while the parent reads stdout, then
reverses the pressure. A stdin acknowledgement forces a read boundary
inside `界`. A zero-time poll reports `TimedOut` while the child waits.
Closing stdin lets the child exit with code 7. Both streams reach EOF,
and the parent recovers two complete records plus a truncated tail.

For HY-692, keep one owner of `IoChild` off the UI thread. Assemble bounded
lines as bytes before decoding UTF-8 and report a truncated final record.
Blood can buffer the other pipe internally while a read waits. This finite
test establishes progress under pressure; it does not establish a memory
bound for continuous output or verify cancellation and descendant cleanup.
Linux and live backend integration remain untested here.
