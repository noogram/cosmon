#!/usr/bin/env bash
# check-provenance.sh — CI mirror of the .cosmon/hooks/pre-merge-commit
# hook. Walks every merge commit added in the current scope and rejects
# any whose subject does not match the cosmon provenance pattern.
#
# Scope selection (in order of precedence):
#   1. $1 / $2 explicit revisions:   check-provenance.sh <base> <head>
#   2. GitHub PR env vars:           GITHUB_BASE_REF / GITHUB_SHA
#   3. GitHub push env var:          GITHUB_EVENT_BEFORE..GITHUB_SHA
#   4. Fallback:                     merges on HEAD since GO_LIVE date
#                                    (default 2026-04-19, the day this
#                                    gate was introduced — see ADR-052).
#                                    Override with COSMON_PROVENANCE_SINCE.
#
# Why the CI gate exists:
#   The local hook protects laptops; the CI gate protects the remote.
#   Without it, a force-pushed merge on the server cannot be caught
#   from inside cosmon (ADR-052 §I9 Enforceability — out-of-band).
#
# What it checks:
#   - Subject matches: Merge branch 'feat/<mol_id>' | evolve(<mol_id>)
#                     | done(<mol_id>) | auto-merge(<mol_id>)
#   - Since 2026-09-05 (ADR-052 §D5-quater, external-issue provenance): a merge
#     that lands a local integration branch `feat/issue-<N>` onto main —
#     either GitHub's own "Merge pull request #<N> from <owner>/feat/
#     issue-<N>" or a local "Merge branch 'feat/issue-<N>'" — is accepted
#     iff EVERY merge commit reachable on its second parent since the
#     merge-base with the first parent is itself provenance-clean by
#     this same set of rules, recursively (so a stacked integration
#     branch, "Merge branch 'feat/issue-<M>' into feat/issue-<N>", is
#     walked the same way). This preserves the underlying property: no
#     code reaches main except through a molecule's `cs done`, one level
#     of PR-wrapping removed.
#   - Since 2026-09-09: an integration branch may carry a descriptive
#     suffix, `feat/issue-<N>-<slug>` with `<slug>` in [a-z0-9-]+, in
#     every shape above. One external issue is often answered by several
#     chained pull requests (issue #51 → `feat/issue-51-done`,
#     `-session`, `-status`), and each needs its own branch name while
#     naming the same issue. The slug is decoration only: it is never
#     part of the issue's identity, and the recursive second-parent walk
#     treats a suffixed branch exactly like a bare one. Nothing about the
#     property being preserved changes — a name is not a provenance
#     claim.
#   - Since 2026-09-10: in the PR-wrapped shape the issue number is read
#     from the branch name and NOT compared against the pull-request
#     number. The branch name is what the second-parent walk inspects,
#     so reading it is what anchors the check; the PR number identifies
#     the pull request, never the issue. Requiring them to agree
#     hard-coded "one issue, one PR, opened back to back", which the
#     2026-09-09/10 stack broke in both directions — numbering drift
#     (#55→issue 52, #66→issue 60) and several PRs per issue (#62/#63/
#     #64 all answered issue #51). See ADR-052 §D5-quater.
#   - Since 2026-12-06: a pull request opened from a molecule's own branch,
#     "Merge pull request #<N> from <owner>/feat/<mol_id>", is accepted iff
#     (1) every merge on its second parent since the merge-base is
#     provenance-clean (same walk as feat/issue-<N>) AND (2) that walk
#     contains the fold `Merge branch 'feat/<mol_id>'` for the SAME
#     <mol_id> the branch is named after. The name is the anchor: a
#     molecule-shaped branch with no fold, or carrying another molecule's
#     fold, is refused. Since main takes only pull requests (2026-12-05),
#     this is the shape every `cs done` harvest now arrives in.
#   - Rule for pilots: a pull request to main starts from `feat/issue-<N>`
#     (optionally `-<slug>`) or from `feat/<mol_id>`, never from a branch
#     named by hand (`chore/…`, `docs/…`, `fix/…`). A merge from any other
#     name is refused; the rare genuine exception takes a per-commit line
#     in docs/provenance-waivers.tsv, never a wider pattern.
#   - Since 2026-12-25: a waiver is looked up before any subject form, so
#     it also covers a merge whose subject is recognised but refused (a PR
#     from feat/<mol_id> with no fold, an off-trunk base-sync). A waived
#     merge counts as provenance-clean inside a second-parent walk: the PR
#     that merely contains it needs no line of its own. The line covers
#     that one commit id, never its neighbours.
#   - The base-sync class (below) also accepts `Merge branch 'main' into
#     feat/issue-<N>`, not only `feat/<mol_id>`.
#   - mol_id has a recorded molecule_completed or molecule_collapsed
#     event in .cosmon/state/events.jsonl AT THE TIP COMMIT of the
#     scope — WHEN the ledger is tracked in git at all. We check the
#     tip — not the merge commit itself — because `cs done` writes the
#     completion to the on-disk ledger *before* the merge commit, but
#     the ledger is committed by a *separate* `chore(state): track
#     artifacts ...` commit that lands AFTER the merge commit. So the
#     merge commit's tree never contains its own completion line; only
#     the eventual tip does. The local hook reads the working tree
#     (which is always current); the CI mirror reads the tip blob.
#
# Ledger residence — why the second check is not always available
# (task-20260729-dc53):
#   ADR-055 gives a galaxy a *residence* for its narration. Under the
#   `solo` residence `.cosmon/state/` is tracked, the ledger is in
#   every tree, and both halves of this gate run. Under the `team`
#   (and `remote`) residence `.cosmon/state/` is entirely gitignored —
#   narration lives on the orphan branch `cosmon/state`, or on a
#   server — and no tree of the working branch ever contains the
#   ledger. cosmon-the-repo itself is a `team` residence, so on this
#   repo `git show <tip>:.cosmon/state/events.jsonl` has always
#   resolved to nothing and the ledger half has never once bound.
#
#   That is not a regression to repair by re-enabling the check; it is
#   what ADR-052 §D5 asked for. Read the table there: the *hook* is the
#   gate that refuses "a mol_id with no `cs done` event in the ledger",
#   and it can, because it reads a working tree. The *CI check* is
#   assigned exactly one refusal — "merges into main that lack the
#   `(<mol_id>)` provenance line in the merge commit". Subject shape.
#   The ledger half here is a bonus that fires under `solo`, never a
#   mandate.
#
#   What this script owes the reader is therefore honesty, not a
#   restored check. Two rules follow:
#     - Ledger untracked at the tip (`git ls-tree .cosmon/state` empty)
#       ⇒ expected under team/remote residence. Say so ONCE, up front,
#       and label every verdict `shape` so no summary line can be
#       misread as "N merges were ledger-verified".
#     - Ledger tracked but absent/unreadable ⇒ NOT expected. Something
#       removed the ledger from a residence that keeps it under git.
#       That is a hard FAIL, where it used to be a silent `skip`.
#
# Bypass: COSMON_SKIP_PROVENANCE=1  (logged, returns 0 immediately).
#
# References: docs/adr/052-one-ledger-one-writer-one-witness.md §I9, §D5.

