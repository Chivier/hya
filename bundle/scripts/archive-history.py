"""Regenerate history.lock.json from a local export of the former registry's v2 tree."""
import argparse
import json
from pathlib import Path
import re

from catalog import version

# The archived repository keeps serving the original packages and proofs.
SOURCE = 'https://github.com/chrono-foundry/hya-bundles/releases/download/'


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
        for rel in manifest['versions']:
            # Do not advertise an unverified legacy source build on the new host.
            rel.pop('source', None)
            for art in rel['artifacts']:
                url = art['download_url']
                if not re.fullmatch(re.escape(SOURCE) + 'v[0-9]+[.][0-9]+[.][0-9]+/' + re.escape(art['filename']), url):
                    raise ValueError(f'unexpected asset {url}')
                if art['sigstore_bundle_url'] != url + '.sigstore.json':
                    raise ValueError(f'unexpected proof for {url}')
        history[name] = sorted(manifest['versions'], key=lambda r: version(r['version']), reverse=True)
    return history


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('registry', type=Path, metavar='REGISTRY_V2')
    parser.add_argument('--out', type=Path, required=True)
    args = parser.parse_args()
    history = extract(args.registry)
    tmp = args.out.with_suffix('.json.tmp')
    tmp.write_text(json.dumps(history, sort_keys=True, separators=(',', ':')) + '\n')
    tmp.replace(args.out)
    print(f'{len(history)} bundles, {sum(map(len, history.values()))} versions, '
          f"{sum(len(r['artifacts']) for v in history.values() for r in v)} artifacts")
