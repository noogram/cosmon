#!/usr/bin/env bash
# provenance-gate-test.sh — reproduces the c1cb pathology against the
# commit-msg hook and verifies it is rejected, then verifies a
# legitimate merge with a recorded completion is accepted.
#
# Layout per scenario:
#   $TMP/repo/                  bare git repo + .cosmon/state/events.jsonl
#       feat/task-…             worker branch with commits
#       main                    target of `git merge`
#   .git/hooks/commit-msg symlink to .cosmon/hooks/commit-msg
#
# Scenarios (each must verify the expected outcome):
#   1. c1cb pathology — events.jsonl has NO MoleculeCompleted for mol_id
#      → `git merge --no-ff` exits non-zero, hook stderr cites ADR-052 §I9.
#   2. Legitimate flow — append MoleculeCompleted line, retry → exits 0.
#   3. Bad subject — `git merge --no-ff -m 'fix: yolo'` → rejected.
#   4. Bypass — same merge with COSMON_SKIP_PROVENANCE=1 → accepted.
#   5. CI mirror — scripts/check-provenance.sh on the merged commit ladder
#      reports the failing case AND the passing case correctly.
#   6. No waiver — three merges with a recognised subject and a real defect
#      (a molecule PR without its fold, a molecule PR over an off-trunk
#      base-sync, an integration PR over two plain merges) fail, with the
#      same messages whether the waiver file is missing, comment-only or
#      not committed.
#   7. Waiver that names something else — another commit, or an
#      abbreviated id → the same failures, message for message.
#   8. Partial waiver — it covers the commit it names, not its neighbour
#      on the same branch.
#   9. Every faulty merge waived → `WAIVE` with subject and reason, and the
#      merges that merely contain them pass without a line of their own.
#
# Read scenario 5 with its scope in mind (ADR-052 §D5-ter). The repo this
# harness builds *commits* .cosmon/state/events.jsonl, i.e. an ADR-055
# `solo` residence. cosmon-the-repo is a `team` residence, where
# .cosmon/state/ is gitignored and no tree can carry the ledger — so
# scenario 5 exercises a ledger-present world the real repo cannot
# instantiate, and a green run here says nothing about whether the ledger
# half binds in CI. It does not. What the CI mirror binds on a team
# residence is the subject-shape check, which is the one refusal §D5
# assigns to CI. The residence axis itself is covered by
# tests/harness/provenance-residence-test.sh.
#
# Exit codes:
#   0  every scenario passed
#   1  at least one scenario failed
#   2  harness setup error

set -u

HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/../.." && pwd)"

if [ ! -f "$REPO/.cosmon/hooks/commit-msg" ]; then
    echo "harness error: $REPO/.cosmon/hooks/commit-msg not found" >&2
    exit 2
fi

TMP="$(mktemp -d -t cosmon-provenance-XXXXXX)"
trap 'rm -rf "$TMP"' EXIT

WORK="$TMP/repo"
mkdir -p "$WORK"
cd "$WORK"

git init -q -b main
git config user.email "harness@cosmon.test"
git config user.name "cosmon harness"

mkdir -p .cosmon/hooks .cosmon/state
cp "$REPO/.cosmon/hooks/commit-msg" .cosmon/hooks/commit-msg
chmod +x .cosmon/hooks/commit-msg
mkdir -p .git/hooks
ln -sf "$WORK/.cosmon/hooks/commit-msg" .git/hooks/commit-msg

: > .cosmon/state/events.jsonl
echo "seed" > seed.txt
git add . >/dev/null
git commit -q -m "init"

# ---------------------------------------------------------------------------
mol_id="task-20260419-f357"
branch="feat/$mol_id"

git checkout -q -b "$branch"
echo "worker output" > work.txt
git add work.txt >/dev/null
git commit -q -m "evolve($mol_id): step 1/1 — worker work"
git checkout -q main

passed=0
failed=0

verdict() {
    local name="$1" expected="$2" got="$3"
    if [ "$expected" = "$got" ]; then
        echo "PASS  $name"
        passed=$((passed + 1))
    else
        echo "FAIL  $name (expected $expected, got $got)"
        failed=$((failed + 1))
    fi
}

# Scenario 1 — c1cb pathology: ledger has no completion for this mol_id.
out=$(git merge --no-ff --no-edit "$branch" 2>&1) && rc=0 || rc=$?
git merge --abort 2>/dev/null || true
verdict "1. c1cb pathology rejected" 1 "$rc"
if ! printf '%s' "$out" | grep -q "ADR-052"; then
    echo "      WARNING: rejection message did not cite ADR-052"
fi

# Scenario 2 — legitimate flow: record MoleculeCompleted, retry.
printf '{"timestamp":"2026-04-19T00:00:00Z","kind":"molecule_completed","molecule_id":"%s","reason":"harness"}\n' \
    "$mol_id" >> .cosmon/state/events.jsonl
