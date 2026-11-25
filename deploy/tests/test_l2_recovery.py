"""Execute deploy control flow with a stateful systemd/clock/HTTP stand-in."""
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import tempfile
import unittest

from test_l2_staging import ROOT, WORKFLOW, step_script
from l2_deploy_test_support import Host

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

    def recovery(self, base, status, script=None, binary=()):
        host=Host(base); stage=base/'stage'; stage.mkdir(); node=base/'node-l2'; archive=node/'archive'; archive.mkdir(parents=True)
        for name in ['restart-l2-node.sh','wait-l2-ready.sh','rebuild-l2-ledger.sh']:
            shutil.copy2(ROOT/'deploy'/name,stage/name)
        if script: (stage/'restart-l2-node.sh').write_text(script)
        (archive/'state.bin').write_text('old ledger')
        (archive/'bundles.jsonl').write_text('signed unposted blocks')
        (archive/'queue.bin').write_text('signed pending sigil')
        result=host.run(stage/'restart-l2-node.sh',stage,node,*binary,EXIT_STATUS=str(status))
        return host,node,result

    def test_status75_puts_the_previous_binary_back_and_fails(self):
        # An older build's directory whose publications have not settled:
        # nothing in it changes, and only that build may carry them on.
        with tempfile.TemporaryDirectory() as tmp:
            binary=Path(tmp)/'glass-l2'; binary.write_text('new build')
            Path(f'{binary}.previous').write_text('old build')
            host,node,result=self.recovery(Path(tmp),75,binary=(str(binary),))
            self.assertEqual(result.returncode,1,result.stderr)
            self.assertEqual(binary.read_text(),'old build')
            self.assertEqual((node/'archive/state.bin').read_text(),'old ledger')
            self.assertEqual(list(node.parent.glob('node-l2.bak-*')),[])
            self.assertIn('::error title=The L2 node needs draining first::',result.stdout)
            actions=[call[1] for call in host.read()['calls'] if call[0]=='systemctl']
            self.assertLess(actions.index('stop'),actions.index('start'))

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

    def test_only_status66_starts_a_new_network(self):
        # A consensus version change: the ledger is refused, then the log.
        for statuses in ['66','65,66']:
            with self.subTest(statuses=statuses),tempfile.TemporaryDirectory() as tmp:
                host,node,result=self.recovery(Path(tmp),statuses)
                self.assertEqual(result.returncode,0,result.stderr)
                self.assertEqual(list((node/'archive').iterdir()),[])
                backups=sorted(node.parent.glob('node-l2.bak-20261112T000000Z.*'),key=lambda b:(b/'bundles.jsonl').exists())
                self.assertEqual(len(backups),len(statuses.split(',')))
                self.assertEqual((backups[-1]/'bundles.jsonl').read_text(),'signed unposted blocks')
                self.assertEqual((backups[-1]/'queue.bin').read_text(),'signed pending sigil')
                self.assertEqual((backups[0]/'state.bin').read_text(),'old ledger')
                actions=[call[1] for call in host.read()['calls'] if call[0]=='systemctl']
                self.assertEqual(actions.count('stop'),actions.count('start'))
                self.assertIn('::warning title=The L2 demo started a new network::',result.stdout)

    def test_no_status_is_handled_twice_and_signed_state_stays_otherwise(self):
        for statuses,log_kept in [('65,65',True),('65,1',True),('66,66',False),('66,65',False),('65,66,65',False),('1',True)]:
            with self.subTest(statuses=statuses),tempfile.TemporaryDirectory() as tmp:
                host,node,result=self.recovery(Path(tmp),statuses)
                self.assertEqual(result.returncode,1,result.stderr)
                self.assertEqual((node/'archive/bundles.jsonl').exists(),log_kept)
                self.assertEqual((node/'archive/queue.bin').exists(),log_kept)

    def test_reported_recovery_mutants_are_detected(self):
        original=(ROOT/'deploy/restart-l2-node.sh').read_text()
        for mutation,status in [
            (original.replace('    *) exit 1 ;;','    *) mode= ;;'),1),
            (original.replace('  systemctl stop "$unit"\n',''),65),
        ]:
            self.assertNotEqual(mutation,original)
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

    def test_interrupted_l2_caddy_is_recovered_before_next_generation(self):
        with tempfile.TemporaryDirectory() as tmp:
            base=Path(tmp); host=Host(base)
            config=base/'caddy'; (config/'sites').mkdir(parents=True)
            pending=config/'.l2-rollback'; pending.mkdir()
            (pending/'Caddyfile').write_text('old main')
            (pending/'l2.caddy').write_text('old site')
            (config/'Caddyfile').write_text('unvalidated main')
            (config/'sites/l2.caddy').write_text('new site')
            script=base/'recover'
            script.write_text('source "'+str(ROOT/'deploy/recover-l2-caddy.sh')+'"\nrecover_l2_caddy "'+str(config)+'" "'+str(host.bin/'caddy')+'"\n')
            result=host.run(script,MOCK_CADDY_DIR=str(config))
            self.assertEqual(result.returncode,0,result.stderr)
            self.assertEqual((config/'Caddyfile').read_text(),'old main')
            self.assertEqual((config/'sites/l2.caddy').read_text(),'old site')
            self.assertFalse(pending.exists())

    def test_l2_caddy_refuses_a_pending_main_generation_without_mutation(self):
        for pending in ['snapshot']:
            with self.subTest(pending=pending),tempfile.TemporaryDirectory() as tmp:
                base=Path(tmp); host=Host(base); stage=base/'stage'; stage.mkdir()
                (stage/'l2.caddy').write_text('new site')
                config=base/'caddy'; (config/'sites').mkdir(parents=True)
                (config/'Caddyfile').write_text('pending main config')
                (config/'sites/l2.caddy').write_text('old site')
                snapshot=base/'rollback'
                snapshot.mkdir(); (snapshot/'manifest').write_text('1\nyes\nprepared\n')
                result=host.run(ROOT/'deploy/install-l2-caddy.sh',stage,config,CADDY_LOCK_FILE=str(base/'caddy.lock'),CADDY_ROLLBACK_DIR=str(snapshot))
                self.assertNotEqual(result.returncode,0)
                self.assertIn('main Caddy deployment is pending',result.stderr)
                self.assertEqual((config/'Caddyfile').read_text(),'pending main config')
                self.assertEqual((config/'sites/l2.caddy').read_text(),'old site')
                self.assertFalse(any(c[0] in ['systemctl','caddy'] for c in host.read()['calls']))

    def test_existing_network_identity_cannot_trigger_an_automatic_rebuild(self):
        source=(ROOT/'deploy/glass_coins_l2.toml').read_text()
        with tempfile.TemporaryDirectory() as tmp:
            base=Path(tmp); old=base/'old'; new=base/'new'; old.write_text(source)
            for text in [source.replace('scan_start_height = 0','scan_start_height = 1'), source.replace('L2_VALIDATOR_PUBKEY','another validator'),source.replace('# No pubkey: under validator sequencing the validator is the publisher.','pubkey = "another publisher"')]:
                new.write_text(text)
                result=subprocess.run(['python3',str(ROOT/'deploy/verify-l2-network.py'),str(old),str(new)],capture_output=True,text=True)
                self.assertNotEqual(result.returncode,0)
                self.assertIn('refusing automatic network identity change',result.stderr)
            old.write_text(source.replace('scan_start_height = 0', ''))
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
    print({'L2_SCAN_START_HEIGHT':'100','L2_VALIDATOR_PUBKEY':'12'*32,'L2_PUBLISHER_PUBKEY':'22'*32}.get(sys.argv[3],''))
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

    def setup_host_key_fixture(self, base, main_pin="", remote_key=None, remote_failure=False, deploy=False, origin="100", established=False):
        # Execute the entire setup script, with no network calls or real keys.
        # ssh-keygen remains real so malformed authenticated responses are
        # rejected by the same parser that production uses.
        public = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAINdamAGCsQq31Uv+08lkBzoO4XLz2qYjJa8CGmj3B1Ea"
        commands=base/'bin'; commands.mkdir(); log=base/'commands.jsonl'
        keys=base/'keys'; keys.mkdir()
        for name,pub in [('validator','12'*32),('publisher','22'*32),('da','33'*32)]:
            (keys/(name+'.secret')).write_text('fixture-only-secret')
            (keys/(name+'.pub')).write_text(pub)
        (keys/'deploy_key').write_text('fixture-only-deploy-key')
        (keys/'deploy_key.pub').write_text(public)
        remote_config=base/'remote-config'; remote_config.mkdir()
        (remote_config/'l2-config-pending').mkdir()
        remote_node=base/'remote-node'; remote_node.mkdir()
        from test_l2_uncommitted import initialize_startup
        initialize_startup(remote_node)
        if established:
            (remote_config/'l2-config-pending/glass_coins_l2.toml').write_text('existing config')
        standin=r'''#!/usr/bin/env python3
import json,os,pathlib,subprocess,sys
name=pathlib.Path(sys.argv[0]).name; args=sys.argv[1:]
with pathlib.Path(os.environ['SETUP_LOG']).open('a') as f: f.write(json.dumps([name,*args])+'\n')
if name=='gh':
    if args[:2]==['repo','view']: print('owner/repo')
    elif args[:2]==['variable','get']:
        print({'L2_SCAN_START_HEIGHT':'100','L2_VALIDATOR_PUBKEY':'12'*32,'L2_PUBLISHER_PUBKEY':'22'*32,'DEPLOY_HOST_KEY':os.environ['MAIN_PIN']}.get(args[2],''))
    elif args[:2]==['secret','set']: sys.stdin.read()
    elif args[:2]==['workflow','run']: print('https://github.com/owner/repo/actions/runs/123')
elif name=='ssh':
    if 'python3' in args:
        sys.exit(subprocess.run([sys.executable,'-',os.environ['REMOTE_CONFIG'],os.environ['REMOTE_NODE']],input=sys.stdin.read(),text=True).returncode)
    if args[-1]=='cat /etc/ssh/ssh_host_ed25519_key.pub':
        if os.environ['REMOTE_FAILURE']=='1': sys.exit(73)
        print(os.environ['REMOTE_KEY'])
elif name=='curl': print('{"main":true}')
elif name=='ssh-keyscan': print('example.test ssh-ed25519 attacker-key-from-unauthenticated-scan')
else: sys.exit('unexpected external action: '+name)
'''
        for name in ['gh','ssh','ssh-keyscan','openssl','curl']:
            path=commands/name; path.write_text(standin); path.chmod(0o755)
        result=subprocess.run(['bash',str(ROOT/'deploy/setup-l2-demo.sh'),'--host','example.test','--scan-start-height',origin,*([] if deploy else ['--no-deploy'])],env={**os.environ,'PATH':f'{commands}:{os.environ["PATH"]}','SETUP_LOG':str(log),'L2_DEMO_DIR':str(keys),'MAIN_PIN':main_pin,'REMOTE_KEY':public+' authenticated host comment' if remote_key is None else remote_key,'REMOTE_FAILURE':str(int(remote_failure)),'REMOTE_CONFIG':str(remote_config),'REMOTE_NODE':str(remote_node)},capture_output=True,text=True)
        records=[json.loads(line) for line in log.read_text().splitlines()]
        return result,records,public

    def test_setup_corrects_first_origin_with_startup_caches_but_preserves_established_network(self):
        for established in [False, True]:
            with self.subTest(established=established),tempfile.TemporaryDirectory() as tmp:
                result,calls,_=self.setup_host_key_fixture(Path(tmp),origin='101',established=established)
                if established:
                    self.assertNotEqual(result.returncode,0)
                    self.assertFalse(any(c[:3]==['gh','variable','set'] for c in calls))
                else:
                    self.assertEqual(result.returncode,0,result.stderr)
                    self.assertIn(['gh','variable','set','L2_SCAN_START_HEIGHT','--env','l2-demo','--body','101'],calls)
                self.assertTrue(any(c[0]=='ssh' and 'python3' in c for c in calls))

    def test_setup_watches_exact_dispatched_run_and_preserves_protections(self):
        with tempfile.TemporaryDirectory() as tmp:
            result,calls,_=self.setup_host_key_fixture(Path(tmp),deploy=True)
            self.assertEqual(result.returncode,0,result.stderr)
            self.assertIn(['gh','run','watch','123','--exit-status'],calls)
            self.assertFalse(any(c[:3]==['gh','run','list'] for c in calls))
            self.assertFalse(any(c[:4]==['gh','api','-X','PUT'] for c in calls))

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
                self.assertTrue(all('StrictHostKeyChecking=yes' in c for c in calls if c[0]=='ssh'))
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
