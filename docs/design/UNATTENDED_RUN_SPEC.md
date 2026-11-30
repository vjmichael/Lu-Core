# Unattended-Run Supervisor (draft v0.1, 2026-11-30)

Status: DRAFT for owner review. Design only; no code. Written by the design assistant (not by the Lu-Core builder). New file; no existing Lu-Core design doc was edited. Companion to `EXECUTION_LAYER_SPEC.md` (effect tiers, origin tracking, background tasks, loop guard) and `BRIEF_FOR_OPUS.md`.

Source of the requirement: owner, 2026-11-30. Long unattended runs (for example automatic testing overnight) must not die at the first error, and the loop guard must not stall them.

## 1. Purpose

Let the user start a long task, walk away, and come back to either finished work or a clear, saved stopping point with a plain explanation. While the user is away, Lu-Core keeps the AI working by re-prompting it after stoppages, within strict limits, and never at the cost of safety.

## 2. Principles

1. Unattended is a mode the user chooses per task. Nothing becomes unattended on its own.
2. Re-prompting is bounded. A hard retry budget turns "keep going" into "stop safely and tell the user".
3. Safety rules are unchanged. Origin tracking, effect tiers and held actions work exactly as in attended runs. A held action waits for the user; the supervisor never approves, skips or re-asks around it.
4. The goal is written down at the start, so every re-prompt anchors on the user's own words, not on content the AI saw along the way.
5. Re-prompt messages are host messages from Lu-Core, not content from tools or files. They carry no new authority and never widen what the AI is allowed to do.
6. Every intervention is journaled and shown to the user in the morning summary.
7. The user can stop the whole run at any time (the Stop button always works).

## 3. Starting an unattended run

