"""Mock host commands for the Caddy transaction; never invoke host services."""
import json
import os
from pathlib import Path
import subprocess
import re
import textwrap

ROOT = Path(__file__).resolve().parents[2]

def workflow_step(name, workflow="deploy.yml"):
    source=(ROOT/".github/workflows"/workflow).read_text()
    lines=source.splitlines(keepends=True)
    marker="      - name: "+name
    start=next(index for index,line in enumerate(lines) if line.rstrip('\r\n')==marker)
    end=start+1
    # A step ends at either the next list item or the next job. A heredoc's
    # content remains indented inside run and must be preserved verbatim.
    while end<len(lines):
        line=lines[end]
        if line.strip() and len(line)-len(line.lstrip())<=6:
            break
        end+=1
    section=''.join(lines[start+1:end])
    body=section.split("        run: ",1)[1]
    return textwrap.dedent(body[2:]) if body.startswith("|\n") else body.strip()+"\n"

def remote_step(name):
    return textwrap.dedent(re.split(r"(?m)^\s*'\s*$",workflow_step(name).split("deploy '\n",1)[1],maxsplit=1)[0])

MOCK = r'''#!/usr/bin/env python3
import json, os, pathlib, sys
p=pathlib.Path(os.environ['HOST_STATE'])
s=json.loads(p.read_text()); name=pathlib.Path(sys.argv[0]).name; args=sys.argv[1:]
s['calls'].append([name,*args]); out=''; code=0
if name=='curl':
    s['curls']+=1
    if any('github.com/caddyserver/' in arg for arg in args):
        pathlib.Path(args[args.index('-o')+1]).write_text('artifact')
    else: code=1 if os.environ.get('FAIL_HTTPS') or (os.environ.get('FAIL_NODE_HTTPS') and any('/'+part+'/health' in arg for part in ['vrpc','validator','courier'] for arg in args)) else 0
elif name=='sync':
    manifest=pathlib.Path(os.environ.get('CADDY_ROLLBACK_DIR','/nonexistent'))/'manifest'
    if os.environ.get('FAIL_HEALTHY_SYNC') and manifest.exists() and manifest.read_text().splitlines()[2]=='healthy': code=1
elif name=='systemctl':
    activity_query=args[0]=='is-active' or (args[0]=='show' and any('ActiveState' in arg for arg in args))
    if activity_query: s['activity_queries']=s.get('activity_queries',0)+1
    query_number=s.get('activity_queries',0)
    if activity_query and query_number==int(os.environ.get('FAIL_ACTIVITY_QUERY','0')):
        code=1
    elif activity_query and args[0]=='show' and query_number==int(os.environ.get('ACTIVITY_QUERY_OUTPUT_AT','0')):
        out=os.environ.get('ACTIVITY_QUERY_OUTPUT','')
    elif args[0]=='daemon-reload':
        manifest=pathlib.Path(os.environ['CADDY_ROLLBACK_DIR'])/'manifest'
        phase=manifest.read_text().splitlines()[2] if manifest.exists() else ''
        if os.environ.get('FAIL_PRE_ACTIVATION')==args[0] or (os.environ.get('FAIL_ROLLBACK_DAEMON_RELOAD') and phase=='rollback'): code=1
        else:
            change=os.environ.get('CHANGE_DURING_PREPARED_RECOVERY')
            if phase=='rollback-prepared' and change:
                s['caddy_active']=change!='inactive'
                s['caddy_invocation']='3'*32
    elif args[0]=='show' and any('ActiveState' in arg for arg in args):
        out='active' if s.get('caddy_active',True) else 'inactive'
    elif args[0]=='show' and 'InvocationID' in args:
        s['invocation_queries']=s.get('invocation_queries',0)+1
        if s['invocation_queries']==int(os.environ.get('FAIL_INVOCATION_QUERY','0')):
            code=1
        elif s['invocation_queries']==int(os.environ.get('INVOCATION_QUERY_OUTPUT_AT','0')):
            out=os.environ.get('INVOCATION_QUERY_OUTPUT','')
        else:
            out=s.get('caddy_invocation','') if s.get('caddy_active') else ''
    elif args[0]=='is-enabled':
        out=s.get('enable_state','enabled' if s.get('enabled') else 'disabled')
        code=0 if out in ['enabled','enabled-runtime','static','indirect','alias','generated','transient'] else 1
    elif args[0]=='enable':
        s['enabled']=True; s['enable_state']='enabled-runtime' if '--runtime' in args else 'enabled'
        if os.environ.get('FAIL_ENABLE'): code=1
    elif args[0]=='disable': s['enabled']=False; s['enable_state']='disabled'
    elif args[0]=='mask': s['enable_state']='masked-runtime' if '--runtime' in args else 'masked'
    elif args[0]=='unmask': s['enable_state']='disabled'
    elif args[0]=='is-active':
        if args[-1]=='caddy':
            config=pathlib.Path(os.environ.get('CADDY_CONFIG','/nonexistent'))
            if os.environ.get('FAIL_CADDY_POST_READY') and config.exists() and config.read_text()=='new config': s['caddy_active']=False
            code=0 if s.get('caddy_active',True) else 3
    elif args[0]=='stop':
        if args[-1]=='caddy':
            if os.environ.get('FAIL_STOP_ONCE') and not s.get('stop_failed'):
                s['stop_failed']=True; code=1
            elif not s.get('caddy_active',True) and not pathlib.Path(os.environ.get('CADDY_UNIT','/nonexistent')).exists():
                code=5
            else: s['caddy_active']=False
    elif args[0]=='start' and s.get('caddy_active',True):
        pass  # systemctl start is a no-op for an already active unit.
    elif args[0] in ['start','restart']:
        if args[-1]=='caddy':
            config=pathlib.Path(os.environ.get('CADDY_CONFIG','/nonexistent'))
            current=config.read_text() if config.exists() else ''
            new=current=='new config'
            s['caddy_active']=False
            code=1 if (new and os.environ.get('FAIL_NEW_ACTIVATION')) or (not new and os.environ.get('FAIL_OLD_ACTIVATION')) else 0
            if code==0:
                s['caddy_active']=True; s['caddy_runtime_config']=current
                s['invocation_count']=s.get('invocation_count',1)+1
                s['caddy_invocation']=format(s['invocation_count'],'032x')
    elif args[0]=='reload':
        config=pathlib.Path(os.environ['CADDY_CONFIG'])
        current=config.read_text() if config.exists() else ''
        code=1 if (current=='new config' and os.environ.get('FAIL_NEW_ACTIVATION')) or (current!='new config' and os.environ.get('FAIL_OLD_ACTIVATION')) else 0
        if code==0 and config.exists(): s['caddy_runtime_config']=current
p.write_text(json.dumps(s))
if out: print(out)
sys.exit(code)
'''

class Host:
    def __init__(self, base):
        self.base=base; self.bin=base/'bin'; self.bin.mkdir()
        self.state=base/'state.json'; self.state.write_text(json.dumps(dict(calls=[],curls=0)))
        for name in ['curl','systemctl','sleep','flock','sync']:
            path=self.bin/name; path.write_text(MOCK); path.chmod(0o755)
        self.env={**os.environ,'PATH':f"{self.bin}:{os.environ['PATH']}",'HOST_STATE':str(self.state)}
    def run(self, path, *args, input='accept\n', **env):
        return subprocess.run(['bash',str(path),*map(str,args)],env={**self.env,**env},input=input,capture_output=True,text=True,timeout=60)
    def read(self): return json.loads(self.state.read_text())