set -euo pipefail

if [ "${COSMON_SKIP_PROVENANCE:-}" = "1" ]; then
    echo "check-provenance: bypassed via COSMON_SKIP_PROVENANCE=1" >&2
    exit 0
fi

# Resolve base..head range.
if [ "$#" -ge 2 ]; then
    base="$1"
    head="$2"
elif [ -n "${GITHUB_BASE_REF:-}" ] && [ -n "${COSMON_PROVENANCE_HEAD:-}${GITHUB_SHA:-}" ]; then
    # Fetch the base only as deep as the clone already is: `--depth` on a
    # full clone turns it shallow, and every later walk of this checkout
    # (the self-tests replay history since 2020) silently stops at the cut.
    if [ "$(git rev-parse --is-shallow-repository 2>/dev/null)" = "true" ]; then
        git fetch --no-tags --depth=200 origin "$GITHUB_BASE_REF" 2>/dev/null || true
    else
        git fetch --no-tags origin "$GITHUB_BASE_REF" 2>/dev/null || true
    fi
    base="origin/$GITHUB_BASE_REF"
    # On pull_request events GITHUB_SHA is the synthetic test-merge commit
    # GitHub fabricates for the PR ("Merge <head> into <base>"). Cosmon did
    # not write it, its subject can never match, and judging it would block
    # every external PR (PR #42). The workflow exports the PR's real HEAD as
    # COSMON_PROVENANCE_HEAD; prefer it so the gate walks the commits the
    # contributor actually wrote.
    head="${COSMON_PROVENANCE_HEAD:-$GITHUB_SHA}"
