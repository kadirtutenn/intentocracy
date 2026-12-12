"""Reading the CSV expense export."""

import csv
import datetime
import io
from collections import namedtuple

from .money import to_amount

Row = namedtuple("Row", "date category description amount")

COLUMNS = ("date", "category", "description", "amount")


def read_rows(text):
    """Yield a Row for every data line of the export.

    The first line is a header naming the columns (any order). Blank lines
    are skipped. Dates are ISO (YYYY-MM-DD); categories are trimmed.
    """
    reader = csv.reader(io.StringIO(text))
    header = None
    for lineno, record in enumerate(reader, 1):
        if not record or all(not field.strip() for field in record):
            continue
        if header is None:
            header = [h.strip().lower() for h in record]
            missing = [c for c in COLUMNS if c not in header]
            if missing:
                raise ValueError("header is missing %s" % ", ".join(missing))
            continue
        if len(record) != len(header):
            raise ValueError("line %d: expected %d fields" % (lineno, len(header)))
        values = dict(zip(header, record))
        yield Row(
            date=datetime.date.fromisoformat(values["date"].strip()),
            category=values["category"].strip(),
            description=values["description"].strip(),
            amount=to_amount(values["amount"]),
        )