git add .cosmon/state/events.jsonl >/dev/null
git commit -q -m "chore: harness records completion for $mol_id"
git merge --no-ff --no-edit "$branch" >/dev/null 2>&1 && rc=0 || rc=$?
verdict "2. legitimate merge accepted" 0 "$rc"
legitimate_merge_sha=$(git rev-parse HEAD)

# Scenario 3 — bad subject (no mol_id at all). Use a separate branch.
git checkout -q -b feat/freeform
echo "freeform" > free.txt
git add free.txt >/dev/null
git commit -q -m "freeform commit"
git checkout -q main
out=$(git merge --no-ff --no-edit -m "fix: yolo no-mol" feat/freeform 2>&1) && rc=0 || rc=$?
git merge --abort 2>/dev/null || true
verdict "3. bad-subject merge rejected" 1 "$rc"

# Scenario 4 — bypass via COSMON_SKIP_PROVENANCE=1.
COSMON_SKIP_PROVENANCE=1 \
    git merge --no-ff --no-edit -m "fix: yolo bypass" feat/freeform >/dev/null 2>&1 && rc=0 || rc=$?
verdict "4. bypass accepted with COSMON_SKIP_PROVENANCE=1" 0 "$rc"

# Scenario 5 — CI mirror: run scripts/check-provenance.sh against the
# whole history. The bypass commit (#4) has no mol_id and no bypass at
# replay time, so the CI mirror should flag it.
# Hermetic: this scenario asserts the "whole history" fallback, so it must
# not inherit the runner's GITHUB_* — on a pull_request event they would
# steer the script into its PR scope (origin/$GITHUB_BASE_REF..$GITHUB_SHA),
# which resolves to nothing inside this synthetic repo and yields a green
# rc=0. Measured 2026-08-04 on the first external PR to ever run this suite
# (noogram/cosmon#44): the test failed on our own environment leakage, not
# on the contributor's diff.
out=$(env -u GITHUB_BASE_REF -u GITHUB_SHA -u GITHUB_EVENT_BEFORE \
        -u COSMON_PROVENANCE_HEAD \
        bash "$REPO/scripts/check-provenance.sh" 2>&1) && rc=0 || rc=$?
if [ "$rc" -ne 0 ] && printf '%s' "$out" | grep -q "$legitimate_merge_sha"; then
    if printf '%s' "$out" | grep -q "ok    $legitimate_merge_sha"; then
        verdict "5a. CI mirror accepts legitimate merge" 0 0
    else
        verdict "5a. CI mirror accepts legitimate merge" 0 1
        printf '%s\n' "$out" | sed 's/^/      /'
    fi
    if printf '%s' "$out" | grep -q "FAIL  "; then
        verdict "5b. CI mirror flags bad-subject merge" 0 0
    else
        verdict "5b. CI mirror flags bad-subject merge" 0 1
    fi
else
    verdict "5. CI mirror exit code (expected non-zero with mixed history)" 1 "$rc"
fi

# ---------------------------------------------------------------------------
# Scenarios 6-9 — waivers for merges whose subject IS a recognised form.
# A second synthetic repo, without hooks (the shapes below are the ones a
# pull request creates on the server) and without a ledger (`team`
# residence, as cosmon-the-repo).
# ---------------------------------------------------------------------------
WAIVED="$TMP/waived"
mkdir -p "$WAIVED/docs"
cd "$WAIVED" || exit 2
git init -q -b main
git config user.email "harness@cosmon.test"
git config user.name "cosmon harness"
git config commit.gpgsign false

add_commit() {
    echo "$1" > "$1.txt"
    git add "$1.txt"
    git commit -q -m "$2"
}
merge_as() {
    git merge -q --no-ff --no-edit -m "$1" "$2"
}
add_commit seed "init"

# A molecule PR whose branch carries no fold.
mol_nofold="task-20261225-a001"
nofold_subject="Merge pull request #1 from noogram/feat/$mol_nofold"
git checkout -q -b "feat/$mol_nofold"
add_commit nofold "fix: direct commit"
git checkout -q main
merge_as "$nofold_subject" "feat/$mol_nofold"
nofold=$(git rev-parse HEAD)

# A molecule PR that has its fold, over a base-sync from a local main that
# was ahead of the published trunk.
mol_ahead="task-20261225-a002"
mol_outer="task-20261225-a003"
git checkout -q -b local-main main
git checkout -q -b "feat/$mol_ahead"
add_commit ahead "fix: ahead of the trunk"
git checkout -q local-main
merge_as "Merge branch 'feat/$mol_ahead'" "feat/$mol_ahead"
git checkout -q -b "feat/$mol_outer" main
add_commit outer "fix: molecule work"
merge_as "Merge branch 'main' into feat/$mol_outer" local-main
offtrunk_sync=$(git rev-parse HEAD)
git checkout -q local-main
merge_as "Merge branch 'feat/$mol_outer'" "feat/$mol_outer"
git checkout -q main
merge_as "Merge pull request #2 from noogram/feat/$mol_outer" local-main
outer=$(git rev-parse HEAD)

