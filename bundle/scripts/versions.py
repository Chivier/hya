"""Compare the bundle versions in this checkout with the published catalog. Standard library only."""
import argparse
import json
from pathlib import Path
import re
import subprocess

from catalog import RETIRED

ROOT = Path(__file__).resolve().parents[1]
FIRST_TAG = 'bundle-v0.7.0'
# Files that never change what a package does.
IGNORED = re.compile(r'(^|/)(tests?/|tests\.rs$|README\.md$|[^/]*\.(test|scenario)\.tsx?$)')


def git(*args, root=ROOT):
    return subprocess.run(['git', '-C', root, *args], check=True, capture_output=True, text=True).stdout


def number(value):
    return tuple(map(int, value.split('.')))


def identity(text, path):
    block = re.search(r'^identity:\n((?:[ \t]+.*\n)+)', text, re.M)
    found = block and [re.search(rf'^\s+{key}:\s*["\']?([^\s"\']+)', block[1], re.M) for key in ('id', 'version')]
    if not found or not all(found):
        raise ValueError(f'{path}: missing bundle identity')
    return found[0][1], found[1][1]


def sources(root=ROOT):
    """Every published bundle in the working tree: ID to (version, directory)."""
    rows = {}
    for path in sorted(root.glob('*/*/bundle.yaml')):
        name, version = identity(path.read_text(), path)
        if name not in RETIRED:
            rows[name] = (version, path.parent)
    if not rows:
        raise ValueError(f'no bundles in {root}')
    return rows


def published(root=ROOT, ref='origin/catalog'):
    """The catalog on its branch, or None before the first publication."""
    if subprocess.run(['git', '-C', root, 'rev-parse', '-q', '--verify', ref], capture_output=True).returncode:
        return None
    if 'registry.json' not in git('ls-tree', '--full-tree', '--name-only', ref, root=root).split():
        return None
    return json.loads(git('show', f'{ref}:registry.json', root=root))


def drift(rows, catalog):
    """Bundles whose source version is not the published one."""
    latest = {e['id']: e['latest_version'] for e in catalog['index']['bundles']}
    return [f"{name}: source {version}, published {latest.get(name, 'never')}"
            for name, (version, _) in rows.items() if latest.get(name) != version]


def inputs(directory, root=ROOT):
    """The bundle's directory and every workspace path its crates are built from."""
    import tomllib
    shared = tomllib.loads((root / 'Cargo.toml').read_text())['workspace']['dependencies']
    found, queue = {directory}, [p.parent for p in directory.rglob('Cargo.toml') if 'tests' not in p.parts]
    seen = set()
    while queue:
        crate = queue.pop().resolve()
        if crate in seen or not (crate / 'Cargo.toml').is_file():
            continue
        seen.add(crate)
        found.add(crate)
        manifest = tomllib.loads((crate / 'Cargo.toml').read_text())
        if isinstance(script := manifest['package'].get('build'), str):
            found.add((crate / script).resolve())
        tables = [manifest, *manifest.get('target', {}).values()]
        for table in tables:
            for kind in ('dependencies', 'build-dependencies'):
                for name, spec in table.get(kind, {}).items():
                    base = crate
                    if isinstance(spec, dict) and spec.get('workspace'):
                        base, spec = root, shared[name]
                    # The SDK is generated and has its own compatibility contract.
                    if isinstance(spec, dict) and 'path' in spec and '.abi-sdk-v3' not in spec['path']:
                        queue.append(base / spec['path'])
    return sorted(found)


def unbumped(rows, catalog, root=ROOT):
    """Bundles that changed after their version was published."""
    problems = []
    for name, (version, directory) in rows.items():
        manifest = catalog['bundles'].get(name)
        release = manifest and manifest['versions'][0]
        # The former registry recorded no commit for its releases.
        if not release or release['version'] != version or 'commit' not in release:
            continue
        paths = [str(p) for p in inputs(directory, root)]
        changed = [f for f in git('diff', '--name-only', release['commit'], '--', *paths, root=root).splitlines()
                   if not IGNORED.search(f)]
        if changed:
            problems.append(f"{name}@{version} is published, but these files changed: {', '.join(changed[:5])}")
    return problems


def next_tag(rows, root=ROOT):
    """The tag to release this checkout under, or None if the newest tag has the same versions."""
    tags = [t for t in git('tag', '--list', 'bundle-v*', root=root).split()
            if re.fullmatch(r'bundle-v\d+\.\d+\.\d+', t)]
    if not tags:
        return FIRST_TAG
    newest = max(tags, key=lambda t: number(t.removeprefix('bundle-v')))
    prefix = git('rev-parse', '--show-prefix', root=root).strip()
    before = {}
    for path in git('ls-tree', '-r', '--name-only', '--full-tree', newest, '--', prefix or '.', root=root).splitlines():
        if re.fullmatch(re.escape(prefix) + r'[^/]+/[^/]+/bundle\.yaml', path):
            name, version = identity(git('show', f'{newest}:{path}', root=root), path)
            before[name] = version
    if all(before.get(name) == version for name, (version, _) in rows.items()):
        return None
    major, minor, patch = number(newest.removeprefix('bundle-v'))
    return f'bundle-v{major}.{minor}.{patch + 1}'


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('command', choices=['published', 'bumped', 'next-tag'])
    command = parser.parse_args().command
    rows = sources()
    if command == 'next-tag':
        print(next_tag(rows) or '')
        return
    catalog = published()
    if catalog is None:
        print('No catalog has been published yet; nothing to compare.')
        return
    if command == 'published' and (behind := drift(rows, catalog)):
        raise SystemExit('Publish these bundles before the host release:\n' + '\n'.join(behind))
    if command == 'bumped' and (problems := unbumped(rows, catalog)):
        raise SystemExit('Bump the version of each changed bundle:\n' + '\n'.join(problems))
    print(f'{len(rows)} bundles match the catalog rules.')


if __name__ == '__main__':
    main()
