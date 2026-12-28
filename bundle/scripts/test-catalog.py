"""Release metadata tests: synthetic bytes, no network or publication."""
import hashlib
import json
import os
from pathlib import Path
import tempfile
import unittest
from datetime import datetime, timedelta, timezone
import runpy
import subprocess
from advisories import render

from catalog import generate, host_floor, prune, REPO, RETIRED, TARGETS
import versions


class CatalogTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dist = Path(tmp.name)
        self.profiles = {'default': ['hya/test', 'hya/resources']}
        self.pack('1.0.0')

    def pack(self, version):
        for target in TARGETS | {'any'}:
            native = target != 'any'
            name = 'test' if native else 'resources'
            filename = f'hya--{name}-{target}.hyabundle'
            row = dict(id='hya/' + name, version=version, filename=filename,
                       runtime_kind='native' if native else 'static', capabilities=[],
                       summary='', requires=['hya/resources'] if native else [], has_tui=False)
            if native:
                row.update(abi_version=3, subdir='builtin/test', crate_dir='native',
                           optional_interfaces=[dict(interface_id=16, min_revision=1)])
                sdk = f'hya-abi-v3-sdk-0.1.0-{target}.tar.gz'
                (self.dist / sdk).write_bytes(b'sdk')
                (self.dist / (sdk + '.sigstore.json')).write_bytes(b'proof')
            (self.dist / filename).write_bytes((filename + version).encode())
            (self.dist / (filename + '.sigstore.json')).write_bytes(b'proof')
            (self.dist / f'inventory-{target}.json').write_text(json.dumps([row]))

    def catalog(self, previous=None, tag='bundle-v1.0.0'):
        return generate(self.dist, self.profiles, tag, 'a' * 40, previous, '0.68.1')

    def test_history(self):
        first = self.catalog()
        next_release = self.catalog(first, 'bundle-v1.0.1')
        self.assertEqual(first['bundles'], next_release['bundles'])
        self.pack('1.0.1')
        updated = self.catalog(next_release, 'bundle-v1.1.0')
        self.assertEqual(updated['revision'], 3)
        self.assertEqual(updated['profiles']['default']['bundles'], ['hya/test@1.0.1', 'hya/resources@1.0.1'])
        new, old = updated['bundles']['hya/test']['versions']
        self.assertEqual(old, first['bundles']['hya/test']['versions'][0])
        self.assertEqual(new['source']['subdir'], 'bundle/builtin/test')
        self.assertEqual(set(new['sdk_urls']), TARGETS)
        self.assertEqual((new['commit'], new['hya_version_req']), ('a' * 40, '>=0.68.1'))
        for art in new['artifacts']:
            self.assertEqual(art['optional_interfaces'][0]['interface_id'], 16)
            self.assertEqual(art['download_url'], REPO + '/releases/download/bundle-v1.1.0/' + art['filename'])

    def test_retired_bundles_are_historical_only(self):
        for name in RETIRED:
            with self.subTest(name):
                self.setUp()
                self.check_historical_only(name)

    def check_historical_only(self, name):
        first = self.catalog()
        self.assertNotIn(name, first['bundles'])
        # The first release imports history as a list of versions, without
        # index metadata. Subsequent releases inherit the previous manifest.
        old = first['bundles']['hya/test']['versions']
        first['bundles'][name] = dict(versions=old)
        second = self.catalog(first, 'bundle-v1.0.1')
        third = self.catalog(second, 'bundle-v1.0.2')
        for release in (second, third):
            self.assertEqual(release['bundles'][name]['versions'], old)
            entry, = [e for e in release['index']['bundles'] if e['id'] == name]
            self.assertEqual(entry['tags'], ['deprecated'])
            self.assertEqual(entry['latest_version'], old[0]['version'])
            self.assertEqual(set(entry['supported_targets']), TARGETS)
        self.profiles['default'].append(name)
        with self.assertRaisesRegex(ValueError, 'profile member'):
            self.catalog(third, 'bundle-v1.0.3')
        self.profiles['default'].pop()
        first['bundles']['hya/other'] = dict(versions=old)
        with self.assertRaisesRegex(ValueError, 'drop published'):
            self.catalog(first, 'bundle-v1.0.1')
        (self.dist / f"{name.replace('/', '--')}-aarch64-apple-darwin.hyabundle").touch()
        with self.assertRaisesRegex(ValueError, 'retired bundle'):
            self.catalog()

    def test_immutable(self):
        prev = self.catalog()
        with self.assertRaisesRegex(ValueError, 'must increase'):
            self.catalog(prev)
        # A rebuild of a published version is dropped, and its release stays.
        (self.dist / 'hya--resources-any.hyabundle').write_bytes(b'other')
        self.assertEqual(self.catalog(prev, 'bundle-v1.1.0')['bundles'], prev['bundles'])
        self.assertEqual(len(prune(self.dist, prev)), 4)
        self.assertEqual(list(self.dist.glob('*.hyabundle')), [])
        self.assertEqual(self.catalog(prev, 'bundle-v1.1.0')['bundles'], prev['bundles'])
        inventory = self.dist / 'inventory-any.json'
        rows = json.loads(inventory.read_bytes())
        rows[0]['requires'] = ['hya/test']
        inventory.write_text(json.dumps(rows))
        with self.assertRaisesRegex(ValueError, 'changed metadata'):
            self.catalog(prev, 'bundle-v1.1.0')

    def test_only_new_versions_are_released(self):
        prev = self.catalog()
        inventory = self.dist / 'inventory-any.json'
        rows = json.loads(inventory.read_bytes())
        rows[0]['version'] = '1.0.1'
        inventory.write_text(json.dumps(rows))
        self.assertEqual(len(prune(self.dist, prev)), 3)
        updated = self.catalog(prev, 'bundle-v1.1.0')
        self.assertEqual(updated['bundles']['hya/test'], prev['bundles']['hya/test'])
        self.assertEqual(updated['bundles']['hya/resources']['versions'][0]['release'], 'bundle-v1.1.0')
        self.assertEqual(updated['profiles']['default']['bundles'], ['hya/test@1.0.0', 'hya/resources@1.0.1'])

    def test_host_floor(self):
        root = self.dist / 'bundle'
        root.mkdir()
        (self.dist / 'versions.toml').write_text('version = "0.68.1"\n')
        self.assertEqual(host_floor(root), '0.68.1')
        for declared, expected in (('0.9.0', '0.68.1'), ('0.69.0', '0.69.0')):
            (root / 'min-host-version').write_text(declared + '\n')
            self.assertEqual(host_floor(root), expected)

    def test_missing_target_or_proof(self):
        (self.dist / 'hya--resources-any.hyabundle.sigstore.json').unlink()
        with self.assertRaisesRegex(ValueError, 'missing proof'):
            self.catalog()
        (self.dist / 'inventory-any.json').unlink()
        with self.assertRaisesRegex(ValueError, 'matrix'):
            self.catalog()

    def test_profile_and_tag(self):
        with self.assertRaisesRegex(ValueError, 'bundle-v'):
            self.catalog(tag='v1.2.3')
        self.profiles['default'].append('unknown/missing')
        with self.assertRaisesRegex(ValueError, 'profile member'):
            self.catalog()

    def test_advisory_refresh(self):
        entries = self.dist / 'advisory-entries.json'
        entries.write_text('[]')
        now = datetime.now(timezone.utc)
        feed = self.dist / 'advisories.json'
        render(entries, feed, False, now)
        render(entries, feed, True, now)
        with self.assertRaisesRegex(ValueError, 'refresh'):
            render(entries, feed, True, now + timedelta(days=31))
        entries.write_text('[{}]')
        with self.assertRaisesRegex(ValueError, 'missing advisory'):
            render(entries, feed, False, now)

    def test_history_keeps_original_assets(self):
        module = runpy.run_path(str(Path(__file__).with_name('archive-history.py')))
        url = module['SOURCE'] + 'v0.2.3/test.hyabundle'
        art = dict(filename='test.hyabundle', download_url=url, sigstore_bundle_url=url + '.sigstore.json')
        manifest = dict(id='hya/test', trust_tier='official', versions=[
            dict(version='0.2.3', artifacts=[art], source={}), dict(version='0.10.0', artifacts=[art])])
        (self.dist / 'bundles/hya').mkdir(parents=True)
        (self.dist / 'index.json').write_text(json.dumps(dict(bundles=[dict(id='hya/test')])))
        path = self.dist / 'bundles/hya/test.json'
        path.write_text(json.dumps(manifest))
        new, old = module['extract'](self.dist)['hya/test']
        self.assertEqual((new['version'], old), ('0.10.0', dict(version='0.2.3', artifacts=[art])))
        art['download_url'] = 'https://example.org/v0.2.3/test.hyabundle'
        path.write_text(json.dumps(manifest))
        with self.assertRaisesRegex(ValueError, 'unexpected asset'):
            module['extract'](self.dist)


