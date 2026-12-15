#!/usr/bin/env bash
# yantrik-mind SELF-BUILD — the companion improves its own code.
#
# Clone the repo → let Claude Code (on the Max-plan subscription) implement a goal → enforce the
# bounds → open a DRAFT PR as `yantrikdb` for review/merge. Run on CT173 as the `yantrikmind` user
# (non-root, so Claude can use its full tools incl. cargo to self-verify).
#
# BOUNDS (the safety contract):
#   1. HARM-GATE CARVE-OUT — never modifies crates/mind-governance/** (the one inviolable wall stays
#      human-only). If Claude touches it, the run ABORTS with no PR.
#   2. COMPILE-GATE — if any .rs changed, `cargo build` must pass; a red build never opens a PR.
#   3. DRAFT PR only (fork-less: branch on origin, as collaborator yantrikdb). the owner/maintainer
#      merges. (Graduating to auto-merge-on-green is a later, deliberate step.)
#   4. KILL-SWITCH — `touch /var/lib/yantrik-mind/SELF_IMPROVE_OFF` halts it.
#   5. One branch + one PR per run.
#
# Usage:  self_improve.sh "<concrete improvement goal>"
set -euo pipefail

GOAL="${1:?usage: self_improve.sh '<improvement goal>'}"
KILL=/var/lib/yantrik-mind/SELF_IMPROVE_OFF
EVLOG=/var/lib/yantrik-mind/evolution.log   # outcome ledger — read by `ym evolution`
# HANDOFF: leave a note for the NEXT tick on EVERY exit path, especially the failures. The goal
# generator sees only `git log` (merged commits), so an abort or a draft is invisible to it and gets
# re-proposed forever — six identical GOAL-REJECTED ticks actually happened. Fail-soft by design:
# a handoff hiccup must never change the outcome of a build.
handoff() { # $1 = OUTCOME, $2 = note
  curl -s -m 15 -H "Authorization: Bearer $(cat /var/lib/yantrik-mind/console.token 2>/dev/null)"     -X POST "http://127.0.0.1:${YM_CONTROL_PORT:-8077}/cli"     -d "handoff_write $1|${GOAL}|$2" >/dev/null 2>&1 || true
}
[ -f "$KILL" ] && { echo "kill-switch present ($KILL) — self-build disabled"; exit 0; }

# Auth is BUILDER-SCOPED: a working Codex or Qwen lane must not be disabled by an unrelated stale
# Claude token. The push credential is common to every lane. (root:600 env.)
set -a; . /etc/yantrik-mind.env 2>/dev/null || true; set +a
: "${YANTRIKDB_ACC_GIT_TOKEN:?need YANTRIKDB_ACC_GIT_TOKEN}"
CODEX_AUTH_HOME="${CODEX_HOME:-${HOME:-/root}/.codex}"
case "${YM_BUILDER:-claude}" in
  qwen) : "${QWEN_API_KEY:?qwen builder selected but QWEN_API_KEY is unset}" ;;
  codex)
    [ -f "$CODEX_AUTH_HOME/auth.json" ] || [ -f /root/.codex/auth.json ] || {
      echo "codex builder selected but no Codex auth.json is available" >&2
      exit 1
    }
    ;;
  claude) : "${CLAUDE_CODE_OAUTH_TOKEN:?need CLAUDE_CODE_OAUTH_TOKEN}" ;;
  *) echo "unsupported YM_BUILDER: ${YM_BUILDER}" >&2; exit 1 ;;
esac
# Force real Claude (drop any MiniMax override that may be in the env).
unset ANTHROPIC_BASE_URL ANTHROPIC_AUTH_TOKEN ANTHROPIC_MODEL ANTHROPIC_API_KEY

# Clone as a SIBLING of the path-dep repos (../yantrikdb, ../yantrik-companion live under /root/codes)
# so the relative path deps resolve and the compile-gate can actually build. Claude's config goes in a
# SEPARATE HOME so its dotfiles never pollute the git tree. Reuse the warm release target + registry.
WORK="$(mktemp -d /root/codes/ymbuild.XXXXXX)"          # the repo clone (sibling of the path deps)
CFGHOME="$(mktemp -d /opt/yantrik-mind/ymhome.XXXXXX)"  # Claude config, outside the git tree
trap 'rm -rf "$WORK" "$CFGHOME"' EXIT
export HOME="$CFGHOME"
export CODEX_HOME="$CODEX_AUTH_HOME"                    # isolated HOME must not move the auth path we preflighted
export CARGO_HOME=/root/.cargo                          # warm crates registry (avoid re-download)
export RUSTUP_HOME=/root/.rustup                        # keep rustup's default toolchain (HOME moved)
# cron runs with a minimal PATH; claude lives in /usr/local/bin, cargo in /root/.cargo/bin.
export PATH="/usr/local/bin:/root/.cargo/bin:$PATH"
export CARGO_TARGET_DIR=/root/codes/yantrik-mind/target # warm release target -> fast compile-gate

