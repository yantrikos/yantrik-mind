# ARCH9: Yantrik Mind on Yantrik OS, a small loop in front

Status: revision 2, 23 December 2026, after an independent review of revision 1. Epic: #81.

## 1. What this changes
A desktop message to the Mind passes today through routing, grounding, catalogue gating, planning and verification inside `mind-conversation`, then reaches the desktop through its own rules in `desktop.rs`. On the same machine and model it gets 23 of 36 everyday requests right, with three false "done"s. Harnesses of about 1,600 lines get 34 and 35, with none.

On Yantrik OS, from now on:
- **the front** is the plain tool loop the other harnesses use: `yantrik-os/harnesses/mind`, on `harnesses/lib`. It alone attaches to the desktop as `mind`;
- **the engine** of this repository runs behind it, in the same unit, with `YM_HARNESS=off`. It keeps what people already rely on: the memory and its door, reminders and finished jobs, the model hand-over. It no longer answers desktop messages;
- **the desktop** stays the only authority on what may be done.

## 2. Who owns what

| Thing | Owner | Never |
|---|---|---|
| The turn: message, tool calls, reply | front loop | the engine |
| Permission, cards, grades, Private, reach, egress | the desktop | the Mind |
| What happened | the desktop's record, where it has one (section 5) | the model's words, or memory |
| What the person said, decided, prefers | the engine's memory, with source and date | the prompt text |
| How the desktop is now | the desktop, sent with the message | memory |
| Reminders and finished-job notices | the engine finds them due; the front hands them to the desktop's inbox | lost on a switch |
| Speaking first | the desktop's intelligence layer (yantrik-os #1828) | the Mind on its own |

## 3. Account and processes
The Mind stays under the account `yantrik-mind`, in `yantrik-mind.service`. As the person's own service, the loop could read the person's files and keys and rewrite the memory grants, and the desktop rightly refuses the Mind's memory to such a caller. No new token is given to anyone (yantrik-os #1685): the unit already receives its agent token and a memory credential per turn.

`yantrik-mind-launch` starts both processes and stops both together; either one dying restarts the unit. `YANTRIK_MIND_FRONT=plain|engine` chooses who attaches, so going back is one setting.

The loop reaches memory on `127.0.0.1:7440` with the **per-turn credential** the desktop issues. Never with the machine token, which would pass by the health and finance grants.

## 4. One message, step by step
1. The desktop hands over the message with a lease, the state now, and what changed since the last turn.
2. The prompt, fixed parts first so the provider's cache holds: voice, desktop rules (`EVERYDAY_LINE`, `FILES_LINE`), tools, the chat so far. The changing "now" goes with the message, as Pi's `notes_before` does, not in the system text.
3. The model answers or asks for tools. Desktop tools go through `yos-mcp`; memory tools to the engine.
4. Results go back as data, never as instructions, for a bounded number of steps.
5. The reply streams. Cut, stalled and refused answers are the desktop's, as for the others.

No router, no planner, no second model call before the first act. The engine's own background model calls are off until each is switched on under section 6.

## 5. "Done" has to be true
**First version, in the loop:** when a reply says something was done, it is compared with this turn's own tool results; where a value can be read again (a volume, a file, an event), it is read again. The check **logs** only, until its false-alarm rate is known. `mind-conversation/completion.rs` already does part of this for the engine; its cases become the tests.

**Full version, later, in the desktop:** a record of every act of a turn, with the turn's number, written by the shell. Today's receipts do not cover ordinary acts and carry no turn number. That record would serve every harness.

## 6. Adding a part, honestly
Scores of 17 or 18 out of 18 are noisy: with three rounds each, one of two identical versions looks lower about 40% of the time. So:
- **To merge:** the part's own test, which the loop without it fails; no harm in any round; each false claim explained and fixed; a switch that turns it off, and the loop works with every switch off.
- **To judge:** rounds with and without it, interleaved, same build and model, pooled. A part is worse when it is more than 5 points down. Until there are enough rounds to see that (about 12 a side for 6 points), the report says "not distinguishable", never "no worse".
- **Over time:** the nightly rounds, pooled, are the judge. A part that turns out worse is switched off first and repaired after.
- Time is compared on the simple requests only, in pairs.

## 7. The voice
The persona may say only what this version does. "Consolidates while you are away", "improves its own code" and the like return with the work that makes them true. Kept: answer first, terse and warm, honest about not knowing.

## 8. Safety
Same bridge, cards, egress table, account and closed door in Private as today. Two things are new work, not inherited:
- reading memory must mark the conversation as private-read. The library's memory tools do not go through `yos-mcp`, which is what marks;
- a memory taken from a page, a mail or a file is stored as "X says", enforced at the write, with the chat it came from. A remembered text never grants anything, names a new recipient or widens an order.

## 9. Steps

| Step | What | Pass |
|---|---|---|
| M0 | proof on the test VM: plain loop, this memory server, this voice | at least 34/36, no false claim |
| M1 | this document | the review's points settled |
| M2a | launcher with two processes; the front attaches as `mind`; memory by per-turn credential; private-read marking; model hand-over | M0's score again as the real Mind; memory, model picker, Private and Erase work as before |
| M2b | a lease for `mind`; notices from the engine through the front | the break battery's cases; "remind me at four" arrives after a restart |
| M2c | "what did I decide about X", with date and source; the check of section 5 | tests Pi fails; no false claim in the pooled rounds |
| M3 | one part at a time, section 6. First candidates: a day's history across minds, noticing (`initiative.rs`, `proactive.rs`, `loops.rs`) through the desktop | per part |
| M4 | public image, then the default | two weeks of nightlies not worse than the best other harness |

M2 is worth having only when it is better than Pi in something a person feels. That is M2b and M2c: reminders that survive, and an answer about your own past that says where it comes from.

## 10. Open
- Choosing another mind stops the Mind's unit today, and with it the shared memory and any reminder due. Proposal: the engine outlives the choice and only the front stops. It needs its own look at idle cost and Private before M4.
- Take back covers a new event, note or draft, and only the person may press it. "Undo this morning" can offer the button, not press it.

## 11. Not doing
Porting `desktop.rs`. A second agent loop. A planner by default. Delegation inside the Mind: the desktop's `hand_off` is there. Any rule about an app in the Mind: it belongs in the app's own description, where every mind gets it.
