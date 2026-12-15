"""Scope predicates shared by the Python workflow and hook examples."""

from collections.abc import Iterator


def request_scopes_only(scopes: Iterator[object]) -> bool:
    # An empty message is not context. Names and roles do not determine scope.
    if next(scopes, None) != "request":
        return False
    for scope in scopes:
        if scope != "request":
            return False
    return True
