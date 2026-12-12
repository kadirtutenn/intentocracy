"""Aggregators.

An aggregator maps a non-empty list of values (in timestamp order) to one
float. Every query path looks aggregators up by name in AGGREGATORS, so a
function that is not registered here cannot be used anywhere.
"""
AGGREGATORS = {}


def aggregator(name):
    def register(fn):
        if name in AGGREGATORS:
            raise ValueError(f"aggregator {name!r} already registered")
        AGGREGATORS[name] = fn
        return fn
    return register


@aggregator("mean")
def mean(values):
    return sum(values) / len(values)


@aggregator("sum")
def total(values):
    return float(sum(values))


@aggregator("min")
def minimum(values):
    return min(values)


@aggregator("max")
def maximum(values):
    return max(values)


@aggregator("count")
def count(values):
    return float(len(values))


@aggregator("first")
def first(values):
    return values[0]


@aggregator("last")
def last(values):
    return values[-1]
