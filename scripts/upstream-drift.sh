#!/usr/bin/env bash
# Report upstream changes since the commits pinned in docs/parity/upstream.toml.
# Usage: scripts/upstream-drift.sh [name...]   (exit 1 when a watched path moved)
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
pins="$root/docs/parity/upstream.toml"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
names=("$@")
if [ ${#names[@]} -eq 0 ]; then
  mapfile -t names < <(grep -E '^\[[a-z-]+\]$' "$pins" | tr -d '[]')
fi
field() { awk -v s="[$1]" -v k="$2" '$0==s{f=1;next} /^\[/{f=0} f && $1==k {sub(/^[^=]*= */,""); print}' "$pins"; }
drift=0
for n in "${names[@]}"; do
  repo="$(field "$n" repo | tr -d '"')"
  pin="$(field "$n" commit | tr -d '"')"
  watch="$(field "$n" watch | tr -d '[],"')"
  if ! git clone -q --filter=blob:none "$repo" "$work/$n"; then
    echo "$n: could not clone $repo"; drift=1; continue
  fi
  head="$(git -C "$work/$n" rev-parse HEAD)"
  if [ "$head" = "$pin" ]; then echo "$n: at pin ${pin:0:7}"; continue; fi
  echo "$n: pin ${pin:0:7} -> head ${head:0:7}"
  if [ -n "$watch" ]; then
    # shellcheck disable=SC2086
    changes="$(git -C "$work/$n" log --oneline "$pin..$head" -- $watch)"
    if [ -n "$changes" ]; then drift=1; echo "$changes" | sed 's/^/  /'; else echo "  no watched paths changed"; fi
  fi
done
exit $drift
