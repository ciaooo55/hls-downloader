"""Isolated acceptance for the free CLI.

Uses local origins only. This is a development component check, not a claim that
the installer, browser or native workbench matrices passed for these binaries.
"""
from __future__ import annotations

import argparse
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import traceback
import uuid
from urllib.parse import urlsplit

from v7_core_ipc import connect, free_port, send_frame as send
from validation_workspace import test_tmp


class Origin(ThreadingHTTPServer):
    daemon_threads = True
    def handle_error(self, *_):
        pass


def run(args):
    import psutil
    args.work.mkdir(parents=True, exist_ok=True)
    args.report.parent.mkdir(parents=True, exist_ok=True)
    os.chdir(args.work)
    resources = args.resources.resolve()
    cli = resources / 'HLSDownloaderCli.exe'
    engine = resources / 'HLSDownloaderEngine.exe'
    result = {'passed': False, 'finished': False, 'scope': 'development component acceptance',
              'checks': [], 'components': {p.name: hashlib.sha256(p.read_bytes()).hexdigest() for p in [cli, engine]}}
    requests = []
    payload = bytes(range(256)) * 32768
    lifecycle_cutoff = len(payload) - 256 * 1024
    release_lifecycle_tail = threading.Event()
    origin = None
    core_port, origin_port = free_port(), free_port()
    base = f'http://127.0.0.1:{origin_port}'

    class Handler(BaseHTTPRequestHandler):
        protocol_version = 'HTTP/1.1'
        def log_message(self, *_):
            pass
        def do_HEAD(self):
            self.handle_body(False)
        def do_GET(self):
            self.handle_body(True)
        def handle_body(self, include):
            path = urlsplit(self.path).path
            record = {'path': path, 'method': self.command, 'range': self.headers.get('Range'),
                      'if_none_match': self.headers.get('If-None-Match'), 'bytes': 0,
                      'user_agent': self.headers.get('User-Agent'), 'referer': self.headers.get('Referer'),
                      'cookie': self.headers.get('Cookie'), 'cli_header': self.headers.get('X-CLI-Fixture')}
            requests.append(record)
            bodies = {
                '/context.bin': b'context-fixture' * 4096,
                '/fixture.bin': payload,
            }
            data = bodies.get(path, b'not found')
            etag = '"fixture-1"'
            status = 200 if path in bodies else 404
            if self.headers.get('If-None-Match') == etag:
                self.send_response(304); self.send_header('ETag', etag); self.send_header('Content-Length', '0'); self.end_headers(); return
            start, end = 0, len(data) - 1
            range_value = self.headers.get('Range')
            if status == 200 and range_value:
                a, b = range_value.removeprefix('bytes=').split('-', 1)
                if not a:
                    start = max(0, len(data) - int(b))
                else:
                    start, end = int(a), min(int(b) if b else end, end)
                status = 206
            self.send_response(status)
            self.send_header('Content-Length', str(end - start + 1))
            self.send_header('ETag', etag)
            self.send_header('Content-Type', 'application/octet-stream')
            self.send_header('Accept-Ranges', 'bytes')
            if status == 206:
                self.send_header('Content-Range', f'bytes {start}-{end}/{len(data)}')
            self.end_headers()
            if not include:
                return
            for offset in range(start, end + 1, 32768):
                chunk = data[offset:min(offset + 32768, end + 1)]
                if path == '/fixture.bin' and offset + len(chunk) > lifecycle_cutoff:
                    release_lifecycle_tail.wait()
                try:
                    self.wfile.write(chunk); self.wfile.flush(); record['bytes'] += len(chunk)
                except OSError:
                    break

    def save():
        args.report.write_text(json.dumps(result, ensure_ascii=False, indent=2), encoding='utf-8')
    def check(name, fn):
        result['phase'] = name; save()
        started = time.monotonic()
        try:
            evidence = fn()
            result['checks'].append({'name': name, 'passed': True, 'seconds': round(time.monotonic()-started, 3), 'evidence': evidence})
        except Exception as e:
            result['checks'].append({'name': name, 'passed': False, 'error': repr(e), 'traceback': traceback.format_exc()})
        save()
    def invoke(*arguments, code=0, input_text=None):
        args.report.with_suffix('.invocation.json').write_text(json.dumps({'arguments':list(map(str,arguments)),'started':time.time()}),encoding='utf-8')
        proc = subprocess.run([str(cli), '--json', *map(str, arguments)], input=input_text.encode('utf-8') if input_text is not None else None, capture_output=True, timeout=40)
        assert proc.returncode == code, (arguments, proc.returncode, proc.stdout.decode('utf-8', 'replace'), proc.stderr.decode('utf-8', 'replace'))
        return json.loads((proc.stdout if code == 0 else proc.stderr).decode('utf-8'))
    def ipc(message):
        with connect(core_port) as channel:
            return send(channel, message)
    def until(fn, predicate, seconds=40):
        deadline = time.monotonic() + seconds
        while True:
            value = fn()
            if predicate(value): return value
            if time.monotonic() >= deadline: raise AssertionError(value)
            time.sleep(.2)
    def task(task_id):
        return next(t for t in ipc({'type': 'snapshot', 'request_id': 1})['tasks'] if t['task_id'] == task_id)
    def owned_cores():
        return [p for p in psutil.process_iter(['exe']) if p.info['exe'] and Path(p.info['exe']) == engine]
    def stop_core():
        for p in owned_cores(): p.kill(); p.wait(timeout=10)

    try:
        os.environ.update(HLS_VM_ACCEPTANCE='1', HLS_V7_DATA_DIR=str(args.work/'data'),
                          HLS_V7_DOWNLOAD_DIR=str(args.work/'downloads'), HLS_V7_CORE_TCP='1', HLS_V7_CORE_BIND=f'127.0.0.1:{core_port}',
                          HLS_V7_PIPE=rf'\\.\pipe\HLSDownloader.FreeParity.{uuid.uuid4().hex}', TEMP=str(args.work/'tmp'), TMP=str(args.work/'tmp'))
        (args.work/'tmp').mkdir(exist_ok=True)
        origin = Origin(('127.0.0.1', origin_port), Handler)
        threading.Thread(target=origin.serve_forever, daemon=True).start()

        def startup():
            assert invoke('list')['tasks'] == []
            for _ in range(3): invoke('list')
            assert len(owned_cores()) == 1
            response = ipc({'type':'store_settings', 'request_id':1, 'values':{
                'legal_terms_accepted':True, 'legal_terms_version':'2026-12-11-cn-1',
                'download_dir':str(args.work/'downloads'), 'temp_dir':str(args.work/'tmp'),
                'download_progress_window_enabled':False, 'download_complete_popup_enabled':False,
                'default_concurrency':2, 'queue_max_active':2}})
            assert response['type'] == 'settings', response
            return {'core_count':1, 'workbench_started':False}
        check('cli-starts-one-core-without-workbench', startup)

        def cli_lifecycle():
            item=invoke('add',base+'/fixture.bin','--name','中文 文件.bin','--dir',args.work/'downloads'/'中文 空格','--paused')['tasks'][0]
            task_id=item['task_id']; assert item['status']=='paused'
            assert task(task_id)['downloaded_bytes']==0
            try:
                invoke('resume', task_id)
                until(lambda:task(task_id),lambda t:t['status']=='downloading' and 0 < t['downloaded_bytes'] < len(payload))
                invoke('pause',task_id)
                until(lambda:task(task_id),lambda t:t['status']=='paused' and t['active_workers']==0)
                stop_core(); invoke('list')
                assert invoke('show',task_id)['tasks'][0]['status']=='paused'
            finally:
                release_lifecycle_tail.set()
            invoke('resume',task_id)
            complete=until(lambda:task(task_id),lambda t:t['status'] in ['completed','failed'])
            assert complete['status']=='completed',complete
            output=Path(complete['output_path']); digest=hashlib.sha256(output.read_bytes()).hexdigest()
            assert digest==hashlib.sha256(payload).hexdigest()
            export=args.work/'任务 导出.json'; invoke('export',task_id,'--output',export)
            assert export.is_file(); invoke('export',task_id,'--output',export,code=5)
            invoke('show','missing-task',code=4); invoke('invalid-command',code=2)
            invoke('remove',task_id); assert output.is_file()
            (args.work/'nested').mkdir(exist_ok=True)
            for relative in [Path('nested')/'..'/export.name, export.name]:
                paused=invoke('add',relative,'--paused')['tasks']
                assert len(paused)==1 and paused[0]['status']=='paused',paused
                invoke('remove',paused[0]['task_id'])
            imported=invoke('import',export); assert imported['tasks'],imported
            return {'sha256':digest,'unicode_path':str(output),'preserved_on_remove':True,'restart_restored_paused':True}
        check('cli-lifecycle-recovery-export-import',cli_lifecycle)

        def cli_queue():
            assert invoke('queue','stop','default')['enabled'] is False
            try:
                # Same-URL admission intentionally reuses the previous imported task.
                item=invoke('add',base+'/fixture.bin?queue-control','--name','queue-control.bin')['tasks'][0]
                current=task(item['task_id'])
                assert current['downloaded_bytes']==0 and current['active_workers']==0,current
            finally:
                assert invoke('queue','start','default')['enabled'] is True
            done=until(lambda:task(item['task_id']),lambda t:t['status'] in ['completed','failed'])
            assert done['status']=='completed',done
            output=Path(done['output_path']);assert hashlib.sha256(output.read_bytes()).digest()==hashlib.sha256(payload).digest()
            for format in ['csv','urls']:
                exported=args.work/('queue-export.'+format)
                invoke('export',item['task_id'],'--format',format,'--output',exported)
                assert exported.stat().st_size>0
            invoke('remove',item['task_id'],'--delete-files');assert not output.exists()
            invoke('queue','start','nonexistent-queue',code=4)
            return {'queued_without_transfer':True,'started_and_sha256_correct':True,'csv_urls_export':True,'explicit_delete_files':True}
        check('cli-queue-controls-and-explicit-file-deletion',cli_queue)

        def cli_context():
            context = dict(url=base+'/context.bin',headers={'Cookie':'cli-fixture=local-only','X-CLI-Fixture':'stdin-fixture'})
            created = invoke('add','--context','-','--name','context.bin',input_text=json.dumps(context))
            assert 'cli-fixture' not in json.dumps(created) and context['url'] not in json.dumps(created)
            item = created['tasks'][0]
            done = until(lambda:task(item['task_id']),lambda t:t['status'] in ['completed','failed'])
            assert done['status']=='completed',done
            assert Path(done['output_path']).read_bytes()==b'context-fixture'*4096
            observed = [r for r in requests if r['path']=='/context.bin']
            assert observed and all(r['cookie']=='cli-fixture=local-only' and r['cli_header']=='stdin-fixture' for r in observed),observed
            return {'stdin_context_applied':True,'default_result_redacted':True}
        check('cli-stdin-context-and-default-redaction',cli_context)

        if args.unit_tests:
            def units():
                filters=['http_engine::tests::active_split_preserves_reserved_read_and_never_overlaps_tail']
                records=[]
                for test in filters:
                    proc=subprocess.run([str(args.unit_tests),test,'--nocapture'],capture_output=True,timeout=30)
                    record={'filter':test,'exit_code':proc.returncode,'stdout':proc.stdout.decode('utf-8','replace'),'stderr':proc.stderr.decode('utf-8','replace')}
                    records.append(record)
                assert all(r['exit_code']==0 and '0 passed' not in r['stdout'] for r in records),records
                return records
            check('targeted-rust-tests-in-sandbox',units)
        result['passed']=bool(result['checks']) and all(c['passed'] for c in result['checks'])
    except Exception as e:
        result['error']=repr(e); result['traceback']=traceback.format_exc()
    finally:
        stop_core()
        if origin:
            origin.shutdown()
            origin.server_close()
        result['requests']=requests; result['finished']=True; save()
    return 0 if result['passed'] else 1


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--resources', type=Path)
    parser.add_argument('--work', type=Path)
    parser.add_argument('--report', type=Path, required=True)
    parser.add_argument('--unit-tests', type=Path)
    parser.add_argument('--isolated-engine', type=Path)
    parser.add_argument('--isolated-cli', type=Path)
    args = parser.parse_args()
    args.report = args.report.resolve()
    if args.unit_tests:
        args.unit_tests = args.unit_tests.resolve()
    if args.isolated_engine or args.isolated_cli:
        if not all((args.isolated_engine, args.isolated_cli)) or args.resources or args.work:
            parser.error('Use both isolated components, or Sandbox resources/work, exclusively')
        workspace = Path(__file__).resolve().parents[2]
        if not args.report.is_relative_to(workspace):
            parser.error('Isolated report must stay in the project workspace')
        sources = {name: source.resolve() for name, source in (
            ('HLSDownloaderEngine.exe', args.isolated_engine), ('HLSDownloaderCli.exe', args.isolated_cli))}
        if any(not source.is_file() for source in sources.values()):
            parser.error('An isolated component is missing')
        previous = Path.cwd()
        with tempfile.TemporaryDirectory(prefix='hls-free-parity-', dir=test_tmp()) as temporary:
            directory = Path(temporary)
            args.resources, args.work = directory/'resources', directory/'work'
            args.resources.mkdir()
            for name, source in sources.items():
                shutil.copy2(source, args.resources/name)
            runtime = args.isolated_engine.resolve().parent/'vcruntime140.dll'
            if runtime.is_file():
                shutil.copy2(runtime, args.resources/runtime.name)
            try:
                code = run(args)
            finally:
                os.chdir(previous)
        report = json.loads(args.report.read_text(encoding='utf-8'))
        report['isolated_runtime_cleaned'] = not directory.exists()
        args.report.write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding='utf-8')
        return code
    if not args.resources or not args.work:
        parser.error('Sandbox resources/work or both isolated components are required')
    assert os.environ.get('USERNAME') == 'WDAGUtilityAccount', 'Existing resources/work is Windows Sandbox only'
    sys.path.insert(0, r'C:\QADeps')
    args.resources, args.work = args.resources.resolve(), args.work.resolve()
    return run(args)


if __name__ == '__main__':
    raise SystemExit(main())