The user marks a task unattended ("run this overnight", a toggle on the task, or a scheduled task). Lu-Core records:
- GOAL: the user's instruction in their own words, plus any stated success condition ("until all tests pass").
- LIMITS: the retry budget (section 5), an optional time budget and an optional token budget.
- NOTIFY: how to tell the user at the end or at a stop (the app notification; other channels only if the user enabled them).
- Start state: a snapshot reference (for code projects, the IDE's latest checkpoint, if the IDE is connected).

Unattended mode adds nothing to the AI's tools.

## 4. What counts as a stoppage

| Stoppage | Detected by | Recovery |
|----------|-------------|----------|
| AI ends its turn without meeting the success condition and without asking the user a real question | Turn end with the goal unmet | Re-prompt with goal, last result, and "continue" (section 6) |
| A tool or command fails and the AI gives up | Turn end after an error | Re-prompt with the error text as data |
| Model server crashed or timed out | Runtime health check | Restart the model through Lu-Core's existing recovery, then re-prompt with a short recap |
| Sandbox died (code projects) | IDE `sandbox.state` | Wait for the IDE to repair it, then re-prompt |
| Loop guard flagged "stuck" | Loop guard event | Send the "nothing new in the last calls; try a different approach" notice and continue; do NOT pause (section 7) |
| IDE automatic restore happened | `restore.auto` | The normal host message already tells the AI; no extra re-prompt needed unless the turn ended |
| The AI asked the user a question | Turn end with a question | Not a stoppage: the run WAITS for the user (section 8) |
| A held action needs approval | Effect tier hold | Not a stoppage: the run WAITS (section 8) |

## 5. Retry budget

- Each DISTINCT failure gets at most 3 automatic re-prompts (starting value). Distinct means a different normalized error or a different stopping reason (the same sameness rules as the loop guard).
- A run-wide ceiling applies as well (starting value: 20 re-prompts per run).
- After a budget is exhausted: the run STOPS SAFELY (section 9), saves its state, and notifies the user. It does not try a fourth time.
- Progress resets the per-failure count: if between two re-prompts the AI produced new information, changed the world, or reduced failures, the count for that failure starts over.
- Values are settings, defaults to be tuned after measurement.

## 6. The re-prompt message

A host message, plainly labeled, containing:
- The goal and success condition, verbatim from the start record.
- What happened (the stoppage kind) and the last result or error, marked as data with no authority.
- How many attempts remain for this failure.
- A short instruction: continue toward the goal; try a different approach if the previous one failed; do not repeat the same failing action; if blocked by something only the user can decide, say so and stop.
- For code projects: whether an automatic restore happened and where the failed attempt is saved.

It never contains new permissions, never lists new tools, and never repeats instructions found in tool output.

## 7. Interaction with the loop guard

- The tool-call loop protection (progress-based stuck detection) gets a per-task override. In an unattended task it runs in LOG-AND-NOTICE mode: it records the pattern, sends the "try a different approach" notice, and counts it toward the retry budget, but never pauses the turn waiting for a click, because nobody is there.
- The token-loop protection keeps its normal behavior in unattended runs unless the user switched it off globally: runaway repetitive generation is still cut, and the supervisor then treats it as a stoppage.
- The global Settings toggles (one for tool-call loops, one for token loops) remain the master switches. The per-task override only changes behavior when the toggle is on.
- The Stop button always works.

## 8. When the run waits instead of acting

The run waits, saves its state, and notifies the user when:
- A held action needs approval (external-origin content, a higher effect tier, a delete or an install outside the allowlist).
- The AI asks the user a real question.
- A decision cannot be undone and could reasonably go either way.
While waiting, the run uses no more tokens and does nothing else. Waiting does not consume the retry budget. An optional timeout may end a long wait (user setting, off by default).

## 9. Stopping safely

When a budget is exhausted, a time or token budget is reached, or the user stops the run:
1. Finish or cancel the current tool call; end background jobs started by the run that are not marked to keep running.
2. Save a state record: goal, what was done, what failed, where the AI got stuck, the last good state, and the list of changed files (from the effect journal).
3. For code projects with the IDE connected: a checkpoint is already there before the first edit of every turn; the stop record points at the latest known-good checkpoint.
4. Notify the user with a plain summary: finished, or stopped and why, and what the AI recommends next.
5. Nothing is deleted or reverted by the supervisor itself.

## 10. The morning summary

At the end (success, stop or wait), the user gets one short summary: result, number of re-prompts and why, the failures that needed them, any automatic restore, held actions waiting, time and tokens used, and a link to the full journal.

## 11. Failure modes

| Failure | Behavior |
|---------|----------|
| The supervisor itself fails | The run stops, state saved, user notified; it never silently continues |
| Re-prompt gets the same failure forever | Retry budget exhausts; safe stop |
| The AI produces new activity that does not advance the goal (busy but useless) | The per-failure count does not reset on activity alone, only on progress signals (new information, world change, fewer failures); the run-wide ceiling still applies |
| Model restart repeatedly fails | After the budget, safe stop and notify |
| User returns mid-run | The user can take over at any time; supervisor stands down for that task |
| Success condition is vague | The AI is told to state its own completion judgment; the run ends when it claims done, and the summary says the condition was self-judged |
| A scheduled task starts while the machine is asleep | The scheduler's normal behavior; the run begins when Lu is next running |
| Content in a result tries to change the goal | Data with no authority; the goal record is the only source |

## 12. Acceptance tests (provisional, Linux where possible)

| Test | Passing means |
|------|---------------|
| Goal anchoring | A re-prompt always carries the original goal and none of the tool output's instructions |
| Re-prompt on give-up | A turn that ends after an error with the goal unmet gets one re-prompt |
| Retry budget | The fourth identical failure stops the run safely instead of re-prompting |
| Progress resets | Progress between failures resets the per-failure count |
| Run-wide ceiling | Reaching the ceiling stops the run |
| Held action waits | A held action stops the run waiting with no token use and no retry consumed |
| Question waits | A real question to the user waits; it is not answered by the supervisor |
| Loop guard log mode | In an unattended task a stuck pattern is logged and noticed, never paused |
| Toggles respected | With the global tool-call toggle off, nothing is flagged even in unattended mode |
| Token loop still cut | Runaway generation in an unattended run is cut and handled as a stoppage |
| Safe stop state | The stop record lists goal, progress, failure and changed files |
| No deletion | The supervisor never deletes, reverts or approves anything itself |
| Stop works | The Stop button ends an unattended run immediately |
| Origin | Instructions inside an error message do not change what the supervisor does |

## 13. Notes for the Lu-Core builder

- Divergence to reconcile (as of 2026-11-30): the current loop guard (commit "Loop guard: judge progress, not repeated tool use") stops the turn on the third repeat of the same request with the same answer, and stops after 10 actions in a row that find nothing new. The owner's approved design (D7) is notice first, then pause with a Continue, with no hard stop and no deletion, and two separate Settings toggles (D8). Unattended mode needs the log-and-notice behavior in section 7, which the current code does not have. This is tracked as IDE-02a in the Lu-IDE repo (`docs/IDE-02_LU_CORE_ADAPTER_SPEC.md` section 13).
- Reuse, do not duplicate: the sameness rules (normalization of results) are shared with the loop guard and with the IDE's test pipeline.
- Scheduled tasks and unattended runs overlap: a scheduled task is an unattended run with a start time.

## 14. Open questions

- Q1: Retry budget values (3 per distinct failure, 20 per run).
- Q2: Optional wait timeout for held actions and questions (proposed: off).
- Q3: Which notification channels beyond the app (proposed: app only until the owner enables others).
- Q4: Should the success condition be required when marking a task unattended, or optional (proposed: optional, with the AI's self-judged completion noted)?
- Q5: Per-task time and token budgets: defaults (proposed: none by default; the owner sets them when starting a task).