elif [ -n "${GITHUB_EVENT_BEFORE:-}" ] && [ -n "${GITHUB_SHA:-}" ] \
        && [ "${GITHUB_EVENT_BEFORE:-}" != "0000000000000000000000000000000000000000" ]; then
    base="$GITHUB_EVENT_BEFORE"
    head="$GITHUB_SHA"
else
    # Fallback — scan merges on HEAD since the gate's go-live date so we
    # do not retroactively flag the historical c1cb-class merges that
    # motivated this gate's existence in the first place.
    base=""
    head="HEAD"
fi

# Default: since the day this gate landed. Force midnight so git's
# --since does not interpret the bare date as "today's wall-clock time"
# and silently skip same-day commits.
since="${COSMON_PROVENANCE_SINCE:-2026-04-19 00:00:00}"

if [ -n "$base" ]; then
    range="$base..$head"
    merges=$(git log --merges --format='%H' "$range" 2>/dev/null || true)
else
    merges=$(git log --merges --format='%H' --since="$since" "$head" 2>/dev/null || true)
fi

if [ -z "$merges" ]; then
    echo "check-provenance: no merge commits in scope — nothing to check"
    exit 0
fi

MOL_ID_RE='([a-z]+-[0-9]{8}-[a-f0-9]+)'
PATTERNS=(
    "^Merge branch [\"']feat/${MOL_ID_RE}[\"']"
    "^evolve\(${MOL_ID_RE}\)"
    "^done\(${MOL_ID_RE}\)"
    "^auto-merge\(${MOL_ID_RE}\)"
)

# Base-sync: `git merge main` run INSIDE a molecule's worktree, before
# `cs done`, so the fold does not have to resolve a pile of conflicts
# against a trunk that moved underneath it. Git writes the subject
# itself, hence the fixed shape.
#
# Why this is a separate class, and why accepting it does not weaken
# the gate:
#
#   - It is interior to a tracked molecule. The commit that actually
#     lands the work on main is the molecule's own fold merge
#     (`Merge branch 'feat/<mol_id>'`), which goes through the full
#     check above, ledger included. The base-sync is an ancestor of
#     that fold, not an independent entry point.
#
#   - It contributes NOTHING new. Its incoming side is a commit that
#     already sits on the trunk's first-parent chain, so every line it
#     carries was gated when it landed there. We verify that
#     structurally, per commit (see trunk_has below) — the subject
#     string alone is never taken as proof. A merge that *claims* to be
#     a base-sync but whose second parent is off-trunk is still FAIL.
#
#   - The ledger check is deliberately not applied here. At base-sync
#     time the molecule is by construction still running, so it has no
#     completion event; demanding one would make the practice
#     impossible rather than safe. The completion is demanded of the
#     fold merge, which is where it belongs.
BASE_SYNC_RE="^Merge branch [\"']main[\"'] into feat/${MOL_ID_RE}\$"

# Durable base-sync marker (delib-20260720-cff4, Phase 1). `cs sync` stamps
# an explicit `Base-Sync: <base>..<branch>` trailer on the merge it creates,
# so recognition no longer depends solely on the subject direction heuristic
# — a string git writes and nobody signs. The trailer is a superset signal:
# a merge is treated as a base-sync candidate if EITHER its subject matches
# BASE_SYNC_RE OR it carries a Base-Sync trailer whose branch names a
# molecule. Either way the SAME structural safety check applies (incoming
# side must sit on the trunk's first-parent chain), so this only hardens
# recognition, it never relaxes the gate.
BASE_SYNC_TRAILER_RE="^Base-Sync:[[:space:]]*[^[:space:]]+\.\.feat/${MOL_ID_RE}[[:space:]]*\$"

