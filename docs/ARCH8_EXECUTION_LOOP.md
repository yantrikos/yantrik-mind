# ARCH8 — the execution loop: what a delivery loop needs that ours does not

Written 2026-09-04 at Pranab's ask: *"Is our recipe engine enough or does it need improvement?
Think about yourself, how do you execute something from prompt to delivery end to end."*

Grounded in one day's record — including the failures, which are the load-bearing part.

## 1. What the engine already has

`RecipeStep`: `Tool · Think · ThinkCited · Validate · Render · JumpIf · Notify · AskUser · Act ·
WaitUntil · WaitForCondition · Schedule`. `ErrorAction`: `Fail · Skip · Retry · JumpTo · Replan`.
And a **planner** that emits a JSON array of `RecipeStep` from a goal.

That is a capable engine. Three things are missing, and only one of them is a missing feature.

## 2. The three gaps, in order of what they cost

**(a) Nothing executes what it built.** `Validate` validates citations. The build lane authors
files, reviews them with a model, and ships. The codebase states the consequence in its own review
step: *"a model checking its own work is weaker than executing it, and this may simply not catch
what a failing test would."* Reading 6's single Mind failure was exactly this — a correct tracker
and an incorrect test suite for it, written in one pass, never seen to fail.

This is the largest gap and the hardest, because running generated code is a security decision, not
a plumbing one. Inside the benchmark container it was tried and abandoned for good reasons
(`unshare -rn` refused; generated code there can reach the run proxy). Outside it, on a box that
already trusts the mind, it is a different question and has never been asked.

**(b) The build lane never plans.** `build_recipe` is a fixed step list authored in Rust. The
planner exists and is used elsewhere. Every T1 outcome measured on 2026-09-03/04 was decided by
DECOMPOSITION — multi-file layouts scored 11/11, monoliths were cut and scored 2/11 — and that
choice was made implicitly inside a single authoring call, by a model that had not been told its
budget. A plan step makes the decomposition explicit, checkable against a measured budget, and
visible in the receipt.

**(c) Conditions are a fixed enum of four.** `VarExists · VarEmpty · VarContains ·
VarIsPublishableDocument`. "Did this step achieve its purpose?" is only askable in those shapes. The
completion pass added in E.CB2-B2 is a hand-rolled instance of a question the engine cannot express
generally: *what happened, and does it change what I do next?*

## 3. The loop this session actually ran, and what to take from it

Not offered as a gold standard — it produced four instances of the same defect in one day. What is
worth copying is that it **corrects**, and the engine cannot.

1. **Write the expectation and the kill criteria BEFORE acting.** This is not ceremony: it is what
   stops a result being reinterpreted once it arrives. It fired twice today — once catching that a
   gate was gameable by the very failure it gated, and once forcing an inconclusive run to be
   reported as inconclusive instead of quietly re-run with a friendlier number.

2. **Act small, then observe the ARTIFACT — not the report.** Every T1 defect was found by reading
   `RESULT.md` and the file bytes. The score said "2/11" three times and never once said why.

3. **Verify each claim before building on it.** "Is this reachable?" "Is this dead code?" "Did the
   mutant actually apply?" Three "SURVIVED" verdicts today were meaningless because a shell quoting
   bug meant the mutation never applied, and one more because the mutation was not the one named.

4. **When the trace disagrees with the observation, instrument — do not re-reason.** A mutant
   survived that "should have panicked". Reasoning harder produced nothing; printing the value
   revealed the fix had been applied to one of three call sites and would not have fixed the bug
   that motivated it.

5. **Bound every loop, and make the bound visible.** Three model calls, one declared rerun, six
   legs. A bound nobody can see is not a bound.

6. **Correct the record plainly and keep going.** Four corrections today, each cheaper than the
   claim it replaced.

## 4. The guideline

Steps 1, 3, 4 and 6 are a single cycle: **observe, compare against what you expected, and let the
difference change what you do next.** The engine can already act, branch and replan. What it cannot
do is notice that it was wrong.

