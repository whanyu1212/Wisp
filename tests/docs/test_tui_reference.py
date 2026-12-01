"""Keep the published command and key tables aligned with the Rust frontend."""

import re

from tests.support.paths import DOCS_SRC_DIR, REPO_ROOT

_CLIENT_SRC = REPO_ROOT / "rust" / "wisp-client" / "src"
_TUI_SRC = REPO_ROOT / "rust" / "wisp-tui" / "src"
_TUI_DOCS = DOCS_SRC_DIR / "guide" / "tui"


def test_slash_command_table_matches_rust_usage() -> None:
    shared_source = (_CLIENT_SRC / "commands.rs").read_text(encoding="utf-8")
    shared_usage = shared_source.split("pub fn usage(", 1)[1].split("pub fn usage_with_locals", 1)[
        0
    ]
    shared_registered = re.findall(r'"\w+" =>\s*(?:\{\s*)?"(/[^"\n]+)"', shared_usage)
    assert shared_registered, "Rust shared usage declarations must be found before comparing docs"

    local_source = (_TUI_SRC / "commands.rs").read_text(encoding="utf-8")
    local_usage = local_source.split("fn tui_local_commands(", 1)[1].split("fn usage(", 1)[0]
    local_registered = re.findall(r'usage:\s*"(/[^"\n]+)"', local_usage)
    assert local_registered, "Rust local usage declarations must be found before comparing docs"

    registered = [*shared_registered, *local_registered]

    document = (_TUI_DOCS / "commands.md").read_text(encoding="utf-8")
    table = document.split("## Slash commands", 1)[1].split("```text\n", 1)[1].split("```", 1)[0]
    documented = [re.split(r"\s{2,}", line.strip())[0] for line in table.splitlines()]
    assert sorted(documented) == sorted(registered)


def test_key_table_covers_visible_default_bindings() -> None:
    source = (_TUI_SRC / "keybindings.rs").read_text(encoding="utf-8")
    defaults = source.split("impl Default for Bindings", 1)[1].split("impl Bindings", 1)[0]
    # Visible chords carry a display label; hidden compatibility aliases do not.
    labels = re.findall(r'"([^"\n]+)"', defaults)
    assert labels, "Rust default key labels must be found before comparing docs"

    document = (_TUI_DOCS / "keybindings.md").read_text(encoding="utf-8")
    table = document.split("\n## Keybindings\n", 1)[1]
    keys = {
        key
        for line in table.splitlines()
        if line.startswith("| ")
        for key in re.findall(r"`([^`]+)`", line.split("|", 2)[1])
    }
    # The short labels in the live UI use PgUp/PgDn; the guide spells them out.
    aliases = {"PgUp": "PageUp", "PgDn": "PageDown"}
    assert {aliases.get(label, label) for label in labels} <= keys
