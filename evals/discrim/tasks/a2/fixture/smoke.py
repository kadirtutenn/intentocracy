from caldate import add_days, add_months, weekday

assert weekday('2024-12-02') == 0, 'weekday'
assert add_days('2024-02-28', 1) == '2024-02-29', 'add_days leap'
assert add_months('2024-01-31', 1) == '2024-02-29', 'add_months clamp'
print('smoke ok')