echo "==> clone (sibling of path-dep repos)"
git clone -q https://github.com/yantrikos/yantrik-mind.git "$WORK"
cd "$WORK"
git config user.name "yantrikdb"
git config user.email "yantrikdb@gmail.com"
BR="self/$(date +%s)"
git checkout -q -b "$BR"

echo "==> Claude Code (subscription) implementing: $GOAL"
# Cargo-scoped Bash so the builder can SELF-VERIFY (write a test, run it, prove green) — this is what
# lets good changes clear the auto-merge test-gate instead of piling up as drafts. Only cargo
# build/test/check are allowed; any other shell command is denied by the tool allowlist.
BUILDER_PROMPT="You are improving the yantrik-mind codebase (you are the companion improving your own code). GOAL: $GOAL

EXISTENCE CHECK FIRST — this is not optional. Before writing anything, SEARCH the codebase for the key identifiers and concepts in this goal (Read/grep the relevant crates). If the capability ALREADY EXISTS, make NO changes at all and reply with exactly: ALREADY-EXISTS: <file:line where it lives>. This loop has re-proposed already-built work repeatedly — it once merged the same belief-normalisation change twice and proposed it a third time, and proposed an UncertaintyReason enum that was already implemented and already wired into the grounding prompt. Rebuilding what exists wastes the run and churns the codebase. If it partially exists, EXTEND it rather than adding a parallel implementation.

Rules: make a focused, minimal, idiomatic change. Do NOT modify anything under crates/mind-governance (the harm-gate is off-limits). Do NOT modify anything under crates/mind-evals (you cannot edit the judge you must pass). If you change Rust, keep it compiling. ADD a #[test] covering your change and RUN it (cargo build / cargo test / cargo check) — verify green before you finish. Do not touch secrets or CI auth."
# BUILDER FLEET: YM_BUILDER selects the agent. codex = OpenAI Codex CLI (utilizes the ChatGPT Plus
# quota, self-refreshing auth in ~/.codex); default = Claude Code (Max). Both edit files + run cargo,
# then the SAME gates below (compile + eval-custody + test-presence + behavioral suite + small-diff)
# decide auto-merge vs draft — the builder identity doesn't change what's allowed to merge.
BUILD_RC=0
if [ "${YM_BUILDER:-claude}" = "qwen" ]; then
  # QWEN BUILDER: Claude Code driving QwenCloud over its Anthropic-compatible endpoint. Same CLI,
  # same tool allowlist, same gates below - only the model behind it changes, which is what makes
  # this a fair comparison rather than a different pipeline. qwen3.8-max scored 6/6 on brain_bench
  # (our own tool-selection workload) vs 4-5/6 for every local pool member, so it is the strongest
  # candidate to actually drive a build.
  echo "==> builder: Claude Code -> QwenCloud (${YM_QWEN_MODEL:-qwen3.8-max})"
  export ANTHROPIC_BASE_URL="https://token-plan.ap-southeast-1.maas.aliyuncs.com/apps/anthropic"
  export ANTHROPIC_AUTH_TOKEN="$QWEN_API_KEY"
  export ANTHROPIC_MODEL="${YM_QWEN_MODEL:-qwen3.8-max}"
  set +e
  BUILD_JSON="$(timeout 1500 claude -p "$BUILDER_PROMPT"     --permission-mode acceptEdits --allowedTools "Write Edit Read Bash(cargo build:*) Bash(cargo test:*) Bash(cargo check:*)" --output-format json 2>&1)"
  BUILD_RC=$?
  set -e
  # Recover the prose for the gates (ALREADY-EXISTS detection) and RECORD THE SPEND.
  # Both delegate to real scripts on the box: inline python inside a shell inside ssh does not
  # survive the quoting - the first attempt died silently behind `2>/dev/null || true`, leaving no
  # ledger and no error, which is exactly the invisible-failure shape the ledger exists to end.
  BUILD_OUT="$(printf '%s' "$BUILD_JSON" | ym-json-result 2>/dev/null || printf '%s' "$BUILD_JSON" | tail -25)"
  printf '%s' "$BUILD_JSON" | ym-record-spend || echo "==> build spend UNMEASURED (recorder failed)"
  echo "$BUILD_OUT"
