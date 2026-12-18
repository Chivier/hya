"""Combine the bus package inventories into one installer snapshot, without v1 inputs."""
import argparse
import hashlib
import json
import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
REPO = 'https://github.com/chrono-foundry/hya'
TARGETS = {'aarch64-apple-darwin', 'aarch64-unknown-linux-gnu', 'x86_64-unknown-linux-gnu'}
RETIRED = 'hya/hashline'


def version(value):
    if not re.fullmatch(r'(?:0|[1-9]\d*)(?:\.(?:0|[1-9]\d*)){2}', value):
        raise ValueError(f'expected stable version: {value}')
    return tuple(map(int, value.split('.')))


def generate(dist, profiles, tag=None, commit=None, previous=None):
    official = tag is not None
    tier = 'official' if official else 'local'
    if official:
        if not tag.startswith('bundle-v') or not re.fullmatch('[0-9a-f]{40}', commit or ''):
            raise ValueError('expected bundle-vX.Y.Z and source commit')
        number = version(tag.removeprefix('bundle-v'))
        if previous and number <= version(previous['release']['tag'].removeprefix('bundle-v')):
            raise ValueError('bundle release must increase')
    inventories = {p.stem.removeprefix('inventory-'): json.loads(p.read_bytes())
                   for p in dist.glob('inventory-*.json')}
    if official and set(inventories) != TARGETS | {'any'}:
        raise ValueError('incomplete release matrix')
    if not inventories:
        raise ValueError('no inventories')
    base = f'{REPO}/releases/download/{tag}/' if official else ''
    rows, artifacts = {}, {}
    for target, inventory in sorted(inventories.items()):
        for item in inventory:
            row = dict(item)
            name, filename = row['id'], row.pop('filename')
            if not re.fullmatch('[a-z0-9-]+/[a-z0-9-]+', name) or filename != f"{name.replace('/', '--')}-{target}.hyabundle":
                raise ValueError(f'invalid package name: {filename}')
            if rows.setdefault(name, row) != row or target in artifacts.setdefault(name, {}):
                raise ValueError(f'{name}: duplicate or inconsistent inventories')
            path = dist / filename
            with path.open('rb') as stream:
                sha = hashlib.file_digest(stream, 'sha256').hexdigest()
            art = dict(filename=filename, target=target, download_url=base + filename,
                       sha256=sha, size_bytes=path.stat().st_size)
            if official:
                if not (dist / (filename + '.sigstore.json')).is_file() or not path.stat().st_size:
                    raise ValueError(f'{filename}: missing proof')
                art['sigstore_bundle_url'] = base + filename + '.sigstore.json'
            if row['runtime_kind'] == 'native':
                if row['abi_version'] != 3:
                    raise ValueError(f'{name}: expected Native ABI v3')
                art['abi_major'] = 3
                art.update({k: row[k] for k in ('encoding', 'required_interfaces', 'optional_interfaces') if k in row})
            artifacts[name][target] = art
    manifests, entries = {}, []
    if RETIRED in rows or any(dist.glob('hya--hashline-*.hyabundle')):
        raise ValueError(f'{RETIRED}: retired bundle cannot be republished')
    if previous and RETIRED in previous['bundles']:
        # Keep every signed historical version discoverable. Only the active
        # rows below may satisfy a new profile or a package prerequisite.
        versions = previous['bundles'][RETIRED]['versions']
        latest = versions[0]
        manifests[RETIRED] = dict(schema_version=2, id=RETIRED, publisher='hya',
                                  trust_tier=tier, versions=versions)
        entries.append(dict(id=RETIRED, publisher='hya', tags=['deprecated'],
                            summary='Temporarily deprecated. Use the built-in read, write, edit and grep tools.',
                            capabilities=['tools'], runtime_kind=latest['runtime_kind'],
                            latest_version=latest['version'], has_tui=False, trust_tier=tier,
                            supported_targets=sorted(a['target'] for a in latest['artifacts']),
                            supports_source_build='source' in latest))
    if previous and previous['bundles'].keys() - rows.keys() - manifests.keys():
        raise ValueError('release would drop published bundle history')
    for name, members in profiles.items():
        if not members or len(members) != len(set(members)) or not set(members) <= rows.keys():
            raise ValueError(f'{name}: empty, duplicate or missing profile member')
    for name, row in rows.items():
        for spec in row['requires']:
            dep, _, pin = spec.partition('@')
            if dep not in rows or (pin and pin != rows[dep]['version']):
                raise ValueError(f'{name}: unresolved prerequisite {spec}')
    for name, row in sorted(rows.items()):
        native = row['runtime_kind'] == 'native'
        targets = set(inventories) - {'any'} if native else {'any'}
        if set(artifacts[name]) != targets:
            raise ValueError(f'{name}: missing target')
        v = row['version']
        version(v)
        rel = dict(version=v, runtime_kind=row['runtime_kind'], requires=row['requires'],
                   artifacts=list(artifacts[name].values()))
        if official:
            rel['release'] = tag
            if native:
                interfaces = {k: row[k] for k in ('encoding', 'required_interfaces', 'optional_interfaces') if k in row}
                sdk_urls = {}
                for target in sorted(targets):
                    sdk, = dist.glob(f'hya-abi-v3-sdk-*-{target}.tar.gz')
                    if not (dist / (sdk.name + '.sigstore.json')).is_file():
                        raise ValueError(f'{sdk.name}: missing proof')
                    sdk_urls[target] = base + sdk.name
                rel['source'] = dict(git_url=REPO + '.git', commit=commit,
                                     subdir='bundle/' + row['subdir'], crate_dir=row['crate_dir'],
                                     abi_version=3, **interfaces)
                rel['sdk_urls'] = sdk_urls
        old = (previous or {}).get('bundles', {}).get(name, {}).get('versions', [])
        if old and version(v) < version(old[0]['version']):
            raise ValueError(f'{name}: version rollback')
        if old and old[0]['version'] == v:
            if {a['target']: a['sha256'] for a in old[0]['artifacts']} != {t: a['sha256'] for t, a in artifacts[name].items()}:
                raise ValueError(f'{name}@{v}: changed bytes; bump the version')
            if any(old[0].get(key) != rel.get(key) for key in ('runtime_kind', 'requires')):
                raise ValueError(f'{name}@{v}: changed metadata; bump the version')
            versions = old
        else:
            versions = [rel, *old]
        publisher = name.split('/')[0]
        manifests[name] = dict(schema_version=2, id=name, publisher=publisher, trust_tier=tier, versions=versions)
        entries.append(dict(id=name, publisher=publisher, summary=row['summary'] or '', tags=[],
                            capabilities=row['capabilities'], runtime_kind=row['runtime_kind'],
                            latest_version=v, supported_targets=sorted(targets), has_tui=row['has_tui'],
                            supports_source_build='source' in versions[0], trust_tier=tier))
    entries.sort(key=lambda row: row['id'])
    pins = {k: dict(schema_version=2, name=k, bundles=[f"{b}@{rows[b]['version']}" for b in members])
            for k, members in profiles.items()}
    catalog = dict(schema_version=1, revision=(previous or {}).get('revision', 0) + 1,
                   index=dict(schema_version=2, profiles=list(pins), bundles=entries),
                   profiles=pins, bundles=manifests)
    if official:
        catalog.update(release=dict(tag=tag, commit=commit), advisories_url='advisories.json')
    return catalog


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('dist', type=Path)
    parser.add_argument('--tag')
    parser.add_argument('--commit')
    parser.add_argument('--output', type=Path)
    args = parser.parse_args()
    path = args.output or (ROOT if args.tag else args.dist) / 'registry.json'
    current = ROOT / 'registry.json'
    previous = json.loads(current.read_bytes()) if args.tag and current.exists() else None
    if args.tag and previous is None:
        history = json.loads((args.dist / 'history.json').read_bytes())
        expected = json.loads((ROOT / 'history.lock.json').read_bytes())
        def identities(manifests):
            return sorted((name, r['version'], a['target'], a['sha256'], a['size_bytes'])
                          for name, releases in manifests.items() for r in releases for a in r['artifacts'])
        if identities(history) != identities(expected):
            raise ValueError('incomplete or modified historical assets')
        previous = dict(revision=0, release=dict(tag='bundle-v0.0.0'),
                        bundles={k: dict(versions=versions) for k, versions in history.items()})
    data = generate(args.dist, json.loads((ROOT / 'profiles.json').read_bytes()), args.tag, args.commit, previous)
    temp = path.with_suffix('.json.tmp')
    temp.write_text(json.dumps(data, indent=2) + '\n')
    temp.replace(path)
    print(f"{path}: {len(data['bundles'])} bundles, revision {data['revision']}")
