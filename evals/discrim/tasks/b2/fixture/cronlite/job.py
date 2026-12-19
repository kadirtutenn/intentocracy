"""A recurring job."""


class Job:
    """A job that runs on the grid start, start + every, start + 2*every, ...

    All datetimes stored on a Job are naive UTC.
    """

    def __init__(self, name, every, start, priority=0, seq=0):
        self.name = name
        self.every = every
        self.start = start
        self.priority = priority
        self.seq = seq
        self.next_run = start
        self.paused = False
        self.runs = []

    def sort_key(self):
        """Order used whenever several jobs share a time: priority high first, then age."""
        return (-self.priority, self.seq)

    def __repr__(self):
        return "Job(%r, every=%s, next_run=%s, paused=%s)" % (
            self.name,
            self.every,
            self.next_run,
            self.paused,
        )
