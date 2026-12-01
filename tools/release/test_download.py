"""Published downloads must be verified before replacing preferred packages."""
import hashlib
import io
import json
from pathlib import Path
import shutil
import tarfile
import tempfile
import unittest
from unittest.mock import patch
import zipfile

import download
import server_archive


class DownloadTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.base = Path(self.temp.name)
        self.assets = self.base / 'assets'
        self.assets.mkdir()
        self.output = self.base / 'output'
        self.revision = 'a' * 40
        self.windows = 'uu-client-windows-x64-' + self.revision[:12] + '.zip'
        self.linux = 'uu-client-linux-x86_64-' + self.revision[:12] + '.tar.gz'
        self.make_windows()
        self.make_linux()
        self.hashes()

    def manifest(self, files, format_version=None):
        record = {'source_commit': self.revision, 'sha256': {n: hashlib.sha256(v).hexdigest() for n, v in files.items()}}
        if format_version is not None: record['format_version'] = format_version
        return json.dumps(record).encode()

    def make_windows(self):
        # Inventory is imported by the same strict Windows installer verifier.
        from package import V3_REQUIRED as REQUIRED
        files = {name: ('fixture ' + name).encode() for name in REQUIRED}
        files['version.json'] = self.manifest(files, format_version=3)
        with zipfile.ZipFile(self.assets / self.windows, 'w') as archive:
            for name, data in files.items():
                archive.writestr(name, data)

    def make_linux(self, corrupt=False, symlink=False, sdk=False):
        names = ('uu', 'uu-gui', 'install.py', 'README.txt', 'eclipse.png',
                 'LICENSE', 'LICENSE-MIT', 'LICENSE-APACHE', 'THIRD-PARTY-NOTICES.txt')
        files = {name: ('fixture ' + name).encode() for name in names}
        files['version.json'] = self.manifest(files)
        if sdk:
            runtime = ['libuu_plugin_sdk.so', 'libstd-0123456789abcdef.so']
            files.pop('version.json')
            for name in ['libpyrowave-shared.so.1', *runtime]: files[name] = ('fixture ' + name).encode()
            manifest = json.loads(self.manifest(files, format_version=3))
            manifest.update(plugin_runtime=runtime, plugin_sdk_id='f' * 64)
            files['version.json'] = json.dumps(manifest).encode()
        if corrupt:
            files['uu'] = b'changed executable'
        with tarfile.open(self.assets / self.linux, 'w:gz') as archive:
            for name, data in files.items():
                info = tarfile.TarInfo('package/' + name)
                info.size = len(data)
                if symlink and name == 'uu':
                    info.type = tarfile.SYMTYPE
                    info.linkname = '/outside'
                    info.size = 0
                archive.addfile(info, io.BytesIO(data))

    def make_server(self, *, corrupt=False, omit=None, extra=None, wrong_mode=False,
                    manifest_update=None, duplicate=False, link=False, bad_arch=False):
        root = 'eclipse-signal-linux-x86_64-' + self.revision[:12]
        self.server = root + '.tar.gz'
        runtime = 'libstd-0123456789abcdef.so'
        files = {name: ('fixture ' + name).encode() for name in server_archive.PAYLOAD}
        elf = bytes.fromhex('7f454c46020101' + '00' * 9 + '03003e00')
        files.update({'eclipse-signal': elf + b'exe', runtime: elf + b'runtime'})
        if bad_arch:
            files['eclipse-signal'] = elf[:18] + b'\xb7\x00' + b'exe'
        if omit:
            del files[omit]
        if extra:
            files[extra] = b'extra'
        record = dict(format_version=1, source_commit=self.revision, platform='x86_64',
                      target='x86_64-unknown-linux-gnu', files={n: hashlib.sha256(b).hexdigest() for n, b in files.items()})
        record.update(manifest_update or {})
        files['version.json'] = json.dumps(record).encode()
        if corrupt:
            files['server.example.yaml'] = b'changed'
        with tarfile.open(self.assets / self.server, 'w:gz') as archive:
            for name, data in files.items():
                info = tarfile.TarInfo(root + '/' + name)
                info.mode = 0o755 if name == 'eclipse-signal' else 0o644
                info.size = len(data)
                if name == 'LICENSE' and wrong_mode:
                    info.mode = 0o4644
                if name == 'LICENSE' and link:
                    info.type, info.linkname, info.size = tarfile.SYMTYPE, '..', 0
                archive.addfile(info, io.BytesIO(data))
                if name == 'version.json' and duplicate:
                    archive.addfile(info, io.BytesIO(data))

    def hashes(self, extra=()):
        (self.assets / 'SHA256SUMS').write_text(''.join(
            download.digest(self.assets / name) + '  ' + name + '\n' for name in (self.windows, self.linux, *extra)))

    def fake_gh(self, arguments):
        if arguments[:2] == ['release', 'view']:
            return json.dumps({'tagName': 'v1.2.3', 'assets': [
                {'name': path.name} for path in sorted(self.assets.iterdir())]})
        if arguments[0] == 'api':
            return self.revision + '\n'
        if arguments[:2] == ['release', 'download']:
            destination = Path(arguments[arguments.index('--dir') + 1])
            for i, item in enumerate(arguments):
                if item == '--pattern':
                    shutil.copy2(self.assets / arguments[i + 1], destination)
            return ''
        self.fail('Unexpected external command: ' + repr(arguments))

    def test_verified_both_platforms_update_compatible_latest_pointers(self):
        with patch.object(download, 'gh', side_effect=self.fake_gh):
            result = download.download('example/project', None, self.output)
        self.assertEqual(result['source_commit'], self.revision)
        for platform, name in (('windows', self.windows), ('linux', self.linux)):
            record = json.loads((self.output / (platform + '-latest.json')).read_text())
            self.assertEqual(record['archive'], name)
            self.assertEqual(record['sha256'], download.digest(self.output / name))
        self.assertFalse(list(self.output.glob('.release-download-*')))

    def test_eclipse_archives_keep_legacy_download_verification(self):
        for attribute in ('windows', 'linux'):
            old = getattr(self, attribute)
            current = old.replace('uu-client-', 'eclipse-', 1)
            (self.assets / old).rename(self.assets / current)
            setattr(self, attribute, current)
        self.hashes()
        with patch.object(download, 'gh', side_effect=self.fake_gh):
            result = download.download('example/project', 'v1.2.3', self.output)
        self.assertEqual(result['source_commit'], self.revision)
        self.assertEqual(json.loads((self.output / 'windows-latest.json').read_text())['archive'], self.windows)
        self.assertEqual(json.loads((self.output / 'linux-latest.json').read_text())['archive'], self.linux)

    def use_tag_names(self, tag):
        for attribute in ('windows', 'linux'):
            old = getattr(self, attribute)
            current = old.replace('uu-client-', 'eclipse-', 1).replace(self.revision[:12], tag)
            (self.assets / old).rename(self.assets / current)
            setattr(self, attribute, current)
        self.hashes()

    def test_tag_names_are_verified_against_requested_tag_and_source(self):
        self.use_tag_names('v1.2.3')
        with patch.object(download, 'gh', side_effect=self.fake_gh):
            result = download.download('example/project', 'v1.2.3', self.output)
        self.assertEqual(result['packages']['windows']['archive'], self.windows)
        self.assertEqual(result['packages']['linux']['archive'], self.linux)

    def test_rc_tag_names_use_the_same_complete_download_verification(self):
        tag = 'v1.2.3-rc.1'
        self.use_tag_names(tag)
        def github(arguments):
            result = self.fake_gh(arguments)
            if arguments[:2] == ['release', 'view']:
                record = json.loads(result)
                record['tagName'] = tag
                return json.dumps(record)
            return result
        with patch.object(download, 'gh', side_effect=github):
            result = download.download('example/project', tag, self.output)
        self.assertEqual(result['release_tag'], tag)
        self.assertEqual(set(result['packages']), {'windows', 'linux'})

    def test_a_different_tag_in_the_filename_is_rejected(self):
        self.use_tag_names('v1.2.4')
        with patch.object(download, 'gh', side_effect=self.fake_gh), self.assertRaisesRegex(ValueError, 'match its tag'):
            download.download('example/project', 'v1.2.3', self.output)
        self.assertFalse(self.output.exists())

    def test_tag_filename_does_not_replace_source_verification(self):
        self.use_tag_names('v1.2.3')
        self.revision = 'b' * 40
        with patch.object(download, 'gh', side_effect=self.fake_gh), self.assertRaisesRegex(ValueError, 'source'):
            download.download('example/project', 'v1.2.3', self.output)
        self.assertFalse(list(self.output.glob('*latest.json')))

    def test_corrupt_second_platform_preserves_previous_pointer_and_packages(self):
        self.output.mkdir()
        previous = b'{"archive":"previous.zip"}\n'
        (self.output / 'windows-latest.json').write_bytes(previous)
        self.make_linux(corrupt=True)
        self.hashes()  # Outer checksum is correct; inner executable is wrong.
        with patch.object(download, 'gh', side_effect=self.fake_gh):
            with self.assertRaisesRegex(ValueError, 'payload hash'):
                download.download('example/project', None, self.output)
        self.assertEqual((self.output / 'windows-latest.json').read_bytes(), previous)
        self.assertFalse((self.output / self.windows).exists())
        self.assertFalse(list(self.output.glob('.release-download-*')))

    def test_server_can_be_required_with_both_desktops_or_downloaded_separately(self):
        self.make_server()
        self.hashes(extra=(self.server,))
        with patch.object(download, 'gh', side_effect=self.fake_gh):
            self.assertEqual(set(download.download('example/project', None, self.output, include_server=True)['packages']),
                             {'windows', 'linux', 'server'})
            record = download.download('example/project', None, self.base / 'server-only', 'server')
        self.assertEqual(set(record['packages']), {'server'})
        self.assertEqual(download.digest(self.assets / self.server), download.digest(self.base / 'server-only' / self.server))

    def test_required_server_rejects_missing_checksum_or_corrupt_contents(self):
        with patch.object(download, 'gh', side_effect=self.fake_gh):
            with self.assertRaisesRegex(ValueError, 'missing'):
                download.download('example/project', None, self.output, include_server=True)
            self.make_server()
            with self.assertRaisesRegex(ValueError, 'Archive hash'):
                download.download('example/project', None, self.output, include_server=True)
            self.make_server(corrupt=True)
            self.hashes(extra=(self.server,))
            with self.assertRaisesRegex(ValueError, 'checksum'):
                download.download('example/project', None, self.output, include_server=True)
        self.assertFalse(list(self.output.glob('*latest.json')))

    def test_shared_checksums_allow_signal_asset_without_selecting_it_as_desktop(self):
        signal = 'eclipse-signal-linux-x86_64-' + self.revision[:12] + '.tar.gz'
        (self.assets / signal).write_bytes(b'standalone server fixture')
        self.hashes(extra=(signal,))
        with patch.object(download, 'gh', side_effect=self.fake_gh) as github:
            result = download.download('example/project', 'v1.2.3', self.output)
        self.assertEqual(set(result['packages']), {'windows', 'linux'})
        self.assertEqual(download.checksums((self.assets / 'SHA256SUMS').read_text())[signal],
                         download.digest(self.assets / signal))
        self.assertFalse((self.output / signal).exists())
        downloads = [call.args[0] for call in github.call_args_list
                     if call.args[0][:2] == ['release', 'download']]
        self.assertEqual(len(downloads), 1)
        self.assertNotIn(signal, downloads[0])

    def test_signal_checksum_still_rejects_unknown_names_paths_and_duplicates(self):
        name = 'eclipse-signal-linux-x86_64-' + self.revision[:12] + '.tar.gz'
        for candidate in ('../' + name, 'directory/' + name, name.replace('.tar.gz', '.zip'),
                          name.replace('linux-x86_64', 'windows-x64'), 'unknown-' + name):
            with self.subTest(name=candidate), self.assertRaisesRegex(ValueError, 'Unsafe'):
                download.checksums('a' * 64 + '  ' + candidate + '\n')
        with self.assertRaisesRegex(ValueError, 'duplicate'):
            download.checksums(('a' * 64 + '  ' + name + '\n') * 2)

    def test_source_manifest_must_match_tag_before_publishing(self):
        self.revision = 'b' * 40
        # Rename archives to the new tag prefix without changing their manifests.
        for old in (self.windows, self.linux):
            (self.assets / old).rename(self.assets / old.replace('a' * 12, 'b' * 12))
        self.windows=self.windows.replace('a' * 12,'b' * 12)
        self.linux=self.linux.replace('a' * 12,'b' * 12)
        self.hashes()
        with patch.object(download, 'gh', side_effect=self.fake_gh):
            with self.assertRaisesRegex(ValueError,'source'):
                download.download('example/project',None,self.output)
        self.assertFalse(list(self.output.glob('*latest.json')))

    def test_outer_checksum_is_verified_even_when_payload_is_valid(self):
        (self.assets / self.windows).write_bytes((self.assets / self.windows).read_bytes()+b'changed')
        with patch.object(download, 'gh', side_effect=self.fake_gh):
            with self.assertRaisesRegex(ValueError,'Archive hash mismatch'):
                download.download('example/project',None,self.output)
        self.assertFalse(list(self.output.glob('*latest.json')))

    def test_platform_selection_does_not_replace_another_platform(self):
        self.make_linux(corrupt=True)
        self.hashes()
        with patch.object(download, 'gh', side_effect=self.fake_gh):
            download.download('example/project', 'v1.2.3', self.output, 'windows')
        self.assertTrue((self.output / self.windows).exists())
        self.assertFalse((self.output / 'linux-latest.json').exists())

    def test_symlink_payload_is_rejected_without_extraction(self):
        self.make_linux(symlink=True)
        with self.assertRaisesRegex(ValueError, 'entry'):
            download.linux_manifest(self.assets / self.linux)

    def test_shared_sdk_payload_is_verified_and_corruption_preserves_download_state(self):
        self.make_linux(sdk=True)
        self.hashes()
        with patch.object(download, 'gh', side_effect=self.fake_gh):
            download.download('example/project', 'v1.2.3', self.output)
        previous = (self.output / 'linux-latest.json').read_bytes()
        self.make_linux(corrupt=True, sdk=True)
        self.hashes()
        with patch.object(download, 'gh', side_effect=self.fake_gh), self.assertRaisesRegex(ValueError, 'payload hash'):
            download.download('example/project', 'v1.2.3', self.output)
        self.assertEqual((self.output / 'linux-latest.json').read_bytes(), previous)

    def test_invalid_requested_tag_never_reaches_github(self):
        with patch.object(download, 'gh') as github:
            with self.assertRaises(ValueError):
                download.download('example/project', '--web', self.output)
        github.assert_not_called()

    def test_checksum_paths_and_duplicate_entries_are_rejected(self):
        for text in ('a' * 64 + '  ../outside.zip\n',
                     ('a' * 64 + '  ' + self.windows + '\n') * 2,
                     'not-a-digest  ' + self.windows + '\n'):
            with self.subTest(text=text):
                with self.assertRaises(ValueError):
                    download.checksums(text)


if __name__ == '__main__':
    unittest.main()
