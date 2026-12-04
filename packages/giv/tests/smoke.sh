#!/usr/bin/env bash
set -euo pipefail

GIV="${GIV:?set GIV=/path/to/giv}"
REAL_GIT="$(command -v git)"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/giv-smoke.XXXXXX")"
DAEMON_PID=""
RO_DAEMON_PID=""

cleanup() {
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
  fusermount3 -u -z "$TMP/mnt-ro" >/dev/null 2>&1 || true
  fusermount3 -u -z "$TMP/mnt" >/dev/null 2>&1 || true
  rm -rf "$TMP"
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
printf 'build/\n*.o\n' > "$TMP/seed/.gitignore"
printf 'hello world\n' > "$TMP/seed/README.md"
printf 'line1\nline2\nline3\nline4\nline5\n' > "$TMP/seed/shared.txt"
mkdir -p "$TMP/seed/src"
printf 'int main() { return 0; }\n' > "$TMP/seed/src/main.c"
"$REAL_GIT" -C "$TMP/seed" add -A
"$REAL_GIT" -C "$TMP/seed" commit -q -m "initial commit"
"$REAL_GIT" -C "$TMP/seed" push -q "$TMP/gitlab.git" main
SEED_HEAD="$("$REAL_GIT" -C "$TMP/seed" rev-parse HEAD)"

echo "=== 2. Admission checks (compliant vs symlink vs LFS .gitattributes) ==="
"$GIV" check-git "$TMP/seed" >/dev/null && ok "compliant repo passes admission"

cp -a "$TMP/seed" "$TMP/bad-sym"
ln -s README.md "$TMP/bad-sym/link.md"
"$REAL_GIT" -C "$TMP/bad-sym" add link.md && "$REAL_GIT" -C "$TMP/bad-sym" commit -q -m "add symlink"
if "$GIV" check-git "$TMP/bad-sym" >/dev/null 2>&1; then
  fail "tracked symlink should be rejected"
else
  ok "tracked symlink rejected by admission"
fi

cp -a "$TMP/seed" "$TMP/bad-lfs"
printf '*.bin filter=lfs diff=lfs merge=lfs\n' > "$TMP/bad-lfs/.gitattributes"
"$REAL_GIT" -C "$TMP/bad-lfs" add .gitattributes && "$REAL_GIT" -C "$TMP/bad-lfs" commit -q -m "add lfs"
if "$GIV" check-git "$TMP/bad-lfs" >/dev/null 2>&1; then
  fail "LFS .gitattributes should be rejected"
else
  ok "byte-altering .gitattributes rejected by admission"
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

# Non-ignored symlink must be rejected by snap!
ln -s README.md "$WS1/bad_sym"
if (cd "$WS1" && "$GIV" snap >/dev/null 2>&1); then
  fail "non-ignored symlink should be rejected on snap"
else
  ok "non-ignored symlink rejected on snap while ignored build/venv_sym is tolerated"
fi
rm "$WS1/bad_sym"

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
"$GIV" sync --control "$TMP/givd.sock" --ws w1 main --mode reset >/dev/null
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
# Worker socket must REJECT admin ops even with valid token
for BAD_OP in shutdown ws_list ws_create ws_remove ws_sync compact land revert undo; do
  if "$GIV" ctl --control "$W1_SOCK" "$BAD_OP" name=w1 token="$W1_TOK" >/dev/null 2>&1; then
    fail "worker socket must reject admin op $BAD_OP"
  fi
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
for i in 1 2 3; do
  echo "auto-gc-$i" > "$TMP/mnt/wg1/autogc.txt"
  (cd "$TMP/mnt/wg1" && "$GIV" snap --label "auto-$i" >/dev/null)
done
SNAPS_BEFORE="$(python3 -S -c 'import sys,json; print(json.load(sys.stdin)["meta"]["snapshots"])' <<<"$("$GIV" ctl --control "$TMP/givd.sock" stat)")"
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

echo ""
echo "ALL $PASS SMOKE CHECKS PASSED!"
