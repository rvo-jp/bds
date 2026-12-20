#!/usr/bin/env python3
"""Real Linux/systemd acceptance with disposable units, user, data and loopback ports.
Does not operate bds.service, existing worlds, Discord endpoints or OS reboot.
Run as root: python3 tests/acceptance/linux.py BDSCTL FIXTURES_DIRECTORY
"""
import fcntl,hashlib,json,os,pathlib,pwd,shutil,signal,socket,subprocess,sys,tempfile,time,uuid

from support.unit_fixture import isolated_unit

def run(*args,ok=True,timeout=90):
    result=subprocess.run([str(a) for a in args],capture_output=True,text=True,timeout=timeout)
    if ok and result.returncode:
        raise AssertionError(f'{args}: {result.stdout}\n{result.stderr}')
    return result

def port():
    with socket.socket() as s:
        s.bind(('127.0.0.1',0));return s.getsockname()[1]

def main():
    assert os.geteuid()==0 and sys.platform=='linux'
    source=pathlib.Path(sys.argv[1]).resolve();fixtures=pathlib.Path(sys.argv[2]).resolve()
    fake=fixtures/"fake_bds";updater=fixtures/"auto_update";initializer=fixtures/"initialize"
    for program in (source,fake,updater,initializer):
        if not program.is_file():raise RuntimeError(f"Missing acceptance program: {program}")
    token=uuid.uuid4().hex[:8];user='bds-test-'+token;unit='bds-smoke-'+token+'.service';receiver='bds-smoke-discord-'+token+'.service'
    # /run may be mounted noexec. Keep executable copies on the same kind of
    # persistent storage as production; test runtime creation separately.
    root=pathlib.Path(tempfile.mkdtemp(prefix='bdsctl-smoke-',dir='/var/lib'));root.chmod(0o755)
    units=[];created=False;runtime_probe=None;binary=root/'bdsctl';shutil.copy2(source,binary)
    report={'checks':[]}
    def check(label):report['checks'].append(label);print('PASS',label,flush=True)
    def ctl(*args,ok=True):return run(binary,'--config',root/'config.toml',*args,ok=ok)
    def status():return json.loads((root/'runtime/status.json').read_text())
    def updating(version,ok=True):return run(updater,root/'config.toml',version,ok=ok)
    def backup_ids():return {p.name for p in (root/'store/backups').iterdir() if not p.name.startswith('.')}
    def cache_release(version,mode=None):
        path=root/'releases'/version;shutil.copytree(release,path,symlinks=True)
        (path/'release.json').write_text(json.dumps({'id':version,'url':'fixture','sha256':'fixture'}))
        if mode:(path/'mode').write_text(mode)
        return path
    try:
        run('useradd','--system','--user-group','--no-create-home','--shell','/usr/sbin/nologin',user);created=True;account=pwd.getpwnam(user)
        for name in ['store','releases','runtime','diagnostics','discord']:(root/name).mkdir()
        for name in ['runtime','diagnostics','discord']:
            os.chown(root/name,account.pw_uid,account.pw_gid);(root/name).chmod(0o700)
        data=root/'store/data';(data/'worlds').mkdir(parents=True);(data/'worlds/data').write_text('original-world')
        (data/'behavior_packs/custom/empty').mkdir(parents=True)
        (data/'behavior_packs/custom/manifest.json').write_text('fixture-custom-pack')
        server_port=port();discord_port=port()
        (data/'server.properties').write_text(f'transport=nethernet\nserver-port={server_port}\n')
        release=root/'releases/1.2.3.4';release.mkdir();shutil.copy2(fake,release/'bedrock_server')
        (release/'release.json').write_text(json.dumps({'id':'1.2.3.4','url':'fixture','sha256':'fixture'}))
        os.symlink('1.2.3.4',root/'releases/current')
        (root/'config.toml').write_text(f'''[paths]
store = "{root}/store"
releases = "{root}/releases"
runtime = "{root}/runtime"
diagnostics = "{root}/diagnostics"
discord_state = "{root}/discord"
webhook_file = "{root}/disabled-webhook"
[server]
user = "{user}"
unit = "{unit}"
port_wait_seconds = 2
startup_seconds = 3
stable_seconds = 1
response_seconds = 1
restart_seconds = 1
start_limit = 2
[maintenance]
notice_seconds = 0
minimum_free_mib = 0
retention = 2
[discord]
enabled = true
listen = "127.0.0.1:{discord_port}"
application_id = "1111111111111111111"
public_key = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
guild_id = "2222222222222222222"
allowed_users = ["3333333333333333333"]
''')
        runtime_probe=pathlib.Path(tempfile.mkdtemp(prefix='bdsctl-runtime-',dir='/run'));runtime_probe.chmod(0o755)
        diagnostics=runtime_probe/'diagnostics';diagnostics.mkdir();os.chown(diagnostics,account.pw_uid,account.pw_gid)
        runtime_unit='bds-runtime-'+token+'.service'
        runtime_config=root/'runtime-config.toml'
        text=(root/'config.toml').read_text().replace(f'runtime = "{root}/runtime"',f'runtime = "{runtime_probe}/runtime"').replace(f'diagnostics = "{root}/diagnostics"',f'diagnostics = "{diagnostics}"').replace(f'unit = "{unit}"',f'unit = "{runtime_unit}"')
        runtime_config.write_text(text)
        run(binary,'--config',runtime_config,'generate-units',root/'runtime-generated',binary)
        text=isolated_unit((root/'runtime-generated'/runtime_unit).read_text(),runtime_probe)
        text='\n'.join(line for line in text.splitlines() if not line.startswith('ExecStartPre='))+'\n'
        text=text.replace('Type=notify','Type=oneshot')
        text='\n'.join(f'ExecStart=/usr/bin/test -O "{runtime_probe}/runtime"' if line.startswith('ExecStart=') else line for line in text.splitlines())+'\n'
        path=pathlib.Path('/run/systemd/system')/runtime_unit;path.write_text(text);units.append(runtime_unit)
        run('systemctl','daemon-reload');run('systemctl','start',runtime_unit)
        assert (runtime_probe/'runtime').stat().st_uid==account.pw_uid
        check('configured RuntimeDirectory is created and owned inside the private runtime fixture')
        ctl('recover');run('chown','-R',user+':'+user,data)
        ctl('generate-units',root/'generated',binary)
        for original,name in [(unit,unit),('bds-discord.service',receiver)]:
            text=(root/'generated'/original).read_text()
            text=isolated_unit(text,root)
            if original=='bds-discord.service':text=text.replace('User=bds-discord','User='+user).replace('Group=bds-discord','Group='+user)
            path=pathlib.Path('/run/systemd/system')/name;path.write_text(text);units.append(name)
        run('systemctl','daemon-reload');run('systemd-analyze','verify',*[pathlib.Path('/run/systemd/system')/x for x in units])
        run('systemd-analyze','verify',*sorted((root/'generated').glob('*.service')),*sorted((root/'generated').glob('*.timer')))
        assert '*:00:00 Asia/Tokyo' in (root/'generated/bds-update.timer').read_text()
        assert ' auto-update' in (root/'generated/bds-update.service').read_text()
        run('systemctl','start',unit,receiver);assert status()['ready'];check('systemd READY requires owned TCP listener and console response')
        work=root/'store/engine/1.2.3.4'
        assert (work/'worlds').resolve()==data/'worlds'
        assert not any(p.is_symlink() for p in release.rglob('*'))
        assert run('runuser','-u',user,'--','test','-w',work).returncode==0
        assert run('runuser','-u',user,'--','test','-w',release/'bedrock_server',ok=False).returncode!=0
        check('execution directory is writable without granting writes to the vendor release')
        # A kernel-observation failure must not be retried as a broken BDS startup.
        run('systemctl','stop',unit);(work/'mode').write_text('uninspectable')
        before_restarts=run('systemctl','show',unit,'-p','NRestarts','--value').stdout
        assert run('systemctl','start',unit,ok=False).returncode
        time.sleep(2)
        assert run('systemctl','show',unit,'-p','ExecMainStatus','--value').stdout.strip()=='78'
        assert run('systemctl','show',unit,'-p','NRestarts','--value').stdout==before_restarts
        assert '起動確認処理の異常' in status()['reason']
        assert run('systemctl','show',unit,'-p','MainPID','--value').stdout.strip()=='0'
        (work/'mode').write_text('stderr-start');run('systemctl','reset-failed',unit);run('systemctl','start',unit)
        assert status()['ready'];run('systemctl','stop',unit);(work/'mode').unlink()
        run('systemctl','start',unit);assert status()['ready']
        check('inspection permission failure stops cleanly without retries, and stderr startup logs are captured')
        # Startup preparation is distinct from a child startup failure. Never
        # launch/retry BDS against another listener or a closing TCP connection.
        run('systemctl','stop',unit)
        commands_before=(data/'worlds/commands.log').read_bytes()
        with socket.socket() as occupied:
            occupied.bind(('127.0.0.1',server_port));occupied.listen()
            run('systemctl','reset-failed',unit,ok=False)
            assert run('systemctl','start',unit,ok=False).returncode
            time.sleep(1.2)
            assert run('systemctl','show',unit,'-p','ExecMainStatus','--value').stdout.strip()=='78'
            assert run('systemctl','show',unit,'-p','NRestarts','--value').stdout.strip()=='0'
            assert status()['phase']=='preparing' and status()['failed'] and status()['pid']==0
            assert '別の待受' in status()['reason']
        check('foreign TCP listener rejects preparation without launching or restarting BDS')
        with socket.socket() as previous:
            previous.bind(('127.0.0.1',server_port));previous.listen()
            with socket.create_connection(('127.0.0.1',server_port)) as client:
                accepted,_=previous.accept()
                with accepted:
                    accepted.shutdown(socket.SHUT_WR)
                    assert client.recv(1)==b''
                    client.shutdown(socket.SHUT_WR)
                    assert accepted.recv(1)==b''
        run('systemctl','reset-failed',unit)
        assert run('systemctl','start',unit,ok=False).returncode
        time.sleep(1.2)
        assert status()['phase']=='preparing' and status()['failed'] and status()['pid']==0
        assert '2秒以内' in status()['reason']
        assert run('systemctl','show',unit,'-p','ExecMainStatus','--value').stdout.strip()=='78'
        assert run('systemctl','show',unit,'-p','NRestarts','--value').stdout.strip()=='0'
        check('closing TCP connections have a bounded preparation deadline and do not consume BDS retries')
        # SIGTERM during preparation must cancel without spawning a child or
        # claiming a BDS save/exit that never took place.
        run('systemctl','reset-failed',unit)
        invocation=status()['invocation'];run('systemctl','start','--no-block',unit)
        until=time.monotonic()+5
        while time.monotonic()<until:
            current=status()
            if current['invocation']!=invocation and current['phase']=='preparing':break
            time.sleep(.01)
        assert current['invocation']!=invocation and current['phase']=='preparing'
        run('systemctl','stop',unit)
        assert status()['phase']=='stopped' and status()['stopped'] and not status()['failed']
        assert status()['pid']==0 and status()['child_exit'] is None
        assert run('systemctl','show',unit,'-p','ExecMainStatus','--value').stdout.strip()=='0'
        assert (data/'worlds/commands.log').read_bytes()==commands_before
        assert ctl('backup',ok=False).returncode
        check('stop during TCP preparation cancels without BDS execution, false save records or world commands')
        server_port=port()
        (data/'server.properties').write_text(f'transport=nethernet\nserver-port={server_port}\n')
        run('systemctl','reset-failed',unit,ok=False);run('systemctl','start',unit)
        assert status()['ready'] and status()['phase']=='running'
        # Neither recovery entry point may mutate a running BDS release.
        invocation=status()['invocation'];commands=(data/'worlds/commands.log').read_bytes()
        def release_links():return {str(p):p.lstat().st_ino for p in release.rglob('*') if p.is_symlink()}
        links=release_links()
        assert ctl('recover',ok=False).returncode and ctl('start-check',ok=False).returncode
        assert links==release_links() and status()['invocation']==invocation and (data/'worlds/commands.log').read_bytes()==commands
        check('manual and startup-only recovery refuse live BDS without replacing its links')
        # Both resident Rust processes, excluding the fake Minecraft child.
        pids=[int(run('systemctl','show',u,'-p','MainPID','--value').stdout) for u in (unit,receiver)]
        assert all(pid>0 for pid in pids),('resident process missing',pids)
        def cpu_ticks(pid):return sum(map(int,pathlib.Path(f'/proc/{pid}/stat').read_text().rsplit(')',1)[1].split()[11:13]))
        status_file=root/'runtime/status.json';state_before=status_file.read_bytes();mtime_before=status_file.stat().st_mtime_ns
        commands_before=(data/'worlds/commands.log').read_bytes()
        def voluntary(pid):return int(next(l.split(':',1)[1] for l in pathlib.Path(f'/proc/{pid}/status').read_text().splitlines() if l.startswith('voluntary_ctxt_switches:')))
        switches_before=voluntary(pids[0])
        before=sum(cpu_ticks(p) for p in pids);started=time.monotonic();time.sleep(30)
        seconds=time.monotonic()-started;after=sum(cpu_ticks(p) for p in pids)
        pss=sum(int(l.split()[1]) for p in pids for l in pathlib.Path(f'/proc/{p}/smaps_rollup').read_text().splitlines() if l.startswith('Pss:'))
        cpu=(after-before)/os.sysconf('SC_CLK_TCK')/seconds*100
        report['resident_pss_kib']=pss;report['idle_cpu_percent_one_core']=round(cpu,3);report['cpu_sample_seconds']=round(seconds,2)
        assert pss<=20*1024,(pss,'PSS target exceeded');assert cpu<=0.1,(cpu,'idle CPU target exceeded');check('two Rust processes meet PSS/idle CPU targets in isolated fixture')
        assert status_file.read_bytes()==state_before and status_file.stat().st_mtime_ns==mtime_before
        assert (data/'worlds/commands.log').read_bytes()==commands_before
        wakeups=voluntary(pids[0])-switches_before;report['idle_supervisor_wakeups']=wakeups
        assert wakeups<=2,('periodic idle wakeups remain',wakeups)
        ctl('status');check('idle supervisor sends no probes, writes no heartbeat and waits without periodic wakeups')
        # The child must receive normal signals, rather than inheriting our signalfd mask.
        child_pid=status()['pid'];mask=int(next(l.split(':',1)[1] for l in pathlib.Path(f'/proc/{child_pid}/status').read_text().splitlines() if l.startswith('SigBlk:')),16)
        assert not mask & sum(1 << (number-1) for number in [signal.SIGTERM,signal.SIGINT,signal.SIGCHLD])
        invocation=status()['invocation'];ctl('console','close-output')
        until=time.monotonic()+2
        while pathlib.Path(f'/proc/{child_pid}/fd/1').exists() and time.monotonic()<until:time.sleep(.01)
        assert not pathlib.Path(f'/proc/{child_pid}/fd/1').exists()
        before=sum(cpu_ticks(p) for p in pids);time.sleep(.2)
        assert sum(cpu_ticks(p) for p in pids)-before<=1,'closed stdout causes a busy loop'
        os.kill(child_pid,signal.SIGKILL)
        until=time.monotonic()+10
        while time.monotonic()<until:
            current=status()
            if current['ready'] and current['invocation']!=invocation:break
            time.sleep(.05)
        assert current['ready'] and current['invocation']!=invocation
        check('child exit wakes supervisor after stdout closes and systemd restarts BDS')
        # Unauthenticated requests can never become an action.
        import urllib.request,urllib.error
        try:urllib.request.urlopen(urllib.request.Request(f'http://127.0.0.1:{discord_port}/interactions',data=b'{"type":1}'),timeout=3)
        except urllib.error.HTTPError as e:assert e.code==401
        else:raise AssertionError('unsigned interaction accepted')
        check('unsigned HTTP interaction rejected')
        # A slow body must not serialize unrelated requests; all sockets expire.
        slow=[]
        try:
            def partial():
                connection=socket.create_connection(('127.0.0.1',discord_port),timeout=1)
                connection.settimeout(3)
                headers=f'POST /interactions HTTP/1.1\r\nHost: localhost\r\nContent-Length: 65536\r\nX-Signature-Timestamp: {int(time.time())}\r\nX-Signature-Ed25519: '+('0'*128)+'\r\n\r\n{'
                connection.sendall(headers.encode());return connection
            slow.append(partial());time.sleep(.1)
            try:urllib.request.urlopen(urllib.request.Request(f'http://127.0.0.1:{discord_port}/interactions',data=b'{}'),timeout=1)
            except urllib.error.HTTPError as e:assert e.code==401
            else:raise AssertionError('unsigned interaction accepted')
            for _ in range(3):slow.append(partial())
            time.sleep(.1)
            try:urllib.request.urlopen(urllib.request.Request(f'http://127.0.0.1:{discord_port}/interactions',data=b'{}'),timeout=1)
            except urllib.error.HTTPError as e:assert e.code==503,e.code
            else:raise AssertionError('unbounded connection accepted')
            for connection in slow:assert b'408' in connection.recv(256).split(b'\r\n',1)[0]
        finally:
            for connection in slow:connection.close()
        check('slow HTTP bodies expire, concurrent requests progress and excess connections are rejected')
        # Maintenance persists across separate CLI processes and blocks boot/manual/Discord starts.
        invocation=status()['invocation'];ctl('maintenance-begin')
        mode=root/'store/state/maintenance-mode.json';assert mode.exists()
        assert run('systemctl','show',unit,'-p','ActiveState','--value').stdout.strip()=='inactive'
        existing=backup_ids() if (root/'store/backups').exists() else set()
        ctl('daily');updating('offline');assert ctl('restart',ok=False).returncode
        run('systemctl','start',unit)
        assert run('systemctl','show',unit,'-p','ActiveState','--value').stdout.strip()=='inactive'
        assert (backup_ids() if (root/'store/backups').exists() else set())==existing
        ctl('maintenance-end');assert not mode.exists() and status()['ready'] and status()['invocation']!=invocation
        run('systemctl','stop',unit);ctl('maintenance-begin');ctl('maintenance-end')
        assert run('systemctl','show',unit,'-p','ActiveState','--value').stdout.strip()=='inactive'
        run('systemctl','start',unit)
        check('persistent maintenance blocks scheduled and manual starts, then restores only previously running BDS')
        ctl('maintenance-begin');(root/'store/engine/1.2.3.4/mode').write_text('no-console')
        assert ctl('maintenance-end',ok=False).returncode and mode.exists()
        assert run('systemctl','show',unit,'-p','MainPID','--value').stdout.strip()=='0'
        (root/'store/engine/1.2.3.4/mode').unlink();run('systemctl','reset-failed',unit);ctl('maintenance-end')
        assert status()['ready'] and not mode.exists()
        check('maintenance exit failure preserves guard and permits an explicit repaired retry')
        # A preflight failure must not send announcements, stop BDS or create a transaction.
        bad_config=root/'full-config.toml';bad_config.write_text((root/'config.toml').read_text().replace('minimum_free_mib = 0','minimum_free_mib = 18446744073709551615'))
        invocation=status()['invocation'];commands=(data/'worlds/commands.log').read_bytes()
        result=run(binary,'--config',bad_config,'backup',ok=False)
        assert result.returncode and status()['invocation']==invocation and (data/'worlds/commands.log').read_bytes()==commands
        assert not (root/'store/state/transaction.json').exists()
        check('capacity preflight failure does not announce, stop or modify the running server')
        # Copy failure must not leave a previously running server stopped.
        fakebin=root/'fakebin';fakebin.mkdir();(fakebin/'rsync').write_text('#!/bin/sh\nexit 23\n');(fakebin/'rsync').chmod(0o755)
        failed=subprocess.run([str(binary),'--config',str(root/'config.toml'),'backup'],env={**os.environ,'PATH':str(fakebin)+':'+os.environ['PATH']},capture_output=True,text=True,timeout=60)
        assert failed.returncode and status()['ready'];check('copy failure restarts old server without touching live world')
        # Killing the manager cannot unlock the still-running copy child.
        entered=root/'copy-entered';finished=root/'copy-finished'
        (fakebin/'rsync').write_text(f'#!/bin/sh\ntouch {entered}\nsleep 3\n/usr/bin/rsync "$@"\ntouch {finished}\n')
        process=subprocess.Popen([str(binary),'--config',str(root/'config.toml'),'backup'],env={**os.environ,'PATH':str(fakebin)+':'+os.environ['PATH']},stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
        until=time.monotonic()+15
        while not entered.exists() and time.monotonic()<until:time.sleep(.05)
        assert entered.exists();process.kill();process.wait(timeout=3)
        assert ctl('recover',ok=False).returncode!=0,'orphan copy lost its lock'
        until=time.monotonic()+10
        while not finished.exists() and time.monotonic()<until:time.sleep(.05)
        assert finished.exists();time.sleep(.1);ctl('recover');run('systemctl','start',unit);assert status()['ready'];check('orphaned copy retains lock and incomplete snapshot is cleaned only afterward')
        # Root job receipts must remain readable by the unprivileged HTTP receiver,
        # including when the maintenance unit applies UMask=0077.
        job={'id':uuid.uuid4().hex,'user':'3333333333333333333','kind':'restart','phase':'dispatched','created':int(time.time()),'boot':pathlib.Path('/proc/sys/kernel/random/boot_id').read_text().strip()}
        jobfile=root/'discord/job.json';jobfile.write_text(json.dumps(job));os.chown(jobfile,account.pw_uid,account.pw_gid);jobfile.chmod(0o600)
        result=subprocess.run([str(binary),'--config',str(root/'config.toml'),'discord-job','restart'],capture_output=True,text=True,timeout=60,preexec_fn=lambda:os.umask(0o077));assert result.returncode==0,result.stderr
        outcome=json.loads(run('runuser','-u',user,'--','cat',root/'store/state/discord-outcome.json').stdout);assert outcome['phase']=='done'
        invocation=status()['invocation'];assert ctl('discord-job','restart',ok=False).returncode;assert status()['invocation']==invocation;check('root job receipt is readable by receiver and duplicate execution is rejected')
        invocation=status()['invocation'];ctl('backup');assert status()['ready'] and status()['invocation']!=invocation;check('offline backup stops and starts real systemd invocation')
        snapshots=sorted((root/'store/backups').iterdir());snapshot=json.loads((snapshots[-1]/'snapshot.json').read_text());sid=snapshot['id'];snapshot_dir=root/'store/backups'/sid
        assert (snapshot_dir/'data/worlds/data').stat().st_ino!=(data/'worlds/data').stat().st_ino
        ctl('verify',sid);ctl('export',sid,root/'snapshot.tar.zst');run('zstd','-t',root/'snapshot.tar.zst');check('snapshot verifies and exports through one zstd process')
        (data/'worlds/data').write_text('changed');ctl('restore',sid);assert (data/'worlds/data').read_text()=='original-world';assert status()['ready'];check('restore copies independent world and restarts successfully')
        bad=cache_release('1.2.3.5','no-listener')
        (bad/'world_templates').write_text('invalid directory')
        result=updating('1.2.3.5',ok=False)
        assert result.returncode and status()['ready'] and os.readlink(root/'releases/current')=='1.2.3.4'
        assert not (root/'store/state/rejected-release.json').exists()
        assert json.loads((root/'store/state/pending-release.json').read_text())['id']=='1.2.3.5'
        (bad/'world_templates').unlink()
        check('execution-copy preparation failure restores service and keeps the candidate retryable')
        (bad/'bedrock_server').chmod(0o644)
        result=updating('1.2.3.5',ok=False)
        assert result.returncode and status()['ready'] and os.readlink(root/'releases/current')=='1.2.3.4'
        assert not (root/'store/state/rejected-release.json').exists()
        assert json.loads((root/'store/state/pending-release.json').read_text())['id']=='1.2.3.5'
        (bad/'bedrock_server').chmod(0o755)
        check('pre-launch failure restores the old service without rejecting an unexecuted update candidate')
        result=updating('1.2.3.5',ok=False);assert result.returncode!=0,result.stdout;assert os.readlink(root/'releases/current')=='1.2.3.4';assert status()['ready'];assert (root/'store/state/rejected-release.json').is_file();assert (data/'worlds/data').read_text()=='original-world';check('failed update rolls back world and executable after bounded retries')
        invocation=status()['invocation'];existing=backup_ids();updating('1.2.3.5')
        assert status()['invocation']==invocation and backup_ids()==existing
        assert json.loads((root/'store/state/rejected-release.json').read_text())['id']=='1.2.3.5'
        check('hourly checks never retry a rejected release or interrupt the recovered server')
        cache_release('1.2.3.6','uninspectable');result=updating('1.2.3.6',ok=False)
        assert result.returncode and status()['ready'] and os.readlink(root/'releases/current')=='1.2.3.4'
        assert json.loads((root/'store/state/rejected-release.json').read_text())['id']=='1.2.3.5'
        assert json.loads((root/'store/state/pending-release.json').read_text())['id']=='1.2.3.6'
        check('manager observation failure does not reject a candidate whose BDS readiness cannot be assessed')
        (root/'releases/1.2.3.6/mode').write_text('no-console')
        (root/'store/engine/1.2.3.6/mode').write_text('no-console')
        result=updating('1.2.3.6',ok=False)
        assert result.returncode and status()['ready'] and os.readlink(root/'releases/current')=='1.2.3.4'
        assert (data/'worlds/data').read_text()=='original-world'
        check('startup still requires console response and rolls back a listening but unresponsive candidate')
        assert any((root/'diagnostics').iterdir());check('failed startup leaves persistent diagnostic evidence')
        run('systemctl','stop',unit);assert status()['stopped'] and status()['child_exit']==0
        transaction={'id':'simulated-interruption','kind':'maintenance','phase':'applying','old_release':'1.2.3.4','snapshot':sid,'was_active':True,'owner':99999999,'owner_start':'not-running','boot':pathlib.Path('/proc/sys/kernel/random/boot_id').read_text().strip()}
        (root/'store/state/transaction.json').write_text(json.dumps(transaction));(data/'worlds/data').write_text('interrupted-new-version');(root/'releases/current').unlink();os.symlink('1.2.3.5',root/'releases/current')
        # Recovery can exceed the former service-wide 19s timeout (3+1+15).
        assert 'TimeoutStartSec=infinity' in (root/'generated'/unit).read_text()
        delayed=root/'delayed-start-check.sh';delayed.write_text(f'#!/bin/sh\nsleep 21\nexec "{binary}" --config "{root}/config.toml" start-check\n');delayed.chmod(0o755)
        override=pathlib.Path('/run/systemd/system')/(unit+'.d');override.mkdir()
        (override/'recovery.conf').write_text(f'[Service]\nExecStartPre=\nExecStartPre=+{delayed}\n')
        try:
            run('systemctl','daemon-reload');run('systemctl','start',unit)
            assert (data/'worlds/data').read_text()=='original-world' and os.readlink(root/'releases/current')=='1.2.3.4' and status()['ready']
        finally:
            shutil.rmtree(override);run('systemctl','daemon-reload')
        check('slow pre-start recovery outlives old service timeout and still applies BDS readiness deadlines')
        check('interrupted update recovers before next BDS start')
        # Half-replaced directory after a power loss is recoverable too.
        run('systemctl','stop',unit);(root/'store/state/transaction.json').write_text(json.dumps(transaction));shutil.rmtree(data)
        ctl('recover');assert (data/'worlds/data').read_text()=='original-world';check('interrupted data-directory replacement is recoverable')
        # The hourly worker uses the full production workflow with a local version source.
        run('systemctl','start',unit);assert status()['ready']
        invocation=status()['invocation'];existing=backup_ids()
        updating('1.2.3.4');assert status()['invocation']==invocation and backup_ids()==existing
        result=updating('offline',ok=False);assert result.returncode
        assert status()['invocation']==invocation and backup_ids()==existing
        check('unchanged versions and unavailable version source do not stop BDS or create backups')
        cache_release('1.2.3.7');updating('1.2.3.7')
        assert status()['ready'] and status()['invocation']!=invocation
        assert os.readlink(root/'releases/current')=='1.2.3.7'
        assert (data/'worlds/data').read_text()=='original-world'
        added=backup_ids()-existing;assert len(added)==1
        before_update=json.loads((root/'store/backups'/added.pop()/'snapshot.json').read_text());assert before_update['release']=='1.2.3.4'
        assert not (root/'store/state/pending-release.json').exists()
        check('new version is backed up, activated and readiness-checked during the hourly run')
        invocation=status()['invocation'];existing=backup_ids()
        updating('1.2.3.7');updating('1.2.3.4')
        assert status()['invocation']==invocation and backup_ids()==existing
        check('repeated checks neither restart the same version nor downgrade to an older release')
        with (root/'store/maintenance.lock').open('a') as lock:
            fcntl.flock(lock,fcntl.LOCK_EX)
            process=subprocess.Popen([str(updater),str(root/'config.toml'),'1.2.3.7'],stdout=subprocess.PIPE,stderr=subprocess.PIPE)
            try:
                time.sleep(.2);assert process.poll() is None
            finally:fcntl.flock(lock,fcntl.LOCK_UN)
            out,err=process.communicate(timeout=5);assert process.returncode==0,(out,err)
        assert status()['invocation']==invocation and backup_ids()==existing
        check('hourly update waits for concurrent maintenance and rechecks before acting')
        run('systemctl','stop',unit);cache_release('1.2.3.8');updating('1.2.3.8')
        assert run('systemctl','show',unit,'-p','ActiveState','--value').stdout.strip()=='inactive'
        assert os.readlink(root/'releases/current')=='1.2.3.7' and backup_ids()==existing
        assert json.loads((root/'store/state/pending-release.json').read_text())['id']=='1.2.3.8'
        check('hourly update stages files without starting a manually stopped server')
        ctl('daily');assert os.readlink(root/'releases/current')=='1.2.3.7'
        assert run('systemctl','show',unit,'-p','ActiveState','--value').stdout.strip()=='inactive'
        assert backup_ids()-existing
        check('daily backup remains independent and does not apply a staged update')
        # A failed service must never turn its world into a successful daily generation.
        existing=backup_ids();success=(root/'store/state/maintenance-success.json').read_bytes()
        active_release=root/'store/engine'/os.readlink(root/'releases/current');(active_release/'mode').write_text('no-console')
        # A clean inactive unit may have been garbage-collected by systemd.
        run('systemctl','reset-failed',unit,ok=False);run('systemctl','start',unit,ok=False)
        until=time.monotonic()+15
        while time.monotonic()<until:
            state=run('systemctl','show',unit,'-p','ActiveState','--value').stdout.strip()
            if state=='failed':break
            time.sleep(.05)
        assert state=='failed' and status()['failed']
        assert ctl('daily',ok=False).returncode and ctl('backup',ok=False).returncode
        assert backup_ids()==existing and (root/'store/state/maintenance-success.json').read_bytes()==success
        run('systemctl','reset-failed',unit)
        assert ctl('daily',ok=False).returncode, 'reset-failed must not forge a clean stop'
        assert backup_ids()==existing and not (root/'store/state/transaction.json').exists()
        (active_release/'mode').unlink()
        check('abnormal exit and reset-failed cannot publish normal backups or prune healthy generations')
        # Restore an export into independent paths, without any download or source checkout.
        recovery=root/'recovered';recovery.mkdir()
        for name in ['store','releases','runtime','diagnostics','discord']:(recovery/name).mkdir()
        restored_unit='bds-restore-'+token+'.service'
        restore_config=root/'restore-config.toml';text=(root/'config.toml').read_text().replace(unit,restored_unit)
        for name in ['store','releases','runtime','diagnostics','discord']:text=text.replace(f'{root}/{name}"',f'{recovery}/{name}"')
        restore_config.write_text(text)
        def restoring(*args,ok=True):return run(binary,'--config',restore_config,*args,ok=ok)
        restoring('import-package',root/'snapshot.tar.zst')
        assert (recovery/'store/data/worlds/data').read_text()=='original-world'
        assert os.readlink(recovery/'releases/current')=='1.2.3.4'
        assert (recovery/'store/data/behavior_packs/custom/manifest.json').read_text()=='fixture-custom-pack'
        assert (recovery/'store/data/behavior_packs/custom/empty').is_dir()
        assert (recovery/'store/engine/1.2.3.4/behavior_packs/custom').resolve()==recovery/'store/data/behavior_packs/custom'
        assert restoring('import-package',root/'snapshot.tar.zst',ok=False).returncode
        for name in ['runtime','diagnostics']:os.chown(recovery/name,account.pw_uid,account.pw_gid)
        restoring('generate-units',recovery/'generated',binary)
        text=(recovery/'generated'/restored_unit).read_text()
        text=isolated_unit(text,root)
        path=pathlib.Path('/run/systemd/system')/restored_unit;path.write_text(text);units.append(restored_unit)
        run('systemctl','daemon-reload');run('systemctl','start',restored_unit)
        assert json.loads((recovery/'runtime/status.json').read_text())['ready']
        run('systemctl','stop',restored_unit)
        check('portable export restores exact BDS and world on fresh paths, starts successfully and refuses overwrites')
        # Tampered contents and unsafe archive links must never publish data/current.
        import tarfile
        unpack=root/'archive-unpack';unpack.mkdir()
        with (root/'archive.tar').open('wb') as stream:subprocess.run(['zstd','-d','-q','-c',str(root/'snapshot.tar.zst')],stdout=stream,check=True)
        with tarfile.open(root/'archive.tar') as archive:archive.extractall(unpack,filter='data')
        (unpack/'data/worlds/data').write_text('tampered')
        with tarfile.open(root/'tampered.tar','w') as archive:
            for child in unpack.iterdir():archive.add(child,arcname=child.name)
        run('zstd','-q',root/'tampered.tar','-o',root/'tampered.tar.zst')
        shutil.rmtree(recovery/'store/data');(recovery/'releases/current').unlink()
        assert restoring('import-package',root/'tampered.tar.zst',ok=False).returncode
        assert not (recovery/'store/data').exists() and not (recovery/'releases/current').exists()
        with tarfile.open(root/'unsafe.tar','w') as archive:
            link=tarfile.TarInfo('data/escape');link.type=tarfile.SYMTYPE;link.linkname='/etc/passwd';archive.addfile(link)
        run('zstd','-q',root/'unsafe.tar','-o',root/'unsafe.tar.zst')
        assert restoring('import-package',root/'unsafe.tar.zst',ok=False).returncode
        assert not (recovery/'store/data').exists()
        check('tampered and symlink-containing recovery archives are rejected before publication')
        # Initial import retries use a durable record, not deletion of existing data.
        imported=root/'imported';old=root/'old';(old/'worlds').mkdir(parents=True)
        (old/'worlds/data').write_text('import-world');(old/'server.properties').write_text(f'transport=nethernet\nserver-port={server_port}\n');(old/'.installed-version').write_text('1.2.3.4')
        cached=imported/'releases/1.2.3.4';cached.mkdir(parents=True);shutil.copy2(fake,cached/'bedrock_server')
        (cached/'release.json').write_text(json.dumps({'id':'1.2.3.4','url':'fixture','sha256':'fixture'}))
        import_config=root/'import-config.toml';text=(root/'config.toml').read_text()
        for name in ['store','releases','runtime','diagnostics','discord']:text=text.replace(f'{root}/{name}"',f'{imported}/{name}"')
        import_config.write_text(text)
        def importing(*args,ok=True):return run(binary,'--config',import_config,*args,ok=ok)
        (cached/'behavior_packs/vanilla').mkdir(parents=True)
        (cached/'behavior_packs/vanilla/kept.json').write_text('vendor')
        (cached/'behavior_packs/vanilla/deleted.json').write_text('vendor')
        (old/'behavior_packs/vanilla').mkdir(parents=True);(old/'behavior_packs/vanilla/kept.json').write_text('vendor')
        assert importing('import-legacy',old,ok=False).returncode
        assert not (imported/'store/data').exists() and not (imported/'releases/current').exists() and not (imported/'store/state/import.json').exists()
        shutil.rmtree(old/'behavior_packs/vanilla')
        assert importing('import-legacy',old,ok=False).returncode
        assert not (imported/'store/data').exists() and not (imported/'store/state/import.json').exists()
        shutil.copytree(cached/'behavior_packs/vanilla',old/'behavior_packs/vanilla')
        check('legacy import refuses removed vendor files and entire packs before publishing any data')
        reference=imported/'releases/1.2.3.3';(reference/'behavior_packs/vanilla').mkdir(parents=True)
        (reference/'release.json').write_text(json.dumps({'id':'1.2.3.3','url':'fixture','sha256':'previous'}))
        (reference/'behavior_packs/vanilla/obsolete.json').write_text('old official bytes')
        obsolete=old/'behavior_packs/vanilla/obsolete.json';obsolete.write_text('old official bytes')
        custom=old/'behavior_packs/custom';custom.mkdir();(custom/'manifest.json').write_text('custom addon remains')
        # Preparation neither requires a stopped unit nor modifies the source/world.
        run('systemctl','start',unit);invocation=status()['invocation']
        importing('prepare-legacy',old,'1.2.3.3')
        plan=imported/'store/state/legacy-plan.json'
        assert len(json.loads(plan.read_text())['extras'])==1 and status()['invocation']==invocation
        assert not (imported/'store/data').exists() and obsolete.read_text()=='old official bytes'
        run('systemctl','stop',unit)
        check('legacy preparation verifies historical leftovers while Minecraft stays running')
        # A changed/removed planned extra or an unplanned addition still blocks publication.
        for action in ['changed','missing','added','current-changed','current-missing']:
            if action=='changed':obsolete.write_text('unknown changed content')
            elif action=='missing':obsolete.unlink()
            elif action=='added':(obsolete.parent/'unapproved.json').write_text('unknown')
            elif action=='current-changed':(obsolete.parent/'kept.json').write_text('modified')
            else:(obsolete.parent/'kept.json').unlink()
            assert importing('import-legacy',old,ok=False).returncode
            assert not (imported/'store/data').exists() and not (imported/'releases/current').exists()
            obsolete.write_text('old official bytes');(obsolete.parent/'kept.json').write_text('vendor')
            (obsolete.parent/'unapproved.json').unlink(missing_ok=True)
        check('legacy import rechecks planned leftovers and rejects subsequent source changes')
        # Fail ownership after publication to exercise durable finalization separately.
        import_config.write_text(text.replace(f'user = "{user}"',f'user = "bds-missing-{token}"'))
        result=importing('import-legacy',old,ok=False);assert result.returncode and (imported/'store/state/import.json').exists()
        assert (imported/'store/data/worlds/data').read_text()=='import-world'
        assert importing('restart',ok=False).returncode
        import_config.write_text(text);importing('import-legacy',old)
        assert not (imported/'store/state/import.json').exists();assert os.readlink(imported/'releases/current')=='1.2.3.4'
        assert (old/'worlds/data').read_text()=='import-world' and obsolete.read_text()=='old official bytes'
        assert not (imported/'store/data/behavior_packs/vanilla').exists() and not plan.exists()
        assert (imported/'store/data/behavior_packs/custom/manifest.json').read_text()=='custom addon remains'
        check('historical leftovers are excluded, custom addons preserved and the source remains unchanged')
        check('failed initial import retries safely without deleting destination or changing source')
        # Simulate power loss just before data publication, then after activation.
        stage=imported/'store/.import-interrupted';(imported/'store/data').rename(stage);(imported/'releases/current').unlink()
        marker=imported/'store/state/import.json';record={'release':'1.2.3.4','stage':stage.name};marker.write_text(json.dumps(record))
        importing('recover');assert (imported/'store/data/worlds/data').read_text()=='import-world';assert not marker.exists()
        marker.write_text(json.dumps(record));importing('recover');assert not marker.exists()
        check('initial import recovers interruption before publication and after activation')
        # New initialization shares the same durable publication as both import paths.
        initialized=root/'initialized';cached=initialized/'releases/1.2.3.4';cached.mkdir(parents=True)
        shutil.copy2(fake,cached/'bedrock_server');(cached/'release.json').write_text(json.dumps({'id':'1.2.3.4','url':'fixture','sha256':'fixture'}))
        (cached/'world_templates').write_text('fail after data publication')
        init_config=root/'init-config.toml';text=(root/'config.toml').read_text()
        for name in ['store','releases','runtime','diagnostics','discord']:text=text.replace(f'{root}/{name}"',f'{initialized}/{name}"')
        init_config.write_text(text)
        def initializing(*args,ok=True):return run(binary,'--config',init_config,*args,ok=ok)
        def init_version(version,ok=True):return run(initializer,init_config,version,ok=ok)
        result=init_version('1.2.3.4',ok=False)
        marker=initialized/'store/state/import.json'
        assert result.returncode and marker.exists() and (initialized/'store/data').is_dir() and not (initialized/'releases/current').exists()
        # Keep an administrator's edits across retries, without checking a newer release.
        preserved=initialized/'store/data/worlds/preserved';preserved.write_text('retain initialized data')
        (cached/'world_templates').unlink();init_version('offline')
        assert not marker.exists() and os.readlink(initialized/'releases/current')=='1.2.3.4' and preserved.read_text()=='retain initialized data'
        assert initializing('init',ok=False).returncode
        check('interrupted init resumes through its durable checkpoint without downloads or overwrites')
        stage=initialized/'store/.import-init-interrupted';(initialized/'store/data').rename(stage);(initialized/'releases/current').unlink()
        record={'release':'1.2.3.4','stage':stage.name};marker.write_text(json.dumps(record))
        initializing('recover');assert preserved.read_text()=='retain initialized data' and not marker.exists()
        marker.write_text(json.dumps(record));initializing('recover');assert not marker.exists()
        # Unknown data has no checkpoint and must never be silently adopted or erased.
        (initialized/'releases/current').unlink()
        assert initializing('recover',ok=False).returncode and initializing('init',ok=False).returncode
        assert preserved.read_text()=='retain initialized data'
        check('init recovery handles publication boundaries and rejects unknown preexisting data')
        # A status write failure must not deadlock BDS on its stdout pipe.
        active_release=root/'store/engine'/os.readlink(root/'releases/current')
        (active_release/'mode').write_text('large-stop-output');run('systemctl','reset-failed',unit,ok=False);run('systemctl','start',unit);assert status()['ready']
        status_file=root/'runtime/status.json';status_file.unlink();status_file.mkdir()
        run('systemctl','--no-block','stop',unit)
        try:
            until=time.monotonic()+10
            while time.monotonic()<until:
                state=run('systemctl','show',unit,'-p','ActiveState','--value').stdout.strip()
                if state=='failed':break
                time.sleep(.1)
            assert state=='failed',state
            assert run('systemctl','show',unit,'-p','MainPID','--value').stdout.strip()=='0'
        finally:
            status_file.rmdir();(active_release/'mode').unlink()
        check('supervisor error still drains large stop output and BDS exits without a forced kill')
        print(json.dumps(report,ensure_ascii=False,indent=2),flush=True)
        if os.environ.get('BDS_ACCEPTANCE_REPORT'):pathlib.Path(os.environ['BDS_ACCEPTANCE_REPORT']).write_text(json.dumps(report,ensure_ascii=False,indent=2)+'\n')
    except BaseException:
        for name in units:print(run('journalctl','-u',name,'--no-pager','-n','70',ok=False).stdout,file=sys.stderr)
        raise
    finally:
        for name in units:
            run('systemctl','stop',name,ok=False);run('systemctl','reset-failed',name,ok=False);(pathlib.Path('/run/systemd/system')/name).unlink(missing_ok=True)
        run('systemctl','daemon-reload',ok=False)
        if created:run('userdel',user,ok=False)
        if runtime_probe is not None:shutil.rmtree(runtime_probe)
        shutil.rmtree(root)
if __name__=='__main__':main()