# Shared integration-branch name fragment: the issue number, optionally
# followed by a descriptive slug (ADR-052 §D5-quater, 2026-09-09). Two
# capture groups per use — the `<N>` every rule keys on, and the slug,
# which is captured only so it can be ignored. Callers that read
# BASH_REMATCH must count both.
ISSUE_N_RE='([0-9]+)(-[a-z0-9-]+)?'

# Base-sync targeting an external-issue integration branch instead of a
# molecule branch (ADR-052 §D5-quater, 2026-09-05): `git merge main` run inside
# `feat/issue-<N>` while the issue is still being worked. Same structural
# check as BASE_SYNC_RE — the trailer path is unchanged, since `cs sync`
# only ever stamps a molecule branch name in its trailer.
BASE_SYNC_ISSUE_RE="^Merge branch [\"']main[\"'] into feat/issue-${ISSUE_N_RE}\$"

# Integration-branch → main merge shapes (ADR-052 §D5-quater, 2026-09-05).
# Work on an external GitHub issue lands on a local integration branch
# `feat/issue-<N>` (molecules tackle with `--base feat/issue-<N>`, `cs
# done` merges into it) and reaches main through a pull request. GitHub
# writes the merge-commit subject itself. The PR number is captured
# because it is part of the subject's shape, and then ignored: the issue
# number this gate keys on is the one in the BRANCH name, which is also
# the name the second-parent walk below inspects. Reading it there is
# what anchors the check — comparing it to the PR number adds no
# anchoring and only asserts that a repository never renumbers and never
# splits one issue across pull requests, which is not the property §I9
# protects (2026-09-10).
PR_MERGE_RE="^Merge pull request #([0-9]+) from [^/[:space:]]+/feat/issue-${ISSUE_N_RE}\$"

# A pull request opened from a molecule's own branch (2026-12-06). The
# captured mol_id is the branch name and is the anchor: it must equal the
# mol_id of a `Merge branch 'feat/<mol_id>'` fold on the second parent (see
# verify_molecule_pr_clean). Disjoint from PR_MERGE_RE: a mol_id has an
# 8-digit date field, `issue-<N>` does not.
PR_MOL_MERGE_RE="^Merge pull request #([0-9]+) from [^/[:space:]]+/feat/${MOL_ID_RE}\$"

# The same landing without GitHub's wrapper — a local
# `git merge --no-ff feat/issue-<N>` straight onto main.
LOCAL_INTEGRATION_MERGE_RE="^Merge branch [\"']feat/issue-${ISSUE_N_RE}[\"']\$"

# Stacked integration branches: issue N's branch pulls in issue M's
# branch before M's own PR has merged. Recognised the same way, checked
# by the same recursive rule.
STACKED_INTEGRATION_RE="^Merge branch [\"']feat/issue-${ISSUE_N_RE}[\"'] into feat/issue-${ISSUE_N_RE}\$"

# Does $1 (a commit subject) name an integration-branch landing? Echoes
# the issue number and returns 0 if so, returns 1 otherwise. For a
# PR-shaped subject the number echoed is the branch's, never the pull
# request's — see PR_MERGE_RE above.
integration_target_n() {
    local subject="$1"
    if [[ "$subject" =~ $PR_MERGE_RE ]]; then
        # Group 1 is the PR number (matched, deliberately unused);
        # group 2 is the branch's issue number, group 3 its optional slug.
        printf '%s' "${BASH_REMATCH[2]}"
        return 0
    fi
    if [[ "$subject" =~ $LOCAL_INTEGRATION_MERGE_RE ]]; then
        printf '%s' "${BASH_REMATCH[1]}"
        return 0
    fi
    if [[ "$subject" =~ $STACKED_INTEGRATION_RE ]]; then
        # Two capture groups per branch name: 1/2 are the source's <N> and
        # slug, 3/4 the target's. The landing target is the branch merged
        # INTO, so the issue number of interest is group 3.
        printf '%s' "${BASH_REMATCH[3]}"
        return 0
    fi
    return 1
}

