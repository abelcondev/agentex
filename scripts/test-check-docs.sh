#!/usr/bin/env bash
set -euo pipefail
checker="$(cd "$(dirname "$0")" && pwd)/check-docs.py"
repo=$(mktemp -d)
trap 'rm -rf "$repo"' EXIT
cd "$repo"
git init -q
git config user.name Test
git config user.email test@example.com
mkdir docs
echo original > README.md
echo original > Cargo.toml
git add .
git commit -qm base
base=$(git rev-parse HEAD)

expect() {
  local actual=0
  python3 "$checker" "${2-$base}" "$(git rev-parse HEAD)" || actual=$?
  if [ "$actual" != "$1" ]; then
    echo "expected $1, got $actual at $(git log -1 --oneline)" >&2
    exit 1
  fi
}

expect 2
echo updated > README.md
echo added > docs/guide.md
git add .
git commit -qm docs
expect 0
expect 2 ""
expect 2 1111111111111111111111111111111111111111
echo changed > Cargo.toml
git commit -qam mixed
expect 2
base=$(git rev-parse HEAD)
printf 'bad \n' > docs/guide.md
git commit -qam whitespace
expect 1
printf 'bad\0data' > docs/guide.md
git commit -qam binary
expect 1
git mv Cargo.toml docs/manifest.md
git commit -qm rename
expect 2
base=$(git rev-parse HEAD)
ln -s ../README.md docs/link.md
git add .
git commit -qm symlink
expect 2
base=$(git rev-parse HEAD)
echo code > $'docs/first.md\nother.rs'
git add .
git commit -qm unusual
expect 2
echo "docs classifier tests passed"
