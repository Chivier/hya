"""Offline release preparation. Never downloads or publishes anything."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import shutil

from catalog import REPO, ROOT, version


def assets(history):
    for name, releases in history.items():
        for rel in releases:
            for a in rel['artifacts']:
                yield name, rel['version'], a


def extract(registry):
    index = json.loads((registry / 'index.json').read_bytes())
    history = {}
    for entry in index['bundles']:
        name = entry['id']
        if not re.fullmatch('[a-z0-9-]+/[a-z0-9-]+', name):
            raise ValueError(name)
        manifest = json.loads((registry / f'bundles/{name}.json').read_bytes())
        if manifest['id'] != name or manifest['trust_tier'] != 'official':
            raise ValueError(name)
        history[name] = []
        for rel in manifest['versions']:
            # Do not advertise an unverified legacy source build on the new host.
            rel.pop('source', None)
            for art in rel['artifacts']:
                tag, file = art.pop('download_url').split('/')[-2:]
                art.pop('sigstore_bundle_url')
                if not re.fullmatch('v[0-9]+[.][0-9]+[.][0-9]+', tag) or file != art['filename'] or '/' in file:
                    raise ValueError(f'unexpected asset {tag}/{file}')
                art['original_tag'] = tag
            history[name].append(rel)
        history[name].sort(key=lambda r: version(r['version']), reverse=True)
    return history


def stage(history, source, output, tag):
    version(tag.removeprefix('bundle-v'))
    if not tag.startswith('bundle-v'):
        raise ValueError('expected bundle-vX.Y.Z')
    output.mkdir(exist_ok=True)
    for name, v, art in assets(history):
        original = source / art.pop('original_tag') / art['filename']
        target = output / f"{art['sha256']}.hyabundle"
        signature = Path(str(original) + '.sigstore.json')
        if not signature.is_file() or not signature.stat().st_size:
            raise ValueError(f'{name}@{v}: missing original proof {signature}')
        with original.open('rb') as f:
            if hashlib.file_digest(f, 'sha256').hexdigest() != art['sha256'] or original.stat().st_size != art['size_bytes']:
                raise ValueError(f'{name}@{v}: corrupted archive')
        shutil.copyfile(original, target)
        shutil.copyfile(signature, str(target) + '.sigstore.json')
        url = f'{REPO}/releases/download/{tag}/{target.name}'
        art.update(filename=target.name, download_url=url, sigstore_bundle_url=url + '.sigstore.json')
    return history


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument('--extract', type=Path, metavar='REGISTRY_V2')
    mode.add_argument('--assets', type=Path, metavar='ARCHIVE_ROOT')
    parser.add_argument('--tag')
    parser.add_argument('--out', type=Path, required=True)
    args = parser.parse_args()
    if args.extract:
        history = extract(args.extract)
        output = args.out
    else:
        if not args.tag:
            parser.error('--assets requires --tag')
        history = stage(json.loads((ROOT / 'history.lock.json').read_bytes()), args.assets, args.out, args.tag)
        output = args.out / 'history.json'
    tmp = output.with_suffix('.json.tmp')
    tmp.write_text(json.dumps(history, sort_keys=True, separators=(',', ':')) + '\n')
    tmp.replace(output)
    print(f'{len(history)} bundles, {sum(map(len, history.values()))} versions, {len(list(assets(history)))} artifacts')