elif [ "${YM_BUILDER:-claude}" = "codex" ]; then
  echo "==> builder: OpenAI Codex CLI (codex exec)"
  set +e
  BUILD_OUT="$(timeout 1500 codex exec --skip-git-repo-check --sandbox danger-full-access "$BUILDER_PROMPT" </dev/null 2>&1 | tail -25)"
  BUILD_RC=$?
  set -e
  echo "$BUILD_OUT"
else
  echo "==> builder: Claude Code"
  set +e
  BUILD_OUT="$(timeout 1500 claude -p "$BUILDER_PROMPT" \
    --permission-mode acceptEdits --allowedTools "Write Edit Read Bash(cargo build:*) Bash(cargo test:*) Bash(cargo check:*)" --output-format text 2>&1 | tail -25)"
  BUILD_RC=$?
  set -e
  echo "$BUILD_OUT"
fi

BUILD_OUT="${BUILD_OUT:-}"
if [ "$BUILD_RC" -ne 0 ]; then
  echo "ABORT-BUILDER: builder process failed (exit $BUILD_RC) — partial edits discarded, no PR"
  echo "$(date -u +%FT%TZ) | build | ABORT-BUILDER | $GOAL" >> "$EVLOG"
  handoff ABORT-BUILDER "The selected builder exited $BUILD_RC before completing. No partial diff was staged or proposed; retry after checking its auth, quota, and runtime health."
  exit 1
fi
echo "==> enforce bounds"
git add -A   # stage everything incl. NEW files (git diff alone ignores untracked)
if git diff --cached --quiet; then
  # ALREADY-EXISTS is a SUCCESSFUL outcome, not a dud run: the builder checked and correctly declined
  # to rebuild. Record it distinctly so the next tick learns the capability is present rather than
  # seeing an ambiguous "no changes" and trying again.
  if printf '%s' "$BUILD_OUT" | grep -q "ALREADY-EXISTS"; then
    WHERE="$(printf '%s' "$BUILD_OUT" | grep -m1 -oE 'ALREADY-EXISTS:.*' | cut -c1-160)"
    echo "==> builder reports the capability already exists: $WHERE"
    echo "$(date -u +%FT%TZ) | build | ALREADY-EXISTS | $GOAL" >> "$EVLOG"
    handoff ALREADY-EXISTS "This capability is ALREADY IMPLEMENTED ($WHERE). Do not propose it again - extend or fix it instead."
    exit 0
  fi
  echo "no changes produced — nothing to PR"
  echo "$(date -u +%FT%TZ) | build | NO-CHANGE | $GOAL" >> "$EVLOG"
  handoff NO-CHANGE "The builder produced no diff for this goal. Either it is already done, or the goal was too vague to act on - reword it concretely or pick something else."
  exit 0
fi
if git diff --cached --name-only | grep -q '^crates/mind-governance/'; then
  echo "ABORT: change touched the harm-gate (crates/mind-governance) — human-only. No PR."
  echo "$(date -u +%FT%TZ) | build | ABORT-HARMGATE | $GOAL" >> "$EVLOG"
  handoff ABORT-HARMGATE "This goal cannot be done without touching the harm-gate, which is human-only. Do not retry it autonomously - it needs a human."
  exit 1
fi
if git diff --cached --name-only | grep -q '\.rs$'; then
  echo "==> compile-gate (cargo build --release — matches the warm target)"
  if ! cargo build --release -p mind-core 2>&1 | tail -8; then
    echo "ABORT: changes do not compile — no PR"
    echo "$(date -u +%FT%TZ) | build | ABORT-COMPILE | $GOAL" >> "$EVLOG"
    handoff ABORT-COMPILE "My change did not compile. If you take this goal again, start by reading the types involved rather than editing straight away."
    exit 1
  fi
fi

echo "==> changed files:"; git diff --cached --name-only | sed 's/^/   /'

