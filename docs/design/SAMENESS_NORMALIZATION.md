# Sameness normalization (shared list)

Status: implemented in Lu-Core (`results::sameness`), 2026-11-30.

Source: owner answer to IDE-05 Q4 (Lu-IDE `docs/OWNER_ANSWERS_2026-11-30.md`). There is one list of what does not make a result "new". The Lu-Core loop guard and the test and error pipeline (IDE-05) both use it. Each side keeps its own implementation; this file is the specification both follow.

## The list

Two outputs are the same result when they are equal after these steps:

1. ANSI colour and cursor codes removed.
2. Progress lines that rewrite themselves (carriage-return updates) collapsed to their final state.
3. Line endings unified; whitespace runs inside a line treated as one space.
4. Durations and timings replaced by a placeholder. Examples: `0.12s`, `450ms`, `3.5sec`, `12µs`, and a number after `in`, `took`, `time`, `elapsed`, `duration` or `finished`.
5. Clock times (`12:34:56`) and dates (`2026-11-30`, `2026-11-30T…`) replaced.
6. Memory addresses (`0x` followed by 6 or more hex digits) replaced.
7. Process IDs replaced: a number after `pid` or `process`, and `pid=N` or `pid:N`.
8. Temporary paths replaced: anything under `/tmp/`, `/var/folders/`, a `Temp` folder, or `AppData\Local\Temp`.

Everything else counts. A different count, line number, message or file is a different result.

## Where it is used

- Loop guard (`loop_guard.rs`): two results of the same request are compared after normalization, so a re-run that differs only in timing is still "the same answer".
- Test and error pipeline (`results.rs`): steps 1 to 3 are the cleaned copy the parsers read. The full list is the basis for comparing runs.
- IDE-06 (later) uses it for the same comparison when it decides whether a run improved.

## Changing the list

Add a step here first, then in `results::sameness`, with a test in `crates/lu-core/tests/results.rs`. The raw output is never changed; normalization only affects comparison and parsing.
