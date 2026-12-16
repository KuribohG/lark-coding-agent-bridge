#!/usr/bin/env bash
# CMake launcher: giv-ccache.sh SOURCE_ROOT CCACHE COMPILER [args...]
# Each build has its own working directory, depfiles, objects and .giv-src.
# Only the ccache store and advisory locks are shared.
set -eu
src=${1%/}
launcher=$2
shift 2
if [[ $src != /* || ! -d $src || $src -ef . || -z ${CCACHE_DIR:-} ]]; then
    echo "giv-ccache requires an absolute source root, an out-of-tree build and CCACHE_DIR" >&2
    exit 2
fi
# Concurrent first compiles can race to create the same link. Never rebind it.
if [[ ! -L .giv-src ]]; then
    ln -sT -- "$src" .giv-src 2>/dev/null || true
fi
if [[ ! -L .giv-src || ! .giv-src -ef $src ]]; then
    echo "giv-ccache: .giv-src does not point to $src in $PWD" >&2
    exit 2
fi
args=()
unit=
for arg in "$@"; do
    case "$arg" in
        *.cc|*.cxx|*.cpp|*.C|*.c) unit=$arg ;;
    esac
    # Preserve generated files in the build tree, flags and macro values.
    case "$arg" in
        "$src"/*|-I"$src"|"-I$src/"*|"-isystem$src/"*|"-iquote$src/"*)
            arg=${arg/"$src"/.giv-src} ;;
    esac
    args+=("$arg")
done
if [[ -n $unit ]]; then
    # The basename only selects a lock. Every waiter rechecks its own
    # compiler, options and input contents through ccache.
    root=$CCACHE_DIR/giv-locks
    name=${unit##*/}
    [[ -d $root ]] || mkdir -p "$root"
    exec 8>>"$root/${name:0:200}.lock"
    flock -x 8
fi
exec "$launcher" "${args[@]}"