class RepositoryTest(unittest.TestCase):
    """Version rules and catalog publication in a scratch repository."""
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.repo = Path(tmp.name) / 'repo'
        self.root = self.repo / 'bundle'
        self.git('init', '-q', '--bare', '-b', 'main', str(self.repo.with_name('remote')), cwd=tmp.name)
        self.git('clone', '-q', str(self.repo.with_name('remote')), str(self.repo), cwd=tmp.name)
        self.write('Cargo.toml', '[workspace.dependencies]\nshared = { path = "shared/lib" }\n')
        self.write('shared/lib/Cargo.toml', '[package]\nname = "shared"\n')
        self.write('shared/lib/src/lib.rs', '')
        self.write('builtin/native/native/Cargo.toml',
                   '[package]\nname = "n"\n[dependencies]\nshared = { workspace = true }\n')
        self.release('1.0.0')
        self.write('builtin/native/README.md', '')
        self.base = self.commit()

    def git(self, *args, cwd=None):
        return subprocess.check_output(['git', '-c', 'user.name=t', '-c', 'user.email=t@example.org', *args],
                                       cwd=cwd or self.repo, text=True, stderr=subprocess.DEVNULL).strip()

    def write(self, path, text):
        path = self.root / path
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def release(self, version):
        for name in ('native', 'skills'):
            self.write(f'builtin/{name}/bundle.yaml',
                       f'kind: Bundle\nidentity:\n  id: hya/{name}\n  version: "{version}"\nnamespace: x\n')

    def commit(self):
        self.git('add', '-A')
        self.git('commit', '-qm', 'change')
        return self.git('rev-parse', 'HEAD')

    def catalog(self, version='1.0.0'):
        names = ('hya/native', 'hya/skills')
        return dict(index=dict(bundles=[dict(id=n, latest_version=version) for n in names]),
                    bundles={n: dict(versions=[dict(version=version, commit=self.base)]) for n in names})

    def test_published_versions_do_not_change(self):
        def problems():
            return [p.split('@')[0] for p in versions.unbumped(versions.sources(self.root), self.catalog(), self.root)]
        self.write('builtin/native/README.md', 'documentation')
        self.write('builtin/native/native/tests/it.rs', 'test')
        self.commit()
        self.assertEqual(problems(), [])
        self.write('shared/lib/src/lib.rs', 'fn changed() {}')
        self.commit()
        self.assertEqual(problems(), ['hya/native'])
        self.write('builtin/skills/skill.md', 'content')
        self.commit()
        self.assertEqual(problems(), ['hya/native', 'hya/skills'])
        self.release('1.0.1')
        self.commit()
        self.assertEqual(problems(), [])
        self.assertEqual(len(versions.drift(versions.sources(self.root), self.catalog())), 2)
        self.assertEqual(versions.drift(versions.sources(self.root), self.catalog('1.0.1')), [])

    def test_next_tag(self):
        def tag():
            return versions.next_tag(versions.sources(self.root), self.root)
        self.assertEqual(tag(), versions.FIRST_TAG)
        self.git('tag', 'bundle-v0.9.9')
        self.git('tag', 'bundle-v0.10.0')
        self.assertIsNone(tag())
        self.release('1.0.1')
        self.commit()
        self.assertEqual(tag(), 'bundle-v0.10.1')

    def test_publication_branch(self):
        script = Path(__file__).with_name('publish.sh')
        out = self.repo.with_name('out')
        out.mkdir()
        self.git('push', '-q', 'origin', 'main')
        self.assertIsNone(versions.published(self.root))

        def publish(kind, text):
            for name in (f'{kind}.json', f'{kind}.json.sigstore.json'):
                (out / name).write_text(text)
            env = dict(os.environ, GITHUB_REF_NAME='test-v1')
            subprocess.run(['bash', script, out, kind], cwd=self.repo, env=env, check=True, capture_output=True)
            self.git('fetch', '-q', 'origin')
        publish('advisories', '{"feed": 1}')
        self.assertIsNone(versions.published(self.root))
        publish('registry', '{"revision": 1}')
        # Another writer moved the branch: the next publication builds on it.
        self.git('update-ref', 'refs/remotes/origin/catalog', 'origin/catalog~1')
        publish('registry', '{"revision": 2}')
        self.assertEqual(versions.published(self.root), dict(revision=2))
        self.assertEqual(self.git('show', 'origin/catalog:advisories.json'), '{"feed": 1}')
        self.assertEqual(self.git('rev-list', '--count', 'origin/catalog'), '3')
        # Every published file keeps the proof of its exact bytes.
        for text in ('{"feed": 1}', '{"revision": 1}', '{"revision": 2}'):
            digest = hashlib.sha256(text.encode()).hexdigest()
            self.assertEqual(self.git('show', f'origin/catalog:proofs/{digest}.sigstore.json'), text)
        self.assertEqual(self.git('status', '--porcelain'), '')


if __name__ == '__main__':
    unittest.main()
