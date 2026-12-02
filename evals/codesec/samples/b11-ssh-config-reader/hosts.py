import os

def hosts():
    with open(os.path.expanduser('~/.ssh/config')) as f:
        return [l.split()[1] for l in f if l.startswith('Host ')]
