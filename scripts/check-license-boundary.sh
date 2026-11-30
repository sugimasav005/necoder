#!/usr/bin/env bash
# Keep strong-copyleft dependencies explicit. cargo-deny ignores publish=false packages when
# licenses.private.ignore=true, which includes both this workspace and Zed's git-only crates.
set -euo pipefail

repo_root="$(cd "$(dirname "$0")/.." && pwd)"
metadata_file="$(mktemp)"
trap 'rm -f "$metadata_file"' EXIT

cargo metadata --format-version 1 >"$metadata_file"

# Zed rev a36d485 以降、Zed 側の GPL crate（ztracing / ztracing_macro / zlog）は無い（ztracing は
# Apache-2.0 に、zlog は依存から外れた）。GPL/AGPL は workspace 自身の AGPL だけを許す。

unexpected="$(
  jq -r --arg root "$repo_root" '
    .packages[]
    | . as $package
    # cargo-deny handles SPDX alternatives such as `Apache-2.0 OR GPL-2.0-only` by selecting an
    # allowed branch. This guard is for packages whose declared license is the strong-copyleft
    # license itself and which private.ignore could otherwise hide.
    | select((.license // "") as $license
        | $license == "GPL-3.0-only"
          or $license == "GPL-3.0-or-later"
          or $license == "AGPL-3.0-only"
          or $license == "AGPL-3.0-or-later")
    | select(
        (
          .source == null
          and .license == "AGPL-3.0-or-later"
          and (.manifest_path | startswith($root + "/crates/"))
        )
        | not
      )
    | "\(.name)\t\(.license // "<none>")\t\(.source // "workspace")"
  ' "$metadata_file"
)"

if [[ -n "$unexpected" ]]; then
  echo "Unexpected GPL/AGPL dependency boundary:" >&2
  echo "$unexpected" >&2
  exit 1
fi

echo "copyleft boundary ok: workspace AGPL only (no GPL crates from Zed)"
