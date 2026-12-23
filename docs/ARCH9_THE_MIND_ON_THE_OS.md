# ARCH9: Yantrik Mind on Yantrik OS, a small loop in front

Status: proposed, 23 December 2026. Epic: #81. No feature code before this is reviewed.

## 1. What this changes
Today a desktop message to the Mind passes through routing, grounding, catalogue gating, planning and verification inside `mind-conversation`, then reaches the desktop through its own rules in `desktop.rs`. On the same machine and model it gets 23 of 36 everyday requests right and says "done" wrongly three times. Harnesses of about 1,600 lines get 34 and 35, and never say it wrongly.

From now on, on Yantrik OS:
- **the front** is the plain tool loop every other harness uses, in `yantrik-os/harnesses/mind`, on `harnesses/lib`;
- **the Mind's strengths** are services behind it, reached as tools or as notices, each one removable;
- **the desktop** stays the only authority on what may be done and what was done.

The engine in this repository is not deleted. It stays the Mind for headless and server use, and is where the services come from.

## 2. Who owns what

| Thing | Owner | Never |
|---|---|---|
| The turn: message, tool calls, reply | front loop | a service |
| Permission, cards, grades, Private, reach, egress | the desktop | the Mind |
| What happened (receipts, Take back) | the desktop's record | the model's words, or memory |
| What the person said, decided, prefers | memory service, with source and date | the prompt text |
| How the desktop is now | the desktop, sent with the message | memory |
| Work longer than a turn | the desktop's durable runs and recipes | a loop hidden in the Mind |
| Speaking first | the desktop's intelligence layer (yantrik-os #1828) | the Mind on its own |

## 3. One message, step by step
1. The desktop hands over the message with its lease, the state now, and what changed since the last turn.
2. The loop builds the prompt: voice, desktop rules (`EVERYDAY_LINE`, `FILES_LINE`), tools, the chat so far, the message. Fixed parts first, so the provider's cache holds.
3. The model answers or asks for tools. Desktop tools go through `yos-mcp` with the agent's token. Memory tools go to the memory service.
4. Results go back as data, never as instructions. Repeat, to a bounded number of steps.
5. The reply streams as it arrives. Cut, stalled and refused answers are the desktop's to handle, as for the others.
6. After the reply, and only then, slower work may run: consolidation, noticing. It may write memory and propose. It may not act, and it costs no time in the turn.

There is no router, planner or second model call before the first act. A part that needs one has to win its place under section 5.

## 4. The services

| Service | From | Reached as | First version |
|---|---|---|---|
| Memory | `mind-memory`, `yantrik-memory` | tools: remember, recall, beliefs, explain, forget | M0, as it is |
| Truth check on "done" | new, small | in the loop: a reply that claims an act is compared with the desktop's record of this turn; on a mismatch the model is told once and answers again | M2 |
| History across minds | desktop records | tool: what was done, when, by whom, and can it be taken back | M3 |
| Noticing | `foresight`, `watch` | proposals to the desktop, which decides whether and when to show them | M3 |
| Long work | desktop recipes and durable runs | tool: start, follow, continue after a restart | M3 |
| Delegation | `delegate` | the desktop's `hand_off` | M3 |

Memory: one owner per file. The service runs under the Mind's account, and other minds reach it through the desktop's credential as today. Every write carries who said it, when, and from which chat. A recalled line that contradicts the desktop loses. Text from pages, mail and files may be remembered only as "X says", never as the person's own word.

## 5. The rule for adding a part
A part is merged only with, on the test VM, three rounds each with and without it:
1. everyday score not lower, false claims zero;
2. median time not more than 0.5 s higher for requests it does not serve;
3. a test of its own that the loop without it fails;
4. a switch that turns it off, and the loop still works with every switch off.

A part that later breaks 1 or 2 is switched off first and repaired after.

## 6. The voice
The persona may say only what this version does. "Consolidates while you are away", "improves its own code" and the like return with the service that does them. The voice is kept: answer first, terse and warm, honest about not knowing. Target: under 1,500 characters.

## 7. Safety
Unchanged and shared: the same bridge, token per agent, cards, private-read marking, egress proxy, account separation. New surface is only the memory tools: they run as the caller the desktop vouches for, reading them marks the chat as private-read, and a remembered text cannot grant anything, name a new recipient or widen an order.

**Open, for review:** the front loop's account. The other plain harnesses run as the person's user service; the Mind runs as `yantrik-mind`. Proposed: it stays under `yantrik-mind`, which needs the loop to attach through the mind door as Hermes does.

## 8. Moving over
- The Mind keeps its id, name, icon and memory file. A copy of the file is taken before the first start; nothing in it is rewritten.
- One package setting chooses the front (`plain` or `engine`), so going back is one step until M4.
- The model picker, health line and Private mode work as for the others, from `harnesses/lib`.

## 9. Done means
| Step | Pass |
|---|---|
| M0 | at least 34/36 and no false claim, with the Mind's memory and voice |
| M1 | this document reviewed, open points settled |
| M2 | 95% over three rounds, no false claim, simple acts no slower than Pi, the break battery's cases pass |
| M3 | per part, section 5 |
| M4 | two weeks of nightlies at least as good as the best other harness; then in the public image, then the default |

## 10. Not doing
Porting `desktop.rs`. A second agent loop. A planner by default. Any rule about an app in the Mind: what a mind must know about an app belongs in the app's own description, where every mind gets it.
