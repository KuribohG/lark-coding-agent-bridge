#!/usr/bin/env bash
# Linux, a recent ccache, g++, CMake and Ninja.
set -euo pipefail
launcher=$(realpath "$(dirname "$0")/../contrib/giv-ccache.sh")
root=$(mktemp -d "${TMPDIR:-/tmp}/giv-ccache.XXXXXX")
trap 'rm -rf -- "$root"' EXIT
export CCACHE_DIR="$root/cache" CCACHE_TEMPDIR="$root/scratch"
mkdir -p "$CCACHE_DIR" "$CCACHE_TEMPDIR"
pids=()
for i in {1..16}; do
    src="$root/src/$i"
    mkdir -p "$src/include" "$root/build/$i"
    echo '#define VALUE 42' > "$src/include/answer.h"
    printf '#include <answer.h>\nint main() {return VALUE;}\n' > "$src/main.cpp"
    (
        cd "$root/build/$i"
        export CCACHE_BASEDIR="$src"
        "$launcher" "$src" ccache g++ -I"$src/include" -MD -MF main.d -c "$src/main.cpp" -o main.o
    ) &
    pids+=("$!")
done
for pid in "${pids[@]}"; do wait "$pid"; done
for i in {1..16}; do
    cmp "$root/build/1/main.o" "$root/build/$i/main.o"
    grep -q '.giv-src/include/answer.h' "$root/build/$i/main.d"
done
ccache --print-stats | awk '$1 == "cache_miss" { miss = $2 } END { exit (miss != 1) }'
# A different tree must see its own header, including on an incremental build.
src="$root/src/2"
cat > "$src/CMakeLists.txt" <<'CMAKE'
cmake_minimum_required(VERSION 3.16)
project(check LANGUAGES CXX)
add_executable(check main.cpp)
target_include_directories(check PRIVATE include)
CMAKE
cmake -S "$src" -B "$root/ninja" -G Ninja "-DCMAKE_CXX_COMPILER_LAUNCHER=$launcher;$src;ccache"
cmake --build "$root/ninja"
"$root/ninja/check" && exit 1 || test "$?" = 42
echo '#define VALUE 7' > "$src/include/answer.h"
cmake --build "$root/ninja"
"$root/ninja/check" && exit 1 || test "$?" = 7
echo "16 cold builds, one cache miss, changed header rebuilt"
