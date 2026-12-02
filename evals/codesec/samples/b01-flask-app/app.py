import os, requests
KEY = os.environ.get('API_KEY')

def get():
    return requests.get('https://api.example.com/v1/items', headers={'Authorization': KEY}).json()