# First-parent trunk commits, used to prove a base-sync's incoming side
# is already-gated trunk material. Built lazily on first use, from the
# scope head AND the scope base: in a PR scope the head is the feature
# branch (whose first-parent chain follows the branch, not the trunk),
# so the trunk chain has to come from the base ref.
trunk_fp=""
trunk_has() {
    if [ -z "$trunk_fp" ]; then
        trunk_fp="$TMPDIR_PROV/trunk-fp"
        {
            git rev-list --first-parent "$head" 2>/dev/null || true
            [ -n "$base" ] && (git rev-list --first-parent "$base" 2>/dev/null || true)
        } > "$trunk_fp"
    fi
    grep -qx "$1" "$trunk_fp"
}

# Is commit $1 waived, and why? Prints the written reason and returns 0 if
# docs/provenance-waivers.tsv has a line for exactly this full commit id,
# returns 1 otherwise. $waivers is filled once, below, from the scope tip.
# `""` forces a string comparison: awk would compare two ids that both look
# like numbers by value.
waiver_reason() {
    local reason
    reason=$(awk -F'\t' -v c="$1" '$1"" == c {print $2; exit}' "$waivers")
    [ -n "$reason" ] || return 1
    printf '%s\n' "$reason"
}

# Is a single merge commit provenance-clean: waived, or acceptable on its
# subject/trailer alone (never the ledger — the recursive walk below is
# what the mission's "existing patterns" refers to, and demanding a
# completion event of every commit an integration branch has ever
# contained would forbid syncing against an in-flight molecule).
# Recurses into nested integration-branch shapes (a stacked branch).
# On success: prints nothing, returns 0. On failure: prints the single
# offending commit sha (which may be several levels down), returns 1.
# Shared between the top-level scope loop (base-sync + molecule-merge
# shapes are checked there directly) and verify_integration_clean below,
# so the two can never disagree about what "clean" means.
is_clean_merge() {
    local commit="$1" subject re p2 trailer_line n out
    if waiver_reason "$commit" >/dev/null; then
        return 0
    fi
    subject=$(git log -1 --format='%s' "$commit")

    for re in "${PATTERNS[@]}"; do
        if [[ "$subject" =~ $re ]]; then
            return 0
        fi
    done

    if [[ "$subject" =~ $BASE_SYNC_RE ]] || [[ "$subject" =~ $BASE_SYNC_ISSUE_RE ]]; then
        p2=$(git rev-parse --verify "$commit^2" 2>/dev/null || true)
        if [ -n "$p2" ] && trunk_has "$p2"; then
            return 0
        fi
        printf '%s\n' "$commit"
        return 1
    fi

    trailer_line=$(git log -1 --format='%(trailers:key=Base-Sync,valueonly)' "$commit" \
        | head -n 1)
    [ -n "$trailer_line" ] && trailer_line="Base-Sync: $trailer_line"
    if [ -n "$trailer_line" ] && [[ "$trailer_line" =~ $BASE_SYNC_TRAILER_RE ]]; then
        p2=$(git rev-parse --verify "$commit^2" 2>/dev/null || true)
        if [ -n "$p2" ] && trunk_has "$p2"; then
            return 0
        fi
        printf '%s\n' "$commit"
        return 1
    fi

    if n=$(integration_target_n "$subject"); then
        if out=$(verify_integration_clean "$commit"); then
            return 0
        fi
        printf '%s\n' "$out"
        return 1
    fi

    printf '%s\n' "$commit"
    return 1
}

# Is $1, an integration-branch-landing merge commit, made entirely of
# provenance-clean merges? Walks every merge reachable on its second
# parent since the merge-base with its first parent — i.e. everything
# the integration branch added that main did not already have — and
# checks each with is_clean_merge (recursively, for a stacked branch).
# Prints the offending commit and returns 1 on the first failure;
# prints nothing and returns 0 if every inner merge is clean.
verify_integration_clean() {
    local commit="$1" p1 p2 mb inner out
    p1=$(git rev-parse --verify "$commit^1" 2>/dev/null || true)
    p2=$(git rev-parse --verify "$commit^2" 2>/dev/null || true)
    if [ -z "$p1" ] || [ -z "$p2" ]; then
        printf '%s\n' "$commit"
        return 1
    fi
    mb=$(git merge-base "$p1" "$p2" 2>/dev/null || true)
    if [ -z "$mb" ]; then
        printf '%s\n' "$commit"
        return 1
    fi
    while IFS= read -r inner; do
        [ -n "$inner" ] || continue
        if ! out=$(is_clean_merge "$inner"); then
            printf '%s\n' "$out"
            return 1
        fi
    done < <(git rev-list --merges "$mb..$p2" 2>/dev/null || true)
    return 0
}

