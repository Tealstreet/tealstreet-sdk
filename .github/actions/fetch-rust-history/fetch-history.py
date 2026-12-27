"""Complete the exact Actions checkout without fetching every branch or tag.

History comes as commits and trees. File contents come only for the commits the guards read, in one
request: git would otherwise fetch a missing file on its own at each read, one at a time.
"""
import json
import os
from pathlib import Path
import re
import subprocess


FETCH = ['fetch', '--no-tags', '--no-recurse-submodules', '--no-auto-gc', '--filter=blob:none']


def git(*args):
    return subprocess.check_output(['git', *args], text=True).strip()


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
subprocess.run(['git', *FETCH, *(['--unshallow'] if shallow else []),
                'origin', *dict.fromkeys(specs)], check=True)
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
    subprocess.run(['git', '-c', 'fetch.negotiationAlgorithm=noop', *FETCH, '--no-write-fetch-head',
                    '--stdin', 'origin'], input='\n'.join(missing) + '\n', text=True, check=True)
    if missing_objects(read):
        raise ValueError('File contents of the commits the guards read are still missing')
print(f'Fetched {len(missing)} files of {len(read)} commits the guards read.')
print('Complete commit and tree history retained for tested checkout, immutable PR commits and landing refs only.')
