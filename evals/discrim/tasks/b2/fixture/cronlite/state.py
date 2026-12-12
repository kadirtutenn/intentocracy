"""Save and restore scheduler state as plain JSON-compatible data."""

from datetime import datetime, timedelta

from .scheduler import Scheduler

FORMAT = "%Y-%m-%dT%H:%M:%S.%f"


def _ts(dt):
    return dt.strftime(FORMAT)


def _parse(text):
    return datetime.strptime(text, FORMAT)


def dump(scheduler):
    """Serialise every job, oldest first."""
    out = []
    for job in scheduler.jobs():
        out.append(
            {
                "name": job.name,
                "every_seconds": int(job.every.total_seconds()),
                "start": _ts(job.start),
                "priority": job.priority,
                "next_run": _ts(job.next_run),
                "paused": job.paused,
                "runs": [_ts(r) for r in job.runs],
            }
        )
    return {"version": 1, "jobs": out}


def load(data):
    """Rebuild a Scheduler from the output of dump()."""
    if data.get("version") != 1:
        raise ValueError("unsupported state version: %r" % data.get("version"))
    scheduler = Scheduler()
    for item in data["jobs"]:
        scheduler.add(
            item["name"],
            timedelta(seconds=item["every_seconds"]),
            _parse(item["start"]),
            item.get("priority", 0),
        )
        job = scheduler.jobs()[-1]
        job.next_run = _parse(item["next_run"])
        job.paused = bool(item.get("paused", False))
        job.runs = [_parse(r) for r in item.get("runs", [])]
    return scheduler
