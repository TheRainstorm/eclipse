"""Regression checks for version accuracy and validation before remote mutations."""
import contextlib
import hashlib
import io
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch
import warnings
import zipfile

import package
import sync


VERSIONS = {'client_version': '0.26.0', 'service_version': '0.25.9-rc1',
            'source_committed_at': '2026-12-21T09:51:55+00:00'}


class ReleaseTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)

    def make_bundle(self, transform=None, with_plugin=False):
        files = {name: ('test ' + name).encode() for name in (*package.REQUIRED,"uu_plugin_sdk.dll","std-0123456789abcdef.dll")}
        manifest = {**VERSIONS, 'built_at_utc': '2026-12-21T09:53:54.851184Z',
                    'format_version': 5,'plugin_sdk_id':'f'*64,'plugin_runtime':['uu_plugin_sdk.dll','std-0123456789abcdef.dll'], 'target':package.TARGET, 'source_commit': 'a' * 40,
                    'sha256': {name: hashlib.sha256(data).hexdigest() for name, data in files.items()}}
        if with_plugin:
            manifest['bundled_plugins'] = {'wallpaper-collects':'eclipse_wallpaper_collects.dll','uu':'uu_compat.dll'}
            manifest['bundled_plugin_sources'] = {'uu':json.loads((package.ROOT/'tools/release/uu-plugin.json').read_text())}
            manifest['bundled_plugin_notices'] = {'uu':['LICENSE','ENGINE-THIRD-PARTY-NOTICES.txt']}
            for name in package.bundled_plugins.files(manifest): files[name] = ('fixture '+name).encode()
            for identifier,library in manifest['bundled_plugins'].items():
                prefix = 'plugins/'+identifier+'/'
                files[prefix+'plugin.json'] = json.dumps(dict(id=identifier,api_version=1,sdk_id='f'*64,
                    library=library,library_sha256=hashlib.sha256(files[prefix+library]).hexdigest())).encode()
                build = dict(source_commit=package.bundled_plugins.source_revision(manifest,identifier),
                             application_source_commit='a'*40,sdk_id='f'*64,target=package.TARGET)
                if identifier=='uu':build['source_repository']=manifest['bundled_plugin_sources']['uu']['repository']
                files[prefix+'build.json'] = json.dumps(build).encode()
            manifest['sha256'].update({name:hashlib.sha256(data).hexdigest() for name,data in files.items() if name.startswith('plugins/')})
        files['version.json'] = json.dumps(manifest).encode()
        if transform:
            transform(files)
        path = self.root / 'package 空格.zip'
        with zipfile.ZipFile(path, 'w') as bundle:
            for name, data in files.items():
                bundle.writestr(name, data)
        return path

    def test_tailnet_component_has_one_fixed_name_and_required_hash(self):
        def attach(files, name='eclipse-tailnet.exe'):
            m = json.loads(files['version.json'])
            m['tailnet_component'] = name
            files[name] = b'fixture'
            m['sha256'][name] = hashlib.sha256(files[name]).hexdigest()
            files['version.json'] = json.dumps(m).encode()
        self.assertEqual(package.verify_package(self.make_bundle(attach))['tailnet_component'], 'eclipse-tailnet.exe')
        with self.assertRaises(ValueError):
            package.verify_package(self.make_bundle(lambda files: attach(files, 'unrelated.exe')))
        def tampered(files):
            attach(files)
            files['eclipse-tailnet.exe'] = b'corrupt'
        with self.assertRaises(ValueError):
            package.verify_package(self.make_bundle(tampered))

    def test_sdk_imports_accept_old_and_new_binutils_tables(self):
        sdk=package.plugin_sdk
        for exports in ['  [   0] exported_symbol\n','  [   0] +base[   1] 00ec81e0 Export RVA\n  [   0] +base[   1] 0000 exported_symbol\n']:
            for row in ['  00123400  12 exported_symbol\n','  00123400  <none>  000c exported_symbol\n']:
                imports='DLL Name: uu_plugin_sdk.dll\n'+row+'\n  00000000 00000000 00000000 00000000 00000000\n'
                with self.subTest(row=row,exports=exports),patch.object(sdk.subprocess,'check_output',side_effect=[exports,imports]):
                    self.assertEqual(sdk.verify_windows_imports(Path('extension.dll'),Path('uu_plugin_sdk.dll')),1)

    def test_sdk_imports_still_reject_missing_symbols(self):
        sdk=package.plugin_sdk
        for row in ['  00123400  12 missing_symbol\n','  00123400  <none>  000c missing_symbol\n']:
            with self.subTest(row=row),patch.object(sdk.subprocess,'check_output',side_effect=['  [0] different_symbol\n','DLL Name: uu_plugin_sdk.dll\n'+row]),self.assertRaisesRegex(RuntimeError,'missing_symbol'):
                sdk.verify_windows_imports(Path('extension.dll'),Path('uu_plugin_sdk.dll'))

    def test_valid_package(self):
        self.assertEqual(sync.verify_package(self.make_bundle())['source_commit'], 'a' * 40)

    def test_package_keeps_independent_client_and_service_versions(self):
        def versions(client, service):
            def change(files):
                manifest = json.loads(files['version.json'])
                manifest['client_version'] = client
                manifest['service_version'] = service
                files['version.json'] = json.dumps(manifest).encode()
            return change
        manifest = sync.verify_package(self.make_bundle(versions('0.26.0-rc1', '0.25.9-rc1')))
        self.assertEqual(manifest['client_version'], '0.26.0-rc1')
        self.assertEqual(manifest['service_version'], '0.25.9-rc1')
        for field, invalid in [('client_version', '0.26.0 rc1'), ('service_version', '0.25.9 rc1')]:
            client = invalid if field == 'client_version' else '0.25.9-rc1'
            service = invalid if field == 'service_version' else '0.25.9-rc1'
            with self.subTest(field=field), self.assertRaisesRegex(ValueError, field):
                sync.verify_package(self.make_bundle(versions(client, service)))

    def test_service_version_comes_from_independent_file_and_commit_timestamp_is_utc(self):
        workspace = package.tomllib.loads((package.ROOT / 'Cargo.toml').read_text(encoding='utf-8'))
        self.assertEqual(package.workspace_version(), workspace['workspace']['package']['version'])
        service_file = package.ROOT / 'tools/windows/service-version.txt'
        self.assertEqual(package.service_version(), service_file.read_text(encoding='utf-8').strip())
        self.assertRegex(package.service_version(), r'^[0-9A-Za-z.+-]{1,64}$')
        self.assertRegex(
            package.source_committed_at('HEAD'),
            r'^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\+00:00$',
        )

    def test_version_fields_allow_legacy_absence_but_reject_malformed_times(self):
        def legacy(files):
            manifest = json.loads(files['version.json'])
            for key in VERSIONS:
                manifest.pop(key)
            files['version.json'] = json.dumps(manifest).encode()
        self.assertNotIn('service_version', package.verify_package(self.make_bundle(legacy)))
        for field in ('source_committed_at', 'built_at_utc'):
            for bad in [None, '2026-02-29T00:00:00Z', '2026-12-21T10:01:02+08:00',
                        '2026-12-21T10:01:02.Z', '2026-12-21T10:01:02.1234567890Z']:
                def corrupt(files):
                    manifest = json.loads(files['version.json'])
                    manifest[field] = bad
                    files['version.json'] = json.dumps(manifest).encode()
                with self.subTest(field=field, bad=bad), self.assertRaisesRegex(ValueError, field):
                    package.verify_package(self.make_bundle(corrupt))

    def test_service_marker_matches_the_client_that_introduced_it(self):
        def git(*args):
            return subprocess.check_output(['git', *args], cwd=package.ROOT, text=True, encoding='utf-8').strip()
        if git('rev-parse', '--is-shallow-repository') == 'true':
            self.skipTest('service version history unavailable in a shallow checkout')
        origin = git('log', '-1', '--format=%H', '--', package.SERVICE_VERSION_FILE)
        original = package.tomllib.loads(git('show', origin + ':Cargo.toml'))
        self.assertEqual(package.service_version(), original['workspace']['package']['version'])

    def test_package_target_is_stable_and_isolates_checkouts_with_a_shared_cargo_target(self):
        base = self.root / 'cargo-target'
        main = self.root / 'main'
        experiment = self.root / 'experiment'
        main_target = package.package_target(base, main)
        self.assertEqual(main_target.parent, base)
        self.assertEqual(main_target, package.package_target(base, main))
        self.assertNotEqual(main_target, package.package_target(base, experiment))

    def test_same_revision_package_is_verified_and_reused_without_a_compiler(self):
        archive=self.make_bundle(with_plugin=True).rename(self.root/(package.archive_name('a'*40)))
        with patch.object(package,'clean_revision',return_value='a'*40), patch.object(package, 'version_metadata', return_value=VERSIONS), patch.object(package,'check_tools',side_effect=AssertionError('compiler must not run')), contextlib.redirect_stdout(io.StringIO()):
            result=package.build_package(self.root)
        self.assertEqual(result['sha256'],package.sha256(archive))
        self.assertEqual(json.loads((self.root/'windows-latest.json').read_text())['source_commit'],'a'*40)

    def test_complete_package_checks_bundled_plugin_hashes_and_sdk(self):
        self.assertIn('wallpaper-collects', sync.verify_package(self.make_bundle(with_plugin=True))['bundled_plugins'])
        def damage(files): files['plugins/wallpaper-collects/eclipse_wallpaper_collects.dll'] = b'changed plugin'
        with self.assertRaisesRegex(ValueError, 'wallpaper-collects'):
            sync.verify_package(self.make_bundle(damage, with_plugin=True))
        def mismatch(files):
            name = 'plugins/wallpaper-collects/plugin.json'
            plugin = json.loads(files[name]); plugin['sdk_id'] = 'e'*64
            files[name] = json.dumps(plugin).encode()
            manifest = json.loads(files['version.json']); manifest['sha256'][name] = hashlib.sha256(files[name]).hexdigest()
            files['version.json'] = json.dumps(manifest).encode()
        with self.assertRaisesRegex(ValueError, 'SDK'):
            sync.verify_package(self.make_bundle(mismatch, with_plugin=True))
        def wrong_source(files):
            name = 'plugins/uu/build.json'
            build = json.loads(files[name]); build['source_commit'] = 'a'*40
            files[name] = json.dumps(build).encode()
            manifest = json.loads(files['version.json']); manifest['sha256'][name] = hashlib.sha256(files[name]).hexdigest()
            files['version.json'] = json.dumps(manifest).encode()
        with self.assertRaisesRegex(ValueError, 'source'):
            sync.verify_package(self.make_bundle(wrong_source, with_plugin=True))

    def test_standalone_plugin_is_recovered_from_complete_cache_without_building(self):
        archive = self.make_bundle(with_plugin=True)
        manifest = sync.verify_package(archive)
        output = self.root/'plugins'
        with zipfile.ZipFile(archive) as bundle, patch.object(package.bundled_plugins.subprocess,'run',side_effect=AssertionError('no build')):
            package.bundled_plugins.export(manifest,bundle.read,output)
        assets = list(output.glob('*.zip')); self.assertEqual(len(assets),2)
        for asset in assets:
            with zipfile.ZipFile(asset) as plugin:
                identifier = json.loads(plugin.read(next(name for name in plugin.namelist() if name.endswith('/plugin.json'))))['id']
                self.assertEqual(set(plugin.namelist()),{name for name in package.bundled_plugins.files(manifest) if name.startswith('plugins/'+identifier+'/')})
                self.assertFalse(any('settings.json' in name for name in plugin.namelist()))

    def test_full_packager_reuses_verified_standalone_plugin_contract(self):
        source = self.make_bundle(with_plugin=True)
        manifest = sync.verify_package(source)
        application = self.root/'application'; application.mkdir()
        output = self.root/'plugin-assets'; output.mkdir()
        with zipfile.ZipFile(source) as original:
            package.bundled_plugins.export(manifest,original.read,output)
        manifest.pop('bundled_plugins')
        manifest['sha256'] = {name:digest for name,digest in manifest['sha256'].items() if not name.startswith('plugins/')}
        environment = {'CARGO_TARGET_DIR': str(self.root / 'windows-package')}
        with patch.object(package.bundled_plugins.subprocess,'run') as run:
            package.bundled_plugins.stage(application,manifest,package.TARGET,[],output,self.root/'build-sdk.dll',
                                          environment=environment)
        self.assertIn('--application',run.call_args.args[0])
        self.assertIs(run.call_args.kwargs['stdout'],sys.stderr)
        self.assertTrue(all(call.kwargs['env'] is environment for call in run.call_args_list))
        package.bundled_plugins.verify(manifest,lambda name:(application/name).read_bytes())
        self.assertEqual(set(manifest['bundled_plugins']),{'wallpaper-collects','uu'})

    def test_corrupt_stale_and_wrong_target_caches_require_building(self):
        for kind in ['corrupt','stale','target','force', *VERSIONS, 'built_at_utc']:
            def change(files):
                if kind=='corrupt':files['eclipse-cli.exe']=b'changed'
                metadata=json.loads(files['version.json'])
                if kind=='stale':metadata['source_commit']='b'*40
                if kind=='target':metadata['target']='other-target'
                if kind in VERSIONS or kind == 'built_at_utc': metadata.pop(kind)
                files['version.json']=json.dumps(metadata).encode()
            self.make_bundle(change, with_plugin=True).replace(self.root/(package.archive_name('a'*40)))
            with self.subTest(kind=kind), patch.object(package,'clean_revision',return_value='a'*40), patch.object(package, 'version_metadata', return_value=VERSIONS), patch.object(package,'check_tools',side_effect=RuntimeError('build required')), contextlib.redirect_stderr(io.StringIO()), self.assertRaisesRegex(RuntimeError,'build required'):
                package.build_package(self.root,rebuild=kind=='force')

    def test_corrupt_payload_rejected(self):
        path = self.make_bundle(lambda files: files.update({'eclipse.exe': b'corrupt'}))
        with self.assertRaisesRegex(ValueError, 'eclipse.exe'):
            sync.verify_package(path)

    def test_license_notices_are_required_and_verified(self):
        for name in package.LICENSES:
            with self.subTest(name=name):
                path = self.make_bundle(lambda files: files.pop(name))
                with self.assertRaises(ValueError):
                    sync.verify_package(path)
                path = self.make_bundle(lambda files: files.update({name: b'changed notice'}))
                with self.assertRaisesRegex(ValueError, name):
                    sync.verify_package(path)

    def test_dispatcher_is_required_and_cannot_be_corrupted_in_new_bundles(self):
        for corrupt in (False, True):
            def transform(files):
                if corrupt: files['libvpl.dll'] = b'changed dispatcher'
                else: files.pop('libvpl.dll')
            with self.assertRaises(ValueError):
                sync.verify_package(self.make_bundle(transform))

    def test_legacy_bundles_remain_installable_and_unknown_formats_are_rejected(self):
        def legacy(files):
            files.pop('libvpl.dll')
            files.pop('libpyrowave-shared-1.dll')
            manifest = json.loads(files['version.json'])
            manifest.pop('format_version')
            for name in manifest.pop('plugin_runtime'):
                files.pop(name);manifest['sha256'].pop(name)
            manifest.pop('plugin_sdk_id')
            manifest['sha256'].pop('libvpl.dll')
            manifest['sha256'].pop('libpyrowave-shared-1.dll')
            self.legacy_names(files,manifest)
            files['version.json'] = json.dumps(manifest).encode()
        self.assertNotIn('format_version', sync.verify_package(self.make_bundle(legacy)))
        def unknown(files):
            manifest = json.loads(files['version.json']);manifest['format_version'] = 6
            files['version.json'] = json.dumps(manifest).encode()
        with self.assertRaises(ValueError): sync.verify_package(self.make_bundle(unknown))

    def test_vpl_only_format_two_remains_installable_and_pyrowave_runtime_is_verified(self):
        def previous(files):
            files.pop('libpyrowave-shared-1.dll');manifest=json.loads(files['version.json'])
            manifest['format_version']=2
            for name in manifest.pop('plugin_runtime'):
                files.pop(name);manifest['sha256'].pop(name)
            manifest.pop('plugin_sdk_id');manifest['sha256'].pop('libpyrowave-shared-1.dll')
            self.legacy_names(files,manifest)
            files['version.json']=json.dumps(manifest).encode()
        self.assertEqual(sync.verify_package(self.make_bundle(previous))['format_version'],2)
        for missing in [False,True]:
            def changed(files):
                if missing:files.pop('libpyrowave-shared-1.dll')
                else:files['libpyrowave-shared-1.dll']=b'wrong runtime'
            with self.assertRaises(ValueError):sync.verify_package(self.make_bundle(changed))

    @staticmethod
    def legacy_names(files,manifest):
        for current,previous in [('eclipse.exe','uu-gui.exe'),('eclipse-cli.exe','uu.exe')]:
            files[previous]=files.pop(current)
            manifest['sha256'][previous]=manifest['sha256'].pop(current)

    def test_previous_sdk_format_keeps_its_own_executable_names(self):
        def previous(files):
            manifest=json.loads(files['version.json']);manifest['format_version']=4
            self.legacy_names(files,manifest)
            files['version.json']=json.dumps(manifest).encode()
        self.assertEqual(sync.verify_package(self.make_bundle(previous))['format_version'],4)

    def test_missing_file_rejected(self):
        path = self.make_bundle(lambda files: files.pop('libstdc++-6.dll'))
        with self.assertRaises(ValueError):
            sync.verify_package(path)

    def test_path_traversal_rejected(self):
        path = self.make_bundle(lambda files: files.update({'../install.ps1': b'bad'}))
        with self.assertRaises(ValueError):
            sync.verify_package(path)

    def test_duplicate_zip_entry_rejected(self):
        path = self.make_bundle()
        with warnings.catch_warnings():
            warnings.simplefilter('ignore', UserWarning)
            with zipfile.ZipFile(path, 'a') as bundle:
                bundle.writestr('install.ps1', b'different installer')
        with self.assertRaises(ValueError):
            sync.verify_package(path)

    def test_latest_pointer_checks_zip_hash(self):
        path = self.make_bundle()
        record = {'archive': path.name, 'sha256': '0' * 64}
        (self.root / 'windows-latest.json').write_text(json.dumps(record), encoding='utf-8')
        with patch.object(sync, 'OUTPUT', self.root):
            with self.assertRaisesRegex(ValueError, 'ZIP'):
                sync.latest_package()
            record['sha256'] = package.sha256(path)
            (self.root / 'windows-latest.json').write_text(json.dumps(record), encoding='utf-8')
            self.assertEqual(sync.latest_package(), path)

    def run_sync(self, path, dry_run=True):
        args = type('Args', (), dict(package=path, host='192.0.2.10', user='tester', port=22,
                                    identity=None, install_dir="D:\\测试 目录\\tester's demo",
                                    no_shortcut=True, dry_run=dry_run))()
        with contextlib.redirect_stdout(io.StringIO()):
            sync.sync_package(args)

    def test_dry_run_never_connects(self):
        with patch.object(sync.subprocess, 'run') as run:
            self.run_sync(self.make_bundle())
            run.assert_not_called()

    def test_cli_requires_user_and_install_directory(self):
        result = subprocess.run([sys.executable, str(Path(sync.__file__)), '--host', '192.0.2.10',
                                 '--dry-run'], capture_output=True, text=True)
        self.assertEqual(result.returncode, 2)
        self.assertIn('--user', result.stderr)
        self.assertIn('--install-dir', result.stderr)

    def test_cli_defaults_to_standard_ssh_port(self):
        result = subprocess.run([sys.executable, str(Path(sync.__file__)), '--host', '192.0.2.10',
                                 '--user', 'tester', '--install-dir', r'C:\Apps\uu-client',
                                 '--package', str(self.make_bundle()), '--dry-run'],
                                capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('tester@192.0.2.10:22', result.stdout)

    def test_corrupt_package_never_uploads(self):
        path = self.make_bundle(lambda files: files.update({'install.ps1': b'bad installer'}))
        with patch.object(sync.subprocess, 'run') as run:
            with self.assertRaises(ValueError):
                self.run_sync(path, dry_run=False)
            run.assert_not_called()

    def test_powershell_literal_and_unicode_transport(self):
        import base64
        with patch.object(sync.subprocess, 'run') as run:
            self.run_sync(self.make_bundle(), dry_run=False)
        upload, remote = [call.args[0] for call in run.call_args_list]
        self.assertEqual(upload[:4], ['scp', '-O', '-P', '22'])
        script = base64.b64decode(remote[-1]).decode('utf-16-le')
        self.assertIn("-InstallDir 'D:\\测试 目录\\tester''s demo' -NoShortcut", script)
        self.assertIn('Get-FileHash -LiteralPath $uploaded', script)
        self.assertEqual(sync.ps_literal("x'; $(whoami)"), "'x''; $(whoami)'")

    def test_untracked_and_modified_source_block_release(self):
        def git(*args):
            return subprocess.check_output(['git', *args], cwd=self.root, stderr=subprocess.DEVNULL)
        git('init', '-q')
        (self.root / 'Cargo.toml').write_text('# test\n')
        git('add', 'Cargo.toml')
        git('-c', 'user.name=Test', '-c', 'user.email=test@example.invalid', 'commit', '-qm', 'test')
        with patch.object(package, 'ROOT', self.root):
            self.assertEqual(len(package.clean_revision()), 40)
            (self.root / 'crates').mkdir()
            new_source = self.root / 'crates/new.rs'
            new_source.write_text('// untracked\n')
            with self.assertRaisesRegex(RuntimeError, 'crates/new.rs'):
                package.clean_revision()
            new_source.unlink()
            (self.root / 'assets').mkdir()
            icon = self.root / 'assets/icon.png'
            icon.write_bytes(b'untracked icon')
            with self.assertRaisesRegex(RuntimeError, 'assets/icon.png'):
                package.clean_revision()
            icon.unlink()
            (self.root / 'Cargo.toml').write_text('# changed\n')
            with self.assertRaisesRegex(RuntimeError, 'Cargo.toml'):
                package.clean_revision()

    def test_mingw_tls_compatibility_blocks_rust_1_101_with_old_binutils(self):
        # Rust 1.95 works with GNU ld 2.41; Rust 1.101+ requires GNU ld >= 2.44.
        package.check_mingw_tls_compatibility(
            'rustc 1.95.0 (59807616e 2026-04-14)',
            'GNU ld (GNU Binutils) 2.41.90.20240122',
        )
        package.check_mingw_tls_compatibility(
            'rustc 1.101.0 (4fe83d837 2026-12-22)',
            'GNU ld (GNU Binutils) 2.44',
        )
        with self.assertRaisesRegex(RuntimeError, '0xC0000005'):
            package.check_mingw_tls_compatibility(
                'rustc 1.101.0 (4fe83d837 2026-12-22)',
                'GNU ld (GNU Binutils) 2.41.90.20240122',
            )


if __name__ == '__main__':
    unittest.main()
