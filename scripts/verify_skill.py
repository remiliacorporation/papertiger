"""Exercise an extracted Papertiger 2.0 skill directory as an agent would use it.

    python scripts/verify_skill.py [--manifest-only] <extracted>/papertiger <expected-version>
"""
import hashlib
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

TOOL = 'papertiger'
args = sys.argv[1:]
manifest_only = False
if args and args[0] == '--manifest-only':
    manifest_only = True
    args = args[1:]
if len(args) != 2:
    sys.exit(__doc__)

skill = Path(args[0]).resolve(strict=True)
version = args[1]
suffix = '.exe' if (skill / 'bin' / f'{TOOL}.exe').is_file() else ''
planner = skill / 'bin' / (TOOL + suffix)
assert planner.is_file(), f'missing binary at {planner}'

expected = {
    'SKILL.md', 'references/agent_integration.md', 'bin/' + planner.name,
    'README.md', 'CHANGELOG.md', 'LICENSE', 'LICENSE-SSL', 'LICENSE-VPL',
    'papertiger-release.json',
}
present = {p.relative_to(skill).as_posix() for p in skill.rglob('*') if p.is_file()}
assert present == expected, (sorted(present - expected), sorted(expected - present))

# Verify papertiger-release.json schema, version, and every listed SHA-256 digest.
manifest = json.loads((skill / 'papertiger-release.json').read_text(encoding='utf-8'))
assert manifest.get('schema') == 'papertiger.release.v2', manifest.get('schema')
assert manifest.get('version') == version, (manifest.get('version'), version)
manifest_files = manifest.get('files')
assert isinstance(manifest_files, dict) and set(manifest_files) == expected - {'papertiger-release.json'}
for rel, expected_sha in manifest_files.items():
    actual_sha = hashlib.sha256((skill / rel).read_bytes()).hexdigest()
    assert actual_sha == expected_sha, (rel, actual_sha, expected_sha)

if manifest_only:
    print(f'{TOOL}: skill directory manifest verified (cross-target)')
    sys.exit(0)


def run(binary, *cmd_args, cwd, success=True, stdin_text=None):
    result = subprocess.run([str(binary), *map(str, cmd_args)], cwd=cwd,
                            input=stdin_text, capture_output=True, text=True)
    assert (result.returncode == 0) == success, (cmd_args, result.stdout, result.stderr)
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

    # 1. Version & fail-closed discovery outside a Papertiger authority
    assert run(planner, '--version', cwd=root).strip() == f'{TOOL} {version}'
    missing = run(planner, 'orient', cwd=outside, success=False)
    assert 'no Papertiger authority' in missing, missing

    # 2. Core lifecycle without requiring --model / PAPERTIGER_MODEL
    run(planner, '--project-root', project, 'init', cwd=outside)
    run(planner, 'plan', 'add', 'work', 'Project work', cwd=nested)
    run(planner, 'new', 'Existing outcome', '--kind', 'feature', '--plan', 'work', cwd=nested)
    assert 'F-1' in run(planner, 'list', cwd=nested)
    assert 'F-1' in run(planner, 'find', 'Existing', cwd=nested)
    run(planner, 'audit', '--deep', cwd=nested)

    # 3. Backup, reserved sidecar refusal, and deterministic export/import recovery
    db_path = project / 'state' / 'papertiger.sqlite'
    backup_path = root / 'planner-backup.sqlite'
    before_export = run(planner, '--db', db_path, 'export', cwd=root)
    backup_json = json.loads(run(planner, '--db', db_path, 'backup', '--output', backup_path, '--json', cwd=root))
    assert backup_json.get('data', {}).get('sha256'), backup_json
    after_export = run(planner, '--db', backup_path, 'export', cwd=root)
    assert before_export == after_export, 'backup export diverged from source export'
    sidecar_err = run(planner, '--db', db_path, 'backup', '--output', f'{db_path}-WAL', cwd=root, success=False)
    assert 'SQLite sidecar suffix' in sidecar_err, sidecar_err

    imported_db = root / 'imported.sqlite'
    export_file = root / 'export.json'
    export_file.write_text(before_export, encoding='utf-8')
    run(planner, '--db', imported_db, 'init', cwd=root)
    run(planner, '--db', imported_db, 'import', export_file, cwd=root)
    run(planner, '--db', imported_db, 'audit', '--deep', cwd=root)

    # 4. Native Rust session-start hook (Claude + outside-authority silence)
    hook_in = json.dumps({'hook_event_name': 'SessionStart', 'cwd': str(nested)})
    hook_out = json.loads(run(planner, 'hook', 'session-start', '--target', 'claude', cwd=root, stdin_text=hook_in))
    assert hook_out['hookSpecificOutput']['hookEventName'] == 'SessionStart', hook_out
    assert '<papertiger-state>' in hook_out['hookSpecificOutput']['additionalContext'], hook_out
    hook_empty = run(planner, 'hook', 'session-start', '--target', 'claude', cwd=root,
                     stdin_text=json.dumps({'hook_event_name': 'SessionStart', 'cwd': str(outside)}))
    assert hook_empty.strip() == '{}', hook_empty

    # 5. Native stdio MCP server initialize handshake
    mcp_req = json.dumps({'jsonrpc': '2.0', 'id': 1, 'method': 'initialize', 'params': {}}) + '\n'
    mcp_out = json.loads(run(planner, 'mcp', cwd=nested, stdin_text=mcp_req).strip().splitlines()[0])
    assert mcp_out.get('id') == 1 and 'result' in mcp_out, mcp_out

    # 6. Self-contained install & install --check into isolated home
    run(planner, 'install', '--home', fake_home, cwd=root)
    run(planner, 'install', '--check', '--home', fake_home, cwd=root)

print(f'{TOOL}: skill directory smoke passed')
