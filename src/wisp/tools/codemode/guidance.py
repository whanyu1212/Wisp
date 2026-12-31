"""Extended script guidance shared by discovery and the inline fallback."""

SCRIPT_GUIDE = """Calls are statically type-checked before running. Call by name with keyword
arguments. Use the exact callable name directly, no tool import is needed.

Concurrency
Use `import asyncio` and `await asyncio.gather(...)` for independent reads. A failed
call ends the group. Use `await gather_settled(...)` to keep outcomes in order with
RuntimeError for failed calls. Reads and shell polls can overlap. Mutations serialize.

Results
The result prefix shown in the codemode description returns a dict with ok, value,
error, failure_code, retryable, recovery_hint, incomplete and exit_code. Inspect
exit_code separately for commands. Slice list fields inside dicts. For a preview
use str(data)[:200]. Catch ValueError to keep the original text if JSON decoding fails.

State
When a second script needs selected IDs, use a task-specific key. In the first
script use await store(key, ids). In the next use ids = await load(key) with
the same key. Verify against the original rows before discarding them.
Values are copied JSON (plain tuples become lists). Use await delete(key) to remove a key.
Keys must be nonempty strings up to 128 UTF-8 bytes. Limits are 128 keys, 32 nested containers,
64 KiB per value and 256 KiB total in compact UTF-8 JSON. Invalid keys and JSON
still raise with try_store. Failure, timeout and cancellation discard staged writes.
Saved state survives compaction and resuming the same branch after restart. Try
await load(key) before refetching retained data unless fresh data is required.

Python subset
Modules json, re, collections, itertools and math are not pre-imported. Use direct
attribute access for objects. For dicts use row.get("id"). Avoid getattr, hasattr, vars and dir.
Use comprehensions like [str(x) for x in items if x] in place of map and filter.
Generator expressions produce lists. For the first matching row, use
matches = [r for r in rows if r.get("active")]
first = matches[0] if matches else None
For large inputs, use a loop and break at the first match.
To help type inference, annotate heterogeneous containers,
e.g. rows: list[dict[str, object]] = []."""
