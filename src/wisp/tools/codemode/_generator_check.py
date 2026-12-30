"""Parse candidate scripts in an isolated interpreter. Never execute the input."""

from __future__ import annotations

import ast
import builtins
import symtable
import sys
from collections.abc import Iterator


def _may_handle_type_error(handler: ast.ExceptHandler, bound: set[str]) -> bool:
    """Defer aliases and complex exception handlers to the worker.

    Args:
        handler (ast.ExceptHandler): Handler protecting a candidate expression.
        bound (set[str]): Names the script can rebind at module level.

    Returns:
        bool: Whether this handler might catch the iterator mismatch.
    """
    if not isinstance(handler.type, ast.Name) or handler.type.id in bound:
        return True
    kind = vars(builtins).get(handler.type.id)
    return not isinstance(kind, type) or issubclass(TypeError, kind)


def _children(node: ast.AST, bound: set[str]) -> Iterator[ast.AST]:
    """Visit module-level expressions that can run outside a TypeError handler.

    Args:
        node (ast.AST): Parent whose execution context controls the child nodes.
        bound (set[str]): Names the script can rebind at module level.

    Yields:
        ast.AST: Candidate children in the same scope.
    """
    if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.Lambda, ast.ClassDef)):
        # A caller can catch the exception, or never invoke the function at all.
        return
    if isinstance(node, (ast.ListComp, ast.SetComp, ast.DictComp, ast.GeneratorExp)):
        # Only the outer iterable runs in this scope. The body can shadow next.
        yield node.generators[0].iter
    elif isinstance(node, (ast.Try, ast.TryStar)) and any(
        _may_handle_type_error(handler, bound) for handler in node.handlers
    ):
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
        bound = {
            symbol.get_name()
            for symbol in scope.get_symbols()
            if symbol.is_local() or symbol.is_assigned() or symbol.is_imported()
        }
        if "next" in bound:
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
        pending.extend(reversed(list(_children(node, bound))))
    return None


if __name__ == "__main__":
    print(_generator_line(sys.stdin.buffer.read().decode("utf-8")) or 0)
