"""Isolated task fixtures and a suspended real player regression."""
from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import os
from pathlib import Path
from validation_workspace import test_tmp
import shutil
import socket
import sqlite3
import subprocess
import time
import uuid

import psutil

from v7_core_ipc import connect, send_frame as send


def wait(predicate, timeout=20):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(.025)
    raise TimeoutError('resource fixture condition not reached')


class Core:
    def __init__(self, engine, root, *, environment=None):
        self.engine, self.root = engine, root
        self.environment = environment or {}

    def __enter__(self):
        self.root.mkdir(parents=True, exist_ok=True)
        with socket.socket() as probe:
            probe.bind(('127.0.0.1', 0))
            self.port = probe.getsockname()[1]
        env = {**os.environ, 'HLS_V7_DATA_DIR': str(self.root/'data'),
               'HLS_V7_DOWNLOAD_DIR': str(self.root/'downloads'), 'HLS_V7_CORE_TCP': '1',
               'HLS_V7_CORE_BIND': f'127.0.0.1:{self.port}',
               'HLS_V7_PIPE': rf'\\.\pipe\HLSResource-{uuid.uuid4().hex}'}
        env.update(self.environment)
        self.log = (self.root/'core.log').open('ab')
        self.process = subprocess.Popen([str(self.engine), '--no-tray'], env=env,
            stdout=self.log, stderr=self.log, creationflags=subprocess.CREATE_NO_WINDOW)
        self.ps = psutil.Process(self.process.pid)
        try:
            self.ipc = connect(self.port)
            self.ipc.settimeout(25)
            self.call({'type': 'store_settings', 'request_id': 1, 'values': {
                'download_progress_window_enabled': False, 'download_complete_popup_enabled': False,
                'av_scan_enabled': False, 'auto_retry_failed_max': 0}})
            return self
        except BaseException:
            self.__exit__()
            raise

    def call(self, value):
        response = send(self.ipc, value)
        assert response.get('type') != 'error', response
        return response

    def command(self, value):
        return self.call({'type': 'command', 'request_id': 2, 'command': value})

    def snapshot(self):
        return self.call({'type': 'snapshot', 'request_id': 3})

    def __exit__(self, *_):
        if getattr(self, 'ipc', None):
            self.ipc.close()
        children = self.ps.children(recursive=True) if self.process.poll() is None else []
        for child in children:
            try:
                child.kill()
            except psutil.NoSuchProcess:
                pass
        self.process.terminate()
        self.process.wait(timeout=15)
        self.log.close()


def seeded_tasks(engine, root, task_count=1000):
    assert 1 <= task_count <= 1000
    with Core(engine, root) as core:
        core.command({'kind': 'create_task', 'spec': {
            'url': 'http://127.0.0.1:9/resource-fixture', 'filename': 'fixture.bin',
            'resource_kind': 'file', 'proxy': 'hls-downloader://direct-proxy'}})
        template = core.snapshot()['tasks'][0]
    db = root/'data/data.db'
    with sqlite3.connect(db) as connection:
        connection.execute('DELETE FROM tasks')
        connection.execute('DELETE FROM task_specs')
        for index in range(task_count):
            tid = f'fixture-{index}'
            task = {**template, 'task_id': tid, 'status': 'paused', 'stage': 'transfer',
                    'downloaded_bytes': 0, 'total_bytes': 1_000_000_000,
                    'speed_bytes_per_sec': 0, 'output_path': '', 'available_actions': ['resume','delete'],
                    'log_tail': ['fixture history ' + 'x'*100]*12}
            connection.execute('INSERT INTO tasks VALUES(?,?,?,?,?)',
                               (tid, json.dumps(task), index, index, 0))
            connection.execute('INSERT INTO task_specs(task_id, spec_json) VALUES(?,?)',
                               (tid, json.dumps({'url': 'http://127.0.0.1:9/fixture', 'resource_kind': 'file'})))
    with Core(engine, root) as core:
        tasks = core.snapshot()['tasks']
        assert len(tasks) == task_count and all(task['status'] == 'paused' for task in tasks)
        return {'tasks': task_count, 'scope': 'persisted paused task fixtures; no injected progress'}


def suspended_player(engine, root, media):
    output = root/'downloads/player.mp4'
    output.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(media, output)
    with Core(engine, root) as core:
        core.command({'kind': 'create_task', 'spec': {
            'url': 'http://127.0.0.1:9/player-fixture', 'filename': 'player.mp4',
            'resource_kind': 'file'}})
        template = core.snapshot()['tasks'][0]
    with sqlite3.connect(root/'data/data.db') as connection:
        template.update(status='completed', stage='completed', output_path=str(output),
                        output_missing=False, playback_ready=True)
        connection.execute('UPDATE tasks SET snapshot_json=? WHERE task_id=?',
                           (json.dumps(template), template['task_id']))
    with Core(engine, root) as core:
        tid = template['task_id']
        def status():
            value = core.command({'kind': 'player_control', 'action': 'status'})
            return next(e['event'] for e in value['events'] if e['event']['kind'] == 'player_session')
        core.command({'kind': 'play_task', 'task_id': tid})
        wait(lambda: status()['position_available'])
        child = next(p for p in core.ps.children() if '--player-process' in p.cmdline())
        child.suspend()
        try:
            with ThreadPoolExecutor(max_workers=1) as executor:
                started = time.perf_counter()
                blocked = executor.submit(status)
                # A second IPC connection must remain useful while player I/O is stuck.
                with connect(core.port) as other:
                    tick = time.perf_counter()
                    assert send(other, {'type': 'snapshot', 'request_id': 88})['tasks']
                    snapshot_ms = (time.perf_counter()-tick)*1000
                value = blocked.result(timeout=15)
                timeout_seconds = time.perf_counter()-started
            assert 8 < timeout_seconds < 14, timeout_seconds
            assert not value['active'], value
            wait(lambda: not child.is_running())
            core.command({'kind': 'play_task', 'task_id': tid})
            wait(lambda: status()['position_available'])
            replacement = next(p for p in core.ps.children() if '--player-process' in p.cmdline())
            assert replacement.pid != child.pid
            core.command({'kind': 'player_control', 'action': 'stop'})
            assert not status()['active']
            return {'timeout_seconds': round(timeout_seconds, 3),
                    'concurrent_snapshot_ms': round(snapshot_ms, 3),
                    'old_pid': child.pid, 'replacement_pid': replacement.pid, 'passed': True}
        finally:
            if child.is_running():
                child.resume()
                child.kill()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--engine', type=Path, required=True)
    parser.add_argument('--media', type=Path, required=True)
    parser.add_argument('--report', type=Path, required=True)
    args = parser.parse_args()
    assert os.environ.get('HLS_VM_ACCEPTANCE') == '1', 'Sandbox only'
    root = test_tmp()/('resources-'+uuid.uuid4().hex)
    result = {'passed': False, 'scope': 'isolated real player fault recovery',
              'engine_sha256': hashlib.sha256(args.engine.read_bytes()).hexdigest()}
    try:
        result['suspended_player'] = suspended_player(args.engine, root/'player', args.media)
        result['passed'] = True
    finally:
        args.report.write_text(json.dumps(result, indent=2), encoding='utf-8')
    print(json.dumps(result))


if __name__ == '__main__':
    main()