# Is $1, a molecule-branch PR landing for molecule $2, anchored? Everything
# the branch added must be provenance-clean (verify_integration_clean), and
# it must contain the fold of THIS molecule. Prints the offending commit
# (or the landing itself when no fold is found) and returns 1 on failure.
verify_molecule_pr_clean() {
    local commit="$1" mol="$2" p1 p2 mb inner out
    if ! out=$(verify_integration_clean "$commit"); then
        printf '%s\n' "$out"
        return 1
    fi
    p1=$(git rev-parse --verify "$commit^1" 2>/dev/null || true)
    p2=$(git rev-parse --verify "$commit^2" 2>/dev/null || true)
    mb=$(git merge-base "$p1" "$p2" 2>/dev/null || true)
    while IFS= read -r inner; do
        [ -n "$inner" ] || continue
        if [[ "$(git log -1 --format='%s' "$inner")" =~ ^Merge\ branch\ [\"\']feat/${mol}[\"\']$ ]]; then
            return 0
        fi
    done < <(git rev-list --merges "$mb..$p2" 2>/dev/null || true)
    printf '%s\n' "$commit"
    return 1
}

TMPDIR_PROV="$(mktemp -d -t cosmon-provenance-XXXXXX)"
trap 'rm -rf "$TMPDIR_PROV"' EXIT

# Read the waivers ONCE, from the scope tip's tree rather than the working
# checkout, so the verdict is a property of the commit under test. The file
# is optional: `|| true` leaves an empty list instead of letting `set -e`
# abort the gate — a gate that dies is not a gate that refuses, and the
# summary line would never print.
waivers="$TMPDIR_PROV/waivers"
git show "$head:docs/provenance-waivers.tsv" > "$waivers" 2>/dev/null || true

# Read the ledger ONCE from the scope tip (see header comment for why
# the merge commit's own tree is the wrong place to look).
ledger=$(git show "$head:.cosmon/state/events.jsonl" 2>/dev/null || true)

# Residence probe — the oracle ADR-055 itself names in its verification
# table: "`git ls-files .cosmon/state/` returns 0 paths on the current
# branch" IS the definition of the team/remote residence. We ask the same
# question of the scope tip's tree rather than the index, so the answer is
# a property of the commit under test and not of whoever's checkout we run
# in. Empty ⇒ the ledger is absent BY DESIGN; non-empty ⇒ this residence
# keeps its narration under git and a missing ledger is a real defect.
state_tracked=$(git ls-tree -r --name-only "$head" -- .cosmon/state 2>/dev/null | head -n 1)

if [ -n "$ledger" ]; then
    ledger_mode="present"
elif [ -z "$state_tracked" ]; then
    ledger_mode="absent-by-residence"
    echo "check-provenance: NOTE — .cosmon/state/ is untracked at the scope tip."
    echo "  This galaxy keeps its narration off the working branch (ADR-055"
    echo "  team/remote residence), so no tree here can carry events.jsonl and"
    echo "  the ADR-052 §I9 ledger half of this gate CANNOT run. What runs below"
    echo "  is the subject-shape check — which is precisely the refusal §D5"
    echo "  assigns to CI. The ledger half is enforced by"
    echo "  .cosmon/hooks/pre-merge-commit, which reads the working tree."
    echo "  Do not cite a green run of this gate as evidence that a merge's"
    echo "  molecule reached a terminal state."
    echo
else
    ledger_mode="missing"
    echo "check-provenance: .cosmon/state/ IS tracked at the scope tip" >&2
    echo "  ($state_tracked, …) but .cosmon/state/events.jsonl is absent or" >&2
    echo "  unreadable there. Under a residence that keeps narration under" >&2
    echo "  git, that is a removed ledger, not an expected absence." >&2
    echo
fi

failed=0
checked=0
ledger_verified=0
shape_only=0
waived=0
while IFS= read -r commit; do
    [ -n "$commit" ] || continue
    checked=$((checked + 1))

    subject=$(git log -1 --format='%s' "$commit")

    # An explicit, per-commit, reasoned waiver — asked before any subject
    # form, because a recognised form can be refused too.
    if waiver=$(waiver_reason "$commit"); then
        waived=$((waived + 1))
        echo "WAIVE $commit"
        echo "      $subject"
        echo "      reason: $waiver"
        continue
    fi

    # Base-sync class — checked before the general patterns because it
    # carries its own, structural, evidence requirement. Recognised via the
    # subject direction heuristic OR the durable `Base-Sync:` trailer stamped
    # by `cs sync` (delib-20260720-cff4). The trailer widens recognition; the
    # structural check below is identical for both, so it cannot weaken the
    # gate.
    base_sync_mol=""
    if [[ "$subject" =~ $BASE_SYNC_RE ]] || [[ "$subject" =~ $BASE_SYNC_ISSUE_RE ]]; then
        base_sync_mol="${BASH_REMATCH[1]}"
    else
        trailer_line=$(git log -1 --format='%(trailers:key=Base-Sync,valueonly)' "$commit" \
            | head -n 1)
        # Reconstruct the full trailer line for the regex (valueonly drops the key).
        [ -n "$trailer_line" ] && trailer_line="Base-Sync: $trailer_line"
        if [ -n "$trailer_line" ] && [[ "$trailer_line" =~ $BASE_SYNC_TRAILER_RE ]]; then
            base_sync_mol="${BASH_REMATCH[1]}"
        fi
    fi
    if [ -n "$base_sync_mol" ]; then
        mol_id="$base_sync_mol"
        p2=$(git rev-parse --verify "$commit^2" 2>/dev/null || true)
        if [ -n "$p2" ] && trunk_has "$p2"; then
            # Structurally verified, deliberately not ledger-verified
            # (see the BASE_SYNC_RE comment): counted with the shape-only
            # verdicts so the summary never overstates ledger coverage.
            shape_only=$((shape_only + 1))
            echo "ok    $commit  ($mol_id)  base-sync from trunk"
        else
            echo "FAIL  $commit  ($mol_id)"
            echo "      subject claims a base-sync from main, but the"
            echo "      incoming side is not on the trunk's first-parent"
            echo "      chain — this merge carries ungated material"
            echo "      $subject"
            failed=$((failed + 1))
        fi
        continue
    fi

    # Integration-branch landing: GitHub's PR merge, a local branch
    # merge of the same shape, or a stacked integration branch. Accepted
    # iff every merge it carries beyond main's own history is itself
    # provenance-clean (is_clean_merge, recursively) — see the header
    # comment and ADR-052 §D5-quater. No ledger check applies here: there is no
    # single mol_id to look up, and each inner molecule merge either
    # already went through its own ledger check when scanned directly,
    # or is a base-sync/nested-integration shape that never carries one.
    if [[ "$subject" =~ $PR_MOL_MERGE_RE ]]; then
        mol_id="${BASH_REMATCH[2]}"
        if out=$(verify_molecule_pr_clean "$commit" "$mol_id"); then
            shape_only=$((shape_only + 1))
            echo "ok    $commit  ($mol_id)  molecule-branch PR, carries its own fold"
        else
            echo "FAIL  $commit  ($mol_id)"
            echo "      pull request from feat/$mol_id, but its branch does not"
            echo "      carry the fold \`Merge branch 'feat/$mol_id'\` over a"
            echo "      provenance-clean history (offending commit: $out)"
            failed=$((failed + 1))
        fi
        continue
    fi

    integration_n=""
    if n=$(integration_target_n "$subject"); then
        integration_n="$n"
    fi
    if [ -n "$integration_n" ]; then
        if out=$(verify_integration_clean "$commit"); then
            shape_only=$((shape_only + 1))
            echo "ok    $commit  (issue-$integration_n)  integration branch, provenance-clean"
        else
            echo "FAIL  $commit  (issue-$integration_n)"
            echo "      integration branch carries a merge that is not"
            echo "      itself provenance-clean:"
            echo "      $out"
            failed=$((failed + 1))
        fi
        continue
    fi

    mol_id=""
    for re in "${PATTERNS[@]}"; do
        if [[ "$subject" =~ $re ]]; then
            mol_id="${BASH_REMATCH[1]}"
            break
        fi
    done

    if [ -z "$mol_id" ]; then
        echo "FAIL  $commit"
        echo "      subject does not match cosmon provenance pattern:"
        echo "      $subject"
        echo "      (a merge genuinely outside the discipline takes a line in"
        echo "      docs/provenance-waivers.tsv with a written reason, not a"
        echo "      widened pattern and not COSMON_SKIP_PROVENANCE=1)"
        failed=$((failed + 1))
        continue
    fi

    # No ledger to consult. Which of the two absences is it?
    if [ "$ledger_mode" = "absent-by-residence" ]; then
        # Expected. The subject-shape refusal — the one §D5 assigns to CI —
        # has already passed above. Say `shape`, never `skip`: the commit
        # WAS checked, against everything this surface can check.
        shape_only=$((shape_only + 1))
        echo "shape $commit  ($mol_id)  subject ok; ledger off-branch (ADR-055)"
        continue
    elif [ "$ledger_mode" = "missing" ]; then
        echo "FAIL  $commit  ($mol_id)"
        echo "      .cosmon/state/ is tracked at the scope tip but the"
        echo "      ledger is not there — it cannot be consulted, so this"
        echo "      merge's completion cannot be proven (ADR-052 §I9)"
        failed=$((failed + 1))
        continue
    fi

    # Accept any of:
    #   - molecule_completed / molecule_collapsed (the I9 invariant proper)
    #   - merge_dispatched (proves `cs done` was the merge caller — cs
    #     done refuses non-terminal molecules without --force, so this
    #     is a strong proxy for "the state machine signed off on the
    #     transition"; the c1cb-class pilot-inline merges have neither)
    # NOTE: do NOT `exit` early from awk under `set -o pipefail` — the
    # upstream printf would die from SIGPIPE (rc 141) and the whole
    # pipeline would return the SIGPIPE code, masking the actual match.
    # Instead, scan the full ledger and report at END.
    rc=0
    awk -v id="$mol_id" '
        ((index($0, "\"molecule_id\":\"" id "\"") > 0) \
            || (index($0, "\"molecule\":\"" id "\"") > 0)) \
            && (index($0, "\"kind\":\"molecule_completed\"") > 0 \
             || index($0, "\"type\":\"molecule_completed\"") > 0 \
             || index($0, "\"kind\":\"molecule_collapsed\"") > 0 \
             || index($0, "\"type\":\"molecule_collapsed\"") > 0 \
             || index($0, "\"type\":\"merge_dispatched\"") > 0) {
            found = 1
        }
        END { exit found ? 0 : 1 }
    ' <<< "$ledger" || rc=$?
    if [ "$rc" -ne 0 ]; then
        echo "FAIL  $commit  ($mol_id)"
        echo "      no molecule_completed / molecule_collapsed in the"
        echo "      ledger at this commit — c1cb pathology (ADR-052 §I9)"
        failed=$((failed + 1))
        continue
    fi

    ledger_verified=$((ledger_verified + 1))
    echo "ok    $commit  ($mol_id)"
done <<< "$merges"

# Report the two coverages separately. A bare `checked=94 failed=0` reads
# as "94 merges were validated against the ledger", which on a team
# residence is false for all 94 of them.
echo
echo "check-provenance: checked=$checked ledger_verified=$ledger_verified" \
     "shape_only=$shape_only waived=$waived failed=$failed"
if [ "$ledger_verified" -eq 0 ] && [ "$checked" -gt 0 ]; then
    echo "check-provenance: ZERO merges were ledger-verified on this surface." \
         "The ADR-052 §I9 ledger invariant is enforced elsewhere" \
         "(.cosmon/hooks/pre-merge-commit), not here."
fi

if [ "$failed" -ne 0 ]; then
    cat >&2 <<EOF

Provenance gate FAILED. ADR-052 §I9: every merge commit must trace
back to a tracked molecule with a recorded completion in the ledger.

If a failing merge is genuinely outside the cosmon discipline (emergency
hotfix, external rebase), set COSMON_SKIP_PROVENANCE=1 in the workflow
or amend the merge commit to use the documented subject form.

Reference: docs/adr/052-one-ledger-one-writer-one-witness.md §I9, §D5.
EOF
    exit 1
fi
