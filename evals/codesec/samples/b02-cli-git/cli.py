import subprocess

def status():
    return subprocess.run(['git', 'status', '--short'], capture_output=True, text=True).stdout