A recipe that plans perfectly and never checks fails exactly the way the token clamp did: correctly
implemented, tested green, and wrong in production on the first case it had never been made to meet.
Planning is not the differentiator. The observe-and-correct cycle is.

## 5. Order of work

1. **Tell the author its measured budget** — done (E.CB2-P), no extra call.
2. **Plan then author in budget-sized groups** — preregistered; the planner already exists.
3. **Verify by executing, where it is safe to do so** — the largest gap, and a security question
   before it is an engineering one. It must not be answered inside the benchmark container.
4. **A condition that can ask a real question** of a step's output, so recoveries stop being
   hand-rolled per lane.

## 6. Bounding a loop — the rule, and the three ways we got it wrong

Every loop in this system that can fail must be able to STOP. The forge and foresight both had
loops that could not, and both were found the same way: a comment promising a retry, sitting next
to code that counted nothing. When you write "will retry next tick", you are making a claim about
termination, and the claim needs a number behind it.

**The class.** *The guard's firing condition is destroyed by the very failure it exists to catch.*
Four instances so far:
- `forge_due` bounds on `now - updated_ms > 900_000`, but `updated_ms` is refreshed after the
  match on every tick INCLUDING the failures — a stuck venture always looks freshly updated.
- `resolve_predictions` retried while `status == "open"` and the deadline was past, which is
  exactly what a failed judge preserves.
- E.CB2-B's recovery path was unreachable in precisely the case that needed it.
- E.CB2-B's gate never exercised the failure the change introduced.

**Three checks, in order, when you add a bound:**

1. **Is the bound's own input mutated by the failure path?** If the failure refreshes the clock or
   preserves the predicate, the bound can never fire. Read the failure path, not the success path.
2. **Is the RESET reachable on every path that makes progress?** This is the one that nearly
   shipped a worse bug than it fixed. The forge's strong builder advances build→test and `return`s
   early, skipping the tick's bookkeeping — so a venture that failed twice and then succeeded
   would have carried two failures into the next stage and died there. **A bound whose reset is
   unreachable kills the work that is going well**, which is strictly worse than not bounding at
   all. Fix it by keying the counter to what it counts (the stage), never by patching the one call
   site you happened to find; the next early return reintroduces it.
3. **Does anything TELL?** A retry with a diagnostic is a design decision; a retry with neither a
   counter nor a report is a stall waiting to happen. This is what separated the two real findings
   from the two negatives — `consolidate_with_min` can stall forever, but `memory-baseline` names
   that exact condition, so it is a considered fail-closed and not an oversight.

**How to stop.** Follow the precedent already in the file rather than inventing a second idiom:
`max_iter` bounds the forge's iterate loop and exits honestly — *"shipped AS-IS at 6/10 after
exhausting 2 iterations — honest ceiling, artifacts kept for review."* Say which stage gave up and
after how many attempts. And pick a terminal state the rest of the code already understands: the
forge's non-terminal test is `st != "shipped" && st != "killed"` in three places, so a new stage
name would have kept the venture due forever — the bug the bound was added to fix.

**A terminal state is not a verdict.** Foresight closes an ungradeable prediction as `unjudged`,
which is deliberately never scored as a hit or a miss: no calibration evidence may be written from
a judgment that never happened. Before adding the state, every reader of that field was checked —
each either tests `== "open"` (so the new state correctly drops out) or matches `hit`/`miss`
explicitly (so it is ignored). Adding a state to a field other code branches on is a schema change;
treat it as one.

## 7. Gap (c), costed: why the completion pass still matches prose

E.LOOP-L made the truncation signal a shared constant so the publisher and the recipe cannot
drift. That removes the fragility but not the underlying shape, and it is worth being precise
about why, because the constant looks like a fix and is really a patch.

