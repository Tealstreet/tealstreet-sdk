"""Complete the exact Actions checkout without fetching every branch or tag.

History comes as commits and trees. File contents come only for the commits the guards read, in one
request: git would otherwise fetch a missing file on its own at each read, one at a time.
"""
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import time


FETCH = ['fetch', '--no-tags', '--no-recurse-submodules', '--no-auto-gc', '--filter=blob:none']


def git(*args):
    return subprocess.check_output(['git', *args], text=True).strip()


def running(session):
    found = []
    for line in subprocess.check_output(['ps', '-axo', 'pid=,stat='], text=True).splitlines():
        pid, state = line.split()[:2]
        try:
            if not state.startswith('Z') and os.getsid(int(pid)) == session:
                found.append(int(pid))
        except OSError:
            pass  # it has ended since, or is not ours to ask about
    return found


def end_session(session):
    deadline = time.monotonic() + 30
    while pids := running(session):
        if time.monotonic() > deadline:
            raise RuntimeError('The failed fetch is still running, so its lock files stay')
        for pid in pids:
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        time.sleep(0.1)


def fetch(*args, options=(), names=None):
    command = ['git', *options, *FETCH, *args]
    # `timeout` gives Git a process group of its own, but not a session, so the session finds all of it.
    process = subprocess.Popen(command, text=True, start_new_session=True,
                               stdin=None if names is None else subprocess.PIPE)
    process.communicate(names)
    if process.returncode == 0:
        return
    # A fetch that was cut off can leave processes and locks behind, and either would fail the next try.
    end_session(process.pid)
    for lock in Path(git('rev-parse', '--git-common-dir')).rglob('*.lock'):
        print(f'Removing {lock}, left by the failed fetch', flush=True)
        lock.unlink(missing_ok=True)
    raise subprocess.CalledProcessError(process.returncode, command)


def missing_objects(commits):
    lines = subprocess.check_output(
        ['git', 'rev-list', '--objects', '--no-walk', '--missing=print', *commits],
        text=True, env={**os.environ, 'GIT_NO_LAZY_FETCH': '1'}).splitlines()
    return [line[1:] for line in lines if line.startswith('?')]


def merge_bases(left, right):
    found = subprocess.run(['git', 'merge-base', '--all', left, right], text=True, capture_output=True)
    return found.stdout.split()


def commit(value):
    if not isinstance(value, str) or not re.fullmatch(r'[a-f0-9]{40}', value):
        raise ValueError('Missing or invalid immutable workflow commit')
    return value


checkout = commit(os.environ.get('GITHUB_SHA'))
if git('rev-parse', 'HEAD') != checkout:
    raise ValueError('Checkout differs from tested workflow commit')
specs = [checkout, '+refs/heads/master:refs/remotes/origin/master']
required = [checkout]
if os.environ.get('GITHUB_EVENT_NAME') == 'pull_request':
    event = json.loads(Path(os.environ['GITHUB_EVENT_PATH']).read_text())
    pull = event['pull_request']
    base, head = commit(pull['base']['sha']), commit(pull['head']['sha'])
    base_ref = pull['base']['ref']
    if not isinstance(base_ref, str):
        raise ValueError('Missing pull request base ref')
    subprocess.run(['git', 'check-ref-format', f'refs/heads/{base_ref}'], check=True)
    specs += [base, head, f'+refs/heads/{base_ref}:refs/remotes/origin/{base_ref}']
    required += [base, head]
shallow = git('rev-parse', '--is-shallow-repository') == 'true'
# The checkout's own packs came from this remote too. Unmarked, git copies all their files into a new pack.
for pack in Path(git('rev-parse', '--git-path', 'objects/pack')).glob('*.pack'):
    pack.with_suffix('.promisor').touch()
fetch(*(['--unshallow'] if shallow else []), 'origin', *dict.fromkeys(specs))
if git('rev-parse', '--is-shallow-repository') != 'false' or git('rev-parse', 'HEAD') != checkout:
    raise ValueError('Targeted history fetch changed checkout or left shallow ancestry')
for sha in required:
    git('rev-parse', '--verify', f'{sha}^{{commit}}')
git('rev-parse', '--verify', 'refs/remotes/origin/master^{commit}')

# The checkout, its parents, the event's commits and the fetched branch tips, and where a pull request forked.
parents = git('show', '-s', '--format=%P', checkout).split()
tips = [spec.split(':')[1] for spec in specs if ':' in spec]
read = [*required, *parents, *tips]
if len(required) > 1:
    read += merge_bases(*required[1:])
    if len(parents) == 2:
        read += merge_bases(*parents)
read = list(dict.fromkeys(read))
missing = missing_objects(read)
if missing:
    fetch('--no-write-fetch-head', '--stdin', 'origin',
          options=['-c', 'fetch.negotiationAlgorithm=noop'], names='\n'.join(missing) + '\n')
    if missing_objects(read):
        raise ValueError('File contents of the commits the guards read are still missing')
print(f'Fetched {len(missing)} files of {len(read)} commits the guards read.')
print('Complete commit and tree history retained for tested checkout, immutable PR commits and landing refs only.')
