---
title: Agent Skills
description: Discover, validate, and invoke project and user skills that follow the Agent Skills specification.
route: guide/skills.html
section: using
order: 11
layout: docs
listed: true
searchable: true
---

# Agent Skills

Wisp discovers metadata from directories that follow the
[Agent Skills specification](https://agentskills.io/specification). Inspect the current catalog and
isolated validation diagnostics with:

```bash
wisp skills [project-path]
```

## Discovery and precedence

| Precedence | Location |
|---|---|
| 1 (highest) | `<project>/.wisp/skills/<name>/SKILL.md` |
| 2 | `<project>/.agents/skills/<name>/SKILL.md` (and trusted project-local plugins) |
| 3 | `~/.wisp/skills/<name>/SKILL.md` |
| 4 | `~/.agents/skills/<name>/SKILL.md` |
| 5 | Enabled marketplace plugins (`<plugin>:<name>`, plus unique unprefixed alias) |
| 6 (lowest) | Wisp package-owned skills |

Each `SKILL.md` must begin with bounded YAML frontmatter containing a specification-valid `name` and
`description`. The declared name must match its parent directory. Wisp keeps string pairs from the
optional `metadata` mapping and ignores nested mappings and lists used by other clients. These
extensions cannot grant permissions. Invalid skills are reported individually.

Wisp scans project locations only after project trust is granted. User locations remain available
in untrusted projects.

### Command prerequisites

Run `wisp skills` or press `d` in `/skills` to see which declared commands Wisp found on `PATH`
when it built the catalog. To declare required executables in a skill you maintain, use a
space-separated string in the existing frontmatter:

```yaml
metadata:
  wisp-requires-bins: "git rg"
```

Use up to eight distinct command names, not paths or shell commands. Wisp also recognizes up
to eight simple `Bash(name:*)` entries in `allowed-tools` as **hints**, not requirements.
A missing hint may have a local fallback. Skills with no declarations or recognized hints have
no status. Wisp doesn't scan instructions, run the commands, check versions or grant access.
A missing command doesn't block invocation or add a Session panel warning.

Checks use absolute `PATH` directories. Restart Wisp after changing its launch environment;
reopening `/skills` shows the cached results.

### Installer-managed directory links

On macOS and Linux, a single directory symlink directly under `~/.agents/skills` or
`~/.wisp/skills` can point to an installed skill of the same name. For example,
`~/.agents/skills/demo` can point to `~/.my-installer/skills/demo`. Only link directories you trust.

Wisp checks the target one directory at a time and rejects additional links in the path.
The catalog remembers the target directory. Refresh skills after an installer changes the link
or replaces that directory. Protected paths apply to both the link name and the target.
Skill source roots, `SKILL.md` files and supporting resources must still be free of links.
Project, plugin and bundled sources cannot load skills through links. Platforms without secure
descriptor traversal, including Windows, keep this restriction for user sources too.

A direct alias to the selected skill is quiet. When a linked user install duplicates another user
install, Wisp also suppresses the warning if both contain only a byte-identical `SKILL.md` of at
most 64 KiB. Otherwise the higher-priority copy wins and Wisp reports the conflict.

### Bundled skills

Wisp ships one read-only package skill:

| Skill | Purpose |
|---|---|
| `wisp-development` | Wisp architecture, the Rust TUI's RPC boundary, generated catalogs, extension surfaces, safety, and verification |

It is available from source checkouts and installed wheels, including in untrusted projects.
Package skills have the lowest precedence; a project or user skill with the same name shadows it
using the same deterministic conflict rules. Wisp does not ship a GitHub delivery skill. Add your own
as a user or project skill if you want one.

## The `skill` tool

When the read-only `skill` tool is exposed, Wisp adds a separately bounded index of escaped skill
names and descriptions to model context. The model can call `skill` with `name` to load the selected
`SKILL.md` instructions, or add a forward-slash `resource` path to read a supporting file inside the
same skill directory.

Loaded content is delimited and labeled as subordinate task guidance; it cannot override Wisp's core
policy, the user's request, or runtime controls. Enable the tool with `--allow-read-tools`,
`--allow-tool skill`, or `--all-tools`, following the same exposure rules as other tools. Print mode
continues to expose no tools unless one of those options is selected.

Instruction and resource reads are UTF-8, bounded, protected-path aware, and reject absolute paths,
traversal, symlinks, junctions, non-regular files, and targets outside the selected skill. Absolute
skill paths are not shown to the model. Bundled scripts are returned only as text and never execute
automatically; execution still requires the normal command tool and approval policy. The optional
`allowed-tools` metadata field is descriptive only and cannot grant tool access or approval.

## Explicit invocation

The active operation keeps one immutable catalog snapshot. First-time project trust refreshes that
snapshot before the pending provider request begins. Invoke a cataloged skill explicitly from any
CLI, JSON/RPC, or TUI prompt flow with:

```text
/skill:<name> [additional instructions]
```

The directive must begin at the first character; names are case-sensitive, and the optional request
may span multiple lines. Wisp securely loads the bounded `SKILL.md` body, expands it into the
provider-visible user message, and applies the same policy to initial prompts, steering, and
follow-ups. Explicit invocation does not require exposing the `skill` tool and does not grant tool
access or approval.

## In the TUI

The TUI fetches the active immutable snapshot at startup. Type `/skill:` to see deterministic prefix
completions for the available names, or run `/skills` to inspect the cached catalog and its discovery
diagnostics without rescanning the filesystem. In the session side panel, `⚠ 1` next to Skills
means one discovery issue; select the row or skill count to open `/skills` for details.
Package and user skills are always available; project
skills refresh after first-time project trust is applied. Both surfaces remain available while a
prompt is running. Skill descriptions, diagnostics, paths, and requests are displayed as literal text
rather than terminal markup.

## Persistence

Sessions retain the exact submitted directive, additional request, instruction-content SHA-256,
truncation state, and provider-visible expansion as typed data. Replay uses that persisted expansion
even if the source skill later changes or disappears; a new invocation reads the current resource and
records a new hash. Live and restored TUI transcripts show a compact invocation row from that typed
metadata instead of exposing the provider-visible expansion.

Standalone skill installation (outside [marketplace plugins](plugins.md)), hot reload for edited `SKILL.md` files, bundled-script auto-execution, fuzzy completion, and a separate skill-management UI remain unsupported.

## Examples

- [`examples/extensions`](https://github.com/whanyu1212/Wisp/tree/main/examples/extensions) — a
  deterministic Python embedder example for static extension authoring. Wisp does not discover or
  import that example (or other user/project Python files) automatically.
- [`examples/skills/wisp-code-review`](https://github.com/whanyu1212/Wisp/tree/main/examples/skills/wisp-code-review)
  — a complete opt-in review skill, including installation instructions and a progressively loaded
  checklist.
