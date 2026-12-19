# Bug report: `cronlite` runs jobs at the wrong times

The repository contains `cronlite`, an in-memory scheduler for recurring jobs (stdlib only). The caller always passes the current time in; nothing reads the system clock.

Public API: `from cronlite import Scheduler, agenda, render_agenda, parse_every, dump, load`.
`Scheduler` methods: `add(name, every, start, priority=0)`, `remove(name)`, `jobs()`, `due(now)`, `run_pending(now)`, `pause(name)`, `resume(name, now)`, `next_run(name)`, `history(name)`.

## Intended behaviour

- A job runs on its grid: `start`, `start + every`, `start + 2*every`, ... `every` is a string such as `"15m"`, `"2h"`, `"1d"` or a `timedelta`.
- `start` and `now` arguments may be naive or timezone-aware datetimes. A naive datetime is taken to be UTC; an aware datetime in any zone means the same instant in UTC. `next_run()`, `history()` and `agenda()` return naive datetimes in UTC.
- `due(now)` returns the names of the non-paused jobs whose next run time is at or before `now`, ordered by next run time, then by priority (higher first), then by the order in which jobs were added.
- `run_pending(now)` runs every job that `due(now)` returns, exactly once, records `now` in that job's history, and returns the names in `due()` order. The job's next run becomes the first grid time strictly after `now`; missed grid times are not run separately (they collapse into this one run).
- `pause(name)` stops a job from being due; while paused, `next_run(name)` is `None`. `resume(name, now)` sets the next run to the first grid time at or after `now` (not earlier than `start`).
- `agenda(scheduler, start, end)` lists upcoming occurrences of non-paused jobs from their next run onwards that fall in `[start, end)`, as `(datetime, name)` pairs with the same ordering as `due()`. It is a read-only view.

## What users see

1. A job is not due at its exact start time: with `start` 10:00, `due(10:00)` returns `[]`.
2. A job added with an aware `start` of 13:00 at UTC+03:00 becomes due at 13:00 UTC instead of 10:00 UTC; aware `now` values in other zones are compared wrongly as well.
3. Jobs drift off their grid: a 15-minute job starting at 10:00 that is run at 10:07 next runs at 10:22 instead of 10:15.
4. Resuming a paused job exactly on a grid time skips that grid time (resume at 11:00 for a 15-minute job from 10:00 gives 11:15, not 11:00).
5. After the dashboard has called `agenda()` or `render_agenda()`, jobs stop becoming due and `next_run()` jumps into the future.

## Behaviour that must be preserved

- `parse_every` accepts `"15m"`, `"2h"`, `"1d"` and raises `ValueError` for `"0m"`, `"15"`, `"m"`, `"15x"` and `"-5m"`.
- Adding a second job with an existing name raises `ValueError`; `remove(name)` removes a job.
- `history(name)` returns a new list each time (mutating it does not change the job).
- `dump(scheduler)` / `load(data)` round-trip every job, including next run, paused flag, history, priority and order.
- `render_agenda` prints one line per agenda occurrence, or `(nothing scheduled)`.

Do not rename public functions, methods or parameters, and do not change their order. Keep the package stdlib only.

A hidden test suite checks every requirement stated above; `python3 smoke.py` is only a smoke test.
