"""Parse candidate scripts in an isolated interpreter. Never execute the input."""

from __future__ import annotations

import ast
import builtins
import symtable
import sys
from collections.abc import Iterator


def _may_handle_type_error(handler: ast.ExceptHandler) -> bool:
    """Defer aliases and complex exception handlers to the worker.

    Args:
        handler (ast.ExceptHandler): Handler protecting a candidate expression.

    Returns:
        bool: Whether this handler might catch the iterator mismatch.
    """
    if not isinstance(handler.type, ast.Name):
        return True
    kind = vars(builtins).get(handler.type.id)
    return not isinstance(kind, type) or issubclass(TypeError, kind)


def _children(node: ast.AST) -> Iterator[ast.AST]:
    """Visit module-level expressions that can run outside a TypeError handler.

    Args:
        node (ast.AST): Parent whose execution context controls the child nodes.

    Yields:
        ast.AST: Candidate children in the same scope.
    """
    if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.Lambda, ast.ClassDef)):
        # A caller can catch the exception, or never invoke the function at all.
        return
    if isinstance(node, (ast.Try, ast.TryStar)) and any(map(_may_handle_type_error, node.handlers)):
        yield from node.handlers
        yield from node.orelse
        yield from node.finalbody
    elif isinstance(node, ast.If) and isinstance(node.test, ast.Constant):
        yield from node.body if node.test.value else node.orelse
    elif isinstance(node, ast.IfExp) and isinstance(node.test, ast.Constant):
        yield node.body if node.test.value else node.orelse
    elif isinstance(node, ast.BoolOp):
        stop_value = isinstance(node.op, ast.Or)
        for operand in node.values:
            yield operand
            if isinstance(operand, ast.Constant) and bool(operand.value) == stop_value:
                break
    else:
        yield from ast.iter_child_nodes(node)


def _generator_line(source: str) -> int | None:
    """Locate a direct call to next with a generator and an optional default.

    Args:
        source (str): Untrusted script text supplied through standard input.

    Returns:
        int | None: First offending line, or None when Monty should decide.
    """
    try:
        tree = ast.parse(source)
        # Validate context-sensitive syntax (e.g. a stray break) without running code.
        compile(tree, "main.py", "exec", flags=ast.PyCF_ALLOW_TOP_LEVEL_AWAIT, dont_inherit=True)
        scope = symtable.symtable(source, "main.py", "exec")
        if "next" not in scope.get_identifiers() or scope.lookup("next").is_local():
            return None
    except (SyntaxError, ValueError, RecursionError):
        # Monty owns syntax diagnostics, including differences from host Python.
        return None

    pending: list[ast.AST] = [tree]
    while pending:
        node = pending.pop()
        if (
            isinstance(node, ast.Call)
            and isinstance(node.func, ast.Name)
            and node.func.id == "next"
            and 1 <= len(node.args) <= 2
            and not node.keywords
            and isinstance(node.args[0], ast.GeneratorExp)
        ):
            return node.lineno
        pending.extend(reversed(list(_children(node))))
    return None


if __name__ == "__main__":
    print(_generator_line(sys.stdin.buffer.read().decode("utf-8")) or 0)
