"""Run the shared-host transaction independently of the L2 demo workflow."""
import json
from pathlib import Path
import shutil
import socket
import tempfile
import unittest

from deploy_test_support import Host, ROOT, remote_step


class Caddy(unittest.TestCase):
    def fixture(self, base, binary_changed=True, unit_changed=True, *, active=True, admin=True, existing=True):
        host=Host(base)
        stage=base/'stage'; stage.mkdir()
        shutil.copy2(ROOT/'deploy/caddy-transaction.sh',stage/'caddy-transaction.sh')
        config=base/'config'; config.mkdir()
        unit=base/'installed-caddy.service'
        desired_unit=(ROOT/'deploy/caddy.service').read_text()
        unit.write_text('old unit' if unit_changed else desired_unit)
        (config/'Caddyfile').write_text('old config')
        (stage/'caddy.service').write_text(desired_unit)
        (stage/'Caddyfile').write_text('new config')
        (stage/'glasscoins-app.service').write_text((ROOT/'deploy/glasscoins-app.service').read_text())
        (stage/'app.tar.gz').touch()
        installed=base/'installed-caddy'; next_binary=base/'next-caddy'
        def binary(version):
            return '''#!/bin/sh
if [ "$1" = version ]; then echo "vVERSION fixture"
elif [ "$1" = validate ] && grep -q '^new config$' "$3"; then
  if [ -n "${KILL_AFTER_VALIDATE:-}" ]; then kill -KILL "$PPID"; exit 1; fi
  if [ -n "${FAIL_NEW_VALIDATE:-}" ]; then exit 1; fi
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
        (host.bin/'chown').write_text('#!/bin/sh\nexit 0\n')
        (host.bin/'tar').write_text("#!/usr/bin/env python3\nimport os,pathlib,shutil,sys\np=pathlib.Path(sys.argv[sys.argv.index('-C')+1]);p.mkdir(parents=True,exist_ok=True)\nif 'app.tar.gz' in sys.argv[2]: (p/'server.js').write_text('app fixture')\nelse: shutil.copy2(os.environ['CADDY_NEXT_BINARY'],p/'caddy')\n")
        for name in ['install','sha512sum','id','chown','tar']: (host.bin/name).chmod(0o755)
        snapshot=base/'rollback'; admin_path=base/'admin.sock'
        if admin:
            listener=socket.socket(socket.AF_UNIX); listener.bind(str(admin_path)); self.addCleanup(listener.close)
        host.env.update(CADDY_BIN=str(installed),CADDY_UNIT=str(unit),CADDY_CONFIG=str(config/'Caddyfile'),CADDY_ROLLBACK_DIR=str(snapshot),CADDY_LOCK_FILE=str(base/'caddy.lock'),CADDY_NEXT_BINARY=str(next_binary),CADDY_HEALTH_DELAY='0',CADDY_ADMIN_SOCK=str(admin_path))
        state=host.read(); state['caddy_active']=active; state['caddy_runtime_config']='old config' if active else ''; host.state.write_text(json.dumps(state))
        remote=remote_step('Install Caddy')
        for old,new in {'${{ env.STAGE }}':str(stage),'${{ env.CADDY_VERSION }}':'2.11.1','${{ env.CADDY_SHA512 }}':'fixture'}.items(): remote=remote.replace(old,new)
        script=base/'caddy-step'; script.write_text(remote)
        return host,stage,snapshot,script,originals

    def originals(self, host, originals):
        for name,env in [('binary','CADDY_BIN'),('unit','CADDY_UNIT'),('config','CADDY_CONFIG')]:
            path=Path(host.env[env])
            if name in originals: self.assertEqual(path.read_bytes(),originals[name],name)
            else: self.assertFalse(path.exists(),name)

    def actions(self,host):
        return [c[1] for c in host.read()['calls'] if c[0]=='systemctl' and c[-1]=='caddy']

    def recover(self,host,**env): return host.run(ROOT/'deploy/caddy-transaction.sh','recover',**env)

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

    def test_failed_validation_keeps_the_old_daemon_serving(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,_,snapshot,script,old=self.fixture(Path(tmp))
            result=host.run(script,FAIL_NEW_VALIDATE='1'); self.assertNotEqual(result.returncode,0)
            self.originals(host,old)
            self.assertTrue(host.read()['caddy_active'])
            self.assertFalse(any(a in self.actions(host) for a in ['stop','start','restart','reload']))
            self.assertFalse(snapshot.exists())

    def test_failed_post_start_health_restores_the_old_service(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,_,snapshot,script,old=self.fixture(Path(tmp))
            result=host.run(script,FAIL_CADDY_POST_READY='1'); self.assertNotEqual(result.returncode,0)
            self.originals(host,old)
            self.assertTrue(host.read()['caddy_active'])
            self.assertEqual(host.read()['caddy_runtime_config'],'old config')
            self.assertFalse(snapshot.exists())

    def test_pre_activation_failures_never_stop_the_known_good_daemon(self):
        for command in ['daemon-reload','enable','sync']:
            with self.subTest(command=command),tempfile.TemporaryDirectory() as tmp:
                host,_,snapshot,script,old=self.fixture(Path(tmp))
                result=host.run(script,FAIL_PRE_ACTIVATION=command); self.assertNotEqual(result.returncode,0)
                self.originals(host,old)
                self.assertTrue(host.read()['caddy_active'])
                self.assertEqual(host.read()['caddy_runtime_config'],'old config')
                self.assertFalse(any(a in self.actions(host) for a in ['stop','start','restart','reload']))
                if command in ['daemon-reload','sync']:
                    self.assertTrue((snapshot/'manifest').exists())
                    self.assertIn('retained recovery snapshot',result.stderr)
                else: self.assertFalse(snapshot.exists())

    def test_interrupted_install_is_recovered_before_matching_files_can_skip_activation(self):
        for binary,unit in [(True,False),(False,True)]:
            with self.subTest(binary=binary,unit=unit),tempfile.TemporaryDirectory() as tmp:
                host,_,snapshot,script,old=self.fixture(Path(tmp),binary,unit)
                killed=host.run(script,KILL_AFTER_VALIDATE='1'); self.assertNotEqual(killed.returncode,0)
                self.assertEqual((snapshot/'manifest').read_text().splitlines(),['1','yes','prepared','111'])
                for name,data in old.items(): self.assertEqual((snapshot/name).read_bytes(),data)
                # Retry exactly the same release after the original process died.
                result=host.run(script); self.assertEqual(result.returncode,0,result.stderr)
                self.assertIn('restart',self.actions(host))
                self.assertEqual(host.read()['caddy_runtime_config'],'new config')
                self.assertFalse(snapshot.exists())

    def test_failed_rollback_retains_snapshot_for_a_later_recovery(self):
        for binary,unit in [(True,True),(False,False)]:
            with self.subTest(binary=binary,unit=unit),tempfile.TemporaryDirectory() as tmp:
                host,_,snapshot,script,old=self.fixture(Path(tmp),binary,unit)
                result=host.run(script,FAIL_NEW_ACTIVATION='1',FAIL_OLD_ACTIVATION='1'); self.assertNotEqual(result.returncode,0)
                self.assertIn('retained recovery snapshot',result.stderr)
                self.assertTrue((snapshot/'manifest').exists())
                for name,data in old.items(): self.assertEqual((snapshot/name).read_bytes(),data)
                self.originals(host,old)
                if binary or unit:
                    self.assertFalse(host.read()['caddy_active'], "the old restart failed too")
                else:
                    self.assertTrue(host.read()['caddy_active'], "failed reloads keep the original daemon serving")
                    self.assertEqual(host.read()['caddy_runtime_config'],'old config')
                    self.assertFalse(any(a in self.actions(host) for a in ['stop','start','restart']))
                result=self.recover(host); self.assertEqual(result.returncode,0,result.stderr)
                self.assertTrue(host.read()['caddy_active'])
                self.assertEqual(host.read()['caddy_runtime_config'],'old config')
                self.assertFalse(snapshot.exists())

    def test_a_prior_runtime_attempt_is_recovered_as_possibly_activated(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,_,snapshot,script,old=self.fixture(Path(tmp))
            self.assertNotEqual(host.run(script,KILL_AFTER_VALIDATE='1').returncode,0)
            (snapshot/'manifest').write_text('1\nyes\nrestart\n111\n')
            state=host.read(); state['caddy_runtime_config']='new config'; host.state.write_text(json.dumps(state))
            result=self.recover(host,FAIL_PRE_ACTIVATION='sync'); self.assertNotEqual(result.returncode,0)
            self.originals(host,old)
            self.assertTrue(host.read()['caddy_active'])
            self.assertEqual(host.read()['caddy_runtime_config'],'old config')
            self.assertIn('stop',self.actions(host)); self.assertIn('start',self.actions(host))
            self.assertTrue((snapshot/'manifest').exists())

    def test_recovery_restores_prior_inactive_state_and_first_install_absence(self):
        for existing in [True,False]:
            with self.subTest(existing=existing),tempfile.TemporaryDirectory() as tmp:
                host,_,snapshot,script,old=self.fixture(Path(tmp),active=False,existing=existing)
                result=host.run(script,FAIL_NEW_ACTIVATION='1'); self.assertNotEqual(result.returncode,0)
                self.originals(host,old); self.assertFalse(host.read()['caddy_active']); self.assertFalse(snapshot.exists())
        with tempfile.TemporaryDirectory() as tmp:
            host,_,snapshot,script,old=self.fixture(Path(tmp),active=False)
            self.assertNotEqual(host.run(script,KILL_AFTER_VALIDATE='1').returncode,0)
            state=host.read(); state['caddy_active']=True; state['caddy_runtime_config']='new config'; host.state.write_text(json.dumps(state))
            result=self.recover(host); self.assertEqual(result.returncode,0,result.stderr)
            self.originals(host,old); self.assertFalse(host.read()['caddy_active']); self.assertFalse(snapshot.exists())

    def test_incomplete_or_unknown_recovery_records_fail_closed_without_touching_assets(self):
        for manifest in [None,'99\nyes\nprepared\n','1\nyes\nunknown\n']:
            with self.subTest(manifest=manifest),tempfile.TemporaryDirectory() as tmp:
                host,_,snapshot,script,old=self.fixture(Path(tmp))
                snapshot.mkdir()
                if manifest is not None: (snapshot/'manifest').write_text(manifest)
                result=host.run(script); self.assertNotEqual(result.returncode,0)
                self.originals(host,old)
                self.assertTrue(snapshot.exists())
                if manifest is not None: self.assertEqual((snapshot/'manifest').read_text(),manifest)
                self.assertFalse(any(c[0]=='systemctl' for c in host.read()['calls']))

    def test_missing_backup_fails_closed_before_stopping_a_running_service(self):
        with tempfile.TemporaryDirectory() as tmp:
            host,_,snapshot,script,_=self.fixture(Path(tmp))
            self.assertNotEqual(host.run(script,KILL_AFTER_VALIDATE='1').returncode,0)
            (snapshot/'binary').unlink()
            before={name:Path(host.env[env]).read_bytes() for name,env in [('binary','CADDY_BIN'),('unit','CADDY_UNIT'),('config','CADDY_CONFIG')]}
            state=host.read(); state['calls']=[]; host.state.write_text(json.dumps(state))
            result=self.recover(host); self.assertNotEqual(result.returncode,0)
            self.assertIn('missing binary',result.stderr)
            self.originals(host,before)
            self.assertTrue(host.read()['caddy_active'])
            self.assertFalse(any(c[0]=='systemctl' for c in host.read()['calls']))
            self.assertTrue(snapshot.exists())

    def test_partial_cleanup_cannot_become_the_next_recovery_baseline(self):
        with tempfile.TemporaryDirectory() as tmp:
            base=Path(tmp); host,_,snapshot,script,_=self.fixture(base)
            result=host.run(script,FAIL_SNAPSHOT_CLEANUP='1'); self.assertNotEqual(result.returncode,0)
            self.assertFalse(snapshot.exists(), 'the active recovery record was retired atomically')
            self.assertIn('could not remove completed snapshot',result.stderr)
            self.assertNotIn('retained recovery snapshot at '+str(snapshot),result.stderr)
            self.assertTrue(list(base.glob('.caddy-complete.*')))
            self.assertTrue(host.read()['caddy_active'])
            self.assertEqual(host.read()['caddy_runtime_config'],'new config')
            result=host.run(script); self.assertEqual(result.returncode,0,result.stderr)
            self.assertTrue(host.read()['caddy_active'])
            self.assertEqual(host.read()['caddy_runtime_config'],'new config')
            self.assertFalse(snapshot.exists())

    def test_app_must_be_healthy_before_any_caddy_transaction(self):
        workflow=(ROOT/'.github/workflows/deploy.yml').read_text()
        self.assertLess(workflow.index('      - name: Install and restart the app\n'),workflow.index('      - name: Install Caddy\n'))
        self.assertNotIn('caddy',remote_step('Install and restart the app').lower())
        for failure in [None,'FAIL_APP_START','FAIL_APP_HTTP']:
            with self.subTest(failure=failure),tempfile.TemporaryDirectory() as tmp:
                base=Path(tmp); host,stage,snapshot,caddy_step,old=self.fixture(base)
                app=remote_step('Install and restart the app').replace('${{ env.STAGE }}',str(stage))
                for before,after in {'/opt/glasscoins/app':str(base/'app'),'/var/lib/glasscoins/app':str(base/'app-state'),'/etc/systemd/system/glasscoins-app.service':str(base/'installed-app.service')}.items(): app=app.replace(before,after)
                app_step=base/'app-step'; app_step.write_text(app)
                # GitHub's subsequent ordinary step runs only after success.
                command=base/'pipeline'; command.write_text('bash '+str(app_step)+' && bash '+str(caddy_step)+'\n')
                result=host.run(command,**({failure:'1'} if failure else {}))
                if failure:
                    self.assertNotEqual(result.returncode,0)
                    self.originals(host,old); self.assertFalse(snapshot.exists())
                    self.assertFalse(any(c[0]=='systemctl' and c[-1]=='caddy' for c in host.read()['calls']))
                else:
                    self.assertEqual(result.returncode,0,result.stderr)
                    calls=host.read()['calls']
                    app_ready=next(i for i,c in enumerate(calls) if c[0]=='curl' and 'http://127.0.0.1:3000/network.json' in c)
                    caddy_first=next(i for i,c in enumerate(calls) if c[0]=='systemctl' and c[-1]=='caddy')
                    self.assertLess(app_ready,caddy_first)
