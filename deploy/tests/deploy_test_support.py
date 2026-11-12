"""Shared command fixtures, independent of either deployment workflow."""
import json
import os
from pathlib import Path
import subprocess
import re
import textwrap

ROOT = Path(__file__).resolve().parents[2]

def workflow_step(name, workflow="deploy.yml"):
    source=(ROOT/".github/workflows"/workflow).read_text()
    section=source.split("      - name: "+name+"\n",1)[1].split("\n      - ",1)[0]
    body=section.split("        run: ",1)[1]
    return textwrap.dedent(body[2:]) if body.startswith("|\n") else body.strip()+"\n"

def remote_step(name):
    return textwrap.dedent(re.split(r"(?m)^\s*'\s*$",workflow_step(name).split("deploy '\n",1)[1],maxsplit=1)[0])

MOCK = r'''#!/usr/bin/env python3
import json, os, pathlib, sys
p=pathlib.Path(os.environ['HOST_STATE'])
s=json.loads(p.read_text()); name=pathlib.Path(sys.argv[0]).name; args=sys.argv[1:]
s['calls'].append([name,*args]); out=''; code=0
if name=='date':
    if args[-1]=='+%s':
        s['clock']+=int(os.environ.get('CLOCK_STEP','1')); out=str(s['clock'])
    elif args[-1]=='+%Y%m%d': out='20261105'
    else: out='20261112T000000Z'
elif name=='curl':
    s['curls']+=1
    if any('github.com/caddyserver/' in arg for arg in args):
        pathlib.Path(args[args.index('-o')+1]).write_text('artifact')
    elif any('127.0.0.1:3000/network.json' in arg for arg in args):
        code=1 if os.environ.get('FAIL_APP_HTTP') else 0
    else: code=0 if s.get('recovered') or (int(os.environ.get('EXIT_STATUS','0'))==0 and s['curls']>int(os.environ.get('READY_AFTER','0'))) else 1
elif name=='sync':
    manifest=pathlib.Path(os.environ.get('CADDY_ROLLBACK_DIR','/nonexistent'))/'manifest'
    phase=manifest.read_text().splitlines()[2] if manifest.exists() else 'prepared'
    code=1 if os.environ.get('FAIL_PRE_ACTIVATION')=='sync' and phase!='prepared' else 0
elif name=='systemctl':
    if args[0] in ['daemon-reload','enable'] and os.environ.get('FAIL_PRE_ACTIVATION')==args[0]: code=1
    elif args[0]=='show':
        if 'CanReload' in args: out='yes'
        if 'ExecMainStatus' in args: out='0' if s.get('recovered') else os.environ.get('EXIT_STATUS','0')
        if 'NRestarts' in args:
            if os.environ.get('RESTART_LOOP'): s['restarts']+=1
            out=str(s['restarts'])
    elif args[0]=='is-failed': code=1
    elif args[0]=='is-active':
        if args[-1]=='caddy':
            config=pathlib.Path(os.environ.get('CADDY_CONFIG','/nonexistent'))
            if os.environ.get('FAIL_CADDY_POST_READY') and config.exists() and config.read_text()=='new config': s['caddy_active']=False
            code=0 if s.get('caddy_active',True) else 3
        else: code=0 if s.get('running',True) else 3
    elif args[0]=='stop':
        if args[-1]=='caddy': s['caddy_active']=False
        else: s['running']=False
    elif args[0] in ['start','restart']:
        if args[-1]=='caddy':
            config=pathlib.Path(os.environ.get('CADDY_CONFIG','/nonexistent'))
            current=config.read_text() if config.exists() else ''
            new=current=='new config'
            s['caddy_active']=False
            code=1 if (new and os.environ.get('FAIL_NEW_ACTIVATION')) or (not new and os.environ.get('FAIL_OLD_ACTIVATION')) else 0
            if code==0: s['caddy_active']=True; s['caddy_runtime_config']=current
        else:
            code=1 if args[-1]=='glasscoins-app' and os.environ.get('FAIL_APP_START') else 0
            if code==0: s['running']=True
            if args[0]=='start': s['recovered']=True
    elif args[0]=='reload':
        site=pathlib.Path(os.environ.get('MOCK_CADDY_DIR','/nonexistent'))/'sites/l2.caddy'
        config=pathlib.Path(os.environ.get('CADDY_CONFIG','/nonexistent'))
        current=config.read_text() if config.exists() else ''
        code=1 if (os.environ.get('FAIL_RELOAD') and site.exists() and site.read_text()=='new site') or (current=='new config' and os.environ.get('FAIL_NEW_ACTIVATION')) or (current!='new config' and os.environ.get('FAIL_OLD_ACTIVATION')) else 0
        if code==0 and config.exists(): s['caddy_runtime_config']=current
elif name=='caddy':
    code=1 if os.environ.get('FAIL_VALIDATE') and (pathlib.Path(os.environ['MOCK_CADDY_DIR'])/'sites/l2.caddy').read_text()=='new site' else 0
p.write_text(json.dumps(s))
if out: print(out)
sys.exit(code)
'''

class Host:
    def __init__(self, base):
        self.base=base; self.bin=base/'bin'; self.bin.mkdir()
        self.state=base/'state.json'; self.state.write_text(json.dumps(dict(calls=[],clock=0,curls=0,restarts=0,running=True)))
        for name in ['date','curl','systemctl','journalctl','sleep','caddy','flock','sync']:
            path=self.bin/name; path.write_text(MOCK); path.chmod(0o755)
        self.env={**os.environ,'PATH':f"{self.bin}:{os.environ['PATH']}",'HOST_STATE':str(self.state)}
    def run(self, path, *args, **env):
        return subprocess.run(['bash',str(path),*map(str,args)],env={**self.env,**env},capture_output=True,text=True,timeout=20)
    def read(self): return json.loads(self.state.read_text())