# An integration PR over two plain merges.
git checkout -q -b plain-1 main
add_commit plain1 "work one"
git checkout -q -b plain-2 main
add_commit plain2 "work two"
git checkout -q -b feat/issue-3 main
merge_as "hand merge one" plain-1
hand_1=$(git rev-parse HEAD)
merge_as "hand merge two" plain-2
hand_2=$(git rev-parse HEAD)
git checkout -q main
merge_as "Merge pull request #3 from noogram/feat/issue-3" feat/issue-3
issue_pr=$(git rev-parse HEAD)

waived_gate() {
    env -u GITHUB_BASE_REF -u GITHUB_SHA -u GITHUB_EVENT_BEFORE \
        -u COSMON_PROVENANCE_HEAD \
        COSMON_PROVENANCE_SINCE="2020-01-01 00:00:00" \
        bash "$REPO/scripts/check-provenance.sh" 2>&1
}
# Commit the waiver file given on stdin at the tip.
commit_waivers() {
    cat > docs/provenance-waivers.tsv
    git add docs/provenance-waivers.tsv
    git commit -q -m "docs: waivers"
}
# Does the gate's last output ($out) contain this exact text?
says() {
    local r=1
    [[ "$out" == *"$2"* ]] && r=0
    verdict "$1" 0 "$r"
}
same_refusal() {
    local r=1
    [ "$out" = "$refused" ] && [ "$rc" -eq 1 ] && r=0
    verdict "$1" 0 "$r"
}

# Scenario 6 — nothing waived.
out=$(waived_gate) && rc=0 || rc=$?
refused="$out"
verdict "6a. unwaived history fails" 1 "$rc"
says "6b. molecule PR without its fold refused" \
    "FAIL  $nofold  ($mol_nofold)
      pull request from feat/$mol_nofold, but its branch does not
      carry the fold \`Merge branch 'feat/$mol_nofold'\` over a
      provenance-clean history (offending commit: $nofold)"
says "6c. off-trunk base-sync refused" \
    "FAIL  $offtrunk_sync  ($mol_outer)
      subject claims a base-sync from main, but the"
says "6d. molecule PR over that base-sync refused, naming it" \
    "provenance-clean history (offending commit: $offtrunk_sync)"
says "6e. integration PR over a plain merge refused, naming it" \
    "FAIL  $issue_pr  (issue-3)
      integration branch carries a merge that is not
      itself provenance-clean:
      $hand_2"
says "6f. every refusal counted" "waived=0 failed=6"

printf '%s\treason\n' "$nofold" "$offtrunk_sync" "$hand_1" "$hand_2" \
    > docs/provenance-waivers.tsv
out=$(waived_gate) && rc=0 || rc=$?
same_refusal "6g. waiver lines that are not committed do not help"

commit_waivers <<<"# only a comment"
out=$(waived_gate) && rc=0 || rc=$?
same_refusal "6h. comment-only waiver file refuses the same way"

# Scenario 7 — lines that name something else.
commit_waivers <<EOF
$(git rev-parse "$nofold^2")	another commit: the PR's own tip
${nofold:0:12}	abbreviated id
${offtrunk_sync:0:39}	one digit short
$(git rev-parse "$offtrunk_sync^1")	another commit: the first parent
EOF
out=$(waived_gate) && rc=0 || rc=$?
same_refusal "7a. waivers for other ids do not help"

# The incoming side is a merge in scope itself: its line waives it alone.
commit_waivers <<EOF
$(git rev-parse "$offtrunk_sync^2")	the incoming side, not the sync
EOF
out=$(waived_gate) && rc=0 || rc=$?
says "7b. waiving the incoming side does not waive the off-trunk base-sync" \
    "FAIL  $offtrunk_sync  ($mol_outer)"
says "7c. nor the molecule PR over it" "FAIL  $outer  ($mol_outer)"

# Scenario 8 — one of the two hand merges on the same branch.
commit_waivers <<EOF
$hand_2	reason two
EOF
out=$(waived_gate) && rc=0 || rc=$?
verdict "8a. partly waived history still fails" 1 "$rc"
says "8b. integration PR still refused, naming the unwaived merge" \
    "itself provenance-clean:
      $hand_1"

# Scenario 9 — every faulty merge waived, no containing merge listed.
commit_waivers <<EOF
# heading

$nofold	no fold on the branch
$offtrunk_sync	local main was ahead
$hand_1	reason one
$hand_2	reason two
EOF
out=$(waived_gate) && rc=0 || rc=$?
verdict "9a. waived history passes" 0 "$rc"
says "9b. recognised but refused subject is WAIVE, with subject and reason" \
    "WAIVE $nofold
      $nofold_subject
      reason: no fold on the branch"
says "9c. off-trunk base-sync is WAIVE" "WAIVE $offtrunk_sync"
says "9d. molecule PR over a waived merge passes without its own line" \
    "ok    $outer  ($mol_outer)"
says "9e. integration PR over waived merges passes without its own line" \
    "ok    $issue_pr  (issue-3)"
says "9f. waived merges counted apart" "waived=4 failed=0"

echo
echo "provenance-gate-test: passed=$passed failed=$failed"
[ "$failed" -eq 0 ]
