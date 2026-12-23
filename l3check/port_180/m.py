import json,subprocess,functools,os
here=os.path.dirname(os.path.abspath(__file__))
@functools.lru_cache(maxsize=None)
def modmap(path):
    r=subprocess.run(['node',os.path.join(here,'modmap.mjs'),path],capture_output=True,check=True,text=True)
    return json.loads(r.stdout)
def where(path,pos):
    for k,v in modmap(path).items():
        if v and v[0]<=pos<v[1]: return k
