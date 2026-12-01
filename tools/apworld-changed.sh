#!/bin/sh
# Says whether the apworld must be built again for this commit, or whether the one in the release
# tagged <previous tag> is still right. Used by tools/release-3ds.sh and the Release workflow.
#
# Usage: sh tools/apworld-changed.sh <previous tag>
# Prints "changed" or "same". Anything unclear, such as a missing tag, counts as changed.
#
# The apworld holds apworld/ and the randomizer built from vendor/z17-randomizer. The tracker's
# map spots are built in too but only the 3DS app uses them, so changes to them alone don't count.
set -eu

cd "$(dirname "$0")/.."
previous=${1:-}
if [ -z "$previous" ] || ! git rev-parse -q --verify "refs/tags/$previous^{commit}" >/dev/null; then
  echo changed
  exit 0
fi
if git diff --quiet "$previous" HEAD -- apworld vendor/z17-randomizer rust-toolchain.toml \
  ':(exclude)vendor/z17-randomizer/randomizer/src/tracker'; then
  echo same
else
  echo changed
fi
