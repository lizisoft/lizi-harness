#!/usr/bin/env python3
"""Exercise real Studio job APIs only in a fresh temporary workspace and offline mock mode."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time
import urllib.error
import urllib.request


class Studio:
    def __init__(self, executable, root):
        self.executable = executable
        self.root = root
        self.endpoint = root / '.lizi' / 'studio-endpoint.json'
        self.process = None
        self.base = None
        self.http = urllib.request.build_opener(urllib.request.ProxyHandler({}))

    def start(self):
        self.endpoint.unlink(missing_ok=True)
        self.process = subprocess.Popen(
            [str(self.executable), '--workspace', str(self.root), 'ui', '--port', '0'],
            cwd=self.root, stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            env={key: value for key, value in os.environ.items()
                 if key.upper() not in {'LIZI_API_KEY', 'OPENAI_API_KEY', 'ANTHROPIC_API_KEY'}},
        )
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            if self.process.poll() is not None:
                raise RuntimeError(f'Studio exited with code {self.process.returncode}')
            try:
                endpoint = json.loads(self.endpoint.read_text('utf-8'))
                self.base = f"http://127.0.0.1:{endpoint['port']}"
                health = self.request('/api/health')
                if health['instance_id'] == endpoint['instance_id']:
                    return
            except (OSError, ValueError, KeyError):
                pass
            time.sleep(0.1)
        raise RuntimeError('Studio health check timed out in temporary workspace')

    def stop(self):
        if self.process is not None:
            self.process.terminate()
            try:
                self.process.wait(10)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait(5)
            self.process = None

    def request(self, path, method='GET', body=None):
        data = None if body is None else json.dumps(body).encode('utf-8')
        headers = {} if data is None else {'Content-Type': 'application/json'}
        request = urllib.request.Request(self.base + path, data=data, headers=headers, method=method)
        with self.http.open(request, timeout=8) as response:
            return json.load(response)

    def create(self, name, prompt, schedule):
        return self.request('/api/jobs', 'POST', {
            'name': name, 'prompt': prompt, 'schedule': schedule,
            'profile_id': 'mock', 'model': 'demo-mock',
        })['job']

    def job(self, job_id):
        return self.request(f'/api/jobs/{job_id}')['job']

    def action(self, job_id, action):
        return self.request(f'/api/jobs/{job_id}/{action}', 'POST')

    def wait_for(self, job_id, predicate, timeout=15):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            job = self.job(job_id)
            if predicate(job):
                return job
            time.sleep(0.15)
        raise AssertionError(f'Job {job_id} did not reach expected state: {self.job(job_id)}')


def verify(executable, root):
    studio = Studio(executable, root)
    project = root / 'synthetic-project'
    project.mkdir()
    bug = project / 'bug.txt'
    bug.write_text('STATUS=BROKEN', 'utf-8')
    try:
        studio.start()
        studio.request('/api/projects', 'POST', {'name': 'synthetic', 'path': str(project)})
        config = studio.request('/api/config')['config']
        config['execution_mode'] = 'auto'
        config['active_profile_id'] = 'mock'
        config['repo_map_enabled'] = False
        studio.request('/api/config', 'POST', config)
        once = studio.create('synthetic once', 'fix bug.txt', {'type': 'once', 'at': int(time.time()) + 60})
        studio.action(once['id'], 'run')
        terminal = studio.wait_for(once['id'], lambda job: job['runs'] and job['runs'][0]['status'] == 'succeeded')
        run = terminal['runs'][0]
        assert terminal['next_run_at'] is None
        assert terminal['status'] == 'completed'
        assert bug.read_text('utf-8') == 'STATUS=BROKEN'
        events = studio.request(f"/api/jobs/{once['id']}/runs/{run['id']}/events")['events']
        results = [e['kind']['result'] for e in events if e['kind']['type'] == 'tool_call_completed']
        assert any(result['tool_name'] == 'read_file' and result['ok'] for result in results)
        assert any(result['tool_name'] == 'apply_patch' and not result['ok'] for result in results)
        assert not any(e['kind']['type'] == 'verifier_started' for e in events)
        print('PASS: manual once, actual mock read + blocked write, persisted events')

        recurring = studio.create('synthetic recurrence', 'report test', {'type': 'interval', 'seconds': 8})
        due = recurring['next_run_at']
        studio.stop()
        while time.time() < due + 9:
            time.sleep(0.2)
        studio.start()
        caughtup = studio.wait_for(recurring['id'], lambda job: job['runs'] and job['runs'][0]['status'] == 'succeeded')
        assert len(caughtup['runs']) == 1
        assert caughtup['runs'][0]['due_at'] == due
        assert caughtup['next_run_at'] >= due + 16
        assert studio.job(once['id'])['runs'][0]['id'] == run['id']
        studio.action(recurring['id'], 'pause')
        assert studio.job(recurring['id'])['status'] == 'paused'
        studio.action(recurring['id'], 'enable')
        assert studio.job(recurring['id'])['status'] == 'enabled'
        studio.action(recurring['id'], 'cancel')
        assert studio.job(recurring['id'])['status'] == 'cancelled'
        try:
            studio.action(recurring['id'], 'run')
        except urllib.error.HTTPError as error:
            assert error.code == 409
        else:
            raise AssertionError('Cancelled job was allowed to run')
        print('PASS: restart, coalesced missed slots, old history, pause/enable/cancel')
    finally:
        studio.stop()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--exe', required=True, type=Path, help='Path to the freshly built lizi CLI executable')
    args = parser.parse_args()
    executable = args.exe.resolve(strict=True)
    if not executable.is_file():
        parser.error('--exe must be the newly built CLI executable')
    with tempfile.TemporaryDirectory(prefix='lizi-jobs-verify-') as temporary:
        verify(executable, Path(temporary))


if __name__ == '__main__':
    main()
