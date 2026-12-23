#!/usr/bin/env python3
"""The workspace directory, resolved against a checkout.

The flip (H8.115e) renamed the workspace directory to `.automata`; H8.115g removed
the old-name fallback once the migration window closed, so a checkout before
the flip is out of scope and the resolver answers one name. Every live script
that reads the workspace asks here instead of spelling it.

The name is resolved at call time, never at import: the coordinator may move
the tree under a running process, so a value cached before the move would be
wrong for the rest of that process.

Usage
    python3 scripts/coord/workspace.py [ROOT]   # print the directory name

Exit codes
    0  the directory was found
    2  it is not there under ROOT
"""

from __future__ import annotations

import sys
from pathlib import Path

# The one name the workspace directory has. The tuple stays so every reader
# keeps one shape; a second entry would be the fallback H8.115g removed.
NAMES = (".automata",)


def workspace_dir(root: Path, probe: str = "") -> Path | None:
    """Resolve the workspace directory under `root`, or None when it is absent.

    `probe` is a subpath that must be a directory under the candidate, so the
    board asks for `todo` and the worktree container asks for `worktrees`
    without mistaking a stray empty `.automata` for the workspace.
    """
    for name in NAMES:
        candidate = root / name
        target = candidate / probe if probe else candidate
        if target.is_dir():
            return candidate
    return None


def main(argv: list[str]) -> int:
    """Print the workspace directory name under the current checkout."""
    root = Path(argv[1]).resolve() if len(argv) > 1 else Path.cwd()
    workspace = workspace_dir(root)
    if workspace is None:
        print(
            "cannot run: no workspace directory ("
            + " or ".join(NAMES)
            + f") under {root}",
            file=sys.stderr,
        )
        return 2
    print(workspace.name)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
