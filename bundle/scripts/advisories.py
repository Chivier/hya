"""Render a signed-feed candidate, or check the last published feed before release."""
import argparse
from datetime import datetime, timedelta, timezone
import json
from pathlib import Path
import re


def validate(rows):
    if not isinstance(rows, list):
        raise ValueError('expected an advisory array')
    for entry in rows:
        for field in ('bundle_id', 'version', 'reason', 'severity', 'sha256'):
            if not isinstance(entry.get(field), str) or not entry[field]:
                raise ValueError(f'missing advisory {field}')
        if not re.fullmatch('[0-9a-fA-F]{64}', entry['sha256']):
            raise ValueError('invalid advisory digest')


def render(entries, path, check, now):
    entries = json.loads(entries.read_bytes())
    validate(entries)
    if check:
        doc = json.loads(path.read_bytes())
        if doc['schema_version'] != 1 or doc['advisories'] != entries:
            raise ValueError('publish the updated advisories before releasing bundles')
        age = now - datetime.fromisoformat(doc['generated_at'])
        if not -timedelta(minutes=10) <= age <= timedelta(days=30):
            raise ValueError('refresh the advisory feed before releasing bundles')
        return
    document = dict(schema_version=1, generated_at=now.isoformat(timespec='seconds'), advisories=entries)
    tmp = path.with_suffix('.json.tmp')
    tmp.write_text(json.dumps(document, indent=2) + '\n')
    tmp.replace(path)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('feed', type=Path)
    parser.add_argument('--check', action='store_true')
    args = parser.parse_args()
    entries = Path(__file__).resolve().parents[1] / 'advisory-entries.json'
    render(entries, args.feed, args.check, datetime.now(timezone.utc))
