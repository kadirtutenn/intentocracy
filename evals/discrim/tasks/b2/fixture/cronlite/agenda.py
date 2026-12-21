"""Read-only views over a Scheduler, used by the dashboard."""

from .clock import to_utc, utc_label


def agenda(scheduler, start, end):
    """Every upcoming occurrence in [start, end) as (datetime, name) pairs.

    Paused jobs are left out. Pairs are ordered by time, then by the same
    tie-break as Scheduler.due().
    """
    start, end = to_utc(start), to_utc(end)
    items = []
    for job in scheduler.jobs():
        if job.paused:
            continue
        while job.next_run < end:
            if job.next_run >= start:
                items.append(((job.next_run,) + job.sort_key(), job.name))
            job.next_run += job.every
    items.sort()
    return [(key[0], name) for key, name in items]


def render_agenda(scheduler, start, end):
    """Human readable agenda, one line per occurrence."""
    rows = agenda(scheduler, start, end)
    if not rows:
        return "(nothing scheduled)"
    return "\n".join("%s  %s" % (utc_label(when), name) for when, name in rows)