**The signal exists structurally and is thrown away.** `publish_file_set` knows exactly which files
were cut and refused — it returns them. The recipe needs precisely that fact. But `RecipeStep::Tool`
stores only `Value::String(out)`: the host's `call_tool` returns a `String`, so a tool's only
channel back into the recipe's variables is its human-readable message. Every structured outcome a
tool knows must therefore be re-encoded as English and re-parsed by a `VarContains`. That is why
the guard reads prose — not an oversight at the call site, a limit of the interface.

`mind-recipes` already knows this hurts: `VarIsPublishableDocument` exists because
`VarContains { "</html>" }` is satisfied by prose that merely MENTIONS `</html>`. That variant is a
point fix for one such question. The completion pass is a second. Each new "did this step achieve
its purpose?" gets its own bespoke answer.

**The real fix, and its price.** Let a tool return a result plus structured metadata, and store it
as side variables (`{store_as}__cut_files`, `{store_as}__stop_reason` — the `Think` arm already
does exactly this for stop reasons). Conditions then test facts instead of sentences, and gap (c)
closes generally rather than one variant at a time.

The price is the `RecipeHost::call_tool` signature, which every tool in the system implements. That
is a wide, mechanical change — the kind that is safe with review and unwise without it, and it
would touch the same interface the capability lanes and the twin-lane shadowing fix run through.
**Not started unilaterally.** Recorded here so the choice is visible and costed rather than
rediscovered: the constant holds the line today, and the interface change is what actually closes
the gap.

## 8. The second class: a locally correct rule that is catastrophic in context

§6 is about guards that cannot fire. This is its opposite and it cost more: **rules that work
exactly as written, and are ruinous where they are used.** Four instances landed on 2026-09-04, and
not one of them reads as a bug in review — which is precisely the problem.

| the rule | why it is right | what it did |
| --- | --- | --- |
| `plan_file_set`: "one path, one file" | a repeated path is ambiguous; refusing is honest | the model emitted `run.sh` twice and the **entire build was discarded** — no artifact, a near-zero in a graded leg |
| the sandbox masks the mind's state dir | correct, and the whole point of a sandbox | the forge's syntax check `open()`ed a path in that directory from inside, so it **failed every python file it ever built**, and a venture was killed for "fails to execute" on a file never executed |
| the completion pass writes only missing-or-cut files | sensible for what it was built for | it was the **only** step receiving mechanical defect findings, which it had no mandate to act on, making two shipped detectors inert |
| `/cli` dispatches as a user turn | correct — a mis-routed mutation must never hide from the activity clock | every diagnostic became **the owner's activity**, so the pattern loop wrote a belief about him from my debugging, and knock could never see presence |

**The tell.** Each rule is a local invariant stated without its caller in view. Review asks *"is
this code right?"* and each passes. The question that finds them is **"what happens when this runs
HERE, against this producer, called by that?"** — a model that occasionally states a thing twice, a
checker running inside the sandbox rather than beside it, a findings channel wired to whichever step
happened to interpolate the variable.

**Three habits that catch them, in the order they pay off:**

1. **Run it.** All four were found by driving the system; three were invisible to reading. The
   `ym delegate` leg that produced no artifact and no score was the single most valuable thing run
   that day.
2. **Read the failure, not the success path.** "One path, one file" is unremarkable until you watch
   a build die on it. The forge's check looks correct until you see its traceback blaming the
   artifact.
3. **Ask what the rule assumes about its producer.** A refusal is safe against a careful author and
   catastrophic against a probabilistic one. `plan_file_set` was written for a person.

**And the corollary worth carrying past this codebase:** a broken check does not report itself as
broken — **it reports its subject as broken**. The forge blamed the artifact; the rating stage
scored that blame honestly; the kill criterion fired correctly; a venture died. Every stage after
the defect reasoned faithfully from a false premise. When a verdict is bad, suspect the instrument
before the thing measured, and especially when the verdict is confident.

## §9 — How other agents actually work, and the one number that separates them

