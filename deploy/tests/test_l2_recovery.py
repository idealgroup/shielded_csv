"""Execute deploy control flow with a stateful systemd/clock/HTTP stand-in."""
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import tempfile
import textwrap
import unittest

from test_l2_staging import ROOT, WORKFLOW, step_script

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
    code=0 if s.get('recovered') or (int(os.environ.get('EXIT_STATUS','0'))==0 and s['curls']>int(os.environ.get('READY_AFTER','0'))) else 1
elif name=='sync': code=1 if os.environ.get('FAIL_PRE_ACTIVATION')=='sync' else 0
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
            s['running']=True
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

class Recovery(unittest.TestCase):
    def test_default_deadline_and_delayed_readiness(self):
        with tempfile.TemporaryDirectory() as tmp:
            host=Host(Path(tmp))
            result=host.run(ROOT/'deploy/wait-l2-ready.sh',READY_AFTER='31')
            self.assertEqual(result.returncode,0,result.stderr)
            self.assertGreater(host.read()['curls'],31)
        with tempfile.TemporaryDirectory() as tmp:
            host=Host(Path(tmp))
            result=host.run(ROOT/'deploy/wait-l2-ready.sh',READY_AFTER='99999',CLOCK_STEP='100')
            self.assertEqual(result.returncode,1,result.stderr)
            self.assertGreaterEqual(host.read()['clock'],1800)
            self.assertLessEqual(host.read()['clock'],2100)

    def test_non65_startup_failure_and_restart_loop_fail_promptly(self):
        for env in [dict(EXIT_STATUS='1'),dict(RESTART_LOOP='1',READY_AFTER='99999')]:
            with self.subTest(env=env),tempfile.TemporaryDirectory() as tmp:
                host=Host(Path(tmp)); result=host.run(ROOT/'deploy/wait-l2-ready.sh',**env)
                self.assertEqual(result.returncode,1,result.stderr)
                self.assertLess(host.read()['clock'],10)

    def recovery(self, base, status, script=None):
        host=Host(base); stage=base/'stage'; stage.mkdir(); node=base/'node-l2'; archive=node/'archive'; archive.mkdir(parents=True)
        for name in ['restart-l2-node.sh','wait-l2-ready.sh','rebuild-l2-ledger.sh']:
            shutil.copy2(ROOT/'deploy'/name,stage/name)
        if script: (stage/'restart-l2-node.sh').write_text(script)
        (archive/'state.bin').write_text('old ledger')
        (archive/'bundles.jsonl').write_text('signed unposted blocks')
        (archive/'queue.bin').write_text('signed pending sigil')
        result=host.run(stage/'restart-l2-node.sh',stage,node,EXIT_STATUS=str(status))
        return host,node,result

    def test_only65_rebuilds_and_node_is_stopped_before_reset(self):
        for status in [1,65]:
            with self.subTest(status=status),tempfile.TemporaryDirectory() as tmp:
                host,node,result=self.recovery(Path(tmp),status)
                self.assertEqual(result.returncode,0 if status==65 else 1,result.stderr)
                self.assertEqual((node/'archive/state.bin').exists(),status!=65)
                self.assertEqual((node/'archive/bundles.jsonl').read_text(),'signed unposted blocks')
                self.assertEqual((node/'archive/queue.bin').read_text(),'signed pending sigil')
                actions=[call[1] for call in host.read()['calls'] if call[0]=='systemctl']
                if status==65:
                    self.assertLess(actions.index('stop'),actions.index('start'))
                    backups=list(node.parent.glob('node-l2.bak-20261112T000000Z.*'))
                    self.assertEqual(len(backups),1)
                    self.assertEqual((backups[0]/'state.bin').read_text(),'old ledger')
                else: self.assertNotIn('stop',actions)

    def test_reported_recovery_mutants_are_detected(self):
        original=(ROOT/'deploy/restart-l2-node.sh').read_text()
        for mutation,status in [
            (original.replace('= 65 ] || exit 1','= 65 ] || true'),1),
            (original.replace('  systemctl stop "$unit"\n',''),65),
        ]:
            with tempfile.TemporaryDirectory() as tmp:
                host,node,result=self.recovery(Path(tmp),status,mutation)
                # Each mutation violates a specific assertion of the test above.
                if status==1: self.assertFalse((node/'archive/state.bin').exists())
                else: self.assertNotEqual(result.returncode,0)

    def test_caddy_reload_rolls_back_both_files_without_restart(self):
        for failure in ['FAIL_VALIDATE','FAIL_RELOAD',None]:
            with self.subTest(failure=failure),tempfile.TemporaryDirectory() as tmp:
                base=Path(tmp); host=Host(base); stage=base/'stage'; stage.mkdir(); (stage/'l2.caddy').write_text('new site')
                config=base/'caddy'; (config/'sites').mkdir(parents=True)
                (config/'Caddyfile').write_text('main site\n'); (config/'sites/l2.caddy').write_text('old site')
                admin_socket=socket.socket(socket.AF_UNIX); admin_socket.bind(str(base/'admin.sock'))
                self.addCleanup(admin_socket.close)
                result=host.run(ROOT/'deploy/install-l2-caddy.sh',stage,config,CADDY_LOCK_FILE=str(base/'caddy.lock'),CADDY_ADMIN_SOCK=str(base/'admin.sock'),CADDY_BIN=str(host.bin/'caddy'),MOCK_CADDY_DIR=str(config),**({failure:'1'} if failure else {}))
                self.assertEqual(result.returncode,1 if failure else 0,result.stderr)
                calls=host.read()['calls']
                self.assertFalse(any(c[0]=='systemctl' and c[1] in ['restart','reload-or-restart','start'] for c in calls))
                if failure:
                    self.assertEqual((config/'Caddyfile').read_text(),'main site\n')
                    self.assertEqual((config/'sites/l2.caddy').read_text(),'old site')
                else: self.assertEqual((config/'sites/l2.caddy').read_text(),'new site')

    def test_l2_caddy_refuses_a_pending_main_generation_without_mutation(self):
        for pending in ['snapshot','marker']:
            with self.subTest(pending=pending),tempfile.TemporaryDirectory() as tmp:
                base=Path(tmp); host=Host(base); stage=base/'stage'; stage.mkdir()
                (stage/'l2.caddy').write_text('new site')
                config=base/'caddy'; (config/'sites').mkdir(parents=True)
                (config/'Caddyfile').write_text('pending main config')
                (config/'sites/l2.caddy').write_text('old site')
                snapshot=base/'rollback'; marker=base/'restart-required'
                if pending=='snapshot': snapshot.mkdir(); (snapshot/'ready').touch()
                else: marker.touch()
                result=host.run(ROOT/'deploy/install-l2-caddy.sh',stage,config,CADDY_LOCK_FILE=str(base/'caddy.lock'),CADDY_ROLLBACK_DIR=str(snapshot),CADDY_RESTART_MARKER=str(marker))
                self.assertNotEqual(result.returncode,0)
                self.assertIn('main Caddy deployment is pending',result.stderr)
                self.assertEqual((config/'Caddyfile').read_text(),'pending main config')
                self.assertEqual((config/'sites/l2.caddy').read_text(),'old site')
                self.assertFalse(any(c[0] in ['systemctl','caddy'] for c in host.read()['calls']))

    def test_existing_network_identity_cannot_trigger_an_automatic_rebuild(self):
        source=(ROOT/'deploy/glass_coins_l2.toml').read_text()
        with tempfile.TemporaryDirectory() as tmp:
            base=Path(tmp); old=base/'old'; new=base/'new'; old.write_text(source)
            for text in [source.replace('scan_start_height = 0','scan_start_height = 1'), source.replace('L2_VALIDATOR_PUBKEY','another validator'),source.replace('L2_PUBLISHER_PUBKEY','another publisher')]:
                new.write_text(text)
                result=subprocess.run(['python3',str(ROOT/'deploy/verify-l2-network.py'),str(old),str(new)],capture_output=True,text=True)
                self.assertNotEqual(result.returncode,0)
                self.assertIn('refusing automatic network identity change',result.stderr)
            new.write_text(source)
            subprocess.run(['python3',str(ROOT/'deploy/verify-l2-network.py'),str(old),str(new)],check=True)

    def test_ssh_uses_literal_stdin_payloads(self):
        for name in ['Install and restart the node','Install and restart the app','Install the Caddy site']:
            script=step_script(name).replace('${{ env.L2_STAGE }}','/tmp/stage')
            expected=script.split("<<'REMOTE'\n",1)[1].rsplit('\nREMOTE',1)[0]+'\n'
            with tempfile.TemporaryDirectory() as tmp:
                base=Path(tmp); output=base/'payload'; argv=base/'args'
                (base/'ssh').write_text('#!/usr/bin/env python3\nimport json,os,pathlib,sys\npathlib.Path(os.environ["ARGS"]).write_text(json.dumps(sys.argv[1:]))\npathlib.Path(os.environ["PAYLOAD"]).write_text(sys.stdin.read())\n')
                (base/'ssh').chmod(0o755)
                result=subprocess.run(['bash','-e','-c',script],env={**os.environ,'PATH':f'{base}:{os.environ["PATH"]}','RUNNER_TEMP':str(base),'ARGS':str(argv),'PAYLOAD':str(output)},capture_output=True,text=True)
                self.assertEqual(result.returncode,0,result.stderr)
                self.assertEqual(output.read_text(),expected)
                self.assertEqual(json.loads(argv.read_text())[-4:],['bash','-s','--','/tmp/stage'])
                checked=subprocess.run(['bash','-n'],input=expected,capture_output=True,text=True)
                self.assertEqual(checked.returncode,0,checked.stderr)
                # Apostrophes travel verbatim to the remote parser, including
                # an even pair that used to terminate the outer SSH quote.
                self.assertIn("stage=$1",expected)

    def test_secret_expressions_never_enter_shell_source(self):
        for section in WORKFLOW.read_text().split('      - name: ')[1:]:
            name=section.split('\n',1)[0]
            self.assertNotIn('${{ secrets.',step_script(name),name)

    def test_setup_on_second_machine_refuses_to_replace_keys_or_origin(self):
        for changed_origin in [False, True]:
            with self.subTest(changed_origin=changed_origin),tempfile.TemporaryDirectory() as tmp:
                base=Path(tmp); bin_dir=base/'bin'; bin_dir.mkdir(); log=base/'commands'
                (bin_dir/'gh').write_text('''#!/usr/bin/env python3
import os,pathlib,sys
with pathlib.Path(os.environ['SETUP_LOG']).open('a') as f: f.write(' '.join(sys.argv[1:])+'\\n')
if sys.argv[1:3]==['repo','view']: print('owner/repo')
elif sys.argv[1:3]==['variable','get']:
    print({'L2_SCAN_START_HEIGHT':'100','L2_VALIDATOR_PUBKEY':'11'*32,'L2_PUBLISHER_PUBKEY':'22'*32}.get(sys.argv[3],''))
''')
                # None of these may execute before identity is established.
                for name in ['openssl','ssh','ssh-keygen','ssh-keyscan','curl']:
                    (bin_dir/name).write_text('#!/bin/sh\necho unexpected external action >&2\nexit 77\n')
                for path in bin_dir.iterdir(): path.chmod(0o755)
                key_dir=base/'new-machine'
                result=subprocess.run(['bash',str(ROOT/'deploy/setup-l2-demo.sh'),'--host','example.test','--scan-start-height','101' if changed_origin else '100','--no-deploy'],env={**os.environ,'PATH':f'{bin_dir}:{os.environ["PATH"]}','SETUP_LOG':str(log),'L2_DEMO_DIR':str(key_dir)},capture_output=True,text=True)
                self.assertNotEqual(result.returncode,0)
                self.assertIn('refusing to change' if changed_origin else 'refusing to generate replacement keys',result.stderr)
                self.assertFalse(key_dir.exists())
                self.assertNotIn('variable set',log.read_text())
                self.assertNotIn('secret set',log.read_text())

    def setup_host_key_fixture(self, base, main_pin="", remote_key=None, remote_failure=False):
        # Execute the entire setup script, with no network calls or real keys.
        # ssh-keygen remains real so malformed authenticated responses are
        # rejected by the same parser that production uses.
        public = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAINdamAGCsQq31Uv+08lkBzoO4XLz2qYjJa8CGmj3B1Ea"
        commands=base/'bin'; commands.mkdir(); log=base/'commands.jsonl'
        keys=base/'keys'; keys.mkdir()
        for name,pub in [('validator','11'*32),('publisher','22'*32),('da','33'*32)]:
            (keys/(name+'.secret')).write_text('fixture-only-secret')
            (keys/(name+'.pub')).write_text(pub)
        (keys/'deploy_key').write_text('fixture-only-deploy-key')
        (keys/'deploy_key.pub').write_text(public)
        standin=r'''#!/usr/bin/env python3
import json,os,pathlib,sys
name=pathlib.Path(sys.argv[0]).name; args=sys.argv[1:]
with pathlib.Path(os.environ['SETUP_LOG']).open('a') as f: f.write(json.dumps([name,*args])+'\n')
if name=='gh':
    if args[:2]==['repo','view']: print('owner/repo')
    elif args[:2]==['variable','get']:
        print({'L2_SCAN_START_HEIGHT':'100','L2_VALIDATOR_PUBKEY':'11'*32,'L2_PUBLISHER_PUBKEY':'22'*32,'DEPLOY_HOST_KEY':os.environ['MAIN_PIN']}.get(args[2],''))
    elif args[:2]==['secret','set']: sys.stdin.read()
elif name=='ssh':
    if args[-1]=='cat /etc/ssh/ssh_host_ed25519_key.pub':
        if os.environ['REMOTE_FAILURE']=='1': sys.exit(73)
        print(os.environ['REMOTE_KEY'])
elif name=='ssh-keyscan': print('example.test ssh-ed25519 attacker-key-from-unauthenticated-scan')
else: sys.exit('unexpected external action: '+name)
'''
        for name in ['gh','ssh','ssh-keyscan','openssl','curl']:
            path=commands/name; path.write_text(standin); path.chmod(0o755)
        result=subprocess.run(['bash',str(ROOT/'deploy/setup-l2-demo.sh'),'--host','example.test','--scan-start-height','100','--no-deploy'],env={**os.environ,'PATH':f'{commands}:{os.environ["PATH"]}','SETUP_LOG':str(log),'L2_DEMO_DIR':str(keys),'MAIN_PIN':main_pin,'REMOTE_KEY':public+' authenticated host comment' if remote_key is None else remote_key,'REMOTE_FAILURE':str(int(remote_failure))},capture_output=True,text=True)
        records=[json.loads(line) for line in log.read_text().splitlines()]
        return result,records,public

    def test_setup_pins_the_key_from_authenticated_ssh_instead_of_a_fresh_scan(self):
        for main_pin in ['', 'other.test ssh-ed25519 main-host-key', 'example.test ssh-ed25519 stale-main-pin']:
            with self.subTest(main_pin=main_pin),tempfile.TemporaryDirectory() as tmp:
                result,calls,public=self.setup_host_key_fixture(Path(tmp),main_pin)
                self.assertEqual(result.returncode,0,result.stderr)
                pins=[c[-1] for c in calls if c[:4]==['gh','variable','set','DEPLOY_HOST_KEY']]
                self.assertEqual(pins,['example.test '+public])
                self.assertFalse(any(c[0]=='ssh-keyscan' for c in calls))
                lookup=[c for c in calls if c[0]=='ssh' and c[-1]=='cat /etc/ssh/ssh_host_ed25519_key.pub']
                self.assertEqual(len(lookup),1)
                self.assertIn('StrictHostKeyChecking=yes',lookup[0])
                self.assertLess(calls.index(lookup[0]),next(i for i,c in enumerate(calls) if c[:3]==['gh','secret','set']))
                self.assertNotIn('fixture-only-secret',result.stdout+result.stderr)

    def test_setup_refuses_unreadable_or_malformed_authenticated_host_keys_before_github_writes(self):
        public="ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAINdamAGCsQq31Uv+08lkBzoO4XLz2qYjJa8CGmj3B1Ea"
        for key,failure in [('',True),('',False),('ssh-rsa AAAA',False),('ssh-ed25519 not-a-key',False),(public+'\n'+public,False)]:
            with self.subTest(key=key,failure=failure),tempfile.TemporaryDirectory() as tmp:
                result,calls,_=self.setup_host_key_fixture(Path(tmp),remote_key=key,remote_failure=failure)
                self.assertNotEqual(result.returncode,0)
                self.assertIn('authenticated SSH host key',result.stderr)
                self.assertFalse(any(c[0]=='ssh-keyscan' for c in calls))
                self.assertFalse(any(c[:3] in [['gh','variable','set'],['gh','secret','set']] or c[:2]==['gh','api'] for c in calls))

    def test_dated_l2_backups_are_actually_pruned(self):
        with tempfile.TemporaryDirectory() as tmp:
            base=Path(tmp); host=Host(base)
            old=base/'node-l2.bak-20260101T000000Z.ABCDEFGH'; old.mkdir()
            recent=base/'node-l2.bak-20261112T000000Z.ABCDEFGH'; recent.mkdir()
            (old/'state.bin').write_text('old ledger')
            script=base/'prune'; script.write_text((ROOT/'deploy/glasscoins-prune').read_text().replace('/var/lib/glasscoins',str(base)))
            result=host.run(script)
            self.assertEqual(result.returncode,0,result.stderr)
            self.assertFalse(old.exists())
            self.assertTrue(recent.exists())

    def test_private_caddy_admin_socket_and_reload_unit_are_shipped(self):
        config=(ROOT/'deploy/Caddyfile').read_text()
        unit=(ROOT/'deploy/caddy.service').read_text()
        self.assertIn('admin unix//run/caddy/admin.sock',config)
        self.assertIn('RuntimeDirectoryMode=0700',unit)
        self.assertIn('ExecReload=/usr/local/bin/caddy reload',unit)
        self.assertIn('--address unix//run/caddy/admin.sock',unit)

    def main_caddy_install_fixture(self, base, binary_changed, unit_changed, *, active=True, admin=True, validate_failure=False, existing=True):
        # Execute the production workflow's remote install body, which invokes
        # the shipped transaction helpers. Only host paths/artifacts are fake.
        workflow=(ROOT/'.github/workflows/deploy.yml').read_text()
        section=workflow.split('      - name: Install Caddy\n',1)[1].split('\n      - ',1)[0]
        body=textwrap.dedent(section.split('        run: |\n',1)[1])
        remote=body.split("deploy '\n",1)[1].rsplit("\n'",1)[0]
        host=Host(base)
        stage=base/'stage'; stage.mkdir()
        for name in ['install-caddy.sh','prepare-caddy.sh','rollback-caddy.sh','activate-caddy.sh']:
            shutil.copy2(ROOT/'deploy'/name,stage/name)
        config=base/'config'; config.mkdir()
        unit=base/'installed-caddy.service'
        current_unit=(ROOT/'deploy/caddy.service').read_text()
        unit.write_text('old unit' if unit_changed else current_unit)
        (config/'Caddyfile').write_text('old config')
        (stage/'caddy.service').write_text(current_unit)
        (stage/'Caddyfile').write_text('new config')
        installed=base/'installed-caddy'
        next_binary=base/'next-caddy'
        def binary(version):
            return '#!/bin/sh\nif [ "$1" = version ]; then echo "v'+version+' fixture"; elif [ "$1" = validate ] && [ -n "${FAIL_NEW_VALIDATE:-}" ] && grep -q "^new config$" "$3"; then exit 1; fi\n'
        installed.write_text(binary('2.11.0' if binary_changed else '2.11.1')); installed.chmod(0o755)
        next_binary.write_text(binary('2.11.1')); next_binary.chmod(0o755)
        originals={name:path.read_bytes() for name,path in [('binary',installed),('unit',unit),('config',config/'Caddyfile')]}
        if not existing:
            for path in [installed,unit,config/'Caddyfile']: path.unlink()
            originals={}
        (host.bin/'curl').write_text('#!/bin/sh\nwhile [ "$1" != -o ]; do shift; done\nprintf artifact > "$2"\n')
        (host.bin/'sha512sum').write_text('#!/bin/sh\ncat >/dev/null\n')
        (host.bin/'id').write_text('#!/bin/sh\nexit 0\n')
        (host.bin/'tar').write_text("#!/usr/bin/env python3\nimport os,pathlib,shutil,sys\nshutil.copy2(os.environ['CADDY_NEXT_BINARY'],pathlib.Path(sys.argv[sys.argv.index('-C')+1])/'caddy')\n")
        for name in ['curl','sha512sum','id','tar']: (host.bin/name).chmod(0o755)
        marker=config/'restart-required'
        snapshot=base/'rollback'
        host.env.update(CADDY_BIN=str(installed),CADDY_UNIT=str(unit),CADDY_CONFIG=str(config/'Caddyfile'),CADDY_RESTART_MARKER=str(marker),CADDY_ROLLBACK_DIR=str(snapshot),CADDY_NEXT_BINARY=str(next_binary),CADDY_HEALTH_DELAY='0')
        state=host.read(); state['caddy_active']=active; state['caddy_runtime_config']='old config' if active else ''; host.state.write_text(json.dumps(state))
        for old,new in {'${{ env.STAGE }}':str(stage),'${{ env.CADDY_VERSION }}':'2.11.1','${{ env.CADDY_SHA512 }}':'fixture','/run/lock/glasscoins-caddy.lock':str(base/'caddy.lock')}.items(): remote=remote.replace(old,new)
        script=base/'install-caddy'; script.write_text(remote)
        result=host.run(script,**({'FAIL_NEW_VALIDATE':'1'} if validate_failure else {}))
        self.assertEqual(result.returncode,1 if validate_failure else 0,result.stderr)
        admin_path=base/'admin.sock'
        if admin:
            admin_socket=socket.socket(socket.AF_UNIX); admin_socket.bind(str(admin_path)); self.addCleanup(admin_socket.close)
        host.env['CADDY_ADMIN_SOCK']=str(admin_path)
        return host,marker,snapshot,script,originals

    def assert_caddy_originals(self, host, originals):
        for name,env in [('binary','CADDY_BIN'),('unit','CADDY_UNIT'),('config','CADDY_CONFIG')]:
            path=Path(host.env[env])
            if name in originals: self.assertEqual(path.read_bytes(),originals[name],name)
            else: self.assertFalse(path.exists(),name)

    def test_main_caddy_activates_binary_and_unit_changes_but_reloads_config(self):
        workflow=(ROOT/'.github/workflows/deploy.yml').read_text()
        for helper in ['install-caddy.sh','prepare-caddy.sh','rollback-caddy.sh','activate-caddy.sh']:
            self.assertIn('deploy/'+helper,workflow)
        self.assertIn('bash "$stage/install-caddy.sh"',workflow)
        self.assertIn('bash "$stage/activate-caddy.sh"',workflow)
        for binary_changed,unit_changed in [(True,False),(False,True),(False,False)]:
            with self.subTest(binary=binary_changed,unit=unit_changed),tempfile.TemporaryDirectory() as tmp:
                host,marker,snapshot,_,originals=self.main_caddy_install_fixture(Path(tmp),binary_changed,unit_changed)
                self.assertEqual(marker.exists(),binary_changed or unit_changed)
                self.assertTrue((snapshot/'ready').exists())
                for name,contents in originals.items(): self.assertEqual((snapshot/name).read_bytes(),contents)
                result=host.run(ROOT/'deploy/activate-caddy.sh',marker)
                self.assertEqual(result.returncode,0,result.stderr)
                actions=[c[1] for c in host.read()['calls'] if c[0]=='systemctl' and c[-1]=='caddy']
                expected='restart' if binary_changed or unit_changed else 'reload'
                self.assertIn(expected,actions)
                self.assertNotIn('reload' if expected=='restart' else 'restart',actions)
                self.assertTrue(host.read()['caddy_active'])
                self.assertEqual(host.read()['caddy_runtime_config'],'new config')
                self.assertFalse(marker.exists())
                self.assertFalse(snapshot.exists())

    def test_main_caddy_inactive_start_and_missing_admin_socket_branches(self):
        for active,admin,expected in [(False,True,'start'),(True,False,'restart')]:
            with self.subTest(active=active,admin=admin),tempfile.TemporaryDirectory() as tmp:
                host,marker,snapshot,_,_=self.main_caddy_install_fixture(Path(tmp),False,False,active=active,admin=admin)
                self.assertFalse(marker.exists())
                result=host.run(ROOT/'deploy/activate-caddy.sh',marker)
                self.assertEqual(result.returncode,0,result.stderr)
                actions=[c[1] for c in host.read()['calls'] if c[0]=='systemctl' and c[-1]=='caddy']
                self.assertIn(expected,actions)
                self.assertNotIn('reload',actions)
                self.assertTrue(host.read()['caddy_active'])
                self.assertFalse(snapshot.exists())

    def test_main_caddy_interrupted_install_cannot_lose_restart_requirement(self):
        for binary_changed,unit_changed,fails in [(True,False,False),(False,True,False),(True,True,True)]:
            with self.subTest(binary=binary_changed,unit=unit_changed,fails=fails),tempfile.TemporaryDirectory() as tmp:
                host,marker,snapshot,install_script,originals=self.main_caddy_install_fixture(Path(tmp),binary_changed,unit_changed)
                # Model a lost marker after files were replaced, then retry the
                # actual install phase: files now match the requested release.
                marker.unlink()
                result=host.run(install_script)
                self.assertEqual(result.returncode,0,result.stderr)
                self.assertFalse(marker.exists())
                result=host.run(ROOT/'deploy/activate-caddy.sh',marker,**({'FAIL_NEW_ACTIVATION':'1'} if fails else {}))
                self.assertEqual(result.returncode,1 if fails else 0,result.stderr)
                actions=[c[1] for c in host.read()['calls'] if c[0]=='systemctl' and c[-1]=='caddy']
                self.assertIn('restart',actions)
                self.assertNotIn('reload',actions)
                self.assertTrue(host.read()['caddy_active'])
                if fails: self.assert_caddy_originals(host,originals)
                self.assertFalse(snapshot.exists())

    def test_failed_main_caddy_activation_restores_previous_generation_and_availability(self):
        for binary_changed,unit_changed,active,admin in [(True,False,True,True),(False,True,True,True),(False,False,True,False),(False,False,True,True),(False,False,False,True)]:
            with self.subTest(binary=binary_changed,unit=unit_changed,active=active,admin=admin),tempfile.TemporaryDirectory() as tmp:
                host,marker,snapshot,_,originals=self.main_caddy_install_fixture(Path(tmp),binary_changed,unit_changed,active=active,admin=admin)
                result=host.run(ROOT/'deploy/activate-caddy.sh',marker,FAIL_NEW_ACTIVATION='1')
                self.assertNotEqual(result.returncode,0)
                self.assert_caddy_originals(host,originals)
                self.assertEqual(host.read()['caddy_active'],active)
                if active: self.assertEqual(host.read()['caddy_runtime_config'],'old config')
                self.assertFalse(marker.exists())
                self.assertFalse(snapshot.exists())

    def test_main_caddy_failed_post_start_health_check_rolls_back(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,marker,snapshot,_,originals=self.main_caddy_install_fixture(Path(tmp),True,False)
            result=host.run(ROOT/'deploy/activate-caddy.sh',marker,FAIL_CADDY_POST_READY='1')
            self.assertNotEqual(result.returncode,0)
            self.assert_caddy_originals(host,originals)
            self.assertTrue(host.read()['caddy_active'])
            self.assertEqual(host.read()['caddy_runtime_config'],'old config')
            self.assertFalse(snapshot.exists())

    def test_main_caddy_validation_failure_restores_without_stopping_old_daemon(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,marker,snapshot,_,originals=self.main_caddy_install_fixture(Path(tmp),True,True,validate_failure=True)
            self.assert_caddy_originals(host,originals)
            self.assertTrue(host.read()['caddy_active'])
            actions=[c[1] for c in host.read()['calls'] if c[0]=='systemctl']
            self.assertFalse(any(action in ['stop','start','restart'] for action in actions))
            self.assertFalse(marker.exists())
            self.assertFalse(snapshot.exists())

    def test_main_caddy_pre_activation_failure_keeps_the_old_daemon_serving(self):
        for command in ['daemon-reload','enable','sync']:
            with self.subTest(command=command),tempfile.TemporaryDirectory() as tmp:
                host,marker,snapshot,_,originals=self.main_caddy_install_fixture(Path(tmp),True,True)
                result=host.run(ROOT/'deploy/activate-caddy.sh',marker,FAIL_PRE_ACTIVATION=command)
                self.assertNotEqual(result.returncode,0)
                self.assert_caddy_originals(host,originals)
                self.assertTrue(host.read()['caddy_active'])
                self.assertEqual(host.read()['caddy_runtime_config'],'old config')
                actions=[c[1] for c in host.read()['calls'] if c[0]=='systemctl']
                self.assertFalse(any(action in ['stop','start','restart','reload'] for action in actions))
                if command in ['daemon-reload','sync']:
                    self.assertTrue(marker.exists())
                    self.assertTrue((snapshot/'ready').exists())
                    self.assertIn('retained recovery snapshot',result.stderr)
                else:
                    self.assertFalse(marker.exists())
                    self.assertFalse(snapshot.exists())

    def test_main_caddy_pending_runtime_attempt_is_not_treated_as_unactivated(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,marker,snapshot,_,originals=self.main_caddy_install_fixture(Path(tmp),True,True)
            # The prior process could have activated the new generation before
            # it died. A preparation failure now must restore its old runtime.
            (snapshot/'activation-attempted').touch()
            state=host.read(); state['caddy_runtime_config']='new config'; host.state.write_text(json.dumps(state))
            result=host.run(ROOT/'deploy/activate-caddy.sh',marker,FAIL_PRE_ACTIVATION='sync')
            self.assertNotEqual(result.returncode,0)
            self.assert_caddy_originals(host,originals)
            self.assertTrue(host.read()['caddy_active'])
            self.assertEqual(host.read()['caddy_runtime_config'],'old config')
            actions=[c[1] for c in host.read()['calls'] if c[0]=='systemctl']
            self.assertIn('stop',actions)
            self.assertIn('start',actions)
            self.assertTrue(marker.exists())
            self.assertTrue((snapshot/'ready').exists())

    def test_main_caddy_rollback_restores_the_prior_inactive_state(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,marker,snapshot,_,originals=self.main_caddy_install_fixture(Path(tmp),False,False,active=False)
            # A service started by an operator between SSH phases must not
            # override the saved inactive state if this activation fails.
            state=host.read(); state['caddy_active']=True; state['caddy_runtime_config']='new config'; host.state.write_text(json.dumps(state))
            result=host.run(ROOT/'deploy/activate-caddy.sh',marker,FAIL_NEW_ACTIVATION='1')
            self.assertNotEqual(result.returncode,0)
            self.assert_caddy_originals(host,originals)
            self.assertFalse(host.read()['caddy_active'])
            self.assertFalse(snapshot.exists())

    def test_main_caddy_snapshot_survives_separate_install_phases_and_failed_rollback(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,marker,snapshot,install_script,originals=self.main_caddy_install_fixture(Path(tmp),True,True)
            # A retry between SSH phases must not overwrite the old generation
            # with the now-installed binary, unit and config.
            result=host.run(install_script)
            self.assertEqual(result.returncode,0,result.stderr)
            for name,contents in originals.items(): self.assertEqual((snapshot/name).read_bytes(),contents)
            result=host.run(ROOT/'deploy/activate-caddy.sh',marker,FAIL_NEW_ACTIVATION='1',FAIL_OLD_ACTIVATION='1')
            self.assertNotEqual(result.returncode,0)
            self.assertFalse(host.read()['caddy_active'])
            self.assertTrue(marker.exists())
            self.assertTrue((snapshot/'ready').exists())
            self.assertIn('retained recovery snapshot',result.stderr)
            for name,contents in originals.items(): self.assertEqual((snapshot/name).read_bytes(),contents)
            # A later activation can still recover the previous generation.
            result=host.run(ROOT/'deploy/rollback-caddy.sh',marker,'restart')
            self.assertEqual(result.returncode,0,result.stderr)
            self.assertTrue(host.read()['caddy_active'])
            self.assert_caddy_originals(host,originals)
            self.assertFalse(marker.exists())
            self.assertFalse(snapshot.exists())

    def test_failed_main_caddy_rollback_reload_retains_recoverable_snapshot(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,marker,snapshot,_,originals=self.main_caddy_install_fixture(Path(tmp),False,False)
            result=host.run(ROOT/'deploy/activate-caddy.sh',marker,FAIL_NEW_ACTIVATION='1',FAIL_OLD_ACTIVATION='1')
            self.assertNotEqual(result.returncode,0)
            self.assert_caddy_originals(host,originals)
            self.assertTrue(host.read()['caddy_active'])
            self.assertEqual(host.read()['caddy_runtime_config'],'old config')
            self.assertTrue(marker.exists())
            self.assertTrue((snapshot/'ready').exists())
            self.assertIn('retained recovery snapshot',result.stderr)
            result=host.run(ROOT/'deploy/rollback-caddy.sh',marker,'reload')
            self.assertEqual(result.returncode,0,result.stderr)
            self.assertFalse(marker.exists())
            self.assertFalse(snapshot.exists())

    def test_failed_first_caddy_start_restores_absence(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,marker,snapshot,_,originals=self.main_caddy_install_fixture(Path(tmp),True,True,active=False,existing=False)
            result=host.run(ROOT/'deploy/activate-caddy.sh',marker,FAIL_NEW_ACTIVATION='1')
            self.assertNotEqual(result.returncode,0)
            self.assert_caddy_originals(host,originals)
            self.assertFalse(host.read()['caddy_active'])
            self.assertFalse(snapshot.exists())