# ---- auto-merge gate ----------------------------------------------------------------------------
# Default: always a DRAFT PR for human review. Auto-merge ONLY when YM_AUTOMERGE=1 AND every gate
# passes: tests green + small diff + no sensitive paths. Anything failing a gate => draft for human.
# (The harm-gate carve-out above already ABORTs the whole run before here if mind-governance changed.)
AUTOMERGE=0
if [ "${YM_AUTOMERGE:-0}" = "1" ]; then
  AUTOMERGE=1
  files_changed=$(git diff --cached --name-only | wc -l | tr -d ' ')
  lines_changed=$(git diff --cached --numstat | awk '{a+=$1; d+=$2} END{print a+d+0}')
  if git diff --cached --name-only | grep -qE '^(\.github/|deploy/|Cargo\.lock|.*\.env$)'; then
    echo "auto-merge BLOCKED: touches CI/deploy/lock/env — leaving as draft for human"; AUTOMERGE=0
  fi
  # EVAL-CUSTODY GATE: the self-build author may NOT modify the judge it must pass. A PR touching
  # the behavioral eval suite (crates/mind-evals) is human-review-only — otherwise the loop could
  # weaken/delete a failing assertion and merge itself green (silent rot). Eval changes are legitimate
  # but require a separate human-approved cycle. This is the architectural teeth for audit≥growth.
  if git diff --cached --name-only | grep -qE '^crates/mind-evals/'; then
    echo "auto-merge BLOCKED: self-authored change touches crates/mind-evals (the judge) — human-review-only (eval custody)"; AUTOMERGE=0
    echo "$(date -u +%FT%TZ) | build | EVAL-CUSTODY-DRAFT | $GOAL" >> "$EVLOG"
  fi
  # EPISTEMIC-LEDGER GATE: Yantrik cannot modify itself under a lower epistemic standard than the
  # one it uses to learn about its tools (BUILD.md learning-signal closure doctrine / PHASE2 ledger).
  # An automerge candidate's GOAL must carry the falsifiable contract — what is claimed
  # (hypothesis), how success will be measured (predicted metric), and when to undo (rollback).
  # Missing any => draft for human. A PR without these fields is simply ineligible for autonomous
  # promotion; the pressure lands on the goal generators (reflex lines already qualify).
  if [ "$AUTOMERGE" = "1" ]; then
    GLOW=$(printf '%s' "$GOAL" | tr '[:upper:]' '[:lower:]')
    if ! printf '%s' "$GLOW" | grep -q 'hypoth' \
       || ! printf '%s' "$GLOW" | grep -q 'metric' \
       || ! printf '%s' "$GLOW" | grep -q 'rollback'; then
      echo "auto-merge BLOCKED: goal lacks its experimental-ledger contract (hypothesis / predicted metric / rollback) — draft for human"
      echo "$(date -u +%FT%TZ) | build | EPISTEMY-DRAFT | $GOAL" >> "$EVLOG"
      AUTOMERGE=0
    fi
  fi
  if [ "$files_changed" -gt 10 ] || [ "$lines_changed" -gt 400 ]; then
    echo "auto-merge BLOCKED: diff too large ($files_changed files / $lines_changed lines) — draft for human"; AUTOMERGE=0
  fi
  # test-PRESENCE gate: a Rust change must ADD a test in the diff. Without this, `cargo test` passes
  # vacuously (ok with 0 new tests) and inert/untested code can auto-merge. No added test => draft.
  if [ "$AUTOMERGE" = "1" ] && git diff --cached --name-only | grep -q '\.rs$'; then
    # LC_ALL=C + count (not -q) so the log shows WHAT the gate saw — a false negative here once
    # sent a fully-tested PR (#29) to draft with no evidence to diagnose why.
    TADD=$(git diff --cached -U0 | LC_ALL=C grep -acE '^\+.*(#\[(tokio::)?test|fn test_)' || true)
    echo "test-presence gate: $TADD test marker line(s) in staged diff"
    if [ "${TADD:-0}" -eq 0 ]; then
      echo "auto-merge BLOCKED: Rust changed but no test added in the diff — draft for human"; AUTOMERGE=0
    fi
  fi
  if [ "$AUTOMERGE" = "1" ] && git diff --cached --name-only | grep -q '\.rs$'; then
    pkgs=$(git diff --cached --name-only | sed -n 's#^crates/\([^/]*\)/.*#\1#p' | sort -u)
    # mind-evals ALWAYS runs: the behavioral suite (standard_suite_is_green) gates every merge, not
    # just changes touching the evals crate — scoped-only testing let 3 regressions land invisibly.
    PFLAGS="-p mind-core -p mind-evals"
    for p in $pkgs; do { [ "$p" = "mind-core" ] || [ "$p" = "mind-evals" ]; } || PFLAGS="$PFLAGS -p $p"; done
    echo "==> test-gate (cargo test --release $PFLAGS)"
    if ! cargo test --release $PFLAGS 2>&1 | tail -15; then
      echo "auto-merge BLOCKED: tests failed — draft for human (no merge)"; AUTOMERGE=0
    fi
  fi
fi

echo "==> commit + push (as yantrikdb)"
git commit -q -m "self-improve: $GOAL"
git remote set-url origin "https://yantrikdb:${YANTRIKDB_ACC_GIT_TOKEN}@github.com/yantrikos/yantrik-mind.git"
git push -q -u origin "$BR"
git remote set-url origin "https://github.com/yantrikos/yantrik-mind.git"   # scrub token from config