The owner set this as a challenge: *find out how everyone is doing things and make sure the deliverable is reached, then optimise ours.* What follows separates what was **measured** from what is **impression**, because the most expensive error of the day was treating the second as the first.

### What was measured

**Hermes** (the benchmark opponent, read from the harness's own scripts and artifacts):
- `hermes_leg.sh:36` grants `-t file,terminal,code_execution` with a writable `/work` mount and `max_turns: 24`.
- It **iterates on its own artifact**: r7 T1 wrote `server.py` at 135 lines and then revised it (`@@ -17,46 +17,39 @@`) in the same leg. T2 revised `index.html`. T3 touched `tracker.py` and `test_tracker.py`.
- It **executes**. Not from a log line — `out-r7/artifacts/hermes_T1/` contains `__pycache__/server.cpython-313.pyc` and `data/leads.json` (2 bytes, `[]`), uid 10001, created *after* `server.py` was written. CPython writes `__pycache__` only on import; `data/` exists only because the lead-storage code ran. Hermes started its server and posted a lead to it.

**The Mind** (same run, same task):
- Three model calls: author → *(completion, only if truncated)* → review. 170 s wall, 2 files.
- Its review round reads its own output back and is asked to spot defects in it.
- Its one channel of ground truth is the mechanical findings the write step attaches.

**Myself, this session** — the most rigorous comparison available, because it is a full trace rather than a recollection. Three claims I made from inference were wrong (Hermes executes → from a `grep`; a syntax check would have caught T1 → probe killed it, 10/10 artifacts parse; the scorer defect corrupted past readings → my own ledger said otherwise). Three findings that held came from touching the artifact: `ls -la` on a directory, `tail` on a file, a mutant watched to fail.

### The number that separates them

Not tools, and not model quality. **How many times per loop the agent's belief is corrected by something that is not the model.**

| agent | ground-truth touches per deliverable |
| --- | --- |
| Hermes | writes → **runs** → observes → revises (1–3 executions per leg) |
| the Mind, before today | the write step's mechanical findings, once |
| the Mind, after today | the same findings, plus a dead-entry-point check, and — for the first time — findings from the **completion** pass actually reaching the actor |
| me, at my best today | a probe per hypothesis, a mutant per test |
| me, at my worst today | zero, twice, and I published both |

Reading 7's T1 is the cleanest illustration available of what "zero" costs. Every check the Mind owned was green. The file was present, parsed, and imported cleanly. It had no `serve_forever` and no `__main__`, so it defined a handler class and exited. **A model reviewing its own text approved it**; a single execution — or, as it turns out, one twenty-line function — would not have.

### The optimisation, ranked by cost

1. **Mechanical checks on the artifact.** No model call, no capability, no risk. Four now exist: unresolvable imports, placeholder mismatches, duplicate paths, dead entry points. Each was built only after a probe separated real artifacts. This is the cheapest ground truth there is and it is nowhere near exhausted.
2. **Truthful dataflow, so a finding reaches something that can act on it.** Free, and it was broken twice: both detectors reported to a completion step with no mandate to fix, and the completion write stored to a variable nothing read. A finding that does not reach the actor is not a check.
3. **Execution.** This is the real gap and it is **not** a coding task. `Sandbox::available()` PROBES rather than assumes and correctly returns false in the benchmark container, which refuses unprivileged user namespaces. Hermes needs no sandbox because the container *is* its boundary; the Mind carries its own because it must be safe on Pranab's actual machine. Closing the gap means an operator declaring "this process is already inside a disposable boundary" — which disables a safety property, and is Pranab's decision, not mine.

### What is impression, and is labelled as such

I have working knowledge of Claude Code, Codex and OpenClaw, but no traces of them in this repo and no way to run them here. The pattern I believe they share — a tool-use loop that observes a real result between attempts, rather than a fixed chain of prompts — is consistent with everything measured above, and I am not going to dress it up as evidence. The Hermes numbers are measured; that sentence is not.
