"""Exercise an extracted Papertiger 2.0 skill directory as an agent would use it.

    python scripts/verify_skill.py <extracted>/papertiger <expected-version>
"""
import os
import subprocess
import sys
import tempfile
from pathlib import Path

TOOL = 'papertiger'
skill = Path(sys.argv[1]).resolve(strict=True)
version = sys.argv[2]
suffix = '.exe' if os.name == 'nt' else ''
planner = skill / 'bin' / (TOOL + suffix)

expected = {
    'SKILL.md', 'references/agent_integration.md', 'bin/' + planner.name,
    'README.md', 'CHANGELOG.md', 'LICENSE', 'LICENSE-SSL', 'LICENSE-VPL',
    'papertiger-release.json',
}
present = {p.relative_to(skill).as_posix() for p in skill.rglob('*') if p.is_file()}
assert present == expected, (sorted(present - expected), sorted(expected - present))


def run(binary, *args, cwd, success=True):
    result = subprocess.run([str(binary), *map(str, args)], cwd=cwd,
                            capture_output=True, text=True)
    assert (result.returncode == 0) == success, (args, result.stdout, result.stderr)
    return result.stdout if success else result.stderr


with tempfile.TemporaryDirectory(prefix=TOOL + ' skill smoke ') as directory:
    root = Path(directory)
    project = root / 'consumer project'
    nested = project / 'nested' / 'work'
    outside = root / 'outside'
    fake_home = root / 'home'
    nested.mkdir(parents=True)
    outside.mkdir()
    fake_home.mkdir()
    (project / '.git').mkdir()

    assert run(planner, '--version', cwd=root).strip() == f'{TOOL} {version}'
    missing = run(planner, 'orient', cwd=outside, success=False)
    assert 'no Papertiger authority' in missing, missing

    run(planner, '--project-root', project, 'init', cwd=outside)
    run(planner, 'plan', 'add', 'work', 'Project work', cwd=nested)
    run(planner, 'new', 'Existing outcome', '--kind', 'feature', '--plan', 'work', cwd=nested)
    assert 'F-1' in run(planner, 'list', cwd=nested)
    assert 'F-1' in run(planner, 'find', 'Existing', cwd=nested)
    run(planner, 'audit', '--deep', cwd=nested)

    run(planner, 'install', '--home', fake_home, cwd=root)
    run(planner, 'install', '--check', '--home', fake_home, cwd=root)

print(f'{TOOL}: skill directory smoke passed')
