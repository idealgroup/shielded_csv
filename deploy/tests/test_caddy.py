"""Run the shared-host Caddy transaction of the main deploy (deploy/caddy-transaction.sh)."""
import json
import os
import select
import subprocess
import sys
from pathlib import Path
import shutil
import shlex
import socket
import tempfile
import unittest

from deploy_test_support import Host, MOCK, ROOT, remote_step


class Caddy(unittest.TestCase):
    def fixture(self, base, binary_changed=True, unit_changed=True, *, active=True, admin=True, existing=True):
        host=Host(base)
        systemctl=host.bin/'systemctl'
        systemctl.write_text(systemctl.read_text().replace("    elif args[0]=='reload':\n", "    elif args[0]=='reload':\n        if not s.get('caddy_active',True):\n            p.write_text(json.dumps(s)); sys.exit(1)\n"))
        stage=base/'stage'; stage.mkdir()
        shutil.copy2(ROOT/'deploy/caddy-transaction.sh',stage/'caddy-transaction.sh')
        shutil.copy2(ROOT/'deploy/recover-l2-caddy.sh',stage/'recover-l2-caddy.sh')
        config=base/'config'; config.mkdir()
        unit=base/'installed-caddy.service'
        desired_unit=(ROOT/'deploy/caddy.service').read_text()
        unit.write_text('old unit' if unit_changed else desired_unit)
        (config/'Caddyfile').write_text('old config')
        (stage/'caddy.service').write_text(desired_unit)
        (stage/'Caddyfile').write_text('new config')
        installed=base/'installed-caddy'; next_binary=base/'next-caddy'
        def binary(version):
            return '''#!/bin/sh
if [ "$1" = version ]; then echo "vVERSION fixture"
elif [ "$1" = validate ]; then
  for site in "$(dirname "$3")"/sites/*.caddy; do
    if [ -f "$site" ] && grep -q '^broken site$' "$site"; then
      echo 'invalid shared site' >&2
      exit 1
    fi
  done
  if grep -q '^new config$' "$3"; then
    if [ -n "${KILL_AFTER_VALIDATE:-}" ]; then kill -KILL "$PPID"; exit 1; fi
    if [ -n "${FAIL_NEW_VALIDATE:-}" ]; then exit 1; fi
  elif [ -n "${FAIL_OLD_VALIDATE:-}" ]; then
    exit 1
  fi
fi
'''.replace('VERSION',version)
        installed.write_text(binary('2.11.0' if binary_changed else '2.11.1')); installed.chmod(0o755)
        next_binary.write_text(binary('2.11.1')); next_binary.chmod(0o755)
        originals={name:path.read_bytes() for name,path in [('binary',installed),('unit',unit),('config',config/'Caddyfile')]}
        if not existing:
            for path in [installed,unit,config/'Caddyfile']: path.unlink()
            originals={}
        real_rm=shutil.which('rm')
        (host.bin/'rm').write_text('''#!/usr/bin/env python3
import os,pathlib,subprocess,sys
args=sys.argv[1:]
if os.environ.get('FAIL_SNAPSHOT_CLEANUP') and any(pathlib.Path(a).name.startswith('.caddy-complete.') for a in args):
    for arg in args:
        path=pathlib.Path(arg)
        if path.name.startswith('.caddy-complete.'):
            (path/'binary').unlink(missing_ok=True)
    sys.exit(74)
sys.exit(subprocess.run([REAL,*args]).returncode)
'''.replace('REAL',repr(real_rm)))
        (host.bin/'rm').chmod(0o755)
        real_cp=shutil.which('cp')
        (host.bin/'cp').write_text("#!/usr/bin/env python3\nimport os,pathlib,subprocess,sys\nargs=sys.argv[1:]\nsource=pathlib.Path(args[-2])\nif source.parent==pathlib.Path(os.environ['CADDY_ROLLBACK_DIR']) and source.name==os.environ.get('FAIL_RESTORE_COPY'):\n    sys.exit(74)\nsys.exit(subprocess.run([REAL,*args]).returncode)\n".replace('REAL',repr(real_cp)))
        (host.bin/'cp').chmod(0o755)
        real_mktemp=shutil.which('mktemp')
        (host.bin/'mktemp').write_text("#!/usr/bin/env python3\nimport os,pathlib,subprocess,sys\nmarker=pathlib.Path(os.environ['HOST_STATE']+'.mktemp-failed')\nif os.environ.get('FAIL_MANIFEST_MKTEMP') and any('/manifest.' in a for a in sys.argv[1:]) and not marker.exists():\n    marker.touch()\n    sys.exit(73)\nsys.exit(subprocess.run([REAL,*sys.argv[1:]]).returncode)\n".replace('REAL',repr(real_mktemp)))
        (host.bin/'mktemp').chmod(0o755)
        real_install=shutil.which('install')
        (host.bin/'install').write_text('''#!/usr/bin/env python3
import subprocess,sys
args=sys.argv[1:]; out=[]
while args:
    arg=args.pop(0)
    if arg in ['-o','-g']: args.pop(0)
    else: out.append(arg)
sys.exit(subprocess.run([REAL,*out]).returncode)
'''.replace('REAL',repr(real_install)))
        (host.bin/'sha512sum').write_text('#!/bin/sh\ncat >/dev/null\n')
        (host.bin/'id').write_text('#!/bin/sh\nexit 0\n')
        (host.bin/'tar').write_text("#!/usr/bin/env python3\nimport os,pathlib,shutil,sys\np=pathlib.Path(sys.argv[sys.argv.index('-C')+1]);p.mkdir(parents=True,exist_ok=True)\nshutil.copy2(os.environ['CADDY_NEXT_BINARY'],p/'caddy')\n")
        for name in ['install','sha512sum','id','tar']: (host.bin/name).chmod(0o755)
        snapshot=base/'rollback'; admin_path=base/'admin.sock'
        if admin:
            listener=socket.socket(socket.AF_UNIX); self.addCleanup(listener.close); listener.bind(str(admin_path))
        host.env.update(CADDY_BIN=str(installed),CADDY_UNIT=str(unit),CADDY_CONFIG=str(config/'Caddyfile'),CADDY_ROLLBACK_DIR=str(snapshot),CADDY_LOCK_FILE=str(base/'caddy.lock'),CADDY_NEXT_BINARY=str(next_binary),CADDY_HEALTH_DELAY='0',CADDY_ADMIN_SOCK=str(admin_path))
        state=host.read(); state['caddy_active']=active; state['caddy_runtime_config']='old config' if active else ''; state['caddy_invocation']='1'*32 if active else ''; host.state.write_text(json.dumps(state))
        script=base/'caddy-step'
        script.write_text('exec bash '+shlex.join([str(stage/'caddy-transaction.sh'),'deploy',str(stage),'2.11.1','fixture','https://example.test'])+'\n')
        return host,stage,snapshot,script,originals

    def originals(self, host, originals):
        for name,env in [('binary','CADDY_BIN'),('unit','CADDY_UNIT'),('config','CADDY_CONFIG')]:
            path=Path(host.env[env])
            if name in originals: self.assertEqual(path.read_bytes(),originals[name],name)
            else: self.assertFalse(path.exists(),name)

    def actions(self,host):
        return [c[1] for c in host.read()['calls'] if c[0]=='systemctl' and c[-1]=='caddy']

    def recover(self,host,**env): return host.run(ROOT/'deploy/caddy-transaction.sh','recover',**env)

    def interrupted_pending_fixture(self, base):
        fixture=self.fixture(base)
        host,_,snapshot,script,_=fixture
        process=subprocess.Popen(['bash',str(script)],env=host.env,stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True)
        try:
            readable,_,_=select.select([process.stdout],[],[],20)
            self.assertTrue(readable,'host helper did not reach outside acceptance')
            self.assertEqual(process.stdout.readline(),'SHIELDED_CSV_CADDY_READY\n')
        finally:
            if process.poll() is None: process.kill()
            _,error=process.communicate(timeout=10)
        self.assertEqual(process.returncode,-9,error)
        self.assertEqual((snapshot/'manifest').read_text().splitlines()[2],'pending')
        return fixture

    def interrupted_l2(self, host):
        config=Path(host.env['CADDY_CONFIG']).parent
        saved=config/'.l2-rollback'; saved.mkdir()
        (saved/'Caddyfile').write_text('old config')
        (saved/'l2.caddy').write_text('old site')
        (config/'sites').mkdir(exist_ok=True)
        (config/'Caddyfile').write_text('interrupted L2 config')
        (config/'sites/l2.caddy').write_text('new site')
        return saved

    def test_stopped_caddy_with_interrupted_l2_does_not_block_main_deploy(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,_,snapshot,script,_=self.fixture(Path(tmp),active=False)
            saved=self.interrupted_l2(host)
            result=host.run(script)
            self.assertEqual(result.returncode,0,result.stderr)
            self.assertTrue(host.read()['caddy_active'])
            self.assertEqual(host.read()['caddy_runtime_config'],'new config')
            self.assertIn('start',self.actions(host))
            self.assertNotIn('reload',self.actions(host))
            self.assertFalse(saved.exists())
            self.assertFalse(snapshot.exists())
            self.assertEqual((Path(host.env['CADDY_CONFIG']).parent/'sites/l2.caddy').read_text(),'old site')

    def test_stopped_caddy_with_interrupted_l2_does_not_block_main_recovery(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,_,snapshot,script,old=self.fixture(Path(tmp))
            self.assertNotEqual(host.run(script,KILL_AFTER_VALIDATE='1').returncode,0)
            saved=self.interrupted_l2(host)
            state=host.read(); state['caddy_active']=False; state['calls']=[]
            host.state.write_text(json.dumps(state))
            result=self.recover(host)
            self.assertEqual(result.returncode,0,result.stderr)
            self.originals(host,old)
            self.assertTrue(host.read()['caddy_active'])
            self.assertEqual(host.read()['caddy_runtime_config'],'old config')
            self.assertIn('start',self.actions(host))
            self.assertNotIn('reload',self.actions(host))
            self.assertFalse(saved.exists())
            self.assertFalse(snapshot.exists())

    def test_failed_live_l2_recovery_retains_its_snapshot_for_retry(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,_,snapshot,script,_=self.fixture(Path(tmp))
            saved=self.interrupted_l2(host)
            result=host.run(script,FAIL_OLD_ACTIVATION='1')
            self.assertNotEqual(result.returncode,0)
            self.assertTrue(saved.exists())
            self.assertFalse(snapshot.exists())
            self.assertTrue(host.read()['caddy_active'])
            self.assertFalse(any(a in self.actions(host) for a in ['stop','start','restart']))
            result=host.run(script)
            self.assertEqual(result.returncode,0,result.stderr)
            self.assertFalse(saved.exists())
            self.assertTrue(host.read()['caddy_active'])

    def test_l2_recovery_preserves_snapshot_when_activity_query_fails(self):
        for operation in ['deploy', 'recover']:
            with self.subTest(operation=operation), tempfile.TemporaryDirectory() as tmp:
                host,_,snapshot,script,_=self.fixture(Path(tmp),admin=False)
                saved=self.interrupted_l2(host)
                state=host.read(); state['caddy_runtime_config']='interrupted L2 config'
                host.state.write_text(json.dumps(state))
                result=host.run(script,FAIL_ACTIVITY_QUERY='1') if operation=='deploy' else self.recover(host,FAIL_ACTIVITY_QUERY='1')
                self.assertNotEqual(result.returncode,0,result.stderr)
                self.assertIn('could not query Caddy activity',result.stderr)
                self.assertTrue(saved.exists())
                self.assertFalse(snapshot.exists())
                self.assertTrue(host.read()['caddy_active'])
                self.assertEqual(host.read()['caddy_runtime_config'],'interrupted L2 config')
                self.assertFalse(any(a in self.actions(host) for a in ['stop','start','restart','reload']))
                # A later successful query must still apply the retained rollback.
                result=self.recover(host)
                self.assertEqual(result.returncode,0,result.stderr)
                self.assertFalse(saved.exists())
                self.assertEqual(host.read()['caddy_runtime_config'],'old config')
                self.assertIn('reload',self.actions(host))

    def test_l2_recovery_preserves_snapshot_for_unknown_or_transitional_activity(self):
        for activity in ['', 'activating', 'deactivating', 'unknown']:
            with self.subTest(activity=activity), tempfile.TemporaryDirectory() as tmp:
                host,_,snapshot,_,_=self.fixture(Path(tmp),admin=False)
                saved=self.interrupted_l2(host)
                state=host.read(); state['caddy_runtime_config']='interrupted L2 config'
                host.state.write_text(json.dumps(state))
                result=self.recover(host,ACTIVITY_QUERY_OUTPUT_AT='1',ACTIVITY_QUERY_OUTPUT=activity)
                self.assertNotEqual(result.returncode,0,result.stderr)
                self.assertIn('cannot determine stable Caddy activity',result.stderr)
                self.assertTrue(saved.exists())
                self.assertFalse(snapshot.exists())
                self.assertEqual(host.read()['caddy_runtime_config'],'interrupted L2 config')
                self.assertFalse(any(a in self.actions(host) for a in ['stop','start','restart','reload']))

    def test_l2_recovery_reloads_recognized_active_states_and_skips_stopped_states(self):
        for activity in ['active', 'reloading', 'refreshing', 'inactive', 'failed']:
            with self.subTest(activity=activity), tempfile.TemporaryDirectory() as tmp:
                active=activity in ['active','reloading','refreshing']
                host,_,snapshot,_,_=self.fixture(Path(tmp),active=active,admin=False)
                saved=self.interrupted_l2(host)
                result=self.recover(host,ACTIVITY_QUERY_OUTPUT_AT='1',ACTIVITY_QUERY_OUTPUT=activity)
                self.assertEqual(result.returncode,0,result.stderr)
                self.assertFalse(saved.exists())
                self.assertFalse(snapshot.exists())
                self.assertEqual('reload' in self.actions(host),active)
                self.assertFalse(any(a in self.actions(host) for a in ['stop','start','restart']))
                self.assertEqual(host.read()['caddy_active'],active)

    def test_private_admin_socket_and_reload_unit_are_shipped(self):
        self.assertIn('admin unix//run/caddy/admin.sock',(ROOT/'deploy/Caddyfile').read_text())
        unit=(ROOT/'deploy/caddy.service').read_text()
        self.assertIn('RuntimeDirectoryMode=0700',unit)
        self.assertIn('ExecReload=/usr/local/bin/caddy reload',unit)
        self.assertIn('--address unix//run/caddy/admin.sock',unit)

    def test_one_locked_transaction_activates_binary_unit_config_start_and_missing_socket(self):
        workflow=(ROOT/'.github/workflows/deploy.yml').read_text()
        self.assertIn('deploy/caddy-transaction.sh',workflow)
        for old in ['activate-caddy.sh','install-caddy.sh','prepare-caddy.sh','rollback-caddy.sh']:
            self.assertNotIn(old,workflow)
        for binary,unit,active,admin,expected in [(True,False,True,True,'restart'),(False,True,True,True,'restart'),(False,False,True,True,'reload'),(False,False,False,True,'start'),(False,False,True,False,'restart')]:
            with self.subTest(binary=binary,unit=unit,active=active,admin=admin),tempfile.TemporaryDirectory() as tmp:
                host,_,snapshot,script,_=self.fixture(Path(tmp),binary,unit,active=active,admin=admin)
                result=host.run(script); self.assertEqual(result.returncode,0,result.stderr)
                self.assertIn(expected,self.actions(host))
                self.assertFalse(any(a in self.actions(host) for a in ['start','restart','reload'] if a!=expected))
                self.assertTrue(host.read()['caddy_active'])
                self.assertEqual(host.read()['caddy_runtime_config'],'new config')
                self.assertFalse(snapshot.exists())
                calls=host.read()['calls']; lock=next(i for i,c in enumerate(calls) if c[0]=='flock')
                self.assertLess(lock,next(i for i,c in enumerate(calls) if c[0]=='systemctl' and c[-1]=='caddy'))

    def test_failed_activation_restores_original_assets_and_availability(self):
        for binary,unit,active,admin in [(True,False,True,True),(False,True,True,True),(False,False,True,False),(False,False,True,True),(False,False,False,True)]:
            with self.subTest(binary=binary,unit=unit,active=active,admin=admin),tempfile.TemporaryDirectory() as tmp:
                host,_,snapshot,script,old=self.fixture(Path(tmp),binary,unit,active=active,admin=admin)
                result=host.run(script,FAIL_NEW_ACTIVATION='1'); self.assertNotEqual(result.returncode,0)
                self.originals(host,old)
                self.assertEqual(host.read()['caddy_active'],active)
                if active: self.assertEqual(host.read()['caddy_runtime_config'],'old config')
                self.assertFalse(snapshot.exists())

    def test_validation_and_https_failures_restore_runtime_files_and_enablement(self):
        for failure in ['FAIL_NEW_VALIDATE','FAIL_HTTPS','FAIL_CADDY_POST_READY']:
            with self.subTest(failure=failure), tempfile.TemporaryDirectory() as tmp:
                host,_,snapshot,script,old=self.fixture(Path(tmp))
                result=host.run(script,**{failure:'1'})
                self.assertNotEqual(result.returncode,0,result.stderr)
                self.originals(host,old)
                self.assertEqual(host.read()['caddy_runtime_config'],'old config')
                self.assertFalse(host.read().get('enabled',False))
                self.assertFalse(snapshot.exists())

    def test_stale_prepared_and_reload_recovery_restarts_restored_files(self):
        for phase in ['prepared','reload']:
            with self.subTest(phase=phase), tempfile.TemporaryDirectory() as tmp:
                host,_,snapshot,script,old=self.fixture(Path(tmp))
                self.assertNotEqual(host.run(script,KILL_AFTER_VALIDATE='1').returncode,0)
                manifest=(snapshot/'manifest').read_text().splitlines(); manifest[2]=phase
                (snapshot/'manifest').write_text('\n'.join(manifest)+'\n')
                state=host.read(); state['caddy_runtime_config']='new config'; state['caddy_invocation']='2'*32; host.state.write_text(json.dumps(state))
                result=self.recover(host); self.assertEqual(result.returncode,0,result.stderr)
                self.originals(host,old)
                self.assertEqual(host.read()['caddy_runtime_config'],'old config')
                self.assertIn('restart',self.actions(host)); self.assertNotIn('stop',self.actions(host))

    def test_interrupted_activation_retries_new_generation_without_downgrade(self):
        for phase in ['restart','reload','pending','healthy']:
            with self.subTest(phase=phase), tempfile.TemporaryDirectory() as tmp:
                host,_,snapshot,script,_=self.fixture(Path(tmp))
                self.assertNotEqual(host.run(script,KILL_AFTER_VALIDATE='1').returncode,0)
                manifest=(snapshot/'manifest').read_text().splitlines(); manifest[2]=phase
                if phase=='pending': manifest[7]='2'*32
                (snapshot/'manifest').write_text('\n'.join(manifest)+'\n')
                state=host.read(); state['calls']=[]; state['caddy_runtime_config']='new config'; state['caddy_invocation']='2'*32; host.state.write_text(json.dumps(state))
                result=host.run(script); self.assertEqual(result.returncode,0,result.stderr)
                self.assertNotIn('stop',self.actions(host)); self.assertNotIn('start',self.actions(host))
                if phase=='pending': self.assertNotIn('restart',self.actions(host))
                self.assertEqual(host.read()['caddy_runtime_config'],'new config')
                self.assertFalse(snapshot.exists())

    def test_failed_rollback_can_be_retried(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,_,snapshot,script,old=self.fixture(Path(tmp))
            result=host.run(script,FAIL_NEW_ACTIVATION='1',FAIL_OLD_ACTIVATION='1')
            self.assertNotEqual(result.returncode,0)
            self.assertEqual((snapshot/'manifest').read_text().splitlines()[2],'rollback')
            self.assertIn('retained recovery snapshot',result.stderr)
            result=self.recover(host); self.assertEqual(result.returncode,0,result.stderr)
            self.originals(host,old)
            self.assertEqual(host.read()['caddy_runtime_config'],'old config')

    def test_incomplete_or_unknown_records_fail_closed(self):
        for manifest in [None,'99\nyes\nprepared\n','3\nyes\nunknown\n']:
            with self.subTest(manifest=manifest), tempfile.TemporaryDirectory() as tmp:
                host,_,snapshot,script,old=self.fixture(Path(tmp)); snapshot.mkdir()
                if manifest is not None: (snapshot/'manifest').write_text(manifest)
                result=host.run(script); self.assertNotEqual(result.returncode,0)
                self.originals(host,old); self.assertTrue(snapshot.exists())
                self.assertFalse(any(c[0]=='systemctl' for c in host.read()['calls']))

    def test_first_install_rollback_restores_absence(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,_,snapshot,script,old=self.fixture(Path(tmp),active=False,existing=False)
            result=host.run(script,FAIL_NEW_ACTIVATION='1'); self.assertNotEqual(result.returncode,0)
            self.originals(host,old); self.assertFalse(host.read()['caddy_active'])
            self.assertFalse(host.read().get('enabled',False)); self.assertFalse(snapshot.exists())

    def test_cleanup_is_swept_and_never_becomes_recovery(self):
        with tempfile.TemporaryDirectory() as tmp:
            base=Path(tmp); host,_,snapshot,script,_=self.fixture(base)
            result=host.run(script,FAIL_SNAPSHOT_CLEANUP='1'); self.assertNotEqual(result.returncode,0)
            self.assertFalse(snapshot.exists()); self.assertTrue(list(base.glob('.caddy-complete.*')))
            orphan=base/'.caddy-rollback.orphan'; orphan.mkdir()
            result=host.run(script); self.assertEqual(result.returncode,0,result.stderr)
            self.assertFalse(list(base.glob('.caddy-complete.*'))); self.assertFalse(orphan.exists())

    def test_workflow_orders_app_before_transaction_and_persists_helper(self):
        # Inspect workflow text only: never execute a path-rewritten app installer
        # on the self-hosted runner.
        workflow=(ROOT/'.github/workflows/deploy.yml').read_text()
        self.assertLess(workflow.index('      - name: Install and restart the app\n'),workflow.index('      - name: Install Caddy\n'))
        self.assertNotIn('caddy',remote_step('Install and restart the app').lower())
        self.assertIn('deploy/caddy-transaction-client.py',workflow)
        self.assertIn('"https://${{ vars.DEPLOY_HOST }}"',workflow)
        self.assertLess(workflow.index('      - name: Install Caddy\n'),workflow.index('      - name: Check HTTPS\n'))

    def test_command_substitution_failure_rolls_back_once(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,_,snapshot,script,old=self.fixture(Path(tmp))
            result=host.run(script,FAIL_MANIFEST_MKTEMP='1')
            self.assertEqual(result.returncode,73,result.stderr)
            self.originals(host,old)
            self.assertEqual(sum(c==['systemctl','daemon-reload'] for c in host.read()['calls']),2)
            self.assertNotIn('recovery failed',result.stderr)
            self.assertFalse(any(a in self.actions(host) for a in ['stop','start','restart','reload']))
            self.assertFalse(snapshot.exists())

    def test_missing_backup_does_not_touch_files_or_runtime(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,_,snapshot,script,_=self.fixture(Path(tmp))
            self.assertNotEqual(host.run(script,KILL_AFTER_VALIDATE='1').returncode,0)
            (snapshot/'binary').unlink()
            state=host.read(); state['calls']=[]; host.state.write_text(json.dumps(state))
            before=Path(host.env['CADDY_CONFIG']).read_bytes()
            result=self.recover(host); self.assertNotEqual(result.returncode,0)
            self.assertEqual(Path(host.env['CADDY_CONFIG']).read_bytes(),before)
            self.assertFalse(self.actions(host)); self.assertTrue(snapshot.exists())

    def test_pre_activation_failure_retains_failed_recovery_for_retry(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,_,snapshot,script,old=self.fixture(Path(tmp))
            result=host.run(script,FAIL_PRE_ACTIVATION='daemon-reload')
            self.assertNotEqual(result.returncode,0)
            self.originals(host,old); self.assertTrue(snapshot.exists())
            self.assertEqual((snapshot/'manifest').read_text().splitlines()[2],'rollback-prepared')
            self.assertTrue(host.read()['caddy_active'])
            self.assertEqual(host.read()['caddy_runtime_config'],'old config')
            self.assertFalse(any(a in self.actions(host) for a in ['start','stop','restart','reload']))
            result=self.recover(host); self.assertEqual(result.returncode,0,result.stderr)
            self.assertTrue(host.read()['caddy_active'])
            self.assertEqual(host.read()['caddy_runtime_config'],'old config')
            self.assertFalse(any(a in self.actions(host) for a in ['start','stop','restart','reload']))
            self.assertFalse(snapshot.exists())

    def test_existing_enablement_is_preserved(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,_,_,script,_=self.fixture(Path(tmp))
            state=host.read(); state['enabled']=True; host.state.write_text(json.dumps(state))
            result=host.run(script,FAIL_HTTPS='1'); self.assertNotEqual(result.returncode,0)
            self.assertTrue(host.read()['enabled'])

    def test_failed_validation_keeps_the_old_daemon_serving(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,_,snapshot,script,old=self.fixture(Path(tmp))
            result=host.run(script,FAIL_NEW_VALIDATE='1')
            self.assertNotEqual(result.returncode,0)
            self.originals(host,old)
            self.assertTrue(host.read()['caddy_active'])
            self.assertEqual(host.read()['caddy_runtime_config'],'old config')
            self.assertFalse(any(a in self.actions(host) for a in ['stop','start','restart','reload']))
            self.assertFalse(snapshot.exists())

    def test_failed_rollback_daemon_reload_does_not_stop_the_live_service(self):
        for running in [True,False]:
            with self.subTest(running=running), tempfile.TemporaryDirectory() as tmp:
                host,_,snapshot,script,old=self.fixture(Path(tmp))
                self.assertNotEqual(host.run(script,KILL_AFTER_VALIDATE='1').returncode,0)
                manifest=(snapshot/'manifest').read_text().splitlines(); manifest[2]='restart'
                (snapshot/'manifest').write_text('\n'.join(manifest)+'\n')
                state=host.read(); state['calls']=[]; state['caddy_active']=running
                state['caddy_runtime_config']='new config'; state['caddy_invocation']='2'*32
                host.state.write_text(json.dumps(state))
                result=self.recover(host,FAIL_PRE_ACTIVATION='daemon-reload')
                self.assertNotEqual(result.returncode,0)
                self.originals(host,old)
                self.assertTrue(host.read()['caddy_active'])
                self.assertNotIn('stop',self.actions(host))
                self.assertTrue(snapshot.exists())
                if not running: self.assertIn('start',self.actions(host))

    def test_recover_retires_accepted_deployment_without_rollback(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,_,snapshot,script,_=self.fixture(Path(tmp))
            state=host.read(); state['enable_state']='static'; host.state.write_text(json.dumps(state))
            result=host.run(script,FAIL_HEALTHY_SYNC='1')
            self.assertNotEqual(result.returncode,0)
            self.assertEqual((snapshot/'manifest').read_text().splitlines()[2],'healthy')
            before={name:Path(host.env[env]).read_bytes() for name,env in [('binary','CADDY_BIN'),('unit','CADDY_UNIT'),('config','CADDY_CONFIG')]}
            state=host.read(); state['calls']=[]; host.state.write_text(json.dumps(state))
            result=self.recover(host); self.assertEqual(result.returncode,0,result.stderr)
            self.originals(host,before)
            self.assertTrue(host.read()['caddy_active'])
            self.assertEqual(host.read()['caddy_runtime_config'],'new config')
            self.assertFalse(self.actions(host)); self.assertFalse(snapshot.exists())

    def test_outside_rejection_or_eof_rolls_back_before_retiring_record(self):
        for decision in ['reject\n','']:
            with self.subTest(decision=decision), tempfile.TemporaryDirectory() as tmp:
                host,_,snapshot,script,old=self.fixture(Path(tmp))
                result=host.run(script,input=decision)
                self.assertNotEqual(result.returncode,0)
                self.assertIn('SHIELDED_CSV_CADDY_READY',result.stdout)
                self.originals(host,old)
                self.assertEqual(host.read()['caddy_runtime_config'],'old config')
                self.assertTrue(host.read()['caddy_active']); self.assertFalse(snapshot.exists())

    def test_node_https_outage_does_not_roll_back_caddy(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,_,snapshot,script,_=self.fixture(Path(tmp))
            result=host.run(script,FAIL_NODE_HTTPS='1')
            self.assertEqual(result.returncode,0,result.stderr)
            calls=[c for c in host.read()['calls'] if c[0]=='curl']
            self.assertFalse(any('/'+part+'/health' in arg for part in ['vrpc','validator','courier'] for c in calls for arg in c))
            self.assertEqual(host.read()['caddy_runtime_config'],'new config')
            self.assertFalse(snapshot.exists())

    def test_failed_interrupted_activation_retry_does_not_redeploy(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,_,snapshot,script,old=self.fixture(Path(tmp))
            self.assertNotEqual(host.run(script,KILL_AFTER_VALIDATE='1').returncode,0)
            manifest=(snapshot/'manifest').read_text().splitlines(); manifest[2]='restart'
            (snapshot/'manifest').write_text('\n'.join(manifest)+'\n')
            state=host.read(); state['calls']=[]; host.state.write_text(json.dumps(state))
            result=host.run(script,FAIL_NEW_ACTIVATION='1')
            self.assertNotEqual(result.returncode,0)
            self.originals(host,old)
            activations=[a for a in self.actions(host) if a in ['start','restart','reload']]
            self.assertEqual(len(activations),2,activations)
            self.assertEqual(activations[0],'restart')
            self.assertEqual(host.read()['caddy_runtime_config'],'old config')
            self.assertFalse(snapshot.exists())

    def test_empty_masked_and_runtime_enable_states_do_not_abort_preparation(self):
        for enabled in ['', 'masked','masked-runtime','enabled-runtime']:
            with self.subTest(enabled=enabled), tempfile.TemporaryDirectory() as tmp:
                host,_,snapshot,script,old=self.fixture(Path(tmp))
                state=host.read(); state['enable_state']=enabled; host.state.write_text(json.dumps(state))
                result=host.run(script,FAIL_NEW_VALIDATE='1')
                self.assertNotEqual(result.returncode,0)
                self.assertNotIn('unsupported Caddy enable state',result.stderr)
                self.originals(host,old)
                self.assertFalse(snapshot.exists())
                if enabled: self.assertEqual(host.read()['enable_state'],enabled)

    def test_rejected_outside_check_does_not_attempt_enablement(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,_,_,script,_=self.fixture(Path(tmp))
            result=host.run(script,input='reject\n')
            self.assertNotEqual(result.returncode,0)
            self.assertNotIn('enable',self.actions(host))
            self.assertNotIn('disable',self.actions(host))

    def test_enable_failure_keeps_accepted_generation_for_completion_retry(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,_,snapshot,script,_=self.fixture(Path(tmp))
            result=host.run(script,FAIL_ENABLE='1')
            self.assertNotEqual(result.returncode,0)
            self.assertEqual((snapshot/'manifest').read_text().splitlines()[2],'healthy')
            self.assertEqual((snapshot/'manifest').read_text().splitlines()[8],'yes')
            self.assertEqual(host.read()['caddy_runtime_config'],'new config')
            self.assertTrue(host.read()['caddy_active'])
            self.assertNotIn('disable',self.actions(host))
            accepted={name:Path(host.env[env]).read_bytes() for name,env in [('binary','CADDY_BIN'),('unit','CADDY_UNIT'),('config','CADDY_CONFIG')]}
            state=host.read(); state['calls']=[]; host.state.write_text(json.dumps(state))
            result=self.recover(host,FAIL_ENABLE='1')
            self.assertNotEqual(result.returncode,0)
            self.assertTrue(snapshot.exists())
            self.originals(host,accepted)
            self.assertEqual(host.read()['caddy_runtime_config'],'new config')
            self.assertFalse(any(a in self.actions(host) for a in ['start','stop','restart','reload','disable']))
            result=self.recover(host); self.assertEqual(result.returncode,0,result.stderr)
            self.originals(host,accepted)
            self.assertTrue(host.read()['enabled'])
            self.assertIn('enable',self.actions(host))
            self.assertFalse(any(a in self.actions(host) for a in ['start','stop','restart','reload','disable']))
            self.assertFalse(snapshot.exists())

    def test_failed_validation_preserves_mask_symlink_and_live_daemon(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,_,snapshot,script,_=self.fixture(Path(tmp))
            unit=Path(host.env['CADDY_UNIT']); unit.unlink(); unit.symlink_to('/dev/null')
            state=host.read(); state['enable_state']='masked'; host.state.write_text(json.dumps(state))
            result=host.run(script,FAIL_NEW_VALIDATE='1')
            self.assertNotEqual(result.returncode,0)
            self.assertTrue(unit.is_symlink()); self.assertEqual(str(unit.readlink()),'/dev/null')
            self.assertTrue(host.read()['caddy_active'])
            self.assertEqual(host.read()['enable_state'],'masked')
            self.assertFalse(any(a in self.actions(host) for a in ['start','stop','restart','reload','enable','disable']))
            self.assertFalse(snapshot.exists())

    def test_changed_request_after_pending_acceptance_requires_fresh_deploy(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,stage,snapshot,script,_=self.fixture(Path(tmp))
            self.assertNotEqual(host.run(script,KILL_AFTER_VALIDATE='1').returncode,0)
            manifest=(snapshot/'manifest').read_text().splitlines(); manifest[2]='pending'; manifest[7]='2'*32
            (snapshot/'manifest').write_text('\n'.join(manifest)+'\n')
            state=host.read(); state['calls']=[]; state['caddy_runtime_config']='new config'; state['caddy_invocation']='2'*32
            host.state.write_text(json.dumps(state))
            (stage/'Caddyfile').write_text('later config')
            result=host.run(script)
            self.assertEqual(result.returncode,75,result.stderr)
            self.assertEqual(Path(host.env['CADDY_CONFIG']).read_text(),'new config')
            self.assertEqual(host.read()['caddy_runtime_config'],'new config')
            self.assertFalse(any(a in self.actions(host) for a in ['start','stop','restart','reload']))
            self.assertFalse(snapshot.exists())

    def test_runner_and_real_host_helper_keep_pending_record_until_outside_decision(self):
        for failure in ['', '1']:
            with self.subTest(failure=failure), tempfile.TemporaryDirectory() as tmp:
                base=Path(tmp); host,stage,snapshot,script,old=self.fixture(base)
                (host.bin/'ssh').write_text('''#!/usr/bin/env python3
import os
os.environ['INSIDE_HOST']='1'
os.environ.pop('FAIL_OUTSIDE',None)
os.execvp('bash',['bash',os.environ['CADDY_TEST_HOST_STEP']])
''')
                (host.bin/'ssh').chmod(0o755)
                observation=base/'outside-observation.json'
                outside='''#!/usr/bin/env python3
import json, os, pathlib, sys
if not os.environ.get('INSIDE_HOST'):
    manifest=pathlib.Path(os.environ['CADDY_ROLLBACK_DIR'])/'manifest'
    state=json.loads(pathlib.Path(os.environ['HOST_STATE']).read_text())
    pathlib.Path(os.environ['OUTSIDE_OBSERVATION']).write_text(json.dumps({
        'phase': manifest.read_text().splitlines()[2],
        'runtime': state['caddy_runtime_config'],
        'active': state['caddy_active'],
        'url': sys.argv[-1],
    }))
    sys.exit(1 if os.environ.get('FAIL_OUTSIDE') else 0)
'''
                (host.bin/'curl').write_text(outside+MOCK.split('\n',1)[1])
                result=subprocess.run([
                    sys.executable,str(ROOT/'deploy/caddy-transaction-client.py'),str(base/'ssh-config'),
                    str(stage),'2.11.1','fixture','https://example.test',
                ],env={**host.env,'CADDY_TEST_HOST_STEP':str(script),'OUTSIDE_OBSERVATION':str(observation),'FAIL_OUTSIDE':failure},capture_output=True,text=True,timeout=60)
                self.assertEqual(result.returncode==0,not bool(failure),result.stderr)
                self.assertEqual(json.loads(observation.read_text()),dict(phase='pending',runtime='new config',active=True,url='https://example.test/network.json'))
                self.assertTrue(host.read()['caddy_active'])
                if failure:
                    self.originals(host,old)
                    self.assertEqual(host.read()['caddy_runtime_config'],'old config')
                else:
                    self.assertEqual(host.read()['caddy_runtime_config'],'new config')
                self.assertFalse(snapshot.exists())

    def test_partial_asset_restore_never_starts_mixed_generation(self):
        for running in [True,False]:
            with self.subTest(running=running), tempfile.TemporaryDirectory() as tmp:
                host,_,snapshot,script,old=self.fixture(Path(tmp))
                self.assertNotEqual(host.run(script,KILL_AFTER_VALIDATE='1').returncode,0)
                manifest=(snapshot/'manifest').read_text().splitlines(); manifest[2]='restart'
                (snapshot/'manifest').write_text('\n'.join(manifest)+'\n')
                state=host.read(); state['calls']=[]; state['caddy_active']=running
                state['caddy_runtime_config']='new config'; state['caddy_invocation']='2'*32 if running else ''
                host.state.write_text(json.dumps(state))
                result=self.recover(host,FAIL_RESTORE_COPY='config')
                self.assertNotEqual(result.returncode,0)
                self.assertEqual(Path(host.env['CADDY_BIN']).read_bytes(),old['binary'])
                self.assertEqual(Path(host.env['CADDY_CONFIG']).read_text(),'new config')
                self.assertEqual(host.read()['caddy_active'],running)
                self.assertFalse(any(a in self.actions(host) for a in ['start','stop','restart','reload']))
                self.assertTrue(snapshot.exists())

    def test_invalid_restored_configuration_never_gets_emergency_start(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,_,snapshot,script,old=self.fixture(Path(tmp))
            self.assertNotEqual(host.run(script,KILL_AFTER_VALIDATE='1').returncode,0)
            manifest=(snapshot/'manifest').read_text().splitlines(); manifest[2]='restart'
            (snapshot/'manifest').write_text('\n'.join(manifest)+'\n')
            state=host.read(); state['calls']=[]; state['caddy_active']=False
            state['caddy_runtime_config']='new config'; state['caddy_invocation']=''
            host.state.write_text(json.dumps(state))
            result=self.recover(host,FAIL_OLD_VALIDATE='1')
            self.assertNotEqual(result.returncode,0)
            self.originals(host,old)
            self.assertFalse(host.read()['caddy_active'])
            self.assertFalse(any(a in self.actions(host) for a in ['start','stop','restart','reload']))
            self.assertTrue(snapshot.exists())

    @unittest.skipUnless(sys.platform.startswith('linux') and shutil.which('systemctl'), 'requires Linux systemd offline unit lookup')
    def test_native_systemd_etc_unit_takes_precedence_over_runtime_mask(self):
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp)
            unit=root/'etc/systemd/system/caddy.service'; unit.parent.mkdir(parents=True)
            unit.write_text((ROOT/'deploy/caddy.service').read_text())
            mask=root/'run/systemd/system/caddy.service'; mask.parent.mkdir(parents=True)
            mask.symlink_to('/dev/null')
            systemctl=shutil.which('systemctl')
            environment={k:v for k,v in os.environ.items() if k!='SYSTEMD_UNIT_PATH'}
            def lookup():
                return subprocess.run([systemctl,'--root',str(root),'is-enabled','caddy.service'],env=environment,capture_output=True,text=True,timeout=10).stdout.strip()
            self.assertEqual(lookup(),'disabled')
            unit.unlink()
            self.assertIn(lookup(),['masked','masked-runtime'])

    def test_invalid_shared_site_does_not_block_unactivated_rollback_or_next_deploy(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,_,snapshot,script,old=self.fixture(Path(tmp))
            site=Path(host.env['CADDY_CONFIG']).parent/'sites/other.caddy'
            site.parent.mkdir(); site.write_text('broken site\n')
            result=host.run(script)
            self.assertNotEqual(result.returncode,0)
            self.assertIn('invalid shared site',result.stderr)
            self.originals(host,old)
            self.assertTrue(host.read()['caddy_active'])
            self.assertEqual(host.read()['caddy_invocation'],'1'*32)
            self.assertEqual(host.read()['caddy_runtime_config'],'old config')
            self.assertFalse(any(a in self.actions(host) for a in ['start','stop','restart','reload']))
            self.assertEqual(site.read_text(),'broken site\n')
            self.assertFalse(snapshot.exists())
            # The shared site's owner can repair it after the main transaction
            # retires, then the next main deploy is allowed to activate normally.
            site.write_text('repaired site\n')
            result=host.run(script); self.assertEqual(result.returncode,0,result.stderr)
            self.assertEqual(host.read()['caddy_runtime_config'],'new config')
            self.assertFalse(snapshot.exists())

    def test_retained_prepared_rollback_cleans_up_with_invalid_shared_site(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,_,snapshot,script,old=self.fixture(Path(tmp))
            result=host.run(script,FAIL_PRE_ACTIVATION='daemon-reload')
            self.assertNotEqual(result.returncode,0)
            self.assertEqual((snapshot/'manifest').read_text().splitlines()[2],'rollback-prepared')
            site=Path(host.env['CADDY_CONFIG']).parent/'sites/other.caddy'
            site.write_text('broken site\n')
            result=self.recover(host); self.assertEqual(result.returncode,0,result.stderr)
            self.originals(host,old)
            self.assertTrue(host.read()['caddy_active'])
            self.assertEqual(host.read()['caddy_invocation'],'1'*32)
            self.assertEqual(host.read()['caddy_runtime_config'],'old config')
            self.assertFalse(any(a in self.actions(host) for a in ['start','stop','restart','reload']))
            self.assertEqual(site.read_text(),'broken site\n')
            self.assertFalse(snapshot.exists())

    def test_inactive_prepared_recovery_still_validates_shared_sites_before_start(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,_,snapshot,script,old=self.fixture(Path(tmp))
            self.assertNotEqual(host.run(script,KILL_AFTER_VALIDATE='1').returncode,0)
            site=Path(host.env['CADDY_CONFIG']).parent/'sites/other.caddy'
            site.write_text('broken site\n')
            state=host.read(); state['calls']=[]; state['caddy_active']=False; state['caddy_invocation']=''
            host.state.write_text(json.dumps(state))
            result=self.recover(host)
            self.assertNotEqual(result.returncode,0)
            self.assertIn('invalid shared site',result.stderr)
            self.originals(host,old)
            self.assertFalse(host.read()['caddy_active'])
            self.assertFalse(any(a in self.actions(host) for a in ['start','stop','restart','reload']))
            self.assertTrue(snapshot.exists())

    def test_preserved_runtime_change_during_cleanup_retains_record_without_start(self):
        for change in ['inactive','different-invocation']:
            with self.subTest(change=change), tempfile.TemporaryDirectory() as tmp:
                host,_,snapshot,script,old=self.fixture(Path(tmp))
                result=host.run(script,FAIL_PRE_ACTIVATION='daemon-reload')
                self.assertNotEqual(result.returncode,0)
                state=host.read(); state['calls']=[]; host.state.write_text(json.dumps(state))
                result=self.recover(host,CHANGE_DURING_PREPARED_RECOVERY=change)
                self.assertNotEqual(result.returncode,0)
                self.originals(host,old)
                self.assertEqual(host.read()['caddy_active'],change!='inactive')
                self.assertEqual(host.read()['caddy_invocation'],'3'*32)
                self.assertFalse(any(a in self.actions(host) for a in ['start','stop','restart','reload']))
                self.assertTrue(snapshot.exists())

    def test_activity_query_error_preserves_old_files_and_live_runtime(self):
        for query in [1,2]:
            with self.subTest(query=query), tempfile.TemporaryDirectory() as tmp:
                host,_,snapshot,script,old=self.fixture(Path(tmp))
                failures=dict(FAIL_ACTIVITY_QUERY=str(query))
                if query==1: failures['FAIL_NEW_VALIDATE']='1'
                result=host.run(script,**failures)
                self.assertNotEqual(result.returncode,0)
                self.originals(host,old)
                self.assertTrue(host.read()['caddy_active'])
                self.assertEqual(host.read()['caddy_invocation'],'1'*32)
                self.assertEqual(host.read()['caddy_runtime_config'],'old config')
                self.assertFalse(any(a in self.actions(host) for a in ['start','stop','restart','reload']))
                self.assertNotIn('SHIELDED_CSV_CADDY_READY',result.stdout)
                self.assertFalse(snapshot.exists())

    def test_invalid_activity_query_output_preserves_old_files_and_live_runtime(self):
        for query in [1,2]:
            for output in ['', 'activating', 'unrecognised-state']:
                with self.subTest(query=query,output=output), tempfile.TemporaryDirectory() as tmp:
                    host,_,snapshot,script,old=self.fixture(Path(tmp))
                    result=host.run(script,ACTIVITY_QUERY_OUTPUT_AT=str(query),ACTIVITY_QUERY_OUTPUT=output)
                    self.assertNotEqual(result.returncode,0)
                    self.originals(host,old)
                    self.assertTrue(host.read()['caddy_active'])
                    self.assertEqual(host.read()['caddy_invocation'],'1'*32)
                    self.assertEqual(host.read()['caddy_runtime_config'],'old config')
                    self.assertFalse(any(a in self.actions(host) for a in ['start','stop','restart','reload']))
                    self.assertNotIn('SHIELDED_CSV_CADDY_READY',result.stdout)
                    self.assertFalse(snapshot.exists())

    def test_mock_start_does_not_replace_an_already_active_generation(self):
        with tempfile.TemporaryDirectory() as tmp:
            base=Path(tmp); host,_,_,_,_=self.fixture(base)
            Path(host.env['CADDY_CONFIG']).write_text('new config')
            step=base/'start-active'; step.write_text('systemctl start caddy\n')
            result=host.run(step,FAIL_NEW_ACTIVATION='1')
            self.assertEqual(result.returncode,0,result.stderr)
            self.assertTrue(host.read()['caddy_active'])
            self.assertEqual(host.read()['caddy_invocation'],'1'*32)
            self.assertEqual(host.read()['caddy_runtime_config'],'old config')

    def test_interrupted_transaction_rejects_different_origin_before_any_probe(self):
        for phase in ['start','restart','reload','pending']:
            with self.subTest(phase=phase), tempfile.TemporaryDirectory() as tmp:
                host,_,snapshot,script,_=self.fixture(Path(tmp))
                self.assertNotEqual(host.run(script,KILL_AFTER_VALIDATE='1').returncode,0)
                manifest=(snapshot/'manifest').read_text().splitlines(); manifest[2]=phase; manifest[7]='2'*32
                (snapshot/'manifest').write_text('\n'.join(manifest)+'\n')
                state=host.read(); state['calls']=[]; state['caddy_runtime_config']='new config'; state['caddy_invocation']='2'*32
                host.state.write_text(json.dumps(state))
                installed={name:Path(host.env[env]).read_bytes() for name,env in [('binary','CADDY_BIN'),('unit','CADDY_UNIT'),('config','CADDY_CONFIG')]}
                saved={p.name:p.read_bytes() for p in snapshot.iterdir()}
                script.write_text(script.read_text().replace('https://example.test','https://other.test'))
                result=host.run(script)
                self.assertEqual(result.returncode,75,result.stderr)
                self.assertIn('original origin',result.stderr)
                self.assertIn('recover',result.stderr)
                self.assertNotIn('SHIELDED_CSV_CADDY_READY',result.stdout)
                self.assertFalse(any(c[0] in ['curl','systemctl'] for c in host.read()['calls']))
                self.assertEqual({p.name:p.read_bytes() for p in snapshot.iterdir()},saved)
                self.originals(host,installed)
                self.assertTrue(host.read()['caddy_active'])
                self.assertEqual(host.read()['caddy_invocation'],'2'*32)
                self.assertEqual(host.read()['caddy_runtime_config'],'new config')

    def test_resume_activity_query_error_preserves_candidate_and_allows_later_retry(self):
        for phase in ['start','restart','reload','pending']:
            with self.subTest(phase=phase), tempfile.TemporaryDirectory() as tmp:
                host,_,snapshot,script,_=self.fixture(Path(tmp))
                self.assertNotEqual(host.run(script,KILL_AFTER_VALIDATE='1').returncode,0)
                manifest=(snapshot/'manifest').read_text().splitlines(); manifest[2]=phase; manifest[7]='2'*32
                (snapshot/'manifest').write_text('\n'.join(manifest)+'\n')
                state=host.read(); state['calls']=[]; state['activity_queries']=0
                state['caddy_runtime_config']='new config'; state['caddy_invocation']='2'*32
                host.state.write_text(json.dumps(state))
                installed={name:Path(host.env[env]).read_bytes() for name,env in [('binary','CADDY_BIN'),('unit','CADDY_UNIT'),('config','CADDY_CONFIG')]}
                saved={p.name:p.read_bytes() for p in snapshot.iterdir()}
                result=host.run(script,FAIL_ACTIVITY_QUERY='1')
                self.assertNotEqual(result.returncode,0)
                self.assertTrue(snapshot.exists(),'activity query error retired the candidate recovery record')
                self.assertEqual({p.name:p.read_bytes() for p in snapshot.iterdir()},saved)
                self.originals(host,installed)
                self.assertTrue(host.read()['caddy_active'])
                self.assertEqual(host.read()['caddy_invocation'],'2'*32)
                self.assertEqual(host.read()['caddy_runtime_config'],'new config')
                self.assertFalse(any(a in self.actions(host) for a in ['start','stop','restart','reload','enable','disable']))
                self.assertFalse(any(c[0]=='curl' for c in host.read()['calls']))
                self.assertNotIn('SHIELDED_CSV_CADDY_READY',result.stdout)
                state=host.read(); state['calls']=[]; host.state.write_text(json.dumps(state))
                result=host.run(script); self.assertEqual(result.returncode,0,result.stderr)
                self.originals(host,installed)
                self.assertTrue(host.read()['caddy_active'])
                self.assertEqual(host.read()['caddy_runtime_config'],'new config')
                if phase=='pending': self.assertNotIn('restart',self.actions(host))
                self.assertFalse(snapshot.exists())

    def test_invalid_resume_activity_output_preserves_pending_candidate(self):
        for output in ['', 'activating']:
            with self.subTest(output=output), tempfile.TemporaryDirectory() as tmp:
                host,_,snapshot,script,_=self.fixture(Path(tmp))
                self.assertNotEqual(host.run(script,KILL_AFTER_VALIDATE='1').returncode,0)
                manifest=(snapshot/'manifest').read_text().splitlines(); manifest[2]='pending'; manifest[7]='2'*32
                (snapshot/'manifest').write_text('\n'.join(manifest)+'\n')
                state=host.read(); state['calls']=[]; state['activity_queries']=0
                state['caddy_runtime_config']='new config'; state['caddy_invocation']='2'*32
                host.state.write_text(json.dumps(state))
                installed={name:Path(host.env[env]).read_bytes() for name,env in [('binary','CADDY_BIN'),('unit','CADDY_UNIT'),('config','CADDY_CONFIG')]}
                saved={p.name:p.read_bytes() for p in snapshot.iterdir()}
                result=host.run(script,ACTIVITY_QUERY_OUTPUT_AT='1',ACTIVITY_QUERY_OUTPUT=output)
                self.assertNotEqual(result.returncode,0)
                self.assertTrue(snapshot.exists(),'invalid activity response retired the candidate recovery record')
                self.assertEqual({p.name:p.read_bytes() for p in snapshot.iterdir()},saved)
                self.originals(host,installed)
                self.assertTrue(host.read()['caddy_active'])
                self.assertEqual(host.read()['caddy_invocation'],'2'*32)
                self.assertEqual(host.read()['caddy_runtime_config'],'new config')
                self.assertFalse(any(a in self.actions(host) for a in ['start','stop','restart','reload','enable','disable']))
                self.assertFalse(any(c[0]=='curl' for c in host.read()['calls']))
                self.assertNotIn('SHIELDED_CSV_CADDY_READY',result.stdout)

    def test_initial_identity_query_failure_does_not_publish_or_mutate(self):
        failures=[dict(FAIL_INVOCATION_QUERY='1'),dict(INVOCATION_QUERY_OUTPUT_AT='1',INVOCATION_QUERY_OUTPUT='malformed')]
        for failure in failures:
            with self.subTest(failure=failure), tempfile.TemporaryDirectory() as tmp:
                host,_,snapshot,script,old=self.fixture(Path(tmp))
                result=host.run(script,**failure)
                self.assertNotEqual(result.returncode,0)
                self.originals(host,old)
                self.assertTrue(host.read()['caddy_active'])
                self.assertEqual(host.read()['caddy_invocation'],'1'*32)
                self.assertEqual(host.read()['caddy_runtime_config'],'old config')
                self.assertFalse(any(a in self.actions(host) for a in ['start','stop','restart','reload','enable','disable']))
                self.assertFalse(any(c[0]=='curl' for c in host.read()['calls']))
                self.assertNotIn('SHIELDED_CSV_CADDY_READY',result.stdout)
                self.assertFalse(snapshot.exists())

    def test_prepared_recovery_identity_query_failure_leaves_record_for_retry(self):
        failures=[dict(FAIL_INVOCATION_QUERY='1'),dict(INVOCATION_QUERY_OUTPUT_AT='1',INVOCATION_QUERY_OUTPUT='malformed')]
        for failure in failures:
            with self.subTest(failure=failure), tempfile.TemporaryDirectory() as tmp:
                host,_,snapshot,script,old=self.fixture(Path(tmp))
                self.assertNotEqual(host.run(script,KILL_AFTER_VALIDATE='1').returncode,0)
                state=host.read(); state['calls']=[]; state['invocation_queries']=0
                host.state.write_text(json.dumps(state))
                installed={name:Path(host.env[env]).read_bytes() for name,env in [('binary','CADDY_BIN'),('unit','CADDY_UNIT'),('config','CADDY_CONFIG')]}
                saved={p.name:p.read_bytes() for p in snapshot.iterdir()}
                result=self.recover(host,**failure)
                self.assertNotEqual(result.returncode,0)
                self.assertEqual({p.name:p.read_bytes() for p in snapshot.iterdir()},saved)
                self.originals(host,installed)
                self.assertTrue(host.read()['caddy_active'])
                self.assertEqual(host.read()['caddy_invocation'],'1'*32)
                self.assertEqual(host.read()['caddy_runtime_config'],'old config')
                self.assertFalse(any(a in self.actions(host) for a in ['start','stop','restart','reload','enable','disable']))
                result=self.recover(host); self.assertEqual(result.returncode,0,result.stderr)
                self.originals(host,old)
                self.assertEqual(host.read()['caddy_invocation'],'1'*32)
                self.assertFalse(any(a in self.actions(host) for a in ['start','stop','restart','reload','enable','disable']))
                self.assertFalse(snapshot.exists())

    def test_pending_identity_query_failure_preserves_candidate_until_retry(self):
        failures=[dict(FAIL_INVOCATION_QUERY='1'),dict(INVOCATION_QUERY_OUTPUT_AT='1',INVOCATION_QUERY_OUTPUT='malformed')]
        for failure in failures:
            with self.subTest(failure=failure), tempfile.TemporaryDirectory() as tmp:
                host,_,snapshot,script,_=self.interrupted_pending_fixture(Path(tmp))
                state=host.read(); candidate=state['caddy_invocation']; state['calls']=[]; state['invocation_queries']=0
                host.state.write_text(json.dumps(state))
                installed={name:Path(host.env[env]).read_bytes() for name,env in [('binary','CADDY_BIN'),('unit','CADDY_UNIT'),('config','CADDY_CONFIG')]}
                saved={p.name:p.read_bytes() for p in snapshot.iterdir()}
                result=host.run(script,**failure)
                self.assertNotEqual(result.returncode,0)
                self.assertTrue(snapshot.exists())
                self.assertEqual({p.name:p.read_bytes() for p in snapshot.iterdir()},saved)
                self.originals(host,installed)
                self.assertTrue(host.read()['caddy_active'])
                self.assertEqual(host.read()['caddy_invocation'],candidate)
                self.assertEqual(host.read()['caddy_runtime_config'],'new config')
                self.assertFalse(any(a in self.actions(host) for a in ['start','stop','restart','reload','enable','disable']))
                self.assertFalse(any(c[0]=='curl' for c in host.read()['calls']))
                self.assertNotIn('SHIELDED_CSV_CADDY_READY',result.stdout)
                result=host.run(script); self.assertEqual(result.returncode,0,result.stderr)
                self.originals(host,installed)
                self.assertEqual(host.read()['caddy_invocation'],candidate)
                self.assertEqual(host.read()['caddy_runtime_config'],'new config')
                self.assertNotIn('restart',self.actions(host))
                self.assertFalse(snapshot.exists())

    def test_successful_unavailable_identity_conservatively_restarts_pending_candidate(self):
        for output in ['', '0'*32]:
            with self.subTest(output=output), tempfile.TemporaryDirectory() as tmp:
                host,_,snapshot,script,_=self.interrupted_pending_fixture(Path(tmp))
                state=host.read(); candidate=state['caddy_invocation']; state['calls']=[]; state['invocation_queries']=0
                host.state.write_text(json.dumps(state))
                result=host.run(script,INVOCATION_QUERY_OUTPUT_AT='1',INVOCATION_QUERY_OUTPUT=output)
                self.assertEqual(result.returncode,0,result.stderr)
                self.assertEqual(self.actions(host).count('restart'),1)
                self.assertNotEqual(host.read()['caddy_invocation'],candidate)
                self.assertEqual(host.read()['caddy_runtime_config'],'new config')
                self.assertTrue(host.read()['caddy_active'])
                self.assertFalse(snapshot.exists())

    def test_postactivation_identity_query_failure_preserves_intent_and_candidate(self):
        failures=[dict(FAIL_INVOCATION_QUERY='2'),dict(INVOCATION_QUERY_OUTPUT_AT='2',INVOCATION_QUERY_OUTPUT='malformed')]
        for failure in failures:
            with self.subTest(failure=failure), tempfile.TemporaryDirectory() as tmp:
                host,_,snapshot,script,_=self.fixture(Path(tmp))
                result=host.run(script,**failure)
                self.assertNotEqual(result.returncode,0)
                self.assertTrue(snapshot.exists())
                self.assertEqual((snapshot/'manifest').read_text().splitlines()[2],'restart')
                self.assertEqual(Path(host.env['CADDY_CONFIG']).read_text(),'new config')
                self.assertEqual(host.read()['caddy_runtime_config'],'new config')
                self.assertTrue(host.read()['caddy_active'])
                self.assertEqual([a for a in self.actions(host) if a in ['start','stop','restart','reload']],['restart'])
                self.assertNotIn('SHIELDED_CSV_CADDY_READY',result.stdout)
                result=host.run(script); self.assertEqual(result.returncode,0,result.stderr)
                self.assertEqual(host.read()['caddy_runtime_config'],'new config')
                self.assertNotIn('start',self.actions(host)); self.assertNotIn('stop',self.actions(host))
                self.assertFalse(snapshot.exists())

    def test_unavailable_original_identity_cannot_preserve_a_restarted_generation(self):
        for output in ['', '0'*32]:
            with self.subTest(output=output), tempfile.TemporaryDirectory() as tmp:
                host,_,snapshot,script,old=self.fixture(Path(tmp))
                result=host.run(script,KILL_AFTER_VALIDATE='1',INVOCATION_QUERY_OUTPUT_AT='1',INVOCATION_QUERY_OUTPUT=output)
                self.assertNotEqual(result.returncode,0)
                self.assertEqual((snapshot/'manifest').read_text().splitlines()[6],'unknown')
                state=host.read(); state['calls']=[]; state['invocation_queries']=0
                state['caddy_runtime_config']='new config'; state['caddy_invocation']='2'*32
                host.state.write_text(json.dumps(state))
                result=self.recover(host,INVOCATION_QUERY_OUTPUT_AT='1',INVOCATION_QUERY_OUTPUT=output)
                self.assertEqual(result.returncode,0,result.stderr)
                self.originals(host,old)
                self.assertEqual(self.actions(host).count('restart'),1)
                self.assertEqual(host.read()['caddy_runtime_config'],'old config')
                self.assertTrue(host.read()['caddy_active'])
                self.assertFalse(snapshot.exists())

    def test_resumed_posthealth_identity_query_failure_preserves_pending_candidate(self):
        failures=[dict(FAIL_INVOCATION_QUERY='2'),dict(INVOCATION_QUERY_OUTPUT_AT='2',INVOCATION_QUERY_OUTPUT='malformed')]
        for failure in failures:
            with self.subTest(failure=failure), tempfile.TemporaryDirectory() as tmp:
                host,_,snapshot,script,_=self.interrupted_pending_fixture(Path(tmp))
                state=host.read(); candidate=state['caddy_invocation']; state['calls']=[]; state['invocation_queries']=0
                host.state.write_text(json.dumps(state))
                installed={name:Path(host.env[env]).read_bytes() for name,env in [('binary','CADDY_BIN'),('unit','CADDY_UNIT'),('config','CADDY_CONFIG')]}
                saved={p.name:p.read_bytes() for p in snapshot.iterdir()}
                result=host.run(script,**failure)
                self.assertNotEqual(result.returncode,0)
                self.assertTrue(snapshot.exists())
                self.assertEqual({p.name:p.read_bytes() for p in snapshot.iterdir()},saved)
                self.originals(host,installed)
                self.assertTrue(host.read()['caddy_active'])
                self.assertEqual(host.read()['caddy_invocation'],candidate)
                self.assertEqual(host.read()['caddy_runtime_config'],'new config')
                self.assertFalse(any(a in self.actions(host) for a in ['start','stop','restart','reload','enable','disable']))
                self.assertEqual(sum(c[0]=='curl' for c in host.read()['calls']),1)
                self.assertNotIn('SHIELDED_CSV_CADDY_READY',result.stdout)
                result=host.run(script); self.assertEqual(result.returncode,0,result.stderr)
                self.originals(host,installed)
                self.assertEqual(host.read()['caddy_invocation'],candidate)
                self.assertEqual(host.read()['caddy_runtime_config'],'new config')
                self.assertNotIn('restart',self.actions(host))
                self.assertFalse(snapshot.exists())

    def test_failed_activation_rollback_ignores_unneeded_identity_query(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,_,snapshot,script,old=self.fixture(Path(tmp))
            result=host.run(script,FAIL_NEW_ACTIVATION='1',FAIL_INVOCATION_QUERY='2')
            self.assertNotEqual(result.returncode,0)
            self.assertTrue(host.read()['caddy_active'],'old generation was not restarted after candidate activation failed')
            self.originals(host,old)
            self.assertEqual(host.read()['caddy_runtime_config'],'old config')
            self.assertEqual(host.read()['invocation_queries'],1)
            self.assertEqual([a for a in self.actions(host) if a in ['start','stop','restart','reload']],['restart','start'])
            self.assertFalse(snapshot.exists())

    def test_runtime_recovery_does_not_require_invocation_identity(self):
        for phase in ['start','restart','reload','pending','rollback']:
            for running in [True,False]:
                with self.subTest(phase=phase,running=running), tempfile.TemporaryDirectory() as tmp:
                    host,_,snapshot,_,old=self.interrupted_pending_fixture(Path(tmp))
                    manifest=(snapshot/'manifest').read_text().splitlines(); manifest[2]=phase
                    if phase in ['start','restart','reload']: manifest[7]='unknown'
                    (snapshot/'manifest').write_text('\n'.join(manifest)+'\n')
                    state=host.read(); state['calls']=[]; state['invocation_queries']=0; state['caddy_active']=running
                    if not running: state['caddy_invocation']=''
                    host.state.write_text(json.dumps(state))
                    result=self.recover(host,FAIL_INVOCATION_QUERY='1')
                    self.assertEqual(result.returncode,0,result.stderr)
                    self.originals(host,old)
                    self.assertTrue(host.read()['caddy_active'])
                    self.assertEqual(host.read()['caddy_runtime_config'],'old config')
                    self.assertEqual(host.read()['invocation_queries'],0)
                    self.assertEqual([a for a in self.actions(host) if a in ['start','stop','restart','reload']],['restart' if running else 'start'])
                    self.assertFalse(snapshot.exists())

    def test_inactive_prepared_recovery_skips_unneeded_identity_query(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,_,snapshot,script,old=self.fixture(Path(tmp))
            self.assertNotEqual(host.run(script,KILL_AFTER_VALIDATE='1').returncode,0)
            state=host.read(); state['calls']=[]; state['invocation_queries']=0
            state['caddy_active']=False; state['caddy_invocation']=''
            host.state.write_text(json.dumps(state))
            result=self.recover(host,FAIL_INVOCATION_QUERY='1')
            self.assertEqual(result.returncode,0,result.stderr)
            self.originals(host,old)
            self.assertTrue(host.read()['caddy_active'])
            self.assertEqual(host.read()['caddy_runtime_config'],'old config')
            self.assertEqual(host.read()['invocation_queries'],0)
            self.assertEqual([a for a in self.actions(host) if a in ['start','stop','restart','reload']],['start'])
            self.assertFalse(snapshot.exists())

    def test_inactive_baseline_stays_stopped_when_rollback_daemon_reload_fails(self):
        for existing in [False,True]:
            with self.subTest(existing=existing), tempfile.TemporaryDirectory() as tmp:
                host,_,snapshot,script,old=self.fixture(Path(tmp),active=False,existing=existing)
                result=host.run(script,input='reject\n',FAIL_ROLLBACK_DAEMON_RELOAD='1')
                self.assertNotEqual(result.returncode,0)
                self.assertFalse(host.read()['caddy_active'])
                self.originals(host,old)
                self.assertEqual((snapshot/'manifest').read_text().splitlines()[2],'rollback')
                self.assertEqual([a for a in self.actions(host) if a in ['start','stop','restart','reload']],['start','stop'])
                result=self.recover(host); self.assertEqual(result.returncode,0,result.stderr)
                self.assertFalse(host.read()['caddy_active'])
                self.originals(host,old)
                self.assertFalse(snapshot.exists())

    def test_inactive_baseline_stays_stopped_during_partial_asset_restore(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,_,snapshot,script,old=self.fixture(Path(tmp),active=False)
            result=host.run(script,input='reject\n',FAIL_RESTORE_COPY='config')
            self.assertNotEqual(result.returncode,0)
            self.assertFalse(host.read()['caddy_active'])
            self.assertEqual(Path(host.env['CADDY_CONFIG']).read_text(),'new config')
            self.assertEqual(Path(host.env['CADDY_BIN']).read_bytes(),old['binary'])
            self.assertEqual((snapshot/'manifest').read_text().splitlines()[2],'rollback')
            self.assertEqual([a for a in self.actions(host) if a in ['start','stop','restart','reload']],['start','stop'])
            result=self.recover(host); self.assertEqual(result.returncode,0,result.stderr)
            self.originals(host,old)
            self.assertFalse(host.read()['caddy_active'])
            self.assertFalse(snapshot.exists())

    def test_inactive_baseline_failed_stop_is_retried_without_accepting_partial_recovery(self):
        for failed_query in ['0','5']:
            with self.subTest(failed_query=failed_query), tempfile.TemporaryDirectory() as tmp:
                host,_,snapshot,script,old=self.fixture(Path(tmp),active=False)
                # Query 5 is the failure handler's check after the first stop
                # fails. Unreadable activity must not leave this candidate up.
                result=host.run(script,input='reject\n',FAIL_STOP_ONCE='1',FAIL_ACTIVITY_QUERY=failed_query)
                self.assertNotEqual(result.returncode,0)
                if failed_query=='5': self.assertIn('could not query Caddy activity',result.stderr)
                self.assertFalse(host.read()['caddy_active'])
                self.assertTrue(host.read()['stop_failed'])
                self.assertTrue(snapshot.exists())
                self.assertEqual((snapshot/'manifest').read_text().splitlines()[2],'rollback')
                self.assertEqual([a for a in self.actions(host) if a in ['start','stop','restart','reload']],['start','stop','stop'])
                result=self.recover(host); self.assertEqual(result.returncode,0,result.stderr)
                self.originals(host,old)
                self.assertFalse(host.read()['caddy_active'])
                self.assertFalse(snapshot.exists())

    def test_accepted_first_install_is_not_stopped_by_failed_completion_retry(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,_,snapshot,script,_=self.fixture(Path(tmp),active=False,existing=False)
            result=host.run(script,FAIL_ENABLE='1')
            self.assertNotEqual(result.returncode,0)
            manifest=(snapshot/'manifest').read_text().splitlines()
            self.assertEqual(manifest[1],'no'); self.assertEqual(manifest[2],'healthy')
            state=host.read(); state['calls']=[]; host.state.write_text(json.dumps(state))
            result=self.recover(host,FAIL_ENABLE='1')
            self.assertNotEqual(result.returncode,0)
            self.assertTrue(host.read()['caddy_active'])
            self.assertEqual(host.read()['caddy_runtime_config'],'new config')
            self.assertNotIn('stop',self.actions(host))
            self.assertTrue(snapshot.exists())
            result=self.recover(host); self.assertEqual(result.returncode,0,result.stderr)
            self.assertTrue(host.read()['caddy_active'])
            self.assertNotIn('stop',self.actions(host))
            self.assertFalse(snapshot.exists())

    def test_failed_first_validation_restores_absence_without_stopping_a_missing_unit(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,_,snapshot,script,old=self.fixture(Path(tmp),active=False,existing=False)
            result=host.run(script,FAIL_NEW_VALIDATE='1')
            self.assertNotEqual(result.returncode,0)
            self.originals(host,old)
            self.assertFalse(host.read()['caddy_active'])
            self.assertFalse(any(a in self.actions(host) for a in ['start','stop','restart','reload']))
            self.assertFalse(snapshot.exists())
