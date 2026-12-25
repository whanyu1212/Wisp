# Blood wire types (HY-689)

Use **explicit Blood types for the first client frames**. Encode outgoing
records with `@derive(std.Json)` and decode incoming events with a strict
reader that dispatches on the wire `type`. Keep the reader separate from
conversation state. [wire_tests.blood](wire_tests.blood) demonstrates the
mapping offline using Blood 0.0.22 and Wisp revision `2b48e39f`.

## Source of truth

Use the [live RPC bundle](../../schemas/live-rpc/) and backend from the
same merged revision. The command and event schemas describe what writers
emit. The [shared fixture](../../tests/fixtures/event_decoding_conformance.json)
describes what Python accepts when fields are missing or unknown. The
`rust-*` projections omit constraints such as `uniqueItems` and cross-field
invariants; use the original schemas for validation.

At this revision there are 76 command tags and 81 event tags. For three
frames, explicit types keep the mapping and reader defaults easy to audit.
For broader coverage, generate dispatch tables, records and field checks
from the original schemas. Resolve references and unions, preserve wire
names, and fail generation on unsupported shapes.
The examples here are test-only; they cover these three frames:

| Direction | Example | Contract |
| --- | --- | --- |
| Send | `rpc.handshake.request` | All five fields, including both capability lists. The test reproduces the [existing client seed](../../fuzz/seeds/client_wire/valid/handshake-request.json), including its example name and version. A live Blood client must identify itself, check required capabilities are supported and reject a mismatched backend package version. |
| Send | `prompt` | `type` and `prompt` are required. Omit unused `id`, `images` and `saved_session_id`. Sending JSON `null` for those fields violates the command output schema. |
| Receive | `message.delta` | Require the tag, `timestamp`, `turn` and `delta`. Fill omitted `role`, `content_index` and `content_kind` with `assistant`, `0` and `text`. Reject explicit nulls, unknown fields, unknown enum values and other tags. |

Use exact wire keys. Blood's `r#type` encodes as `type`. The local `kind`
field reads `content_kind`; `kind` is rejected on the wire. No two tags in
either discriminator map point to the same definition. The probe checks
that `prompt` and `message.delta` each map to the expected definition and
match its `type` constant. It compares both outgoing frames by key and
value with their examples and checks the exact required key sets.

Nullability is independent of omission: for example, `agent.completed.model`
permits an explicit null. Use `patch_field` when absence, null and a value
differ.

The event schema requires all seven emitted `message.delta` fields. The
probe checks the three literal reader defaults against the schema, then
replays six distinct field removals and one unknown-field addition against
the canonical event. The shared fixture keeps `type` for dispatch, so the
probe tests a missing or incorrect tag separately.

Six verdicts match Python directly. Python computes `timestamp` when
absent; Blood requires the emitted timestamp, following
the [Rust client](../../rust/wisp-protocol/tests/event_decoding_conformance.rs).
For other events, account for computed `stats.cost` and `effective_tokens`
separately. Never synthesize a timestamp or derive defaults from a sample.

## Validation boundaries

`Cursor.next_doc` bounds one complete JSON value. Require exhaustion before
returning it. Walk members with `next_field`, compare decoded `key_str()`
values and reject repeats, including escaped spellings. `message.delta` is
flat, so the probe checks every field directly. For nested events, check
each object with its own key set, descending through arrays and free-form
objects before any lookup or conversion that can discard duplicates. Plain
derived decoding skips unknown fields; see [the JSON probes](json_tests.blood).

The probe uses signed 64-bit integers and Blood's RFC 3339 timestamp range.
It does not establish parity for arbitrary Python integers or dates. Server
handshake responses, transport limits, command constraints beyond these
examples, nested duplicate detection and other events remain for HY-692
and HY-694. No wire schema or runtime behavior changes here.

## Check for drift

From the repository root with the Wisp development environment available:

```sh
uv run python -m wisp.rpc.protocol_schema --check
UPDATE_EVENT_DECODING_FIXTURE=0 uv run pytest tests/rpc/test_event_decoding_conformance.py
git diff --exit-code 2b48e39f -- schemas/live-rpc/ tests/fixtures/event_decoding_conformance.json fuzz/seeds/client_wire/valid/handshake-request.json
```

The first two checks compare the bundle and Python verdicts with the
current backend. The diff also flags coordinated changes since the reviewed
revision. Review changed tags, constraints and defaults, update the mapping
and tests, then advance the baseline to the reviewed merged revision.

From `blood/` with the [pinned compiler](../README.md#build-the-preview),
bypass verdict caching because the tests read files outside the package:

```sh
BLOOD_NO_VERDICT_CACHE=1 blood test probes/wire_tests.blood --engine native --timeout 12
```
