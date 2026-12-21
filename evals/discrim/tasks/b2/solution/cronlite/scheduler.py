"""In-memory scheduler for recurring jobs. Time is always passed in by the caller."""

from datetime import timedelta

from .clock import next_slot, parse_every, slot_after, to_utc
from .job import Job


class Scheduler:
    def __init__(self):
        self._jobs = {}
        self._seq = 0

    def add(self, name, every, start, priority=0):
        """Register a job. `every` is "15m"/"2h"/"1d" or a timedelta."""
        if name in self._jobs:
            raise ValueError("job %r already exists" % name)
        if isinstance(every, str):
            every = parse_every(every)
        if not isinstance(every, timedelta) or every <= timedelta(0):
            raise ValueError("every must be a positive interval")
        self._seq += 1
        self._jobs[name] = Job(name, every, to_utc(start), priority, self._seq)

    def remove(self, name):
        del self._jobs[name]

    def jobs(self):
        """The registered Job objects, oldest first."""
        return list(self._jobs.values())

    def _get(self, name):
        try:
            return self._jobs[name]
        except KeyError:
            raise KeyError("no job named %r" % name) from None

    def due(self, now):
        """Names of the jobs that should run at `now`, in run order."""
        now = to_utc(now)
        ready = [j for j in self._jobs.values() if not j.paused and j.next_run <= now]
        ready.sort(key=lambda j: (j.next_run,) + j.sort_key())
        return [j.name for j in ready]

    def run_pending(self, now):
        """Run every due job once at `now` and schedule its next run."""
        now = to_utc(now)
        names = self.due(now)
        for name in names:
            job = self._jobs[name]
            job.runs.append(now)
            job.next_run = slot_after(job.start, job.every, now)
        return names

    def pause(self, name):
        self._get(name).paused = True

    def resume(self, name, now):
        job = self._get(name)
        job.paused = False
        job.next_run = next_slot(job.start, job.every, to_utc(now))

    def next_run(self, name):
        job = self._get(name)
        return None if job.paused else job.next_run

    def history(self, name):
        return list(self._get(name).runs)
