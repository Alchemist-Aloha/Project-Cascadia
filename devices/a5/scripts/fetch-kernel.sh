#!/usr/bin/env bash
#
# Put the kernel source at build/linux, pinned to the version this port is
# written against.
#
#   bash scripts/fetch-kernel.sh              # clone it
#   KERNEL_SRC=/path/to/linux bash scripts/fetch-kernel.sh   # use an existing tree
#
# The patch stack applies to the exact release in kernel-source.sh.
# Keep older trees under a different name when switching branches.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TREE="$ROOT/build/linux"
source "$ROOT/scripts/kernel-source.sh"
KERNEL_URL="${KERNEL_URL:-https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git}"

fail() { echo "error: $*" >&2; exit 1; }
have() { command -v "$1" >/dev/null 2>&1; }

have git || fail "git is not installed"

if [ -n "${KERNEL_SRC:-}" ]; then
    src="$(cd "$KERNEL_SRC" && pwd -P)" || fail "KERNEL_SRC=$KERNEL_SRC does not exist"
    check_kernel_source "$src"
    mkdir -p "$ROOT/build"
    # A symlink, not a copy: the tree is ~1.5 GB and the build writes into it.
    [ -e "$TREE" ] && [ ! -L "$TREE" ] && fail "$TREE exists and is not a symlink; move it aside first"
    ln -sfn "$src" "$TREE"
    echo "==> build/linux -> $src ($KERNEL_TAG)"
    exit 0
fi

if [ -e "$TREE" ] || [ -L "$TREE" ]; then
    check_kernel_source "$TREE" || fail "move build/linux aside or select a $KERNEL_TAG tree with KERNEL_SRC"
    echo "==> build/linux already present ($KERNEL_TAG)"
    exit 0
fi

echo "==> cloning $KERNEL_URL at $KERNEL_TAG into build/linux"
echo "    (shallow: one commit, no history -- still a few hundred MB)"
echo "    git may warn that refs/tags/$KERNEL_TAG \"is not a commit\": the tag is"
echo "    annotated, git checks out the commit it points to, and that is correct."
mkdir -p "$ROOT/build"
git -c advice.detachedHead=false clone --depth 1 --branch "$KERNEL_TAG" "$KERNEL_URL" "$TREE"
check_kernel_source "$TREE"
echo "==> done: $KERNEL_TAG at $TREE"
