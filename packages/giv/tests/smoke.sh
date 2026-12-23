#!/usr/bin/env bash
set -euo pipefail

GIV="${GIV:?set GIV=/path/to/giv}"
REAL_GIT="$(command -v git)"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/giv-smoke.XXXXXX")"
DAEMON_PID=""
RO_DAEMON_PID=""

cleanup() {
  if [[ -n "${HUMAN_CTL_DIR:-}" ]] && [[ -d "$HUMAN_CTL_DIR" ]]; then
    for s in "$HUMAN_CTL_DIR"/*.sock; do
      [[ -S "$s" ]] && "$GIV" ctl --control "$s" shutdown >/dev/null 2>&1 || true
    done
  fi
  if [[ -n "$RO_DAEMON_PID" ]] && kill -0 "$RO_DAEMON_PID" 2>/dev/null; then
    "$GIV" ctl --control "$TMP/givd-ro.sock" shutdown >/dev/null 2>&1 || true
    kill -TERM "$RO_DAEMON_PID" 2>/dev/null || true
    wait "$RO_DAEMON_PID" 2>/dev/null || true
  fi
  if [[ -n "$DAEMON_PID" ]] && kill -0 "$DAEMON_PID" 2>/dev/null; then
    "$GIV" ctl --control "$TMP/givd.sock" shutdown >/dev/null 2>&1 || true
    kill -TERM "$DAEMON_PID" 2>/dev/null || true
    wait "$DAEMON_PID" 2>/dev/null || true
  fi
  if [[ -n "${HUMAN_MNT_DIR:-}" ]] && [[ -d "$HUMAN_MNT_DIR" ]]; then
    for m in "$HUMAN_MNT_DIR"/*; do
      [[ -d "$m" ]] && fusermount3 -u -z "$m" >/dev/null 2>&1 || true
    done
  fi
  fusermount3 -u -z "$TMP/mnt-ro" >/dev/null 2>&1 || true
  fusermount3 -u -z "$TMP/mnt" >/dev/null 2>&1 || true
  # A failed assertion can bypass the later phases' normal daemon shutdown.
  # Never let recursive cleanup traverse a still-mounted workspace.
  local pid m
  for pid in $(jobs -pr); do
    kill -TERM "$pid" 2>/dev/null || true
  done
  for m in "$TMP"/*.mnt; do
    [[ -d "$m" ]] && fusermount3 -u -z "$m" >/dev/null 2>&1 || true
  done
  rm -rf --one-file-system -- "$TMP"
}
trap cleanup EXIT

PASS=0
ok() { PASS=$((PASS + 1)); echo "  [PASS #$PASS] $1"; }
fail() { echo "  [FAIL] $1" >&2; exit 1; }
assert_eq() {
  if [[ "$1" != "$2" ]]; then
    fail "$3: expected '$2', got '$1'"
  fi
}

echo "=== 1. Prepare seed Git repo & bare GitLab mirror ==="
mkdir -p "$TMP/seed" "$TMP/gitlab.git" "$TMP/shim"
"$REAL_GIT" init -q --bare -b main "$TMP/gitlab.git"
"$REAL_GIT" init -q -b main "$TMP/seed"
"$REAL_GIT" -C "$TMP/seed" config user.name "Human Dev"
"$REAL_GIT" -C "$TMP/seed" config user.email "human@example.com"
printf 'build/\n*.o\n.cargo/\n' > "$TMP/seed/.gitignore"
printf 'hello world\n' > "$TMP/seed/README.md"
printf 'line1\nline2\nline3\nline4\nline5\n' > "$TMP/seed/shared.txt"
mkdir -p "$TMP/seed/src"
printf 'int main() { return 0; }\n' > "$TMP/seed/src/main.c"
"$REAL_GIT" -C "$TMP/seed" add -A
"$REAL_GIT" -C "$TMP/seed" commit -q -m "initial commit"
"$REAL_GIT" -C "$TMP/seed" push -q "$TMP/gitlab.git" main
SEED_HEAD="$("$REAL_GIT" -C "$TMP/seed" rev-parse HEAD)"

echo "=== 2. Admission checks (allows symlinks & LFS, rejects eol=crlf & custom filters) ==="
"$GIV" check-git "$TMP/seed" >/dev/null && ok "compliant repo passes admission"

cp -a "$TMP/seed" "$TMP/ok-sym"
ln -s README.md "$TMP/ok-sym/link.md"
"$REAL_GIT" -C "$TMP/ok-sym" add link.md && "$REAL_GIT" -C "$TMP/ok-sym" commit -q -m "add symlink"
SYM_CHK="$("$GIV" check-git "$TMP/ok-sym")"
python3 -S -c 'import sys,json; d=json.load(sys.stdin); assert d["compliant"] is True and d["features"]["symlinks"]==1, d' <<<"$SYM_CHK"
ok "tracked symlink accepted by admission and reported in features"

cp -a "$TMP/seed" "$TMP/ok-lfs"
printf '*.bin filter=lfs diff=lfs merge=lfs -text\n' > "$TMP/ok-lfs/.gitattributes"
"$REAL_GIT" -C "$TMP/ok-lfs" add .gitattributes && "$REAL_GIT" -C "$TMP/ok-lfs" commit -q -m "add lfs"
LFS_CHK="$("$GIV" check-git "$TMP/ok-lfs")"
python3 -S -c 'import sys,json; d=json.load(sys.stdin); assert d["compliant"] is True and d["features"]["has_lfs"] is True, d' <<<"$LFS_CHK"
ok "Git LFS .gitattributes accepted by admission and reported in features"

cp -a "$TMP/seed" "$TMP/bad-attr"
printf '*.txt eol=crlf\n*.sec filter=git-crypt\n' > "$TMP/bad-attr/.gitattributes"
"$REAL_GIT" -C "$TMP/bad-attr" add .gitattributes && "$REAL_GIT" -C "$TMP/bad-attr" commit -q -m "add crlf + crypt"
if "$GIV" check-git "$TMP/bad-attr" >/dev/null 2>&1; then
  fail "eol=crlf / custom filter .gitattributes should be rejected"
else
  ok "non-LFS byte-altering .gitattributes (eol=crlf, filter=git-crypt) rejected by admission"
fi

echo "=== 3. Init giv repo (full copy into pack slab, zero loose objects) & start givd ==="
"$GIV" init --from-git "$TMP/gitlab.git" --ref refs/heads/main --copy "$TMP/repo.giv" >/dev/null
ok "giv init --from-git --copy succeeded"

mkdir -p "$TMP/state" "$TMP/mnt"
"$GIV" daemon --repo "$TMP/repo.giv" --state "$TMP/state" --control "$TMP/givd.sock" --worker-control "$TMP/givd-worker.sock" --threads 16 "$TMP/mnt" >"$TMP/givd.log" 2>&1 &
DAEMON_PID=$!
for _ in $(seq 1 100); do
  if [[ -S "$TMP/givd.sock" ]] && "$GIV" ctl --control "$TMP/givd.sock" stat >/dev/null 2>&1; then
    break
  fi
  sleep 0.05
done
STAT_JSON="$("$GIV" ctl --control "$TMP/givd.sock" stat)"
assert_eq "$(python3 -S -c 'import sys,json; print(json.load(sys.stdin)["store"]["loose_objects"])' <<<"$STAT_JSON")" "0" "zero loose objects"
ok "givd mounted & serving with 0 loose objects"

echo "=== 4. Create zero-.git workspace, verify hidden marker & file operations ==="
"$GIV" ctl --control "$TMP/givd.sock" ws_create name=w1 base=main >/dev/null
WS1="$TMP/mnt/w1"
[[ ! -e "$WS1/.git" ]] || fail "workspace must not expose .git"
if ls -a "$WS1" | grep -qx '.giv-ws'; then
  fail ".giv-ws should be omitted from readdir"
fi
[[ -r "$WS1/.giv-ws" ]] || fail ".giv-ws should be readable on direct lookup"
assert_eq "$(cat "$WS1/README.md")" "hello world" "lower file read via FUSE"
ok "zero-.git workspace created with hidden lookup-only .giv-ws"

# Make edits: modify, create nested, delete, ignored build artifact + ignored symlink
printf 'LINE1_W1\nline2\nline3\nline4\nline5\n' > "$WS1/shared.txt"
printf 'w1 feature\n' > "$WS1/w1.txt"
mkdir -p "$WS1/build"
printf 'compiled obj\n' > "$WS1/build/out.o"
ln -s /nonexistent "$WS1/build/venv_sym"
ok "ignored build/venv_sym tolerated cleanly in workspace overlay"
mkdir -p "$WS1/.cargo"
printf '[build]\ntarget-dir = "build/cargo"\n' > "$WS1/.cargo/config.toml"
mkdir -p "$WS1/src/.cargo"
printf '[build]\nrustflags = ["-C", "target-cpu=native"]\n' > "$WS1/src/.cargo/config.toml"
STATUS_JSON="$(cd "$WS1" && "$GIV" status --json)"
python3 -S -c 'import sys,json; d=json.load(sys.stdin); assert d["ignored_build_config"] == [".cargo/config.toml", "src/.cargo/config.toml"], d' <<<"$STATUS_JSON"
STATUS_TEXT="$(cd "$WS1" && "$GIV" status)"
grep -q 'ignored build configuration' <<<"$STATUS_TEXT" || fail "status did not warn about ignored Cargo configuration"
ok "ignored Cargo configuration is surfaced even though it stays out of status entries"

echo "=== 5. Immutable CitC-style snapshot, readonly mount & materialize ==="
SNAP_JSON="$(cd "$WS1" && "$GIV" snap --label precheck-1)"
SNAP_ID="$(python3 -S -c 'import sys,json; print(json.load(sys.stdin)["snapshot"]["id"])' <<<"$SNAP_JSON")"
SNAP_TREE="$(python3 -S -c 'import sys,json; print(json.load(sys.stdin)["snapshot"]["tree_oid"])' <<<"$SNAP_JSON")"
# Edit workspace AFTER snap; snapshot must stay immutable!
printf 'LATER_EDIT\n' > "$WS1/w1.txt"

"$GIV" ctl --control "$TMP/givd.sock" snap_mount snapshot="$SNAP_ID" name=ro-snap1 >/dev/null
assert_eq "$(cat "$TMP/mnt/ro-snap1/w1.txt")" "w1 feature" "readonly snap isolated from later edits"
if (echo hack > "$TMP/mnt/ro-snap1/w1.txt") 2>/dev/null; then
  fail "readonly snap mount should refuse writes (EROFS)"
else
  ok "readonly snapshot mount serves immutable tree and refuses writes"
fi

"$GIV" ctl --control "$TMP/givd.sock" snap_materialize snapshot="$SNAP_ID" dest="$TMP/mat-snap1" >/dev/null
assert_eq "$(cat "$TMP/mat-snap1/w1.txt")" "w1 feature" "materialized snapshot content"
[[ ! -e "$TMP/mat-snap1/build/out.o" ]] || fail "ignored artifact must not enter snapshot"
ok "snapshot materialized cleanly for remote execution"

# Restore w1.txt for clean commit later
printf 'w1 feature\n' > "$WS1/w1.txt"

echo "=== 6. Tier-2 lightweight git shim (read-only parity + write blocking + nested git init passthrough) ==="
ln -sf "$GIV" "$TMP/shim/git"
export PATH="$TMP/shim:$PATH"
export GIV_REAL_GIT="$REAL_GIT"

GIT_STATUS_TEXT="$(git -C "$WS1" status 2>&1)"
grep -q 'ignored build configuration' <<<"$GIT_STATUS_TEXT" || fail "git status shim did not warn about ignored Cargo configuration"
PORCELAIN_WITH_WARNING="$(git -C "$WS1" status --porcelain 2>&1)"
grep -q 'ignored build configuration' <<<"$PORCELAIN_WITH_WARNING" || fail "porcelain status shim dropped the ignored configuration warning"

expect_unsupported() {
  local rc=0
  "$@" >/dev/null 2>&1 || rc=$?
  [[ "$rc" -eq 2 ]] || fail "expected unsupported option exit 2, got $rc: $*"
}
expect_unsupported git -C "$WS1" branch --merged HEAD
expect_unsupported git -C "$WS1" describe --exact-match
expect_unsupported git -C "$WS1" describe --match 'v*'
expect_unsupported git -C "$WS1" reflog expire --expire=now --all
expect_unsupported git -C "$WS1" archive --format=zip -o "$TMP/rejected.zip" HEAD
expect_unsupported git -C "$WS1" blame -w README.md
expect_unsupported git -C "$WS1" config --file "$TMP/no-such-config" --get user.name
expect_unsupported git --work-tree=/ -C "$WS1" status --porcelain
[[ ! -e "$TMP/rejected.zip" ]] || fail "unsupported archive format wrote an output file"

assert_eq "$(git -C "$WS1" rev-parse HEAD)" "$SEED_HEAD" "git rev-parse HEAD"
assert_eq "$(git -C "$WS1" rev-parse --show-toplevel)" "$WS1" "git rev-parse --show-toplevel"
assert_eq "$(git -C "$WS1" rev-parse --is-inside-work-tree)" "true" "git rev-parse --is-inside-work-tree"
assert_eq "$(git -C "$WS1" rev-parse --is-bare-repository)" "false" "git rev-parse --is-bare-repository"
assert_eq "$(git -C "$WS1" config --get core.bare)" "false" "read-only git config --get"

PORC="$(git -C "$WS1" status --porcelain)"
grep -q '^ M shared.txt$' <<<"$PORC" || fail "git status missing modified shared.txt: $PORC"
grep -q '^?? w1.txt$' <<<"$PORC" || fail "git status missing untracked w1.txt: $PORC"
if grep -q 'build/out.o' <<<"$PORC"; then
  fail "git status leaked ignored build/out.o"
fi
assert_eq "$(git -C "$WS1" diff --name-only)" "shared.txt" "git diff --name-only"
git -C "$WS1" diff | grep -q '^-line1$' || fail "git diff missing -line1"
git -C "$WS1" diff | grep -q '^+LINE1_W1$' || fail "git diff missing +LINE1_W1"
assert_eq "$(git -C "$WS1" show HEAD:README.md)" "hello world" "git show HEAD:README.md"
git -C "$WS1" cat-file -e HEAD:src/main.c || fail "git cat-file -e"
assert_eq "$(git -C "$WS1" ls-files src)" "src/main.c" "git ls-files"
assert_eq "$(git -C "$WS1" ls-files -- ':(literal)README.md')" "README.md" "git ls-files :(literal)"
assert_eq "$(git -C "$WS1" ls-files -- ':/src/main.c')" "src/main.c" "git ls-files :/"
assert_eq "$(git -C "$WS1" rev-list --count HEAD)" "1" "git rev-list --count"
git -C "$WS1" check-ignore -q build/out.o || fail "git check-ignore"
ok "git shim read-only commands match Git semantics"

# Compare the wire formats byte-for-byte, including embedded NULs, binary
# payloads and the missing-object record in the middle of a batch.
"$GIV" ctl --control "$TMP/givd.sock" ws_create name=wire base=main >/dev/null
WIRE="$TMP/mnt/wire"
(
  cd "$WIRE"
  if "$GIV" add -A 2>"$TMP/add.err"; then fail "worker staging allowed"; fi
  grep -q 'giv commit' "$TMP/add.err" || fail "missing self-staging hint"
  printf 'raw\0bytes\n' > binary.dat
  printf 'trailing \n' > added.txt
  "$GIV" commit -m 'wire formats' >/dev/null
  assert_eq "$(git rev-parse main)" "$SEED_HEAD" "agent commits leave main unchanged"
  assert_eq "$(cat "$(git rev-parse --git-path HEAD)")" "$(git rev-parse HEAD)" "private virtual HEAD"
  [[ ! -e "$(git rev-parse --git-path MERGE_HEAD)" ]] || fail "unexpected merge marker"
  git show-ref --verify --quiet refs/heads/main || fail "main ref missing"
  if git show-ref --verify --quiet refs/heads/no-such; then fail "nonexistent ref reported"; fi
  assert_eq "$(git for-each-ref --format='%(refname)' 'refs/heads/m*')" "refs/heads/main" "ref glob"
  assert_eq "$(git rev-list --count --merges HEAD)" "0" "no merges"
  assert_eq "$(git rev-parse HEAD:binary.dat)" "$("$REAL_GIT" hash-object binary.dat)" "blob oid"
  git cat-file blob HEAD:binary.dat | cmp - binary.dat
  if git cat-file blob HEAD:missing > /dev/null 2>"$TMP/missing.err"; then fail "missing blob accepted"; fi
  [[ -s "$TMP/missing.err" ]] || fail "missing blob not diagnosed"
  printf 'HEAD:binary.dat\nHEAD:missing\nHEAD:README.md\n' > "$TMP/queries"
  for path in binary.dat README.md; do
    printf '%s blob %s\n' "$(git rev-parse "HEAD:$path")" "$(wc -c < "$path")"
    cat "$path"
    printf '\n'
    if [[ "$path" == binary.dat ]]; then printf 'HEAD:missing missing\n'; fi
  done > "$TMP/batch"
  git cat-file --batch < "$TMP/queries" | cmp - "$TMP/batch"
  git cat-file '--batch-check=%(objecttype) %(objectsize)' < "$TMP/queries" > "$TMP/check"
  printf 'blob 10\nHEAD:missing missing\nblob 12\n' | cmp - "$TMP/check"
  for args in 'ls-tree -rlz main -- src README.md' 'log -1 --format=%H%x00%ci%x00%cI%x00%aI main' 'cat-file -p main:src'; do
    "$REAL_GIT" -C "$TMP/seed" $args > "$TMP/native"
    git $args | cmp - "$TMP/native"
  done
  assert_eq "$(git diff --summary main HEAD -- added.txt)" " create mode 100644 added.txt" "added file summary"
  assert_eq "$(git diff --name-only --diff-filter=A main HEAD -- '*.txt')" added.txt "filter by type and glob"
  if git diff --check main HEAD > "$TMP/check"; then fail "trailing whitespace accepted"; else assert_eq "$?" 2 "diff --check"; fi
  grep -q '^added.txt:1:' "$TMP/check" || fail "incorrect whitespace report"
  printf 'edited\n' > README.md
  assert_eq "$(git grep -o hello HEAD -- README.md)" "HEAD:README.md:hello" "grep historical tree"
  if git grep -q edited HEAD -- README.md; then fail "historical grep read dirty files"; fi
  if git diff --quiet -- '*.md'; then fail "glob missed edit"; fi
  git diff --quiet -- . ':(exclude)README.md' || fail "excluded edit still visible"
  if git ls-files --error-unmatch -- missing >/dev/null 2>&1; then fail "missing file accepted"; fi
  if git log -1 --format=%Q >/dev/null 2>&1; then fail "unknown log format accepted"; fi
  if git diff --unknown >/dev/null 2>&1; then fail "unknown option accepted"; fi
  if git diff missing-ref -- README.md >/dev/null 2>&1; then fail "unknown revision accepted"; fi
  python3 -S -c 'import os; f=open("io.tmp","wb"); f.write(b"test"); f.flush(); os.fsync(f.fileno()); f.close()'
  "$GIV" ctl --control "$TMP/givd.sock" stat | python3 -S -c 'import sys,json; io=json.load(sys.stdin)["fuse_io"]; assert io["write"]["bytes"]>=4 and io["fsync"]["calls"]>=1, io'
)
ok "worker wire formats, history, path filters, diff checks and FUSE I/O stats"

# Newly added dcz-critical read-only git shim commands: archive, count-objects, grep
TAR_LIST="$(git -C "$WS1" archive --format=tar --prefix=pkg/ HEAD | tar -tf - | sort)"
grep -qx 'pkg/README.md' <<<"$TAR_LIST" || fail "git archive missing pkg/README.md: $TAR_LIST"
grep -qx 'pkg/src/main.c' <<<"$TAR_LIST" || fail "git archive missing pkg/src/main.c: $TAR_LIST"
git -C "$WS1" archive --format=tar -o "$TMP/sub.tar" HEAD src
assert_eq "$(tar -tf "$TMP/sub.tar")" "src/main.c" "git archive -o path filter"
ok "git archive streams valid POSIX tar with --prefix, -o, and path filters"

CO_V="$(git -C "$WS1" count-objects -v)"
grep -qx 'count: 0' <<<"$CO_V" || fail "git count-objects -v missing count: 0: $CO_V"
grep -q '^in-pack: ' <<<"$CO_V" || fail "git count-objects -v missing in-pack: $CO_V"
git -C "$WS1" count-objects -vH | grep -q '^size: 0 bytes$' || fail "git count-objects -vH"
ok "git count-objects -v / -vH reports zero loose objects and pack slab counts"

assert_eq "$(git -C "$WS1" grep -l 'LINE1_W1')" "shared.txt" "git grep -l working tree"
assert_eq "$(git -C "$WS1" grep -n -i 'line1_w1')" "shared.txt:1:LINE1_W1" "git grep -ni"
assert_eq "$(git -C "$WS1" grep -c -F 'int main()')" "src/main.c:1" "git grep -cF"
assert_eq "$(git -C "$WS1" grep 'hello world' HEAD)" "HEAD:README.md:hello world" "git grep against HEAD rev"
if git -C "$WS1" grep -q 'definitely_not_present_xyz'; then
  fail "git grep should exit 1 on no match"
fi
ok "git grep supports working-tree and rev search with -n/-i/-l/-c/-F/-q"

# Write commands MUST be blocked with exit code 2!
for badcmd in "config core.bare true" "checkout main" "commit -m x" "push origin main" "reset --hard"; do
  set +e
  git -C "$WS1" $badcmd >/dev/null 2>&1
  rc=$?
  set -e
  assert_eq "$rc" "2" "mutating git '$badcmd' must exit 2"
done
ok "mutating git commands blocked cleanly (exit 2)"

# Nested `git init` (both `git init <subdir>` and `git -C <subdir> init`) MUST pass through to real git!
git init -q -b main "$WS1/build/scratch_repo"
git -C "$WS1/build/scratch_repo" config user.name "Test"
git -C "$WS1/build/scratch_repo" config user.email "t@t"
echo hi > "$WS1/build/scratch_repo/f.txt"
git -C "$WS1/build/scratch_repo" add f.txt
git -C "$WS1/build/scratch_repo" commit -q -m "nested test repo"
assert_eq "$(git -C "$WS1/build/scratch_repo" rev-list --count HEAD)" "1" "nested git init passthrough"
mkdir -p "$WS1/build/scratch_repo2"
git -C "$WS1/build/scratch_repo2" init -q -b main
[[ -d "$WS1/build/scratch_repo2/.git" ]] || fail "git -C <subdir> init must pass through"
ok "nested git init test repos pass through to real git transparently"

echo "=== 7. Parallel multi-agent 3-way merge, stable ChangeId, conflict isolation & ws_sync ==="
"$GIV" ctl --control "$TMP/givd.sock" ws_create name=w2 base=main >/dev/null
"$GIV" ctl --control "$TMP/givd.sock" ws_create name=w3 base=main >/dev/null
WS2="$TMP/mnt/w2"
WS3="$TMP/mnt/w3"

printf 'line1\nline2\nline3\nline4\nLINE5_W2\n' > "$WS2/shared.txt"
printf 'w2 feature\n' > "$WS2/w2.txt"

printf 'CONFLICT_W3\nline2\nline3\nline4\nline5\n' > "$WS3/shared.txt"

C1_JSON="$(cd "$WS1" && "$GIV" commit -m "w1 change")"
C2_JSON="$(cd "$WS2" && "$GIV" commit -m "w2 change")"
C3_JSON="$(cd "$WS3" && "$GIV" commit -m "w3 conflicting change")"
CHG1="$(python3 -S -c 'import sys,json; print(json.load(sys.stdin)["change_id"])' <<<"$C1_JSON")"
CHG2="$(python3 -S -c 'import sys,json; print(json.load(sys.stdin)["change_id"])' <<<"$C2_JSON")"
CHG3="$(python3 -S -c 'import sys,json; print(json.load(sys.stdin)["change_id"])' <<<"$C3_JSON")"

LAND_JSON="$("$GIV" land --control "$TMP/givd.sock" "$CHG1" "$CHG2" "$CHG3")"
LANDED_N="$(python3 -S -c 'import sys,json; print(len(json.load(sys.stdin)["landed"]))' <<<"$LAND_JSON")"
CONF_N="$(python3 -S -c 'import sys,json; print(len(json.load(sys.stdin)["conflicts"]))' <<<"$LAND_JSON")"
assert_eq "$LANDED_N" "2" "w1+w2 must land cleanly via in-process 3-way merge"
assert_eq "$CONF_N" "1" "w3 must be isolated as conflict"
ok "batch land: w1 + w2 3-way merged atomically, w3 isolated as conflict"

# Sync w1 to main: must see w2.txt AND merged shared.txt while keeping build/out.o!
MTIME_BEFORE="$(python3 -S -c 'import os,sys; print(os.stat(sys.argv[1]).st_mtime_ns)' "$WS1/shared.txt")"
"$GIV" sync --control "$TMP/givd.sock" --ws w1 main --mode reset >/dev/null
MTIME_AFTER="$(python3 -S -c 'import os,sys; print(os.stat(sys.argv[1]).st_mtime_ns)' "$WS1/shared.txt")"
(( MTIME_AFTER > MTIME_BEFORE )) || fail "ws_sync must advance the mtime of changed source files"
assert_eq "$(cat "$WS1/w2.txt")" "w2 feature" "ws_sync exposes w2.txt"
assert_eq "$(head -n1 "$WS1/shared.txt")" "LINE1_W1" "merged top line"
assert_eq "$(tail -n1 "$WS1/shared.txt")" "LINE5_W2" "merged bottom line"
[[ -f "$WS1/build/out.o" ]] || fail "untracked build/out.o must survive ws_sync reset"
ok "ws_sync updated workspace in O(changed) while preserving build/"

# Stable ChangeId check: chg2 has landed_oid != original commit_oid (was rebased), same ChangeId!
CHG2_SHOW="$("$GIV" ctl --control "$TMP/givd.sock" change_show change="$CHG2")"
python3 -S -c 'import sys,json; c=json.load(sys.stdin)["change"]; assert c["status"]=="landed" and len(c["revisions"])==2 and c["landed_oid"]==c["revisions"][-1]["commit_oid"]' <<<"$CHG2_SHOW"
ok "stable ChangeId tracks rebased revision cleanly"

echo "=== 8. Content-addressed Observation Cache & Revert/Undo ==="
"$GIV" obs record --control "$TMP/givd.sock" --snapshot "$SNAP_ID" --target unit-tests --status pass --duration-ms 420 >/dev/null
OBS_Q="$("$GIV" obs query --control "$TMP/givd.sock" --tree "$SNAP_TREE" --target unit-tests)"
python3 -S -c 'import sys,json; obs=json.load(sys.stdin)["observations"]; assert len(obs)==1 and obs[0]["status"]=="pass"' <<<"$OBS_Q"
ok "observation cache hit by content-addressed tree_oid"

MAIN_BEFORE_REV="$("$GIV" ctl --control "$TMP/givd.sock" resolve_rev rev=main | python3 -S -c 'import sys,json; print(json.load(sys.stdin)["oid"])')"
"$GIV" revert --control "$TMP/givd.sock" "$CHG2" >/dev/null
MAIN_AFTER_REV="$("$GIV" ctl --control "$TMP/givd.sock" resolve_rev rev=main | python3 -S -c 'import sys,json; print(json.load(sys.stdin)["oid"])')"
[[ "$MAIN_BEFORE_REV" != "$MAIN_AFTER_REV" ]] || fail "revert must advance main"
"$GIV" undo --control "$TMP/givd.sock" >/dev/null
MAIN_AFTER_UNDO="$("$GIV" ctl --control "$TMP/givd.sock" resolve_rev rev=main | python3 -S -c 'import sys,json; print(json.load(sys.stdin)["oid"])')"
assert_eq "$MAIN_AFTER_UNDO" "$MAIN_BEFORE_REV" "undo restores exact pre-revert main"
ok "in-process revert + op-log undo verified"

echo "=== 9. 100% GitLab bidirectional export/import + git fsck --full + non-FF rebase ==="
LOOSE_BEFORE="$("$REAL_GIT" --git-dir="$TMP/gitlab.git" count-objects | awk '{print $1}')"
EXP1="$("$GIV" ctl --control "$TMP/givd.sock" export_git git_path="$TMP/gitlab.git" src_ref=refs/heads/main dst_ref=refs/heads/main)"
"$REAL_GIT" --git-dir="$TMP/gitlab.git" fsck --full --strict >/dev/null
"$REAL_GIT" clone -q "$TMP/gitlab.git" "$TMP/human-clone"
assert_eq "$(cat "$TMP/human-clone/w1.txt")" "w1 feature" "GitLab clone has w1.txt"
assert_eq "$(cat "$TMP/human-clone/w2.txt")" "w2 feature" "GitLab clone has w2.txt"
assert_eq "$(tail -n1 "$TMP/human-clone/shared.txt")" "LINE5_W2" "GitLab clone has 3-way merged shared.txt"
"$REAL_GIT" -C "$TMP/human-clone" log -n 1 | grep -q "Giv-Change-Id: $CHG2" || fail "missing Giv-Change-Id trailer"
LOOSE_AFTER="$("$REAL_GIT" --git-dir="$TMP/gitlab.git" count-objects | awk '{print $1}')"
assert_eq "$((LOOSE_AFTER - LOOSE_BEFORE))" "0" "exported GitLab packfile created 0 new loose objects"
ok "GitLab export passed git fsck --full with 0 new loose objects and exact trailers"

# Simulate concurrent human push to GitLab + agent land in giv (non-FF!)
"$REAL_GIT" -C "$TMP/human-clone" config user.name "Human"
"$REAL_GIT" -C "$TMP/human-clone" config user.email "h@e"
echo "from human on gitlab" > "$TMP/human-clone/human.txt"
"$REAL_GIT" -C "$TMP/human-clone" add human.txt
"$REAL_GIT" -C "$TMP/human-clone" commit -q -m "human MR merged on GitLab"
"$REAL_GIT" -C "$TMP/human-clone" push -q origin main

echo "from agent in giv" > "$WS1/agent_after.txt"
C4_JSON="$(cd "$WS1" && "$GIV" commit -m "agent concurrent commit" --new)"
CHG4="$(python3 -S -c 'import sys,json; print(json.load(sys.stdin)["change_id"])' <<<"$C4_JSON")"
"$GIV" land --control "$TMP/givd.sock" "$CHG4" >/dev/null

EXP2="$("$GIV" ctl --control "$TMP/givd.sock" export_git git_path="$TMP/gitlab.git" src_ref=refs/heads/main dst_ref=refs/heads/main)"
python3 -S -c 'import sys,json; assert json.load(sys.stdin)["export"]["rebased_on_remote"] is True' <<<"$EXP2"
"$REAL_GIT" --git-dir="$TMP/gitlab.git" fsck --full --strict >/dev/null
"$REAL_GIT" -C "$TMP/human-clone" pull -q --ff-only origin main
assert_eq "$(cat "$TMP/human-clone/human.txt")" "from human on gitlab" "human commit preserved"
assert_eq "$(cat "$TMP/human-clone/agent_after.txt")" "from agent in giv" "rebased agent commit exported"
ok "non-FF GitLab export auto-imported human commit, rebased in-memory, and pushed FF cleanly"

echo "=== 10. Crash recovery (kill -9 givd with dirty edits & whiteouts) ==="
echo "dirty before crash" > "$WS1/unsaved.txt"
rm "$WS1/README.md"
kill -9 "$DAEMON_PID"
wait "$DAEMON_PID" 2>/dev/null || true
DAEMON_PID=""

"$GIV" daemon --repo "$TMP/repo.giv" --state "$TMP/state" --control "$TMP/givd.sock" --worker-control "$TMP/givd-worker.sock" --threads 16 "$TMP/mnt" >>"$TMP/givd.log" 2>&1 &
DAEMON_PID=$!
for _ in $(seq 1 100); do
  if [[ -S "$TMP/givd.sock" ]] && "$GIV" ctl --control "$TMP/givd.sock" stat >/dev/null 2>&1; then
    break
  fi
  sleep 0.05
done
assert_eq "$(cat "$WS1/unsaved.txt")" "dirty before crash" "dirty file survived kill -9"
[[ ! -e "$WS1/README.md" ]] || fail "whiteout deletion must survive kill -9"
ST_AFTER="$("$GIV" ctl --control "$TMP/givd.sock" stat)"
assert_eq "$(python3 -S -c 'import sys,json; print(json.load(sys.stdin)["store"]["loose_objects"])' <<<"$ST_AFTER")" "0" "still 0 loose objects after crash recovery"
ok "kill -9 crash recovery detached dead mount and preserved all workspace edits & slab objects"

echo "=== 11. Remote mirror bidirectional sync (giv sync-remote over file:// URL) ==="
"$REAL_GIT" init -q --bare -b main "$TMP/remote.git"
"$GIV" ctl --control "$TMP/givd.sock" sync_remote remote_url="file://$TMP/remote.git" src_ref=refs/heads/main remote_ref=refs/heads/main >/dev/null
"$REAL_GIT" --git-dir="$TMP/remote.git" fsck --full --strict >/dev/null
"$REAL_GIT" clone -q "file://$TMP/remote.git" "$TMP/remote-human"
"$REAL_GIT" -C "$TMP/remote-human" config user.name "Remote Human"
"$REAL_GIT" -C "$TMP/remote-human" config user.email "rh@example.com"
echo "remote human line" > "$TMP/remote-human/remote_human.txt"
"$REAL_GIT" -C "$TMP/remote-human" add remote_human.txt
"$REAL_GIT" -C "$TMP/remote-human" commit -q -m "remote human commit"
"$REAL_GIT" -C "$TMP/remote-human" push -q origin main

# Also land a new agent change locally, then run sync_remote -> must auto-fetch, rebase & FF-push!
echo "agent remote sync" > "$WS2/agent_sync.txt"
C5_JSON="$(cd "$WS2" && "$GIV" commit -m "agent sync commit" --new)"
CHG5="$(python3 -S -c 'import sys,json; print(json.load(sys.stdin)["change_id"])' <<<"$C5_JSON")"
"$GIV" land --control "$TMP/givd.sock" "$CHG5" >/dev/null
SR2="$("$GIV" ctl --control "$TMP/givd.sock" sync_remote remote_url="file://$TMP/remote.git" src_ref=refs/heads/main remote_ref=refs/heads/main)"
python3 -S -c 'import sys,json; d=json.load(sys.stdin)["sync"]; assert d["pushed"] is True and d["export"]["rebased_on_remote"] is True' <<<"$SR2"
"$REAL_GIT" --git-dir="$TMP/remote.git" fsck --full --strict >/dev/null
"$REAL_GIT" -C "$TMP/remote-human" pull -q --ff-only origin main
assert_eq "$(cat "$TMP/remote-human/remote_human.txt")" "remote human line" "sync-remote preserved remote human commit"
assert_eq "$(cat "$TMP/remote-human/agent_sync.txt")" "agent remote sync" "sync-remote pushed rebased agent commit"
ok "giv sync-remote performed full bidirectional fetch/rebase/FF-push via private bare mirror"

echo "=== 12. Cross-node CitC readonly daemon auto-refresh & standalone materialize ==="
mkdir -p "$TMP/state-ro" "$TMP/mnt-ro"
GIV_LATE_TIMES=1 "$GIV" daemon --readonly --repo "$TMP/repo.giv" --state "$TMP/state-ro" --control "$TMP/givd-ro.sock" --threads 8 "$TMP/mnt-ro" >"$TMP/givd-ro.log" 2>&1 &
RO_DAEMON_PID=$!
for _ in $(seq 1 100); do
  if [[ -S "$TMP/givd-ro.sock" ]] && "$GIV" ctl --control "$TMP/givd-ro.sock" stat >/dev/null 2>&1; then
    break
  fi
  sleep 0.05
done
RO_STAT="$("$GIV" ctl --control "$TMP/givd-ro.sock" stat)"
python3 -S -c 'import sys,json; d=json.load(sys.stdin); assert d["readonly"] is True and d["late_times"] is True' <<<"$RO_STAT"
if "$GIV" ctl --control "$TMP/givd-ro.sock" compact >/dev/null 2>&1; then
  fail "readonly givd must refuse compact"
fi
if "$GIV" ctl --control "$TMP/givd-ro.sock" ws_create name=badw base=main readonly=false >/dev/null 2>&1; then
  fail "readonly givd must refuse writable ws_create"
fi
# Create a brand-new snapshot on primary givd AFTER ro daemon already started!
echo "cross node snap content" > "$WS2/cross_node.txt"
SNAP2_JSON="$(cd "$WS2" && "$GIV" snap --label cross-node)"
SNAP2_ID="$(python3 -S -c 'import sys,json; print(json.load(sys.stdin)["snapshot"]["id"])' <<<"$SNAP2_JSON")"
# Readonly daemon must auto-refresh store + meta and serve the new snapshot read-only!
"$GIV" ctl --control "$TMP/givd-ro.sock" snap_mount snapshot="$SNAP2_ID" name=ro-xnode >/dev/null
assert_eq "$(cat "$TMP/mnt-ro/ro-xnode/cross_node.txt")" "cross node snap content" "cross-node readonly daemon auto-refreshed new snapshot"
if (echo hack > "$TMP/mnt-ro/ro-xnode/cross_node.txt") 2>/dev/null; then
  fail "cross-node readonly mount must reject writes"
fi
# Standalone CLI materialize (zero daemon socket needed!)
"$GIV" materialize --repo "$TMP/repo.giv" --snapshot "$SNAP2_ID" "$TMP/standalone-mat" >/dev/null
assert_eq "$(cat "$TMP/standalone-mat/cross_node.txt")" "cross node snap content" "standalone giv materialize content"
ok "cross-node readonly givd auto-refresh, GIV_LATE_TIMES=1, and standalone giv materialize verified"

echo "=== 12b. CitC + TAP snap_id execution (giv exec daemon/fuse/materialize + cross-node obs cache) ==="
SNAP2_SHOW="$("$GIV" snap show --repo "$TMP/repo.giv" "$SNAP2_ID")"
SNAP2_TREE="$(python3 -S -c 'import sys,json; d=json.load(sys.stdin); assert d["snapshot"]["id"]=="'"$SNAP2_ID"'" and d["snapshot"]["tree_oid"]; print(d["snapshot"]["tree_oid"])' <<<"$SNAP2_SHOW")"
"$GIV" snap list --repo "$TMP/repo.giv" | python3 -S -c 'import sys,json; s=json.load(sys.stdin)["snapshots"]; assert any(x["id"]=="'"$SNAP2_ID"'" for x in s)'
ok "giv snap show/list works directly against repo.giv without daemon socket"

# 1) Persistent readonly daemon + scratch writable overlay + git shim + atomic obs record
EXEC_DAEMON="$("$GIV" exec --repo "$TMP/repo.giv" --snapshot "$SNAP2_ID" --daemon-socket "$TMP/givd-ro.sock" --writable --cache-target tap-unit --json -- bash -c '
  set -euo pipefail
  [[ "$GIV_SNAPSHOT_ID" == "'"$SNAP2_ID"'" ]]
  [[ "$GIV_TREE_OID" == "'"$SNAP2_TREE"'" ]]
  [[ "$GIV_EXEC_MODE" == "daemon" ]]
  [[ "$(cat cross_node.txt)" == "cross node snap content" ]]
  [[ "$(git rev-parse --is-inside-work-tree)" == "true" ]]
  mkdir -p build && echo "built" > build/out.txt
')"
python3 -S -c 'import sys,json; d=json.load(sys.stdin); assert d["cached"] is False and d["mode"]=="daemon" and d["status"]=="pass" and d["exit_code"]==0 and d["observation"]["status"]=="pass", d' <<<"$EXEC_DAEMON"
# Original immutable snapshot must remain untouched!
[[ ! -e "$TMP/mnt-ro/ro-xnode/build/out.txt" ]] || fail "scratch exec write leaked into immutable snapshot"
ok "giv exec --daemon-socket --writable ran in scratch overlay over immutable snap_id with git shim"

# 2) Cross-node cache HIT in materialize mode (skips running failing command `false`!)
EXEC_HIT="$("$GIV" exec --repo "$TMP/repo.giv" --snapshot "$SNAP2_ID" --mode materialize --cache-target tap-unit --skip-if-cached --json -- false)"
python3 -S -c 'import sys,json; d=json.load(sys.stdin); assert d["cached"] is True and d["status"]=="pass" and d["exit_code"]==0, d' <<<"$EXEC_HIT"
ok "giv exec --skip-if-cached hit cross-node atomic obs cache without executing command"

# 3) DSec fallback mode (--mode materialize, no /dev/fuse needed) + atomic obs immediately visible on primary givd!
EXEC_MAT="$("$GIV" exec --repo "$TMP/repo.giv" --snapshot "$SNAP2_ID" --mode materialize --cache-target dsec-fallback --json -- bash -c '
  set -euo pipefail
  [[ "$GIV_EXEC_MODE" == "materialize" ]]
  [[ "$(cat cross_node.txt)" == "cross node snap content" ]]
')"
python3 -S -c 'import sys,json; d=json.load(sys.stdin); assert d["cached"] is False and d["mode"]=="materialize" and d["status"]=="pass", d' <<<"$EXEC_MAT"
OBS_REMOTE="$("$GIV" obs query --control "$TMP/givd.sock" --tree "$SNAP2_TREE" --target dsec-fallback)"
python3 -S -c 'import sys,json; obs=json.load(sys.stdin)["observations"]; assert len(obs)==1 and obs[0]["status"]=="pass", obs' <<<"$OBS_REMOTE"
ok "giv exec --mode materialize recorded atomic obs visible immediately on primary givd without refresh"

# 4) Ephemeral self-contained FUSE mode (--mode fuse --writable)
EXEC_FUSE="$("$GIV" exec --repo "$TMP/repo.giv" --snapshot "$SNAP2_ID" --mode fuse --writable --json -- bash -c '
  set -euo pipefail
  [[ "$GIV_EXEC_MODE" == "fuse" ]]
  [[ "$(cat cross_node.txt)" == "cross node snap content" ]]
  echo scratch > local_tmp.txt
')"
python3 -S -c 'import sys,json; d=json.load(sys.stdin); assert d["cached"] is False and d["mode"]=="fuse" and d["status"]=="pass", d' <<<"$EXEC_FUSE"
ok "giv exec --mode fuse --writable spawned and cleaned up ephemeral readonly givd cleanly"

echo "=== 13. Worker control socket privilege isolation & capability token enforcement ==="
W1_MARKER="$(cat "$WS1/.giv-ws")"
W1_SOCK="$(python3 -S -c 'import sys,json; print(json.load(sys.stdin)["socket"])' <<<"$W1_MARKER")"
W1_TOK="$(python3 -S -c 'import sys,json; print(json.load(sys.stdin)["token"])' <<<"$W1_MARKER")"
assert_eq "$W1_SOCK" "$TMP/givd-worker.sock" ".giv-ws points to scoped worker socket (not admin)"
[[ "$W1_TOK" == ws_* ]] || fail "expected ws_* capability token, got '$W1_TOK'"
# Worker socket must REJECT admin & human-only ops even with valid token
for BAD_OP in shutdown ws_list ws_create ws_remove ws_sync ws_rebase ws_revert ws_clean compact land revert undo; do
  if "$GIV" ctl --control "$W1_SOCK" "$BAD_OP" name=w1 token="$W1_TOK" >/dev/null 2>&1; then
    fail "worker socket must reject admin/human op $BAD_OP"
  fi
done
# Agent workspace git shim must strictly block mutating commands (including new rebase/revert/clean) with exit 2
for BLOCKED_CMD in "add README.md" "commit -m nope" "rebase main" "revert HEAD" "clean -fd"; do
  set +e
  (cd "$WS1" && PATH="$TMP/shim:$PATH" GIV_REAL_GIT="$REAL_GIT" git $BLOCKED_CMD >/dev/null 2>&1)
  RC=$?
  set -e
  assert_eq "$RC" "2" "agent git shim must block \`git $BLOCKED_CMD\` with exit 2"
done
# Worker socket must REJECT requests with missing or wrong-workspace token
if "$GIV" ctl --control "$W1_SOCK" ws_status name=w1 >/dev/null 2>&1; then
  fail "worker socket must reject request without token"
fi
if "$GIV" ctl --control "$W1_SOCK" ws_status name=w2 token="$W1_TOK" >/dev/null 2>&1; then
  fail "worker socket must reject cross-workspace access (w1 token -> w2)"
fi
# Worker socket ALLOWS self ws_status with matching token
"$GIV" ctl --control "$W1_SOCK" ws_status name=w1 token="$W1_TOK" >/dev/null
ok "worker socket + capability token enforces least privilege and cross-workspace isolation"

echo "=== 14. Nested .gitignore rules & precedence ==="
mkdir -p "$WS1/sub"
printf '*.log\n' > "$WS1/.gitignore"
printf '!keep.log\n*.gen\n' > "$WS1/sub/.gitignore"
printf 'x\n' > "$WS1/root.log"
printf 'x\n' > "$WS1/sub/drop.log"
printf 'x\n' > "$WS1/sub/keep.log"
printf 'x\n' > "$WS1/sub/out.gen"
ST_NESTED="$(cd "$WS1" && "$GIV" status --json)"
python3 -S -c '
import sys, json
paths = {e["path"] for e in json.load(sys.stdin)["entries"]}
assert "sub/keep.log" in paths, f"sub/keep.log must be un-ignored: {paths}"
assert "root.log" not in paths, f"root.log must be ignored: {paths}"
assert "sub/drop.log" not in paths, f"sub/drop.log must be ignored: {paths}"
assert "sub/out.gen" not in paths, f"sub/out.gen must be ignored by nested .gitignore: {paths}"
' <<<"$ST_NESTED"
ok "nested .gitignore (parent/child negation + subdir rules) enforced in status & check-ignore"

echo "=== 15. Meta checkpoint, snapshot pruning, atomic manifest.json & grace-period compaction ==="
# Stop ro daemon first before compacting segments
"$GIV" ctl --control "$TMP/givd-ro.sock" shutdown >/dev/null 2>&1 || true
wait "$RO_DAEMON_PID" 2>/dev/null || true
RO_DAEMON_PID=""
COMP_JSON="$("$GIV" ctl --control "$TMP/givd.sock" compact gc=true grace_secs=3600 compact_meta=true keep_snapshots=1)"
python3 -S -c '
import sys, json
d = json.load(sys.stdin)
c = d["compact"]
m = d["meta_compact"]
assert c["before_segments"] >= 1 and c["after_segments"] == 2 and c["kept_objects"] > 0, c
assert c["deferred_segments"] >= 1 and c["manifest_generation"] >= 2, c
assert m["after_snapshots"] <= m["before_snapshots"] and m["after_bytes"] <= m["before_bytes"], m
' <<<"$COMP_JSON"
[[ -f "$TMP/repo.giv/objects/manifest.json" ]] || fail "compaction must atomically publish objects/manifest.json"
python3 -S -c '
import json
m = json.load(open("'"$TMP"'/repo.giv/objects/manifest.json"))
assert m["generation"] >= 2 and len(m["retired"]) >= 1, m
'
# Verify main commit remains completely readable after compaction
"$GIV" materialize --repo "$TMP/repo.giv" --rev refs/heads/main "$TMP/post-compact" >/dev/null
assert_eq "$(cat "$TMP/post-compact/agent_sync.txt")" "agent remote sync" "post-compact main readable"
ST_COMP="$("$GIV" ctl --control "$TMP/givd.sock" stat)"
assert_eq "$(python3 -S -c 'import sys,json; print(json.load(sys.stdin)["store"]["loose_objects"])' <<<"$ST_COMP")" "0" "0 loose objects after compaction"
ok "meta checkpoint + snapshot pruning + atomic manifest.json + grace-period compaction verified"

echo "=== 16. In-process graft, ref_set/ref_del & objects_only pack export (0 loose objects) ==="
"$GIV" ctl --control "$TMP/givd.sock" ws_create name=wg1 base=main >/dev/null
"$GIV" ctl --control "$TMP/givd.sock" ws_create name=wg2 base=main >/dev/null
MAIN_BASE="$("$GIV" ctl --control "$TMP/givd.sock" resolve_rev rev=main | python3 -S -c 'import sys,json; print(json.load(sys.stdin)["oid"])')"
echo "graft a" > "$TMP/mnt/wg1/graft_a.txt"
GA_OID="$(cd "$TMP/mnt/wg1" && "$GIV" commit -m "graft a" | python3 -S -c 'import sys,json; print(json.load(sys.stdin)["commit_oid"])')"
echo "graft b" > "$TMP/mnt/wg2/graft_b.txt"
GB_OID="$(cd "$TMP/mnt/wg2" && "$GIV" commit -m "graft b" | python3 -S -c 'import sys,json; print(json.load(sys.stdin)["commit_oid"])')"
GRAFT_JSON="$("$GIV" ctl --control "$TMP/givd.sock" graft onto="$GA_OID" base="$MAIN_BASE" head="$GB_OID")"
GRAFT_HEAD="$(python3 -S -c 'import sys,json; d=json.load(sys.stdin); assert d["linear"] is True and d["commits"]==1 and d["head"], d; print(d["head"])' <<<"$GRAFT_JSON")"
"$GIV" ctl --control "$TMP/givd.sock" ref_set name=refs/giv/work/smoke oid="$GRAFT_HEAD" >/dev/null
"$GIV" ctl --control "$TMP/givd.sock" ref_del name=refs/giv/work/smoke >/dev/null
"$REAL_GIT" init -q --bare -b main "$TMP/packonly.git"
"$GIV" ctl --control "$TMP/givd.sock" export_git git_path="$TMP/packonly.git" commit="$GRAFT_HEAD" objects_only=true >/dev/null
LOOSE_PACKONLY="$(find "$TMP/packonly.git/objects" -maxdepth 2 -type f ! -path '*/pack/*' ! -path '*/info/*' | wc -l)"
assert_eq "$LOOSE_PACKONLY" "0" "objects_only export must create 0 loose objects"
"$REAL_GIT" --git-dir="$TMP/packonly.git" cat-file -e "$GRAFT_HEAD^{commit}"
ok "in-process graft + ref_set/ref_del + objects_only single packfile export (0 loose objects) verified"

echo "=== 17. Automatic background maintenance loop (GC, snapshot cap, manifest bump) ==="
# Establish the baseline before enabling GC. On busy hosts the first tick
# can otherwise prune the fixtures before we get to measure them.
for i in 1 2 3; do
  echo "auto-gc-$i" > "$TMP/mnt/wg1/autogc.txt"
  (cd "$TMP/mnt/wg1" && "$GIV" snap --label "auto-$i" >/dev/null)
done
SNAPS_BEFORE="$(python3 -S -c 'import sys,json; print(json.load(sys.stdin)["meta"]["snapshots"])' <<<"$("$GIV" ctl --control "$TMP/givd.sock" stat)")"
"$GIV" ctl --control "$TMP/givd.sock" shutdown >/dev/null 2>&1 || true
wait "$DAEMON_PID" 2>/dev/null || true
DAEMON_PID=""
"$GIV" daemon --repo "$TMP/repo.giv" --state "$TMP/state" \
  --control "$TMP/givd.sock" --worker-control "$TMP/givd-worker.sock" \
  --threads 8 --gc-interval-secs 1 --auto-compact-segments 2 --keep-snapshots 1 --snapshot-ttl-secs 0 --compact-grace-secs 60 \
  "$TMP/mnt" >>"$TMP/givd.log" 2>&1 &
DAEMON_PID=$!
for _ in $(seq 1 100); do
  if [[ -S "$TMP/givd.sock" ]] && "$GIV" ctl --control "$TMP/givd.sock" stat >/dev/null 2>&1; then
    break
  fi
  sleep 0.05
done
sleep 2.2
ST_AUTO="$("$GIV" ctl --control "$TMP/givd.sock" stat)"
python3 -S -c '
import sys, json
d = json.load(sys.stdin)
before = int(sys.argv[1])
assert d["maintenance"]["gc_runs"] >= 1, d["maintenance"]
assert d["meta"]["snapshots"] < before, (d["meta"], before)
assert d["store"]["manifest_generation"] >= 3, d["store"]
' "$SNAPS_BEFORE" <<<"$ST_AUTO"
ok "automatic background maintenance loop ran checkpoint/snapshot-prune/slab-compact cleanly"

echo "=== 18. Regression checks (shim parity, readonly ws restart, symlink-safe diff, git gc on exported packs) ==="
# 1) `git init -b main` at workspace root must be blocked (exit 2) and must NOT create .git.
set +e
(cd "$TMP/mnt/wg1" && PATH="$TMP/shim:$PATH" GIV_REAL_GIT="$REAL_GIT" git init -b main >/dev/null 2>&1)
RC_INIT_B=$?
set -e
assert_eq "$RC_INIT_B" "2" "git init -b main at giv root must exit 2"
[[ ! -e "$TMP/mnt/wg1/.git" ]] || fail "git init -b main must not create .git in giv workspace"

# 2) `git diff <path>`, `git ls-files -co`, `git log -- .`, `git config user.name` work cleanly.
echo "diff-probe-line" > "$TMP/mnt/wg1/README.md"
DIFF_PATH_OUT="$(cd "$TMP/mnt/wg1" && PATH="$TMP/shim:$PATH" GIV_REAL_GIT="$REAL_GIT" git diff README.md)"
[[ "$DIFF_PATH_OUT" == *"diff-probe-line"* ]] || fail "git diff <path> failed: $DIFF_PATH_OUT"
LS_CO="$(cd "$TMP/mnt/wg1" && PATH="$TMP/shim:$PATH" GIV_REAL_GIT="$REAL_GIT" git ls-files -co)"
[[ "$LS_CO" == *"README.md"* && "$LS_CO" == *"autogc.txt"* ]] || fail "git ls-files -co must union cached+others: $LS_CO"
LOG_DOT="$(cd "$TMP/mnt/wg1" && PATH="$TMP/shim:$PATH" GIV_REAL_GIT="$REAL_GIT" git log -n 1 --oneline -- .)"
[[ -n "$LOG_DOT" ]] || fail "git log -- . returned empty"

# 3) Symlink in upper must NOT be followed by giv diff (never leaks target file contents).
ln -s /etc/passwd "$TMP/mnt/wg1/sym_leak_test"
DIFF_SYM="$(cd "$TMP/mnt/wg1" && "$GIV" diff)"
[[ "$DIFF_SYM" != *"root:"* ]] || fail "giv diff followed untracked symlink!"
rm -f "$TMP/mnt/wg1/sym_leak_test"

# 4) Readonly workspace persists across givd restart.
"$GIV" ctl --control "$TMP/givd.sock" ws_create name=ro_survive base=main readonly=true >/dev/null
"$GIV" ctl --control "$TMP/givd.sock" shutdown >/dev/null 2>&1 || true
wait "$DAEMON_PID" 2>/dev/null || true
DAEMON_PID=""
"$GIV" daemon --repo "$TMP/repo.giv" --state "$TMP/state" \
  --control "$TMP/givd.sock" --worker-control "$TMP/givd-worker.sock" \
  --threads 8 "$TMP/mnt" >>"$TMP/givd.log" 2>&1 &
DAEMON_PID=$!
for _ in $(seq 1 100); do
  if [[ -S "$TMP/givd.sock" ]] && "$GIV" ctl --control "$TMP/givd.sock" stat >/dev/null 2>&1; then
    break
  fi
  sleep 0.05
done
[[ -f "$TMP/mnt/ro_survive/agent_sync.txt" ]] || fail "readonly workspace did not survive givd restart"
if echo "nope" > "$TMP/mnt/ro_survive/agent_sync.txt" 2>/dev/null; then
  fail "readonly workspace became writable after restart"
fi

# 5) Exported packfiles use standard Git pack-<sha1>.pack naming and survive `git gc --prune=now`.
PACK_COUNT="$(find "$TMP/packonly.git/objects/pack" -maxdepth 1 -name 'pack-[0-9a-f]*.pack' ! -name 'pack-giv-*' | wc -l)"
[[ "$PACK_COUNT" -ge 1 ]] || fail "expected canonical pack-<sha1>.pack in packonly.git"
"$REAL_GIT" --git-dir="$TMP/packonly.git" update-ref refs/heads/check-gc "$GRAFT_HEAD"
"$REAL_GIT" --git-dir="$TMP/packonly.git" gc --quiet --prune=now
"$REAL_GIT" --git-dir="$TMP/packonly.git" fsck --full --strict >/dev/null
ok "regression checks (shim parity, symlink-safe diff, readonly restart persistence, canonical git gc packs) verified"

echo "=== 19. Human daily-coding workflow (giv open, staging, partial commit, amend, stash, interactive merge/resolve, blame, describe, human git shim) ==="
HUMAN_HOME="$TMP/giv-home"
HUMAN_MNT_DIR="$TMP/giv-mnt"
HUMAN_CTL_DIR="$TMP/giv-ctl"
mkdir -p "$HUMAN_HOME" "$HUMAN_MNT_DIR" "$HUMAN_CTL_DIR"

cp -a "$TMP/seed" "$TMP/human-repo"
"$REAL_GIT" -C "$TMP/human-repo" tag v1.0.0
H_WS="$(GIV_HOME="$HUMAN_HOME" GIV_MOUNT_ROOT="$HUMAN_MNT_DIR" GIV_SOCK_ROOT="$HUMAN_CTL_DIR" "$GIV" open "$TMP/human-repo" dev)"
[[ -d "$H_WS" && -f "$H_WS/README.md" ]] || fail "giv open failed to mount workspace: $H_WS"
[[ -L "$HUMAN_HOME/shim/git" ]] || fail "giv open did not auto-create $HUMAN_HOME/shim/git symlink"
GIV_HOME="$HUMAN_HOME" GIV_MOUNT_ROOT="$HUMAN_MNT_DIR" GIV_SOCK_ROOT="$HUMAN_CTL_DIR" "$GIV" daemon status | grep -q 'running' || fail "giv daemon status did not report running"
ok "giv open auto-initialized repo, imported tags, created shim symlink, started daemon, and mounted human workspace"

H_SHIM="$HUMAN_HOME/shim"

# Strict human commit + content-addressed staging (MM / AM / AD) + separated diffs + restore from index + --amend
printf 'part A\n' > "$H_WS/part_a.txt"
printf 'part B\n' > "$H_WS/part_b.txt"
if (cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git commit -m "should fail unstaged" >/dev/null 2>&1); then
  fail "human workspace git commit without staged files must be refused"
fi
(cd "$H_WS" && "$GIV" add part_a.txt >/dev/null)
STAGED_DIFF="$(cd "$H_WS" && "$GIV" diff --staged --name-only)"
assert_eq "$STAGED_DIFF" "part_a.txt" "giv diff --staged shows only staged file"
(cd "$H_WS" && "$GIV" commit -m "add part A" >/dev/null)
# part_b.txt must remain uncommitted while part_a.txt is committed!
assert_eq "$(cd "$H_WS" && "$GIV" status --json | python3 -S -c 'import sys,json; print(",".join(e["path"] for e in json.load(sys.stdin)["entries"]))')" "part_b.txt" "partial commit kept unstaged part_b.txt"
(cd "$H_WS" && "$GIV" commit --amend -m "add part A (amended)" >/dev/null)
assert_eq "$(cd "$H_WS" && "$GIV" log -n 1 | sed 's/^[^ ]* //')" "add part A (amended)" "giv commit --amend updated HEAD message"

# Content-addressed staging: stage v1 -> edit to v2 -> verify MM status, separated diffs, restore-from-index, commit v1 keeps v2!
printf 'version 1\n' > "$H_WS/part_a.txt"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git add part_a.txt)
printf 'version 2\n' > "$H_WS/part_a.txt"
assert_eq "$(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git status --porcelain part_a.txt)" "MM part_a.txt" "stage v1 then edit v2 shows MM"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git diff --cached part_a.txt | grep -q '+version 1') || fail "git diff --cached must show staged v1"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git diff --cached part_a.txt | grep -qv '+version 2') || fail "git diff --cached must NOT show unstaged v2"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git diff part_a.txt | grep -q '^-version 1$') || fail "git diff must diff against staged v1"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git diff part_a.txt | grep -q '^+version 2$') || fail "git diff must show unstaged v2"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git restore part_a.txt)
assert_eq "$(cat "$H_WS/part_a.txt")" "version 1" "git restore without --source restores from staged v1"
printf 'version 2\n' > "$H_WS/part_a.txt"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git commit -m "commit staged v1 only" >/dev/null)
assert_eq "$(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git show HEAD:part_a.txt)" "version 1" "HEAD committed exact staged v1 blob"
assert_eq "$(cat "$H_WS/part_a.txt")" "version 2" "post-add edit v2 survived commit intact in worktree"
assert_eq "$(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git status --porcelain part_a.txt)" " M part_a.txt" "v2 remains unstaged M after committing v1"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git restore part_a.txt)

# AD edge case: stage new file then delete in worktree -> commit adds file to HEAD while keeping it deleted ( D) in worktree
printf 'ephemeral\n' > "$H_WS/ad_file.txt"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git add ad_file.txt)
rm "$H_WS/ad_file.txt"
assert_eq "$(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git status --porcelain ad_file.txt)" "AD ad_file.txt" "staged new file deleted in worktree shows AD"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git commit -m "commit AD file" >/dev/null)
assert_eq "$(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git show HEAD:ad_file.txt)" "ephemeral" "AD commit persisted staged blob in HEAD"
[[ ! -e "$H_WS/ad_file.txt" ]] || fail "AD file must remain deleted in worktree after commit"
assert_eq "$(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git status --porcelain ad_file.txt)" " D ad_file.txt" "AD file shows D after commit"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git restore ad_file.txt)
ok "strict human commit, content-addressed MM/AD staging, separated diffs, restore-from-index, and --amend verified"

# Interactive $GIT_EDITOR commit & amend + empty message abort
printf 'editor payload\n' > "$H_WS/editor_file.txt"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git add editor_file.txt)
cat > "$TMP/fake-editor.sh" <<'EOF'
#!/usr/bin/env bash
printf 'commit from GIT_EDITOR\n# comment line should be stripped\n' > "$1"
EOF
chmod +x "$TMP/fake-editor.sh"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" GIT_EDITOR="$TMP/fake-editor.sh" git commit >/dev/null)
assert_eq "$(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git log -n 1 --format=%s)" "commit from GIT_EDITOR" "GIT_EDITOR commit subject applied and comments stripped"
cat > "$TMP/fake-amend-editor.sh" <<'EOF'
#!/usr/bin/env bash
grep -q 'commit from GIT_EDITOR' "$1" || exit 9
printf 'amended from GIT_EDITOR\n# comment\n' > "$1"
EOF
chmod +x "$TMP/fake-amend-editor.sh"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" GIT_EDITOR="$TMP/fake-amend-editor.sh" git commit --amend >/dev/null)
assert_eq "$(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git log -n 1 --format=%s)" "amended from GIT_EDITOR" "GIT_EDITOR --amend pre-populated and updated message"
cat > "$TMP/fake-empty-editor.sh" <<'EOF'
#!/usr/bin/env bash
printf '# only comments\n\n' > "$1"
EOF
chmod +x "$TMP/fake-empty-editor.sh"
if (cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" GIT_EDITOR="$TMP/fake-empty-editor.sh" git commit --allow-empty >/dev/null 2>&1); then
  fail "empty commit message from editor must abort commit"
fi
ok "interactive GIT_EDITOR commit, --amend pre-population, comment stripping, and empty-message abort verified"

# Stash push / list / pop
(cd "$H_WS" && "$GIV" stash push -m "wip part b" >/dev/null)
[[ ! -e "$H_WS/part_b.txt" ]] || fail "giv stash push must revert stashed untracked file"
(cd "$H_WS" && "$GIV" stash list | grep -q 'wip part b') || fail "giv stash list missing entry"
(cd "$H_WS" && "$GIV" stash pop >/dev/null)
assert_eq "$(cat "$H_WS/part_b.txt")" "part B" "giv stash pop restored part_b.txt"
(cd "$H_WS" && "$GIV" restore part_b.txt >/dev/null)
[[ ! -e "$H_WS/part_b.txt" ]] || fail "giv restore must remove reverted untracked file"
ok "giv stash push/list/pop and giv restore verified"

# Branch, switch, interactive merge with conflict markers, resolve, and 2-parent merge commit
(cd "$H_WS" && "$GIV" switch -c feat-x >/dev/null)
printf 'line1\nFEAT_X_LINE2\nline3\nline4\nline5\n' > "$H_WS/shared.txt"
(cd "$H_WS" && "$GIV" commit -a -m "feat-x edit" >/dev/null)
FEAT_OID="$(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git rev-parse HEAD)"

(cd "$H_WS" && "$GIV" switch main >/dev/null)
printf 'line1\nMAIN_LINE2\nline3\nline4\nline5\n' > "$H_WS/shared.txt"
(cd "$H_WS" && "$GIV" commit -a -m "main edit" >/dev/null)

set +e
(cd "$H_WS" && "$GIV" merge feat-x >/dev/null 2>&1)
MERGE_RC=$?
set -e
[[ "$MERGE_RC" -ne 0 ]] || fail "conflicting merge must exit non-zero"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git ls-files -u -- shared.txt) >"$TMP/unmerged"
assert_eq "$(grep -Ec '^100644 [[:xdigit:]]{40} [123][[:space:]]shared.txt$' "$TMP/unmerged")" 3 "conflict index stages"
grep -q '^<<<<<<< HEAD$' "$H_WS/shared.txt" || fail "missing <<<<<<< conflict marker"
grep -q '^>>>>>>> feat-x$' "$H_WS/shared.txt" || fail "missing >>>>>>> conflict marker"
if (cd "$H_WS" && "$GIV" commit -m "should fail" >/dev/null 2>&1); then
  fail "commit must refuse while conflicts remain unresolved"
fi
if (cd "$H_WS" && "$GIV" resolve shared.txt >/dev/null 2>&1); then
  fail "giv resolve must refuse while conflict markers remain in file"
fi
printf 'line1\nRESOLVED_LINE2\nline3\nline4\nline5\n' > "$H_WS/shared.txt"
(cd "$H_WS" && "$GIV" resolve shared.txt >/dev/null)
(cd "$H_WS" && "$GIV" commit -m "merge feat-x resolved" >/dev/null)
PARENT_CNT="$(cd "$H_WS" && "$GIV" log -n 1 --json | python3 -S -c 'import sys,json; print(len(json.load(sys.stdin)["commits"][0]["parents"]))')"
assert_eq "$PARENT_CNT" "2" "resolved merge commit must have 2 parents"
ok "interactive 3-way conflict markers, guarded resolve, and 2-parent merge commit verified"

# Blame, describe, rebase (clean + conflict + abort + continue), revert, clean, remote, and human git shim push back to real Git repo
assert_eq "$(cd "$H_WS" && "$GIV" describe --abbrev 0)" "v1.0.0" "giv describe --abbrev 0"
(cd "$H_WS" && "$GIV" describe --long | grep -q '^v1\.0\.0-[0-9]\+-g[0-9a-f]\+$') || fail "giv describe --long format"
(cd "$H_WS" && "$GIV" blame shared.txt | grep -q 'RESOLVED_LINE2') || fail "giv blame output"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git describe --tags --abbrev=0 | grep -qx 'v1.0.0') || fail "git shim describe"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git branch --show-current | grep -qx 'main') || fail "git shim branch --show-current"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git remote -v | grep -q '^origin	.* (fetch)$') || fail "git remote -v output"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git remote get-url origin | grep -q "$TMP/human-repo") || fail "git remote get-url origin"

# git rebase: clean replay + conflict pause + abort + resolve/continue
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git switch -c rb-clean >/dev/null)
printf 'rb1\n' > "$H_WS/rb1.txt"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git add rb1.txt && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git commit -m "rb commit 1" >/dev/null)
printf 'rb2\n' > "$H_WS/rb2.txt"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git add rb2.txt && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git commit -m "rb commit 2" >/dev/null)

(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git switch main >/dev/null)
printf 'main advance\n' > "$H_WS/main_adv.txt"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git add main_adv.txt && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git commit -m "main advance" >/dev/null)
MAIN_ADV_OID="$(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git rev-parse HEAD)"

(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git switch rb-clean >/dev/null)
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git rebase main >/dev/null)
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git merge-base --is-ancestor "$MAIN_ADV_OID" HEAD) || fail "rebased branch must have main as ancestor"
assert_eq "$(cat "$H_WS/rb1.txt")" "rb1" "rebased rb1.txt preserved"
assert_eq "$(cat "$H_WS/rb2.txt")" "rb2" "rebased rb2.txt preserved"
assert_eq "$(cat "$H_WS/main_adv.txt")" "main advance" "rebased main_adv.txt present"

# Conflicting rebase: pause -> abort -> retry -> resolve -> git add -> rebase --continue
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git switch -c rb-conflict main >/dev/null)
printf 'line1\nRB_CONFLICT_LINE\nline3\nline4\nline5\n' > "$H_WS/shared.txt"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git commit -a -m "rb conflict edit" >/dev/null)
RB_ORIG_OID="$(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git rev-parse HEAD)"

(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git switch main >/dev/null)
printf 'line1\nMAIN_CONFLICT_LINE\nline3\nline4\nline5\n' > "$H_WS/shared.txt"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git commit -a -m "main conflict edit" >/dev/null)
MAIN_CONF_OID="$(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git rev-parse HEAD)"

(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git switch rb-conflict >/dev/null)
set +e
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git rebase main >/dev/null 2>&1)
RB_RC=$?
set -e
[[ "$RB_RC" -ne 0 ]] || fail "conflicting git rebase must exit non-zero"
grep -q '^<<<<<<< HEAD$' "$H_WS/shared.txt" || fail "rebase conflict missing marker"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git status | grep -q 'rebase in progress') || fail "git status must show rebase in progress"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git rebase --abort >/dev/null)
assert_eq "$(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git rev-parse HEAD)" "$RB_ORIG_OID" "git rebase --abort restored original HEAD"

set +e
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git rebase main >/dev/null 2>&1)
set -e
printf 'line1\nREBASED_RESOLVED\nline3\nline4\nline5\n' > "$H_WS/shared.txt"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git add shared.txt)
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git rebase --continue >/dev/null)
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git merge-base --is-ancestor "$MAIN_CONF_OID" HEAD) || fail "continued rebase must have main as ancestor"
assert_eq "$(cat "$H_WS/shared.txt")" "$(printf 'line1\nREBASED_RESOLVED\nline3\nline4\nline5')" "resolved rebase content preserved"
ok "git rebase (clean replay, conflict markers, --abort, and resolve + --continue) verified"

# Workspace-scoped git revert + git clean (-nd / -fd protecting staged files)
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git switch main >/dev/null)
printf 'to be reverted\n' > "$H_WS/revert_me.txt"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git add revert_me.txt && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git commit -m "add revert_me" >/dev/null)
REV_TARGET="$(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git rev-parse HEAD)"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git revert "$REV_TARGET" >/dev/null)
[[ ! -e "$H_WS/revert_me.txt" ]] || fail "git revert must remove file added by reverted commit"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git log -n 1 --format=%s | grep -q 'Revert "add revert_me"') || fail "git revert commit subject"

mkdir -p "$H_WS/junk_dir"
printf 'junk file\n' > "$H_WS/junk.tmp"
printf 'nested junk\n' > "$H_WS/junk_dir/a.txt"
printf 'staged keep\n' > "$H_WS/keep_staged.txt"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git add keep_staged.txt)
CLEAN_DRY="$(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git clean -nd)"
echo "$CLEAN_DRY" | grep -q 'Would remove junk.tmp' || fail "git clean -nd missing junk.tmp"
echo "$CLEAN_DRY" | grep -q 'Would remove junk_dir/a.txt' || fail "git clean -nd missing junk_dir/a.txt"
echo "$CLEAN_DRY" | grep -qv 'keep_staged.txt' || fail "git clean -nd must not list staged file"
[[ -f "$H_WS/junk.tmp" ]] || fail "git clean -nd must not delete files"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git clean -fd >/dev/null)
[[ ! -e "$H_WS/junk.tmp" && ! -e "$H_WS/junk_dir" ]] || fail "git clean -fd must remove untracked files and dirs"
[[ -f "$H_WS/keep_staged.txt" ]] || fail "git clean -fd must preserve staged file"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git reset keep_staged.txt >/dev/null && rm "$H_WS/keep_staged.txt")
ok "git revert, git clean (-nd/-fd with staged protection), and git remote verified"

printf 'human git shim edit\n' > "$H_WS/from_shim.txt"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git add from_shim.txt)
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git status -sb --porcelain | grep -q '^A  from_shim.txt$') || fail "git shim staged status"
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git commit -m "commit via human git shim" >/dev/null)
(cd "$H_WS" && PATH="$H_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git push origin main:refs/heads/giv-exported >/dev/null)
"$REAL_GIT" -C "$TMP/human-repo" fsck --full --strict >/dev/null
assert_eq "$("$REAL_GIT" -C "$TMP/human-repo" show refs/heads/giv-exported:from_shim.txt)" "human git shim edit" "exported human git shim commit readable in real git"
ok "blame, describe, human git shim write ops (add/commit/status/branch/describe/push), and git fsck verified"

GIV_HOME="$HUMAN_HOME" GIV_MOUNT_ROOT="$HUMAN_MNT_DIR" GIV_SOCK_ROOT="$HUMAN_CTL_DIR" "$GIV" daemon stop "$TMP/human-repo" >/dev/null

echo "=== 20. Phase 2: Tracked symlinks (120000), read-only submodule mount-through (160000), and transparent Git LFS ==="
mkdir -p "$TMP/p2-sub" "$TMP/p2-repo"
"$REAL_GIT" init -q -b main "$TMP/p2-sub"
"$REAL_GIT" -C "$TMP/p2-sub" config user.name "Sub Dev"
"$REAL_GIT" -C "$TMP/p2-sub" config user.email "sub@example.com"
printf '#define SUB_VER 42\n' > "$TMP/p2-sub/lib.h"
"$REAL_GIT" -C "$TMP/p2-sub" add lib.h && "$REAL_GIT" -C "$TMP/p2-sub" commit -q -m "sub init"

"$REAL_GIT" init -q -b main "$TMP/p2-repo"
"$REAL_GIT" -C "$TMP/p2-repo" config user.name "P2 Dev"
"$REAL_GIT" -C "$TMP/p2-repo" config user.email "p2@example.com"
printf 'parent readme\n' > "$TMP/p2-repo/README.md"
mkdir -p "$TMP/p2-repo/docs" "$TMP/p2-repo/data"
ln -s ../README.md "$TMP/p2-repo/docs/latest.md"
printf '*.parquet filter=lfs diff=lfs merge=lfs -text\n' > "$TMP/p2-repo/.gitattributes"
# Seed real LFS object + pointer blob
LFS_BODY="PAR1_INITIAL_PARQUET_CONTENT_1234567890_PAR1"
LFS_SHA="$(printf '%s' "$LFS_BODY" | sha256sum | awk '{print $1}')"
LFS_SIZE="${#LFS_BODY}"
mkdir -p "$TMP/p2-repo/.git/lfs/objects/${LFS_SHA:0:2}/${LFS_SHA:2:2}"
printf '%s' "$LFS_BODY" > "$TMP/p2-repo/.git/lfs/objects/${LFS_SHA:0:2}/${LFS_SHA:2:2}/$LFS_SHA"
printf 'version https://git-lfs.github.com/spec/v1\noid sha256:%s\nsize %s\n' "$LFS_SHA" "$LFS_SIZE" > "$TMP/p2-repo/data/sample.parquet"
"$REAL_GIT" -C "$TMP/p2-repo" -c protocol.file.allow=always submodule add -q "$TMP/p2-sub" third_party/mylib
"$REAL_GIT" -C "$TMP/p2-repo" add -A
"$REAL_GIT" -C "$TMP/p2-repo" commit -q -m "p2 init with symlink, submodule, and LFS"

P2_CHK="$("$GIV" check-git "$TMP/p2-repo")"
python3 -S -c '
import sys, json
d = json.load(sys.stdin)
assert d["compliant"] is True, d
assert d["features"]["symlinks"] == 1, d
assert d["features"]["has_lfs"] is True, d
assert "third_party/mylib" in d["features"]["submodules"], d
' <<<"$P2_CHK"
ok "check-git accepts combined symlink + submodule + Git LFS repo"

P2_WS="$(GIV_HOME="$HUMAN_HOME" GIV_MOUNT_ROOT="$HUMAN_MNT_DIR" GIV_SOCK_ROOT="$HUMAN_CTL_DIR" "$GIV" open "$TMP/p2-repo" dev)"
# 1) Tracked symlink read + new symlink commit
assert_eq "$(readlink "$P2_WS/docs/latest.md")" "../README.md" "tracked symlink target preserved over FUSE"
assert_eq "$(cat "$P2_WS/docs/latest.md")" "parent readme" "tracked symlink dereference over FUSE"
ln -s ../README.md "$P2_WS/docs/v2.md"

# 2) Submodule read-only mount-through + local build outputs surviving ws_sync reset
P2_MODULE="$TMP/p2-repo/.git/modules/third_party/mylib"
mv "$P2_MODULE" "$TMP/p2-pending-module"
[[ ! -e "$P2_WS/third_party/mylib/lib.h" ]] || fail "uninitialized submodule still exposes its tracked file"
mv "$TMP/p2-pending-module" "$P2_MODULE"
assert_eq "$(cat "$P2_WS/third_party/mylib/lib.h")" "#define SUB_VER 42" "submodule file readable via FUSE mount-through"
mkdir -p "$P2_WS/third_party/mylib/target"
printf 'cargo artifact\n' > "$P2_WS/third_party/mylib/target/out.o"
P2_ST="$(cd "$P2_WS" && "$GIV" status --json)"
python3 -S -c 'import sys,json; paths=[e["path"] for e in json.load(sys.stdin)["entries"]]; assert not any("third_party/mylib" in p for p in paths), paths' <<<"$P2_ST"

# 3) Transparent Git LFS read + write + export back to real Git
assert_eq "$(cat "$P2_WS/data/sample.parquet")" "$LFS_BODY" "LFS file returns real bytes (not pointer text)"
assert_eq "$(stat -c%s "$P2_WS/data/sample.parquet")" "$LFS_SIZE" "LFS stat reports real byte size"
NEW_LFS_BODY="PAR1_UPDATED_PARQUET_PAYLOAD_9876543210_PAR1"
NEW_LFS_SHA="$(printf '%s' "$NEW_LFS_BODY" | sha256sum | awk '{print $1}')"
printf '%s' "$NEW_LFS_BODY" > "$P2_WS/data/sample.parquet"

(cd "$P2_WS" && "$GIV" add -A >/dev/null && "$GIV" commit -m "update symlink and LFS payload" >/dev/null)
# Verify ws_sync --mode reset preserves submodule build output!
(cd "$P2_WS" && "$GIV" sync HEAD --mode reset >/dev/null)
assert_eq "$(cat "$P2_WS/third_party/mylib/target/out.o")" "cargo artifact" "build artifact inside submodule survives ws_sync reset"

# Export to target Git repo and verify: git fsck, 120000 symlink, 160000 submodule intact, LFS pointer in git tree + real LFS object copied!
(cd "$P2_WS" && "$GIV" push --as refs/heads/p2-exported >/dev/null)
"$REAL_GIT" -C "$TMP/p2-repo" fsck --full --strict >/dev/null
"$REAL_GIT" -C "$TMP/p2-repo" ls-tree -r refs/heads/p2-exported | grep -q '^120000 blob .*docs/v2.md$' || fail "exported symlink missing 120000 mode"
"$REAL_GIT" -C "$TMP/p2-repo" ls-tree refs/heads/p2-exported third_party/mylib | grep -q '^160000 commit ' || fail "exported parent submodule 160000 entry corrupted"
"$REAL_GIT" -C "$TMP/p2-repo" show refs/heads/p2-exported:data/sample.parquet | grep -q "^oid sha256:$NEW_LFS_SHA$" || fail "exported LFS blob must be clean LFS pointer"
assert_eq "$(cat "$TMP/p2-repo/.git/lfs/objects/${NEW_LFS_SHA:0:2}/${NEW_LFS_SHA:2:2}/$NEW_LFS_SHA")" "$NEW_LFS_BODY" "exported LFS object copied to target .git/lfs/objects"
ok "Phase 2 end-to-end (tracked symlinks, read-only submodule mount-through, transparent LFS read/write/export, git fsck) verified"

GIV_HOME="$HUMAN_HOME" GIV_MOUNT_ROOT="$HUMAN_MNT_DIR" GIV_SOCK_ROOT="$HUMAN_CTL_DIR" "$GIV" daemon stop "$TMP/p2-repo" >/dev/null

echo "=== 21. Phase 3: Piper+CitC parity (writeback, dir rename, hard links, sparse, auto-snap/.giv/rewind, stacked CLs, subset obs, path index) ==="
mkdir -p "$TMP/p3-repo/dir_a/sub" "$TMP/p3-repo/dir_b" "$TMP/p3-repo/docs"
printf '0123456789' > "$TMP/p3-repo/len.txt"
printf 'alpha-1\nalpha-2\nalpha-3\nalpha-4\n' > "$TMP/p3-repo/dir_a/sub/f1.txt"
printf 'beta-content\n' > "$TMP/p3-repo/dir_b/f2.txt"
printf 'docs-v1\n' > "$TMP/p3-repo/docs/guide.md"
"$REAL_GIT" -C "$TMP/p3-repo" init -q -b main
"$REAL_GIT" -C "$TMP/p3-repo" config user.email test@example.com
"$REAL_GIT" -C "$TMP/p3-repo" config user.name Tester
"$REAL_GIT" -C "$TMP/p3-repo" add -A
"$REAL_GIT" -C "$TMP/p3-repo" commit -q -m "p3 base"

"$GIV" init --from-git "$TMP/p3-repo" "$TMP/p3.giv" >/dev/null
"$GIV" daemon --repo "$TMP/p3.giv" --state "$TMP/p3.state" --control "$TMP/p3.sock" "$TMP/p3.mnt" >/dev/null 2>&1 &
P3_PID=$!
P3_STOP() {
  kill "$P3_PID" 2>/dev/null || true
  wait "$P3_PID" 2>/dev/null || true
  fusermount3 -u -z "$TMP/p3.mnt" 2>/dev/null || true
}
for _ in $(seq 1 50); do [ -S "$TMP/p3.sock" ] && "$GIV" ctl --control "$TMP/p3.sock" stat >/dev/null 2>&1 && break; sleep 0.05; done

"$GIV" ctl --control "$TMP/p3.sock" stat | grep -q '"writeback": true' || fail "writeback cache should default on"
"$GIV" ctl --control "$TMP/p3.sock" ws_create name=w1 human=true >/dev/null
"$GIV" ctl --control "$TMP/p3.sock" ws_create name=w2 human=true >/dev/null

# 1) Writeback + set_base length grow/shrink safety
assert_eq "$(cat "$TMP/p3.mnt/w2/len.txt")" "0123456789" "initial len.txt"
python3 -S -c 'open("'"$TMP/p3.mnt/w1/len.txt"'","w").write("Z"*4096)'
C_BIG="$("$GIV" commit --control "$TMP/p3.sock" --ws w1 -a -m "grow" | python3 -S -c 'import sys,json; print(json.load(sys.stdin)["commit_oid"])')"
"$GIV" sync --control "$TMP/p3.sock" --ws w2 "$C_BIG" --mode reset >/dev/null
assert_eq "$(stat -c%s "$TMP/p3.mnt/w2/len.txt")" "4096" "writeback set_base grow size"
printf 'XYZ' > "$TMP/p3.mnt/w1/len.txt"
C_SMALL="$("$GIV" commit --control "$TMP/p3.sock" --ws w1 -a -m "shrink" | python3 -S -c 'import sys,json; print(json.load(sys.stdin)["commit_oid"])')"
"$GIV" sync --control "$TMP/p3.sock" --ws w2 "$C_SMALL" --mode reset >/dev/null
assert_eq "$(stat -c%s "$TMP/p3.mnt/w2/len.txt")" "3" "writeback set_base shrink size"
assert_eq "$(cat "$TMP/p3.mnt/w2/len.txt")" "XYZ" "writeback set_base shrink content"

# 2) Lower dir rename (no EXDEV), hard links, and sparse view
mv "$TMP/p3.mnt/w2/dir_a" "$TMP/p3.mnt/w2/dir_moved"
[ ! -e "$TMP/p3.mnt/w2/dir_a" ] || fail "old lower dir still exists after rename"
assert_eq "$(head -n 1 "$TMP/p3.mnt/w2/dir_moved/sub/f1.txt")" "alpha-1" "renamed lower dir file readable"

ln "$TMP/p3.mnt/w2/dir_b/f2.txt" "$TMP/p3.mnt/w2/dir_b/f2_hl.txt"
assert_eq "$(stat -c%h "$TMP/p3.mnt/w2/dir_b/f2.txt")" "2" "hard link nlink=2"
assert_eq "$(stat -c%i "$TMP/p3.mnt/w2/dir_b/f2.txt")" "$(stat -c%i "$TMP/p3.mnt/w2/dir_b/f2_hl.txt")" "hard link shares inode"
printf 'via-hl\n' > "$TMP/p3.mnt/w2/dir_b/f2_hl.txt"
assert_eq "$(cat "$TMP/p3.mnt/w2/dir_b/f2.txt")" "via-hl" "hard link write visible on sibling"
rm "$TMP/p3.mnt/w2/dir_b/f2.txt"
assert_eq "$(cat "$TMP/p3.mnt/w2/dir_b/f2_hl.txt")" "via-hl" "hard link survives sibling unlink"

"$GIV" sparse set dir_a --control "$TMP/p3.sock" --ws w1 >/dev/null
[ -f "$TMP/p3.mnt/w1/dir_a/sub/f1.txt" ] || fail "sparse included file missing"
[ ! -e "$TMP/p3.mnt/w1/dir_b" ] || fail "sparse excluded dir visible"
"$GIV" sparse clear --control "$TMP/p3.sock" --ws w1 >/dev/null
[ -f "$TMP/p3.mnt/w1/dir_b/f2.txt" ] || fail "sparse clear did not restore dir_b"
ok "Phase 3 FUSE writeback+set_base, lower dir rename, hard links, and sparse client views verified"

# 3) Auto-snapshots, virtual .giv/ browser, and CitC upper rewind
! ls -A "$TMP/p3.mnt/w1" | grep -qx '.giv' || fail ".giv leaked into root readdir"
printf 'precious-wip\n' > "$TMP/p3.mnt/w1/dir_a/sub/f1.txt"
cat "$TMP/p3.mnt/w1/.giv/modified" | grep -qx 'dir_a/sub/f1.txt' || fail ".giv/modified missing dirty file"
"$GIV" sync --control "$TMP/p3.sock" --ws w1 HEAD --mode reset >/dev/null
assert_eq "$(head -n 1 "$TMP/p3.mnt/w1/dir_a/sub/f1.txt")" "alpha-1" "reset dropped wip"
AUTO_SNAP="$("$GIV" history --control "$TMP/p3.sock" --ws w1 | python3 -S -c 'import sys,json; print(json.load(sys.stdin)["snapshots"][0]["snapshot_id"])')"
assert_eq "$(cat "$TMP/p3.mnt/w1/.giv/snapshots/$AUTO_SNAP/dir_a/sub/f1.txt")" "precious-wip" ".giv/snapshots serves historical dirty file"
"$GIV" undo --workspace --control "$TMP/p3.sock" --ws w1 >/dev/null
assert_eq "$(cat "$TMP/p3.mnt/w1/dir_a/sub/f1.txt")" "precious-wip" "giv undo --workspace restored dirty upper"
ok "Phase 3 auto-snapshots, virtual .giv/ directory, and CitC upper time-travel rewind verified"

# 4) Stacked CLs + cascade stack sync + atomic land --stack + subset obs cache + path-indexed history
"$GIV" ctl --control "$TMP/p3.sock" ws_create name=s1 human=false >/dev/null
printf 'stack-parent-1\n' > "$TMP/p3.mnt/s1/dir_a/p.rs"
S1_OUT="$("$GIV" commit --control "$TMP/p3.sock" --ws s1 -m "stack parent v1")"
S1_CHG="$(python3 -S -c 'import sys,json; print(json.load(sys.stdin)["change_id"])' <<<"$S1_OUT")"
S1_OID="$(python3 -S -c 'import sys,json; print(json.load(sys.stdin)["commit_oid"])' <<<"$S1_OUT")"

"$GIV" ctl --control "$TMP/p3.sock" ws_create name=s2 base="$S1_OID" human=false >/dev/null
printf 'stack-child-1\n' > "$TMP/p3.mnt/s2/dir_a/c.rs"
S2_CHG="$("$GIV" commit --control "$TMP/p3.sock" --ws s2 --parent "$S1_CHG" -m "stack child" | python3 -S -c 'import sys,json; print(json.load(sys.stdin)["change_id"])')"

printf 'stack-parent-extra\n' > "$TMP/p3.mnt/s1/dir_a/p_extra.rs"
"$GIV" commit --control "$TMP/p3.sock" --ws s1 --amend -m "stack parent v2" >/dev/null
"$GIV" stack sync "$S1_CHG" --control "$TMP/p3.sock" | grep -q '"synced_workspace": true' || fail "stack sync did not update child ws"
[ -f "$TMP/p3.mnt/s2/dir_a/p_extra.rs" ] || fail "cascade rebased child ws missing parent amend"
"$GIV" land --stack "$S2_CHG" --control "$TMP/p3.sock" | python3 -S -c 'import sys,json; d=json.load(sys.stdin); assert [x["id"] for x in d["landed"]]==["'"$S1_CHG"'","'"$S2_CHG"'"], d'

"$GIV" exec --repo "$TMP/p3.giv" --rev main --cache-target dir_a_test --inputs dir_a --json -- test -f dir_a/c.rs | grep -q '"cached": false' || fail "initial subset obs exec"
"$GIV" ctl --control "$TMP/p3.sock" ws_create name=s3 base=main human=false >/dev/null
printf 'docs-v2\n' > "$TMP/p3.mnt/s3/docs/guide.md"
S3_CHG="$("$GIV" commit --control "$TMP/p3.sock" --ws s3 -m "docs only" | python3 -S -c 'import sys,json; print(json.load(sys.stdin)["change_id"])')"
"$GIV" land "$S3_CHG" --control "$TMP/p3.sock" >/dev/null
"$GIV" exec --repo "$TMP/p3.giv" --rev main --cache-target dir_a_test --inputs dir_a --skip-if-cached --json -- false | grep -q '"cached": true' || fail "subset obs cache should hit across unrelated docs edit"
"$GIV" index-history --control "$TMP/p3.sock" main | grep -q '"indexed_commits":' || fail "index-history failed"

# 5) Dogfood UX polish: global flags before subcommand, subcommand --help, strict export_git keys,
#    git clone passthrough outside ws (blocked at ws root), and Git-style diff --stat bars.
"$GIV" --control "$TMP/p3.sock" stat | grep -q '"writeback": true' || fail "leading --control flag failed"
"$GIV" export-git --help | grep -q 'giv export-git --repo' || fail "subcommand --help failed"
! "$GIV" ctl --control "$TMP/p3.sock" export_git git_path="$TMP/p3-repo" target_ref=refs/heads/oops >/dev/null 2>&1 || fail "export_git should reject unknown target_ref key"
(cd "$TMP/p3.mnt/w1" && PATH="$TMP/shim:$PATH" GIV_REAL_GIT="$REAL_GIT" git clone -q "$TMP/p3-repo" "$TMP/p3-ext-clone") || fail "git clone to outside dir should pass through"
[ -f "$TMP/p3-ext-clone/dir_a/sub/f1.txt" ] || fail "external git clone missing file"
set +e
(cd "$TMP/p3.mnt/w1" && PATH="$TMP/shim:$PATH" GIV_REAL_GIT="$REAL_GIT" git clone -q "$TMP/p3-repo" . >/dev/null 2>&1)
RC_CLONE_ROOT=$?
set -e
assert_eq "$RC_CLONE_ROOT" "2" "git clone directly into giv ws root must exit 2"
printf 'stat-line-1\nstat-line-2\n' >> "$TMP/p3.mnt/w1/dir_a/sub/f1.txt"
STAT_OUT="$(cd "$TMP/p3.mnt/w1" && PATH="$TMP/shim:$PATH" GIV_REAL_GIT="$REAL_GIT" git diff --stat)"
[[ "$STAT_OUT" == *"++"* && "$STAT_OUT" == *"1 file changed"* ]] || fail "git diff --stat missing +++/summary: $STAT_OUT"
SHORTSTAT_OUT="$(cd "$TMP/p3.mnt/w1" && PATH="$TMP/shim:$PATH" GIV_REAL_GIT="$REAL_GIT" git diff --shortstat)"
[[ "$SHORTSTAT_OUT" == *"1 file changed"* && "$SHORTSTAT_OUT" != *"diff --git"* ]] || fail "git diff --shortstat failed: $SHORTSTAT_OUT"
GREP_LOG="$(cd "$TMP/p3.mnt/w1" && PATH="$TMP/shim:$PATH" GIV_REAL_GIT="$REAL_GIT" git log --grep="p3 base" --oneline)"
[[ "$GREP_LOG" == *"p3 base"* && "$GREP_LOG" != *"stack child"* ]] || fail "git log --grep failed: $GREP_LOG"
(cd "$TMP/p3.mnt/w1" && PATH="$TMP/shim:$PATH" GIV_REAL_GIT="$REAL_GIT" git reflog -n 5 | grep -q 'HEAD@{0}:') || fail "git reflog failed"
(cd "$TMP/p3.mnt/w1" && PATH="$TMP/shim:$PATH" GIV_REAL_GIT="$REAL_GIT" git shortlog -sn | grep -q 'Tester') || fail "git shortlog -sn failed"
(cd "$TMP/p3.mnt/w1" && PATH="$TMP/shim:$PATH" GIV_REAL_GIT="$REAL_GIT" git diff-tree --no-commit-id --name-only -r main | grep -q 'docs/guide.md') || fail "git diff-tree failed"
(cd "$TMP/p3.mnt/w1" && PATH="$TMP/shim:$PATH" GIV_REAL_GIT="$REAL_GIT" git ls-remote . | grep -q 'refs/heads/main') || fail "git ls-remote . failed"

# 6) Phase 4 CitC+Critique UX: cross-rebase `change diff` interdiff + `change show`,
#    snapshot-to-snapshot & `@~N` `giv diff`, single-file/dir partial `giv rewind`,
#    and zero-copy dirty `giv ws clone` (writable, `--exclude-ignored`, `--readonly`).
# 6a) Critique-style cross-rebase `change diff` interdiff
"$GIV" ctl --control "$TMP/p3.sock" ws_create name=cl_a base=main human=false >/dev/null
printf 'line1\nline2-cl-r1\nline3\n' > "$TMP/p3.mnt/cl_a/dir_a/feature.rs"
CL_R1_OUT="$("$GIV" commit --control "$TMP/p3.sock" --ws cl_a -m "feature r1")"
CL_ID="$(python3 -S -c 'import sys,json; print(json.load(sys.stdin)["change_id"])' <<<"$CL_R1_OUT")"

# Advance upstream `main` with an unrelated file while CL is open.
"$GIV" ctl --control "$TMP/p3.sock" ws_create name=cl_up base=main human=false >/dev/null
printf 'unrelated-upstream-change\n' > "$TMP/p3.mnt/cl_up/docs/upstream_noise.md"
UP_CHG="$("$GIV" commit --control "$TMP/p3.sock" --ws cl_up -m "upstream noise" | python3 -S -c 'import sys,json; print(json.load(sys.stdin)["change_id"])')"
"$GIV" land "$UP_CHG" --control "$TMP/p3.sock" >/dev/null

# Rebase CL onto the new `main`, make a review fix (r2), and amend same ChangeId.
"$GIV" rebase --control "$TMP/p3.sock" --ws cl_a main >/dev/null
printf 'line1\nline2-cl-r2-review-fix\nline3\n' > "$TMP/p3.mnt/cl_a/dir_a/feature.rs"
"$GIV" commit --control "$TMP/p3.sock" --ws cl_a --amend -m "feature r2 after rebase" >/dev/null

"$GIV" change show "$CL_ID" --control "$TMP/p3.sock" | grep -q 'r2' || fail "giv change show missing r2"
INTERDIFF_JSON="$("$GIV" change diff "$CL_ID" 1..2 --json --control "$TMP/p3.sock")"
python3 -S -c '
import sys, json
d = json.load(sys.stdin)
assert d["rebased_interdiff"] is True, d
assert d["from_rev"] == 1 and d["to_rev"] == 2, d
paths = [e["path"] for e in d["entries"]]
assert paths == ["dir_a/feature.rs"], f"expected pure interdiff without upstream noise, got {paths}"
assert "line2-cl-r1" in d["text"] and "line2-cl-r2-review-fix" in d["text"], d["text"]
assert "upstream_noise.md" not in d["text"], d["text"]
' <<<"$INTERDIFF_JSON"
FULL_DIFF="$("$GIV" change diff "$CL_ID" --full --name-only --control "$TMP/p3.sock")"
assert_eq "$FULL_DIFF" "dir_a/feature.rs" "giv change diff --full shows full CL delta"

# 6b) Snapshot-to-snapshot & `@~N` `giv diff` + single-file & dir-prefix partial `giv rewind`
"$GIV" ctl --control "$TMP/p3.sock" ws_create name=rw_ws base=main human=true >/dev/null
printf 'a-v1\n' > "$TMP/p3.mnt/rw_ws/dir_a/sub/f1.txt"
printf 'keep-b-v1\n' > "$TMP/p3.mnt/rw_ws/dir_b/f2.txt"
printf 'new-untracked-v1\n' > "$TMP/p3.mnt/rw_ws/dir_a/temp.txt"
SNAP_A="$("$GIV" snap --control "$TMP/p3.sock" --ws rw_ws --label snap-a | python3 -S -c 'import sys,json; print(json.load(sys.stdin)["snapshot"]["id"])')"

printf 'a-v2\n' > "$TMP/p3.mnt/rw_ws/dir_a/sub/f1.txt"
printf 'keep-b-v2-staged\n' > "$TMP/p3.mnt/rw_ws/dir_b/f2.txt"
printf 'added-after-snap-a\n' > "$TMP/p3.mnt/rw_ws/dir_a/extra.txt"
"$GIV" add --control "$TMP/p3.sock" --ws rw_ws dir_b/f2.txt >/dev/null
SNAP_B="$("$GIV" snap --control "$TMP/p3.sock" --ws rw_ws --label snap-b | python3 -S -c 'import sys,json; print(json.load(sys.stdin)["snapshot"]["id"])')"

# Snapshot-to-snapshot diff and snapshot-to-worktree diff (including untracked files in snapshots!)
SNAP_AB_DIFF="$("$GIV" diff --control "$TMP/p3.sock" --ws rw_ws "$SNAP_A" "$SNAP_B" --name-status)"
echo "$SNAP_AB_DIFF" | grep -q 'dir_a/sub/f1.txt' || fail "snapA..snapB diff missing f1.txt: $SNAP_AB_DIFF"
echo "$SNAP_AB_DIFF" | grep -q 'dir_a/extra.txt' || fail "snapA..snapB diff missing extra.txt: $SNAP_AB_DIFF"
SNAP_B_CLEAN="$("$GIV" diff --control "$TMP/p3.sock" --ws rw_ws "$SNAP_B" --name-only)"
assert_eq "$SNAP_B_CLEAN" "" "giv diff snapB vs identical live worktree (with untracked files) must be empty"

# Partial rewind of `dir_a` ONLY back to SNAP_A: restores f1.txt, deletes extra.txt, leaves dir_b/f2.txt & staged intact!
PARTIAL_RW="$("$GIV" rewind --control "$TMP/p3.sock" --ws rw_ws "$SNAP_A" -- dir_a)"
python3 -S -c '
import sys, json
d = json.load(sys.stdin)
assert d["partial"] is True, d
assert "dir_a/sub/f1.txt" in d["restored_paths"], d
assert "dir_a/extra.txt" in d["deleted_paths"], d
assert d["safety_snapshot"], d
' <<<"$PARTIAL_RW"
assert_eq "$(cat "$TMP/p3.mnt/rw_ws/dir_a/sub/f1.txt")" "a-v1" "partial rewind restored dir_a/sub/f1.txt"
[ ! -e "$TMP/p3.mnt/rw_ws/dir_a/extra.txt" ] || fail "partial rewind did not delete dir_a/extra.txt"
assert_eq "$(cat "$TMP/p3.mnt/rw_ws/dir_b/f2.txt")" "keep-b-v2-staged" "partial rewind must leave unrelated dir_b/f2.txt untouched"
"$GIV" diff --control "$TMP/p3.sock" --ws rw_ws --staged --name-only | grep -qx 'dir_b/f2.txt' || fail "partial rewind must preserve staged index"
# Verify `@~1` diff against pre-rewind safety snapshot shows the partial rewind delta!
AT1_DIFF="$("$GIV" diff --control "$TMP/p3.sock" --ws rw_ws @~1 --name-only)"
echo "$AT1_DIFF" | grep -q 'dir_a/sub/f1.txt' || fail "giv diff @~1 missing rewound file: $AT1_DIFF"

# 6c) Zero-copy dirty workspace clone (`giv ws clone`)
printf '*.ign\n' > "$TMP/p3.mnt/rw_ws/.gitignore"
printf 'ignored-payload\n' > "$TMP/p3.mnt/rw_ws/build.ign"
rm "$TMP/p3.mnt/rw_ws/docs/guide.md"
CLONE_OUT="$("$GIV" ws clone rw_ws rw_fork --control "$TMP/p3.sock" --json)"
python3 -S -c '
import sys, json
d = json.load(sys.stdin)
assert d["cloned_from"] == "rw_ws", d
assert d["upper_files"] >= 4, d
assert d["whiteouts"] >= 1, d
assert d["staged_count"] >= 1, d
' <<<"$CLONE_OUT"
assert_eq "$(cat "$TMP/p3.mnt/rw_fork/dir_a/sub/f1.txt")" "a-v1" "cloned ws inherited dirty upper file"
assert_eq "$(cat "$TMP/p3.mnt/rw_fork/dir_b/f2.txt")" "keep-b-v2-staged" "cloned ws inherited second dirty file"
assert_eq "$(cat "$TMP/p3.mnt/rw_fork/build.ign")" "ignored-payload" "default ws clone preserves ignored files"
[ ! -e "$TMP/p3.mnt/rw_fork/docs/guide.md" ] || fail "cloned ws did not inherit whiteout deletion"
"$GIV" diff --control "$TMP/p3.sock" --ws rw_fork --staged --name-only | grep -qx 'dir_b/f2.txt' || fail "cloned ws did not inherit staged entry"

# Modifying fork must NOT affect source workspace (strict isolation)
printf 'fork-only-edit\n' > "$TMP/p3.mnt/rw_fork/dir_a/sub/f1.txt"
assert_eq "$(cat "$TMP/p3.mnt/rw_ws/dir_a/sub/f1.txt")" "a-v1" "mutating cloned ws must not affect source ws"

# Clone with `--exclude-ignored` skips ignored untracked files, and `--readonly` freezes dirty state!
"$GIV" ws clone rw_ws rw_noign --exclude-ignored --control "$TMP/p3.sock" >/dev/null
[ ! -e "$TMP/p3.mnt/rw_noign/build.ign" ] || fail "ws clone --exclude-ignored copied ignored file"
assert_eq "$(cat "$TMP/p3.mnt/rw_noign/dir_a/sub/f1.txt")" "a-v1" "ws clone --exclude-ignored kept dirty tracked file"
"$GIV" ws clone rw_ws rw_ro --readonly --control "$TMP/p3.sock" >/dev/null
assert_eq "$(cat "$TMP/p3.mnt/rw_ro/dir_a/sub/f1.txt")" "a-v1" "ws clone --readonly serves dirty upper snapshot"
ok "Phase 4 CitC+Critique UX (cross-rebase change diff, snapshot/@~N diff, partial rewind, dirty ws clone) verified"

# 7) Universal TAP (Phase 1 + Phase 2):
#    - FUSE `trace_reads` Constructive Trace cache (sibling edit HIT, read-file edit MISS,
#      new file in readdir'd dir MISS, negative-dep ENOENT appearance MISS)
#    - Custom JSON `[[discover]]`, flaky `--retries`, `--shard 1/2` & `2/2`
#    - Postsubmit `giv tap watch --once --auto-bisect --auto-revert` pinning exact culprit ChangeId!
mkdir -p "$TMP/tap-repo/.giv" "$TMP/tap-repo/lib" "$TMP/tap-repo/tests"
cat > "$TMP/tap-repo/lib/alpha.py" <<'PY'
def val(): return 10
PY
cat > "$TMP/tap-repo/lib/beta.py" <<'PY'
def val(): return 20
PY
cat > "$TMP/tap-repo/tests/test_alpha.py" <<'PY'
import os, sys
sys.path.insert(0, os.path.abspath("lib"))
# Trigger readdir on repo root & lib/ (just like Python's FileFinder!) and negative probe on override.cfg
os.listdir("lib")
assert not os.path.exists("override.cfg"), "unexpected override.cfg"
import alpha
assert alpha.val() == 10, f"expected 10, got {alpha.val()}"
PY
cat > "$TMP/tap-repo/tests/test_beta.py" <<'PY'
import os, sys
sys.path.insert(0, os.path.abspath("lib"))
os.listdir("lib")
import beta
assert beta.val() == 20, f"expected 20, got {beta.val()}"
PY
cat > "$TMP/tap-repo/.giv/tap.toml" <<'TOML'
[defaults]
jobs = 4
hermetic = true
trace_reads = true

[[discover]]
name = "py"
cmd = ["python3", "-c", "import glob, json; print(json.dumps([{'name': f, 'cmd': ['python3', f]} for f in sorted(glob.glob('tests/test_*.py'))]))"]
TOML
"$REAL_GIT" -C "$TMP/tap-repo" init -q -b main
"$REAL_GIT" -C "$TMP/tap-repo" config user.email test@example.com
"$REAL_GIT" -C "$TMP/tap-repo" config user.name Tester
"$REAL_GIT" -C "$TMP/tap-repo" add -A
"$REAL_GIT" -C "$TMP/tap-repo" commit -q -m "tap base"

"$GIV" init --from-git "$TMP/tap-repo" "$TMP/tap.giv" >/dev/null
"$GIV" daemon --repo "$TMP/tap.giv" --state "$TMP/tap.state" --control "$TMP/tap.sock" "$TMP/tap.mnt" >/dev/null 2>&1 &
TAP_PID=$!
for _ in $(seq 1 50); do [ -S "$TMP/tap.sock" ] && "$GIV" ctl --control "$TMP/tap.sock" stat >/dev/null 2>&1 && break; sleep 0.05; done

# Initial cold TAP run: discovers 2 targets, executes both, records FUSE Constructive Traces!
TAP_R1="$("$GIV" tap run --repo "$TMP/tap.giv" --daemon-socket "$TMP/tap.sock" --rev main --json)"
python3 -S -c '
import sys, json
r = json.load(sys.stdin)
assert r["ok"] is True and r["total"] == 2 and r["cached"] == 0, r
by_name = {t["name"]: t for t in r["targets"]}
assert by_name["py:tests/test_alpha.py"]["trace_counts"]["read_files"] >= 2, by_name
assert by_name["py:tests/test_beta.py"]["trace_counts"]["read_files"] >= 2, by_name
' <<<"$TAP_R1"

# Edit ONLY lib/beta.py (keeping value valid 20): test_alpha MUST hit Constructive Trace cache (even though it did listdir("lib")!), while test_beta MUST re-run!
"$GIV" ctl --control "$TMP/tap.sock" ws_create name=tapw base=main human=false >/dev/null
printf '# harmless comment\ndef val(): return 20\n' > "$TMP/tap.mnt/tapw/lib/beta.py"
C_BETA="$("$GIV" commit --control "$TMP/tap.sock" --ws tapw -m "touch beta only" | python3 -S -c 'import sys,json; print(json.load(sys.stdin)["change_id"])')"
"$GIV" land "$C_BETA" --control "$TMP/tap.sock" >/dev/null
TAP_R2="$("$GIV" tap run --repo "$TMP/tap.giv" --daemon-socket "$TMP/tap.sock" --rev main --json)"
python3 -S -c '
import sys, json
r = json.load(sys.stdin)
assert r["ok"] is True and r["total"] == 2 and r["cached"] == 1, r
by_name = {t["name"]: t for t in r["targets"]}
assert by_name["py:tests/test_alpha.py"]["cached"] is True, by_name
assert by_name["py:tests/test_beta.py"]["cached"] is False, by_name
' <<<"$TAP_R2"

# Verify sharding (`--shard 1/2` + `--shard 2/2`) covers disjoint halves cleanly
SH1="$("$GIV" tap list --repo "$TMP/tap.giv" --daemon-socket "$TMP/tap.sock" --rev main --shard 1/2 --json | python3 -S -c 'import sys,json; print(json.load(sys.stdin)["total"])')"
SH2="$("$GIV" tap list --repo "$TMP/tap.giv" --daemon-socket "$TMP/tap.sock" --rev main --shard 2/2 --json | python3 -S -c 'import sys,json; print(json.load(sys.stdin)["total"])')"
assert_eq "$SH1" "1" "tap --shard 1/2 count"
assert_eq "$SH2" "1" "tap --shard 2/2 count"

# Seed tap watch green baseline at current main
"$GIV" tap watch --repo "$TMP/tap.giv" --daemon-socket "$TMP/tap.sock" --ref refs/heads/main --once --json >/dev/null

# Land a batch of 5 commits where commit #3 breaks test_alpha via negative-dep `override.cfg`!
for k in 1 2 3 4 5; do
  "$GIV" sync --control "$TMP/tap.sock" --ws tapw main --mode reset >/dev/null
  if [ "$k" -eq 3 ]; then
    printf 'boom=1\n' > "$TMP/tap.mnt/tapw/override.cfg"
    BAD_CHG="$("$GIV" commit --control "$TMP/tap.sock" --ws tapw --new -m "culprit commit adding override.cfg" | python3 -S -c 'import sys,json; print(json.load(sys.stdin)["change_id"])')"
    "$GIV" land "$BAD_CHG" --control "$TMP/tap.sock" >/dev/null
  else
    printf 'note %s\n' "$k" > "$TMP/tap.mnt/tapw/note_$k.txt"
    OK_CHG="$("$GIV" commit --control "$TMP/tap.sock" --ws tapw --new -m "innocent commit $k" | python3 -S -c 'import sys,json; print(json.load(sys.stdin)["change_id"])')"
    "$GIV" land "$OK_CHG" --control "$TMP/tap.sock" >/dev/null
  fi
done

# Run postsubmit `tap watch --once --auto-bisect --auto-revert`:
# Must catch the regression via negative-dep invalidation, bisect 5 commits in <=3 steps,
# pinpoint exact `BAD_CHG`, and auto-revert it so main is green again!
set +e
WATCH_OUT="$("$GIV" tap watch --repo "$TMP/tap.giv" --daemon-socket "$TMP/tap.sock" --control "$TMP/tap.sock" --ref refs/heads/main --once --auto-bisect --auto-revert --json)"
WATCH_RC=$?
set -e
assert_eq "$WATCH_RC" "1" "tap watch must exit 1 when batch fails"
python3 -S -c '
import sys, json
w = json.load(sys.stdin)
assert w["batch_commits"] == 5, w
assert len(w["culprits"]) == 1, w
c = w["culprits"][0]
assert c["target"] == "py:tests/test_alpha.py", c
assert c["culprit_change_id"] == "'"$BAD_CHG"'", f"expected culprit '"$BAD_CHG"', got {c}"
assert len(w["auto_reverted"]) == 1, w
' <<<"$WATCH_OUT"

# After auto-revert, main is GREEN again (and test_alpha hits original cached Constructive Trace!)
TAP_AFTER_REVERT="$("$GIV" tap run --repo "$TMP/tap.giv" --daemon-socket "$TMP/tap.sock" --rev main --json)"
python3 -S -c '
import sys, json
r = json.load(sys.stdin)
assert r["ok"] is True and r["failed"] == 0, r
' <<<"$TAP_AFTER_REVERT"

# Regression check: readdirplus on mount root must return matching workspace generation
# so listing the mount root never unhashes a live workspace's cwd as `(deleted)`.
python3 -S -c '
import os
os.chdir("'"$TMP/tap.mnt/tapw"'")
os.listdir("'"$TMP/tap.mnt"'")
assert os.getcwd() == "'"$TMP/tap.mnt/tapw"'", os.getcwd()
assert "(deleted)" not in os.readlink("/proc/self/cwd")
'

"$GIV" ctl --control "$TMP/tap.sock" shutdown >/dev/null
wait "$TAP_PID" 2>/dev/null || true
ok "Phase 5 Universal TAP (FUSE trace_reads Constructive Trace, negative deps, discover, sharding, batch watch + auto-bisect + auto-revert) verified"

# 8) Busy-mount shutdown safety: even with a process holding cwd inside the mountpoint,
#    `giv ctl shutdown` must seal cleanly and exit within a few seconds (no SIGTERM hang).
(cd "$TMP/p3.mnt/w1" && sleep 30) &
HOLDER_PID=$!
sleep 0.1
"$GIV" --control "$TMP/p3.sock" ctl shutdown >/dev/null
SHUT_OK=0
for _ in $(seq 1 60); do
  if ! kill -0 "$P3_PID" 2>/dev/null; then
    SHUT_OK=1
    break
  fi
  sleep 0.1
done
kill "$HOLDER_PID" 2>/dev/null || true
wait "$HOLDER_PID" 2>/dev/null || true
assert_eq "$SHUT_OK" "1" "givd hung on busy-mount shutdown while process held cwd inside mount"

P3_STOP
ok "Phase 3 stacked CLs (sync + land --stack), subset obs cache, path-inverted history index, CLI/shim polish, and busy-mount shutdown verified"

echo "=== 22. Directory rename safety, collision conflicts & rename/modify conflict materialization ==="
mkdir -p "$TMP/dr-repo/z" "$TMP/dr-repo/u" "$TMP/dr-repo/d1"
printf 'b\n' > "$TMP/dr-repo/z/b.txt"
printf 'c\n' > "$TMP/dr-repo/z/c.txt"
printf 'ua\n' > "$TMP/dr-repo/u/a.txt"
printf 'ub\n' > "$TMP/dr-repo/u/b.txt"
printf 'stay\n' > "$TMP/dr-repo/u/stay.txt"
printf 'da\n' > "$TMP/dr-repo/d1/a.txt"
printf 'db\n' > "$TMP/dr-repo/d1/b.txt"
printf 'line1\nline2\nline3\nline4\nline5\nline6\n' > "$TMP/dr-repo/orig.txt"
"$REAL_GIT" -C "$TMP/dr-repo" init -q -b main
"$REAL_GIT" -C "$TMP/dr-repo" config user.email test@example.com
"$REAL_GIT" -C "$TMP/dr-repo" config user.name Tester
"$REAL_GIT" -C "$TMP/dr-repo" add -A
"$REAL_GIT" -C "$TMP/dr-repo" commit -q -m "dr base"

DR_WS="$(GIV_HOME="$HUMAN_HOME" GIV_MOUNT_ROOT="$HUMAN_MNT_DIR" GIV_SOCK_ROOT="$HUMAN_CTL_DIR" "$GIV" open "$TMP/dr-repo" dev)"
DR_SHIM="$TMP/dr-shim"
mkdir -p "$DR_SHIM"
ln -sf "$GIV" "$DR_SHIM/git"
dr_git() {
  (cd "$DR_WS" && PATH="$DR_SHIM:$PATH" GIV_REAL_GIT="$REAL_GIT" git "$@")
}

# 1) Clean dir rename + notice, AND partial refactor must NOT hijack u/extra.txt
dr_git switch -c side-clean >/dev/null
printf 'new\n' > "$DR_WS/z/new.txt"
printf 'extra\n' > "$DR_WS/u/extra.txt"
dr_git add -A >/dev/null
dr_git commit -m "side clean adds" >/dev/null

dr_git switch main >/dev/null
dr_git mv z y >/dev/null
mkdir -p "$DR_WS/v"
dr_git mv u/a.txt v/a.txt >/dev/null
dr_git mv u/b.txt v/b.txt >/dev/null
dr_git commit -m "rename z->y and partial move u->v" >/dev/null

DR_MERGE_OUT="$(dr_git merge side-clean -m "merge clean dir rename")"
grep -q 'Path updated:.*z/new.txt.*y/new.txt' <<<"$DR_MERGE_OUT" || fail "expected Path updated notice: $DR_MERGE_OUT"
assert_eq "$(cat "$DR_WS/y/new.txt")" "new" "vacated dir rename redirected z/new.txt -> y/new.txt"
[[ ! -e "$DR_WS/z/new.txt" ]] || fail "z/new.txt must be removed after redirect"
assert_eq "$(cat "$DR_WS/u/extra.txt")" "extra" "partial refactor must keep u/extra.txt in u/"
[[ ! -e "$DR_WS/v/extra.txt" ]] || fail "partial refactor must NOT hijack u/extra.txt into v/"

# 2) Directory rename/add collision materializes conflict markers + AA status
dr_git switch -c side-col >/dev/null
printf 'theirs clash\n' > "$DR_WS/d1/clash.txt"
dr_git add -A >/dev/null
dr_git commit -m "side adds d1/clash.txt" >/dev/null

dr_git switch main >/dev/null
dr_git mv d1 d2 >/dev/null
printf 'ours clash\n' > "$DR_WS/d2/clash.txt"
dr_git add -A >/dev/null
dr_git commit -m "main renames d1->d2 and adds d2/clash.txt" >/dev/null

set +e
dr_git merge side-col -m "merge dir rename collision" >/dev/null 2>&1
DR_COL_RC=$?
set -e
assert_eq "$DR_COL_RC" "1" "dir rename/add collision must exit 1"
grep -q '<<<<<<<' "$DR_WS/d2/clash.txt" || fail "d2/clash.txt missing conflict markers"
[[ ! -e "$DR_WS/d1/clash.txt" ]] || fail "d1/clash.txt must not linger on collision"
DR_COL_ST="$(dr_git status --porcelain)"
grep -q '^AA d2/clash.txt$' <<<"$DR_COL_ST" || fail "expected AA d2/clash.txt in status: $DR_COL_ST"
printf 'resolved clash\n' > "$DR_WS/d2/clash.txt"
dr_git add d2/clash.txt >/dev/null
dr_git commit -m "resolve dir rename collision" >/dev/null

# 3) Rename/modify content conflict materializes conflict markers at dst + UU status
dr_git switch -c side-rm >/dev/null
printf 'theirs-line1\nline2\nline3\nline4\nline5\nline6\n' > "$DR_WS/orig.txt"
dr_git add orig.txt >/dev/null
dr_git commit -m "side edits orig.txt" >/dev/null

dr_git switch main >/dev/null
dr_git mv orig.txt moved.txt >/dev/null
printf 'ours-line1\nline2\nline3\nline4\nline5\nline6\n' > "$DR_WS/moved.txt"
dr_git add moved.txt >/dev/null
dr_git commit -m "main renames and edits orig.txt -> moved.txt" >/dev/null

set +e
dr_git merge side-rm -m "merge rename modify conflict" >/dev/null 2>&1
DR_RM_RC=$?
set -e
assert_eq "$DR_RM_RC" "1" "rename/modify content conflict must exit 1"
grep -q '<<<<<<<' "$DR_WS/moved.txt" || fail "moved.txt missing conflict markers on rename/modify conflict"
grep -q 'theirs-line1' "$DR_WS/moved.txt" || fail "moved.txt missing theirs hunk on rename/modify conflict"
[[ ! -e "$DR_WS/orig.txt" ]] || fail "orig.txt must be deleted on rename/modify conflict"
DR_RM_ST="$(dr_git status --porcelain)"
grep -q '^UU moved.txt$' <<<"$DR_RM_ST" || fail "expected UU moved.txt in status: $DR_RM_ST"
printf 'resolved-line1\nline2\nline3\nline4\nline5\nline6\n' > "$DR_WS/moved.txt"
dr_git add moved.txt >/dev/null
dr_git commit -m "resolve rename/modify conflict" >/dev/null

GIV_HOME="$HUMAN_HOME" GIV_MOUNT_ROOT="$HUMAN_MNT_DIR" GIV_SOCK_ROOT="$HUMAN_CTL_DIR" "$GIV" daemon stop "$TMP/dr-repo" >/dev/null
ok "directory rename safety (partial-refactor guard, notice, collision markers/AA) & rename/modify conflict materialization verified"

echo "=== 23. TAP inverted path index, [[build]] change gating & Trace dependency pruning ==="
mkdir -p "$TMP/tap23-repo/.giv" "$TMP/tap23-repo/src" "$TMP/tap23-repo/lib" "$TMP/tap23-repo/docs" "$TMP/tap23-counts"
printf 'exp-v1\n' > "$TMP/tap23-repo/src/gen_src.txt"
printf 'trc-v1\n' > "$TMP/tap23-repo/src/traced_src.txt"
printf 'def val(): return 10\n' > "$TMP/tap23-repo/lib/alpha.py"
printf 'hello\n' > "$TMP/tap23-repo/docs/readme.md"
cat > "$TMP/tap23-repo/.giv/tap.toml" <<TOML
[defaults]
jobs = 2

[[build]]
name = "gen_explicit"
cmd = ["python3", "-S", "-c", "import os, pathlib; pathlib.Path('$TMP/tap23-counts/explicit.log').open('a').write('1' + chr(10)); pathlib.Path(os.environ['GIV_TAP_BUILD_DIR'], 'explicit.out').write_text(pathlib.Path('src/gen_src.txt').read_text())"]
inputs = ["src/gen_src.txt"]
outputs = ["\$GIV_TAP_BUILD_DIR/explicit.out"]

[[build]]
name = "gen_traced"
cmd = ["python3", "-S", "-c", "import os, pathlib; pathlib.Path('$TMP/tap23-counts/traced.log').open('a').write('1' + chr(10)); pathlib.Path(os.environ['GIV_TAP_BUILD_DIR'], 'traced.out').write_text(pathlib.Path('src/traced_src.txt').read_text())"]

[[target]]
name = "t_explicit"
build = "gen_explicit"
extra_fingerprints = ["\$GIV_TAP_BUILD_DIR/explicit.out"]
cmd = ["python3", "-S", "-c", "import os, pathlib; assert pathlib.Path(os.environ['GIV_TAP_BUILD_DIR'], 'explicit.out').read_text().strip().startswith('exp-')"]

[[target]]
name = "t_traced"
build = "gen_traced"
extra_fingerprints = ["\$GIV_TAP_BUILD_DIR/traced.out"]
cmd = ["python3", "-S", "-c", "import os, pathlib; assert pathlib.Path(os.environ['GIV_TAP_BUILD_DIR'], 'traced.out').read_text().strip().startswith('trc-')"]

[[target]]
name = "t_alpha"
cmd = ["python3", "-S", "-c", "import sys; sys.path.insert(0, 'lib'); import alpha; assert alpha.val() == 10"]

[[target]]
name = "t_alpha2"
cmd = ["python3", "-S", "-c", "import sys; sys.path.insert(0, 'lib'); import alpha; assert alpha.val() > 0"]
TOML

"$REAL_GIT" -C "$TMP/tap23-repo" init -q -b main
"$REAL_GIT" -C "$TMP/tap23-repo" config user.email test@example.com
"$REAL_GIT" -C "$TMP/tap23-repo" config user.name Tester
"$REAL_GIT" -C "$TMP/tap23-repo" add -A
"$REAL_GIT" -C "$TMP/tap23-repo" commit -q -m "tap23 base"

"$GIV" init --from-git "$TMP/tap23-repo" "$TMP/tap23.giv" >/dev/null
"$GIV" daemon --repo "$TMP/tap23.giv" --state "$TMP/tap23.state" --control "$TMP/tap23.sock" "$TMP/tap23.mnt" >/dev/null 2>&1 &
TAP23_PID=$!
for _ in $(seq 1 50); do [ -S "$TMP/tap23.sock" ] && "$GIV" ctl --control "$TMP/tap23.sock" stat >/dev/null 2>&1 && break; sleep 0.05; done

T23_BDIR="$TMP/tap23-build"
# 1) Cold run: both builds execute once, meta/tap-index.json is created
T23_R1="$("$GIV" tap run --repo "$TMP/tap23.giv" --daemon-socket "$TMP/tap23.sock" --build-dir "$T23_BDIR" --rev main --json)"
python3 -S -c '
import sys, json
r = json.load(sys.stdin)
assert r["ok"] is True and r["total"] == 4 and r["cached"] == 0, r
b = {x["name"]: x for x in r["builds"]}
assert b["gen_explicit"]["status"] == "pass" and b["gen_explicit"]["cached"] is False, b
assert b["gen_traced"]["status"] == "pass" and b["gen_traced"]["cached"] is False, b
' <<<"$T23_R1"
[[ -f "$TMP/tap23.giv/meta/tap-index.json" ]] || fail "meta/tap-index.json missing after cold tap run"
assert_eq "$(wc -l < "$TMP/tap23-counts/explicit.log" | tr -d ' ')" "1" "gen_explicit cold count"
assert_eq "$(wc -l < "$TMP/tap23-counts/traced.log" | tr -d ' ')" "1" "gen_traced cold count"

T23_BASE_OID="$("$GIV" ctl --control "$TMP/tap23.sock" resolve_rev rev=main | python3 -S -c 'import sys,json; print(json.load(sys.stdin)["oid"])')"
"$GIV" ctl --control "$TMP/tap23.sock" ws_create name=w23 base=main human=false >/dev/null

# 2) Unrelated edit (`docs/readme.md`): affected == 0, BOTH [[build]] steps gated/skipped, all targets hit O(1) index_cache!
printf 'hello doc update\n' > "$TMP/tap23.mnt/w23/docs/readme.md"
C_DOC="$("$GIV" commit --control "$TMP/tap23.sock" --ws w23 --new -m "docs only" | python3 -S -c 'import sys,json; print(json.load(sys.stdin)["change_id"])')"
"$GIV" land "$C_DOC" --control "$TMP/tap23.sock" >/dev/null

T23_AFF_DOC="$("$GIV" tap affected --repo "$TMP/tap23.giv" --from "$T23_BASE_OID" --to main --json)"
python3 -S -c '
import sys, json
a = json.load(sys.stdin)
assert a["changed_files"] == 1 and a["affected_targets"] == [] and a["affected_builds"] == [], a
assert len(a["unaffected_targets"]) == 4 and len(a["unaffected_builds"]) == 2, a
' <<<"$T23_AFF_DOC"

T23_R2="$("$GIV" tap run --repo "$TMP/tap23.giv" --daemon-socket "$TMP/tap23.sock" --build-dir "$T23_BDIR" --rev main --json)"
python3 -S -c '
import sys, json
r = json.load(sys.stdin)
assert r["ok"] is True and r["cached"] == 4, r
b = {x["name"]: x for x in r["builds"]}
assert b["gen_explicit"]["status"] == "cached" and b["gen_explicit"]["cached"] is True, b
assert b["gen_traced"]["status"] == "cached" and b["gen_traced"]["cached"] is True, b
for t in r["targets"]:
    assert t["mode"] == "index_cache", t
' <<<"$T23_R2"
assert_eq "$(wc -l < "$TMP/tap23-counts/explicit.log" | tr -d ' ')" "1" "gen_explicit skipped on unrelated doc edit"
assert_eq "$(wc -l < "$TMP/tap23-counts/traced.log" | tr -d ' ')" "1" "gen_traced skipped on unrelated doc edit"

# 3) Edit `src/gen_src.txt`: ONLY gen_explicit + t_explicit re-run; gen_traced & other targets stay cached!
T23_PRE_EXP="$("$GIV" ctl --control "$TMP/tap23.sock" resolve_rev rev=main | python3 -S -c 'import sys,json; print(json.load(sys.stdin)["oid"])')"
"$GIV" sync --control "$TMP/tap23.sock" --ws w23 main --mode reset >/dev/null
printf 'exp-v2\n' > "$TMP/tap23.mnt/w23/src/gen_src.txt"
C_EXP="$("$GIV" commit --control "$TMP/tap23.sock" --ws w23 --new -m "edit gen_src" | python3 -S -c 'import sys,json; print(json.load(sys.stdin)["change_id"])')"
"$GIV" land "$C_EXP" --control "$TMP/tap23.sock" >/dev/null

T23_AFF_EXP="$("$GIV" tap affected --repo "$TMP/tap23.giv" --from "$T23_PRE_EXP" --to main --json)"
python3 -S -c '
import sys, json
a = json.load(sys.stdin)
assert a["affected_builds"] == ["gen_explicit"], a
assert a["affected_targets"] == ["t_explicit"], a
' <<<"$T23_AFF_EXP"

T23_R3="$("$GIV" tap run --repo "$TMP/tap23.giv" --daemon-socket "$TMP/tap23.sock" --build-dir "$T23_BDIR" --rev main --json)"
python3 -S -c '
import sys, json
r = json.load(sys.stdin)
assert r["ok"] is True and r["cached"] == 3, r
b = {x["name"]: x for x in r["builds"]}
assert b["gen_explicit"]["cached"] is False and b["gen_traced"]["cached"] is True, b
by_t = {t["name"]: t for t in r["targets"]}
assert by_t["t_explicit"]["cached"] is False, by_t
assert by_t["t_traced"]["mode"] == "index_cache", by_t
' <<<"$T23_R3"
assert_eq "$(wc -l < "$TMP/tap23-counts/explicit.log" | tr -d ' ')" "2" "gen_explicit rebuilt on input edit"
assert_eq "$(wc -l < "$TMP/tap23-counts/traced.log" | tr -d ' ')" "1" "gen_traced still skipped"

# 4) Edit `src/traced_src.txt`: zero-config traced build `gen_traced` detects change and rebuilds; `gen_explicit` stays skipped!
"$GIV" sync --control "$TMP/tap23.sock" --ws w23 main --mode reset >/dev/null
printf 'trc-v2\n' > "$TMP/tap23.mnt/w23/src/traced_src.txt"
C_TRC="$("$GIV" commit --control "$TMP/tap23.sock" --ws w23 --new -m "edit traced_src" | python3 -S -c 'import sys,json; print(json.load(sys.stdin)["change_id"])')"
"$GIV" land "$C_TRC" --control "$TMP/tap23.sock" >/dev/null
T23_R4="$("$GIV" tap run --repo "$TMP/tap23.giv" --daemon-socket "$TMP/tap23.sock" --build-dir "$T23_BDIR" --rev main --json)"
python3 -S -c '
import sys, json
r = json.load(sys.stdin)
assert r["ok"] is True and r["cached"] == 3, r
b = {x["name"]: x for x in r["builds"]}
assert b["gen_explicit"]["cached"] is True and b["gen_traced"]["cached"] is False, b
' <<<"$T23_R4"
assert_eq "$(wc -l < "$TMP/tap23-counts/explicit.log" | tr -d ' ')" "2" "gen_explicit skipped on traced_src edit"
assert_eq "$(wc -l < "$TMP/tap23-counts/traced.log" | tr -d ' ')" "2" "gen_traced rebuilt on traced_src edit"

# 5) Delete declared output on disk: build gate MUST detect missing output and rebuild!
rm -f "$T23_BDIR/explicit.out"
"$GIV" tap run --repo "$TMP/tap23.giv" --daemon-socket "$TMP/tap23.sock" --build-dir "$T23_BDIR" --rev main --json >/dev/null
assert_eq "$(wc -l < "$TMP/tap23-counts/explicit.log" | tr -d ' ')" "3" "gen_explicit rebuilt after output deleted"

# 6) Trace dependency pruning + multi-target failure clustering over 10 commits (culprit at #7 breaks BOTH t_alpha & t_alpha2)
"$GIV" tap watch --repo "$TMP/tap23.giv" --daemon-socket "$TMP/tap23.sock" --build-dir "$T23_BDIR" --ref refs/heads/main --once --json >/dev/null
T23_GOOD_OID="$("$GIV" ctl --control "$TMP/tap23.sock" resolve_rev rev=main | python3 -S -c 'import sys,json; print(json.load(sys.stdin)["oid"])')"
for k in 1 2 3 4 5 6 7 8 9 10; do
  "$GIV" sync --control "$TMP/tap23.sock" --ws w23 main --mode reset >/dev/null
  if [ "$k" -eq 7 ]; then
    printf 'def val(): return -99\n' > "$TMP/tap23.mnt/w23/lib/alpha.py"
    BAD23_CHG="$("$GIV" commit --control "$TMP/tap23.sock" --ws w23 --new -m "culprit 7 breaks alpha" | python3 -S -c 'import sys,json; print(json.load(sys.stdin)["change_id"])')"
    "$GIV" land "$BAD23_CHG" --control "$TMP/tap23.sock" >/dev/null
  else
    printf 'doc %s\n' "$k" > "$TMP/tap23.mnt/w23/docs/n_$k.md"
    OK23_CHG="$("$GIV" commit --control "$TMP/tap23.sock" --ws w23 --new -m "doc $k" | python3 -S -c 'import sys,json; print(json.load(sys.stdin)["change_id"])')"
    "$GIV" land "$OK23_CHG" --control "$TMP/tap23.sock" >/dev/null
  fi
done

T23_SUSP="$("$GIV" tap suspects --repo "$TMP/tap23.giv" --targets t_alpha,t_alpha2 --good "$T23_GOOD_OID" --bad main --json)"
python3 -S -c '
import sys, json
s = json.load(sys.stdin)
assert s["pruned"] is True and s["suspects"] == [7] and s["skipped_steps"] == 9, s
' <<<"$T23_SUSP"

T23_BISECT="$("$GIV" tap bisect --repo "$TMP/tap23.giv" --daemon-socket "$TMP/tap23.sock" --build-dir "$T23_BDIR" --good "$T23_GOOD_OID" --bad main --target t_alpha --json)"
python3 -S -c '
import sys, json
b = json.load(sys.stdin)
assert b["pruned"] is True and b["pruned_commits"] == 9 and b["suspect_count"] == 1, b
assert b["culprit_change_id"] == "'"$BAD23_CHG"'", b
assert len(b["steps"]) <= 2, f"pruned bisect should take <=2 steps on 10 commits: {b}"
' <<<"$T23_BISECT"

set +e
T23_WATCH="$("$GIV" tap watch --repo "$TMP/tap23.giv" --daemon-socket "$TMP/tap23.sock" --build-dir "$T23_BDIR" --ref refs/heads/main --once --auto-bisect --json)"
T23_WRC=$?
set -e
assert_eq "$T23_WRC" "1" "tap23 watch must exit 1 on broken batch"
python3 -S -c '
import sys, json
w = json.load(sys.stdin)
assert w["batch_commits"] == 10 and len(w["culprits"]) == 2, w
by_t = {c["target"]: c for c in w["culprits"]}
assert by_t["t_alpha"]["culprit_change_id"] == "'"$BAD23_CHG"'", by_t
assert by_t["t_alpha2"]["culprit_change_id"] == "'"$BAD23_CHG"'", by_t
reasons = {c["prune_reason"] for c in w["culprits"]}
assert "cluster_culprit_verified" in reasons, f"expected clustered culprit reuse across sibling targets: {w}"
' <<<"$T23_WATCH"

# 7) Non-hermetic target (`hermetic = false`): never writes pass/fail traces, never pruned (even with stale traces), always affected
cat > "$TMP/tap23-nonherm.toml" <<'EOF'
[defaults]
jobs = 2

[[target]]
name = "t_alpha"
cmd = ["python3", "-S", "-c", "import sys; sys.path.insert(0, 'lib'); import alpha; assert alpha.val() == 10"]
hermetic = false

[[target]]
name = "t_nonherm"
cmd = ["python3", "-S", "-c", "import sys; sys.path.insert(0, 'lib'); import alpha; sys.exit(0 if alpha.val() > 0 else 1)"]
hermetic = false
EOF
set +e
"$GIV" tap run --repo "$TMP/tap23.giv" --config "$TMP/tap23-nonherm.toml" --daemon-socket "$TMP/tap23.sock" --build-dir "$T23_BDIR" --rev main --filter '^t_nonherm$' --json >/dev/null
T23_NHRC=$?
set -e
assert_eq "$T23_NHRC" "1" "non-hermetic target fails on broken alpha"
python3 -S -c '
import json, pathlib
idx = json.loads(pathlib.Path("'"$TMP/tap23.giv/meta/tap-index.json"'").read_text())
tkeys = sorted(idx.get("targets", {}).keys())
assert "t_nonherm" not in tkeys, f"non-hermetic target must not record fail trace in tap-index: {tkeys}"
traces_root = pathlib.Path("'"$TMP/tap23.giv/meta/tap-traces"'")
if traces_root.exists():
    for p in traces_root.rglob("*.json"):
        data = json.loads(p.read_text())
        assert data.get("target") != "t_nonherm", f"non-hermetic target must not record legacy trace: {p}"
'
T23_NHSUSP="$("$GIV" tap suspects --repo "$TMP/tap23.giv" --config "$TMP/tap23-nonherm.toml" --targets t_nonherm --good "$T23_GOOD_OID" --bad main --json)"
python3 -S -c '
import sys, json
s = json.load(sys.stdin)
assert s["pruned"] is False and s["reason"] == "non_hermetic_target", s
' <<<"$T23_NHSUSP"
T23_STALESUSP="$("$GIV" tap suspects --repo "$TMP/tap23.giv" --config "$TMP/tap23-nonherm.toml" --targets t_alpha --good "$T23_GOOD_OID" --bad main --json)"
python3 -S -c '
import sys, json
s = json.load(sys.stdin)
assert s["pruned"] is False and s["reason"] == "non_hermetic_target", s
' <<<"$T23_STALESUSP"
T23_NHAFF="$("$GIV" tap affected --repo "$TMP/tap23.giv" --config "$TMP/tap23-nonherm.toml" --from main --to main --json)"
python3 -S -c '
import sys, json
a = json.load(sys.stdin)
assert "t_nonherm" in a["affected_targets"] and "t_nonherm" not in a["unaffected_targets"], a
assert "t_alpha" in a["affected_targets"] and "t_alpha" not in a["unaffected_targets"], a
' <<<"$T23_NHAFF"

"$GIV" ctl --control "$TMP/tap23.sock" shutdown >/dev/null
wait "$TAP23_PID" 2>/dev/null || true
ok "TAP inverted path index (index_cache + affected), [[build]] change gating (explicit + traced + output verify), and Trace dependency pruning + clustering verified"

echo "=== 24. Zero-sudo hermetic sandbox (env + Landlock FS + Seccomp net) & --verify-determinism trace-drift ==="
mkdir -p "$TMP/sb24-repo/cases" "$TMP/sb24-repo/.giv" "$TMP/sb24-ext" "$TMP/sb24-sdk-a" "$TMP/sb24-sdk-b" "$TMP/sb24-rw-cache"
printf 'case-one\n' > "$TMP/sb24-repo/cases/c1.txt"
printf 'case-two\n' > "$TMP/sb24-repo/cases/c2.txt"
printf 'secret-outside\n' > "$TMP/sb24-ext/secret.txt"
printf 'declared-ro\n' > "$TMP/sb24-ext/declared.txt"
printf '0\n' > "$TMP/sb24-ext/counter.txt"
printf 'sdk-alpha\n' > "$TMP/sb24-sdk-a/ver.txt"
printf 'sdk-beta\n' > "$TMP/sb24-sdk-b/ver.txt"

cat > "$TMP/sb24-repo/.giv/tap.toml" <<TOML
[defaults]
jobs = 2

[[target]]
name = "t_clean"
cmd = ["python3", "-S", "-c", "import os, pathlib; assert pathlib.Path('cases/c1.txt').read_text().strip() == 'case-one'; assert pathlib.Path('$TMP/sb24-ext/declared.txt').read_text().strip() == 'declared-ro'; assert os.environ.get('SB24_WATCH') == 'ok42'; assert 'SB24_LEAK' not in os.environ"]
watch_env = ["SB24_WATCH"]
extra_fingerprints = ["$TMP/sb24-ext/declared.txt"]

[[target]]
name = "t_sneak_outside"
cmd = ["python3", "-S", "-c", "import pathlib; assert pathlib.Path('$TMP/sb24-ext/secret.txt').read_text().strip() == 'secret-outside'"]

[[target]]
name = "t_sneak_net"
cmd = ["python3", "-S", "-c", "import socket; s = socket.socket(socket.AF_INET, socket.SOCK_STREAM); s.bind(('127.0.0.1', 0)); s.close()"]

[[target]]
name = "t_random_uncovered"
cmd = ["python3", "-S", "-c", "import pathlib; c = pathlib.Path('$TMP/sb24-ext/counter.txt'); n = int(c.read_text().strip()); c.write_text(str(n + 1)); pick = 'cases/c1.txt' if (n % 2 == 0) else 'cases/c2.txt'; assert pathlib.Path(pick).read_text().strip().startswith('case-')"]

[[target]]
name = "t_random_covered"
inputs = ["cases"]
cmd = ["python3", "-S", "-c", "import pathlib; c = pathlib.Path('$TMP/sb24-ext/counter.txt'); n = int(c.read_text().strip()); c.write_text(str(n + 1)); pick = 'cases/c1.txt' if (n % 2 == 0) else 'cases/c2.txt'; assert pathlib.Path(pick).read_text().strip().startswith('case-')"]

[[target]]
name = "t_generic_sdk"
sandbox_ro = ["\${HOST_ENV:SB24_SDK_DIR:-$TMP/sb24-sdk-a}"]
sandbox_rw = ["\${HOST_ENV:SB24_RW_CACHE:-$TMP/sb24-rw-cache}"]
env = { TOOL_SDK = "\${HOST_ENV:SB24_SDK_DIR:-$TMP/sb24-sdk-a}", TOOL_CACHE = "\${HOST_ENV:SB24_RW_CACHE:-$TMP/sb24-rw-cache}" }
cmd = ["python3", "-S", "-c", "import os, pathlib; sdk = pathlib.Path(os.environ['TOOL_SDK']); cache = pathlib.Path(os.environ['TOOL_CACHE']); ver = (sdk / 'ver.txt').read_text().strip(); assert ver in ('sdk-alpha', 'sdk-beta'), ver; (cache / 'seen.txt').write_text(ver); print(ver)"]
TOML

"$REAL_GIT" -C "$TMP/sb24-repo" init -q -b main
"$REAL_GIT" -C "$TMP/sb24-repo" config user.email test@example.com
"$REAL_GIT" -C "$TMP/sb24-repo" config user.name Tester
"$REAL_GIT" -C "$TMP/sb24-repo" add -A
"$REAL_GIT" -C "$TMP/sb24-repo" commit -q -m "sb24 base"

"$GIV" init --from-git "$TMP/sb24-repo" "$TMP/sb24.giv" >/dev/null
"$GIV" daemon --repo "$TMP/sb24.giv" --state "$TMP/sb24.state" --control "$TMP/sb24.sock" "$TMP/sb24.mnt" >/dev/null 2>&1 &
SB24_PID=$!
for _ in $(seq 1 50); do [ -S "$TMP/sb24.sock" ] && "$GIV" ctl --control "$TMP/sb24.sock" stat >/dev/null 2>&1 && break; sleep 0.05; done

# 1) giv exec --sandbox env strips undeclared env vars and isolates HOME/TMPDIR
SB24_ENV_OUT="$(SB24_LEAK=nope SB24_KEEP=yes "$GIV" exec --repo "$TMP/sb24.giv" --daemon-socket "$TMP/sb24.sock" --rev main --sandbox env --sandbox-pass-env SB24_KEEP -- python3 -S -c 'import os; assert "SB24_LEAK" not in os.environ; assert os.environ.get("SB24_KEEP") == "yes"; assert "sandbox-home" in os.environ["HOME"]; print("ENV_OK")')"
assert_eq "$SB24_ENV_OUT" "ENV_OK" "giv exec --sandbox env"

# 2) giv exec --sandbox strict on live FUSE workspace (when kernel Landlock ABI >= 1)
LANDLOCK_ABI="$(python3 -S -c 'import ctypes; libc = ctypes.CDLL("libc.so.6"); print(libc.syscall(444, 0, 0, 1))')"
if [ "$LANDLOCK_ABI" -ge 1 ]; then
  # Clean target with watch_env + extra_fingerprints passes under strict sandbox on live FUSE!
  SB24_R1="$(SB24_LEAK=nope SB24_WATCH=ok42 "$GIV" tap run --repo "$TMP/sb24.giv" --daemon-socket "$TMP/sb24.sock" --rev main --filter '^t_clean$' --sandbox strict --json)"
  python3 -S -c '
import sys, json
r = json.load(sys.stdin)
assert r["ok"] is True and r["targets"][0]["status"] == "pass", r
' <<<"$SB24_R1"
  # Second strict run hits index_cache
  SB24_R2="$(SB24_LEAK=nope SB24_WATCH=ok42 "$GIV" tap run --repo "$TMP/sb24.giv" --daemon-socket "$TMP/sb24.sock" --rev main --filter '^t_clean$' --sandbox strict --json)"
  python3 -S -c '
import sys, json
r = json.load(sys.stdin)
assert r["ok"] is True and r["targets"][0]["status"] == "cached_pass", r
' <<<"$SB24_R2"
  # Undeclared external file read passes when sandbox=off, MUST FAIL under --sandbox strict (and off cache MUST NOT bypass strict!)
  SB24_OFF="$("$GIV" tap run --repo "$TMP/sb24.giv" --daemon-socket "$TMP/sb24.sock" --rev main --filter '^t_sneak_outside$' --sandbox off --json)"
  python3 -S -c '
import sys, json
r = json.load(sys.stdin)
assert r["ok"] is True and r["targets"][0]["status"] == "pass", r
' <<<"$SB24_OFF"
  set +e
  SB24_STRICT_FAIL="$("$GIV" tap run --repo "$TMP/sb24.giv" --daemon-socket "$TMP/sb24.sock" --rev main --filter '^t_sneak_outside$' --sandbox strict --json)"
  SB24_SF_RC=$?
  set -e
  assert_eq "$SB24_SF_RC" "1" "strict sandbox blocks undeclared external file read and ignores off cache"
  python3 -S -c '
import sys, json
r = json.load(sys.stdin)
assert r["ok"] is False and r["targets"][0]["cached"] is False and "PermissionError" in (r["targets"][0].get("stderr_tail") or ""), r
' <<<"$SB24_STRICT_FAIL"
  # Network deny blocks AF_INET under --sandbox strict; --sandbox-net allow permits loopback TCP
  set +e
  SB24_NET_FAIL="$("$GIV" tap run --repo "$TMP/sb24.giv" --daemon-socket "$TMP/sb24.sock" --rev main --filter '^t_sneak_net$' --sandbox strict --sandbox-net deny --json)"
  SB24_NF_RC=$?
  set -e
  assert_eq "$SB24_NF_RC" "1" "strict sandbox net=deny blocks AF_INET socket"
  SB24_NET_OK="$("$GIV" tap run --repo "$TMP/sb24.giv" --daemon-socket "$TMP/sb24.sock" --rev main --filter '^t_sneak_net$' --sandbox strict --sandbox-net allow --json)"
  python3 -S -c '
import sys, json
r = json.load(sys.stdin)
assert r["ok"] is True and r["targets"][0]["status"] == "pass", r
' <<<"$SB24_NET_OK"
  # Language-agnostic HOST_ENV / HOST_HOME placeholder expansion with sandbox_ro + sandbox_rw + cache invalidation
  SB24_SDK_FB="$("$GIV" tap run --repo "$TMP/sb24.giv" --daemon-socket "$TMP/sb24.sock" --rev main --filter '^t_generic_sdk$' --sandbox strict --json)"
  python3 -S -c '
import sys, json, pathlib
r = json.load(sys.stdin)
assert r["ok"] is True and r["targets"][0]["status"] == "pass", r
assert pathlib.Path("'"$TMP/sb24-rw-cache/seen.txt"'").read_text().strip() == "sdk-alpha"
' <<<"$SB24_SDK_FB"
  # Switching HOST_ENV invalidates the Constructive Trace cache and grants RO access to the new SDK dir!
  SB24_SDK_B="$(SB24_SDK_DIR="$TMP/sb24-sdk-b" "$GIV" tap run --repo "$TMP/sb24.giv" --daemon-socket "$TMP/sb24.sock" --rev main --filter '^t_generic_sdk$' --sandbox strict --json)"
  python3 -S -c '
import sys, json, pathlib
r = json.load(sys.stdin)
assert r["ok"] is True and r["targets"][0]["status"] == "pass" and r["targets"][0]["cached"] is False, r
assert pathlib.Path("'"$TMP/sb24-rw-cache/seen.txt"'").read_text().strip() == "sdk-beta"
' <<<"$SB24_SDK_B"
fi

# 3) --verify-determinism: catches uncovered random file sampling, refuses to cache, and accepts Merkle-covered inputs!
set +e
SB24_DET_FAIL="$("$GIV" tap run --repo "$TMP/sb24.giv" --daemon-socket "$TMP/sb24.sock" --rev main --filter '^t_random_uncovered$' --verify-determinism --json)"
SB24_DF_RC=$?
set -e
assert_eq "$SB24_DF_RC" "1" "verify-determinism rejects random uncovered file sampling"
python3 -S -c '
import sys, json, pathlib
r = json.load(sys.stdin)
t = r["targets"][0]
assert r["ok"] is False and t["status"] == "nondeterministic", r
drift = t.get("trace_drift") or {}
drifted = set(drift.get("run1_only_reads", [])) | set(drift.get("run2_only_reads", []))
assert drifted == {"cases/c1.txt", "cases/c2.txt"}, f"unexpected drift: {drift}"
idx = json.loads(pathlib.Path("'"$TMP/sb24.giv/meta/tap-index.json"'").read_text())
assert "t_random_uncovered" not in idx.get("targets", {}), "drifting target must not be cached"
' <<<"$SB24_DET_FAIL"

SB24_DET_OK="$("$GIV" tap run --repo "$TMP/sb24.giv" --daemon-socket "$TMP/sb24.sock" --rev main --filter '^t_random_covered$' --verify-determinism --json)"
python3 -S -c '
import sys, json
r = json.load(sys.stdin)
assert r["ok"] is True and r["targets"][0]["status"] == "pass" and r["targets"][0]["attempts"] == 2, r
' <<<"$SB24_DET_OK"

"$GIV" ctl --control "$TMP/sb24.sock" shutdown >/dev/null
wait "$SB24_PID" 2>/dev/null || true
ok "Zero-sudo hermetic sandbox (env + Landlock FS + Seccomp net) & --verify-determinism trace-drift verified"

echo ""
echo "ALL $PASS SMOKE CHECKS PASSED!"
