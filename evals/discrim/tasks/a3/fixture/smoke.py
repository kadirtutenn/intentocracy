from datetime import datetime

from cronnext import next_fire

assert next_fire('*/15 * * * *', datetime(2026, 12, 7, 10, 50)) == datetime(2026, 12, 7, 11, 0), 'step'
assert next_fire('0 9 * * MON-FRI', datetime(2026, 12, 4, 9, 0)) == datetime(2026, 12, 7, 9, 0), 'weekday range'
assert next_fire('@daily', datetime(2026, 12, 7, 23, 59, 59)) == datetime(2026, 12, 8), 'macro'
print('smoke ok')