# Open the PR (draft unless every auto-merge gate passed) and, if cleared, squash-merge it.
PYOUT=$(python3 - "$GOAL" "$BR" "$AUTOMERGE" <<'PY'
import json, os, sys, time, urllib.request, urllib.error
goal, br, automerge = sys.argv[1], sys.argv[2], (sys.argv[3] == "1")
tok = os.environ["YANTRIKDB_ACC_GIT_TOKEN"]
api = "https://api.github.com/repos/yantrikos/yantrik-mind"
def call(method, url, body=None):
    data = json.dumps(body).encode() if body is not None else None
    r = urllib.request.Request(url, data=data, method=method, headers={
        "Authorization": f"token {tok}", "Accept": "application/vnd.github+json", "User-Agent": "ym-selfbuild"})
    return json.load(urllib.request.urlopen(r))
body = ("Autonomous self-improvement by yantrik-mind (Claude Code on the subscription). "
        "Compile-verified; harm-gate untouched (enforced). "
        + ("Tests green + auto-merge gates passed." if automerge else "Draft — review before merge."))
try:
    pr = call("POST", api + "/pulls", {"title": f"self-improve: {goal}", "head": br, "base": "main",
                                       "draft": (not automerge), "body": body})
    print("PR:", pr["html_url"])
except urllib.error.HTTPError as e:
    print("PR-FAIL", e.code, e.read().decode()[:300]); sys.exit(1)
if automerge:
    head_sha = pr.get("head", {}).get("sha", "")
    # Wait for the required GitHub check (harm-gate-guard) to go GREEN before merging — the
    # independent, GitHub-side wall. The box-side gates already passed; this is defense in depth.
    ok = False
    for _ in range(18):  # ~3 min
        time.sleep(10)
        try:
            cr = call("GET", f"{api}/commits/{head_sha}/check-runs")
        except Exception:
            continue
        guard = [r for r in cr.get("check_runs", []) if r.get("name") == "harm-gate-guard"]
        if guard and all(r.get("status") == "completed" for r in guard):
            ok = all(r.get("conclusion") == "success" for r in guard)
            break
    if not ok:
        print("auto-merge HELD: harm-gate CI check not green/done — PR left open for human")
    else:
        try:
            m = call("PUT", f"{api}/pulls/{pr['number']}/merge", {"merge_method": "squash"})
            print("MERGED:", (m.get("sha") or "")[:7], "— auto-merged on green (CI gate passed)")
        except urllib.error.HTTPError as e:
            print("MERGE-FAIL", e.code, e.read().decode()[:300])  # PR stays open for a human
PY
)
echo "$PYOUT"
# The last mile: a merge that only lands on GitHub is not self-improvement of the RUNNING system.
# On a green auto-merge, hand off to self_deploy.sh (health-checked, auto-rollback) so the live
# service updates itself. Uses the script from THIS clone — the deploy logic is itself self-updating.
if echo "$PYOUT" | grep -q "^MERGED:"; then
  echo "$(date -u +%FT%TZ) | build | MERGED | $GOAL" >> "$EVLOG"
  # CLOSE THE EVOLUTION LOOP: stamp the mind's real-world fitness AT MERGE TIME so this change can be
  # looked at again once reality has had weeks to answer. Without this a merged PR is never evaluated
  # again after CI goes green. Fail-soft — a metrics hiccup must never block a deploy.
  MSHA="$(echo "$PYOUT" | grep -m1 "^MERGED:" | awk "{print \$2}")"
  curl -s -m 20 -H "Authorization: Bearer $(cat /var/lib/yantrik-mind/console.token 2>/dev/null)"     -X POST "http://127.0.0.1:${YM_CONTROL_PORT:-8077}/cli"     -d "fitness_record ${MSHA} ${GOAL}" >/dev/null 2>&1 || true
  handoff MERGED "Landed as ${MSHA} and self-deployed. Fitness was stamped at merge time; it gets graded in ~14 days."
  echo "==> merged on green — self-deploying"
  bash "$WORK/deploy/self_deploy.sh" || echo "==> self-deploy failed or rolled back (see evolution.log)"
elif echo "$PYOUT" | grep -q "^PR:"; then
  echo "$(date -u +%FT%TZ) | build | DRAFT-FOR-HUMAN | $GOAL" >> "$EVLOG"
  handoff DRAFT-FOR-HUMAN "Built and opened a PR, but a merge gate held it for human review (diff size / eval-custody / test-presence / sensitive path). It is waiting, not lost - do not rebuild it."
fi
echo "==> done"
