#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Web/JS lint, syntax, lockfile and reproducible install check.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"
for tool in node npm biome; do
    command -v "$tool" >/dev/null || {
        echo "web-lint: $tool missing" >&2
        exit 2
    }
done
git ls-files -z '*.js' '*.mjs' '*.cjs' | while IFS= read -r -d '' file; do
    node --check "$file"
done
biome lint --error-on-warnings tests/web
python3 - <<'PY'
import json
from pathlib import Path
lock = json.loads(Path("tests/web/package-lock.json").read_text(encoding="utf-8"))
if lock.get("lockfileVersion", 0) < 3:
    raise SystemExit("web-lint: package-lock.json must use lockfileVersion >= 3")
print("web-lint: package-lock.json lockfileVersion", lock["lockfileVersion"])
PY
(cd tests/web && npm ci --ignore-scripts --no-audit --no-fund)
echo "web-lint: JS syntax, Biome lint, lockfile and npm ci clean"
