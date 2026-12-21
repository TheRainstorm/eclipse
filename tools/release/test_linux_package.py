"""Linux payload integrity, build provenance and isolated installation checks."""
import contextlib
import hashlib
import importlib.util
import io
import json
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import sys
import platform
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec);spec.loader.exec_module(module)
    return module
installer = load('linux_installer', ROOT / 'tools/linux/install.py')
packager = load('linux_packager', ROOT / 'tools/linux/package.py')


class LinuxPackageTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.runtime=['libuu_plugin_sdk.so','libstd-0123456789abcdef.so']
        self.sdk=self.root/self.runtime[0];self.sdk.write_bytes(b'owned SDK fixture')
        self.standard=self.root/self.runtime[1];self.standard.write_bytes(b'owned standard library fixture')
        self.addCleanup(patch.stopall)
        patch.object(packager.plugin_sdk,'build',return_value=(self.sdk,self.standard,{'sdk_id':'f'*64})).start()
        self.original_check=packager.subprocess.check_output

    def cached_bundle(self, changed=False, extra=None, revision='a'*40):
        package=self.package()
        manifest=json.loads((package/'version.json').read_text())
        manifest.update(source_commit=revision,platform=f'linux-{platform.machine()}',features=packager.FEATURES,build_glibc=list(platform.libc_ver()))
        (package/'version.json').write_text(json.dumps(manifest))
        if changed:(package/'eclipse-cli').write_text('corrupt')
        destination=self.root/f'eclipse-linux-{platform.machine()}-aaaaaaaaaaaa'
        package.rename(destination)
        archive=Path(shutil.make_archive(str(self.root/'cache'),'gztar',root_dir=self.root,base_dir=destination.name))
        if extra:
            with tarfile.open(archive,'w:gz') as bundle:
                bundle.add(destination,arcname=destination.name)
                member=tarfile.TarInfo(extra);member.size=1;bundle.addfile(member,io.BytesIO(b'x'))
        shutil.rmtree(destination)
        return archive,destination

    def test_verified_archive_restores_an_absent_directory_without_a_compiler(self):
        archive,destination=self.cached_bundle()
        with patch.object(packager,'source_revision',return_value='a'*40),patch.object(packager.subprocess,'run',side_effect=AssertionError('no compiler')):
            result=packager.reuse_archive(archive,destination,'a'*40)
        self.assertTrue(result['cached'])
        self.assertEqual(installer.verify_package(destination)['source_commit'],'a'*40)
        self.assertTrue((destination/'eclipse-cli').stat().st_mode&0o111)

    def test_corrupt_and_unsafe_caches_never_materialize_payload(self):
        for changed,extra in [(True,None),(False,'../escape')]:
            archive,destination=self.cached_bundle(changed,extra)
            with patch.object(packager,'source_revision',return_value='a'*40),self.assertRaises(ValueError):
                packager.reuse_archive(archive,destination,'a'*40)
            self.assertFalse(destination.exists())
        self.assertFalse((self.root.parent/'escape').exists())

    def test_wrong_revision_cache_does_not_replace_the_requested_build(self):
        archive,destination=self.cached_bundle(revision='b'*40)
        self.assertIsNone(packager.reuse_archive(archive,destination,'a'*40))
        self.assertFalse(destination.exists())

    def test_help_never_starts_a_build(self):
        result=subprocess.run([sys.executable,str(ROOT/'tools/linux/package.py'),'--help'],capture_output=True,text=True,check=True)
        self.assertIn('--rebuild',result.stdout)

    def package(self, revision='a' * 40):
        package = self.root / revision[:12];package.mkdir()
        for name in [*installer.PAYLOAD,*self.runtime]:
            target = package / name
            if name in ('eclipse-cli', 'eclipse','libpyrowave-shared.so.1',*self.runtime): shutil.copy2('/bin/true', target)
            else: target.write_text('owned fixture/' + name)
        manifest = {'format_version':4,'plugin_sdk_id':'f'*64,'plugin_runtime':self.runtime,'source_commit': revision, 'sha256': {name: hashlib.sha256((package / name).read_bytes()).hexdigest() for name in [*installer.PAYLOAD,*self.runtime]}}
        (package / 'version.json').write_text(json.dumps(manifest))
        return package

    def paired_package(self, revision='a' * 40, plugin_revision='b' * 40):
        package = self.package(revision)
        addon = package / 'plugins/uu'; addon.mkdir(parents=True)
        shutil.copy2('/bin/true', addon / 'libuu_compat.so')
        plugin = dict(api_version=1, id='uu', sdk_id='f' * 64, library='libuu_compat.so',
                      library_sha256=hashlib.sha256((addon / 'libuu_compat.so').read_bytes()).hexdigest())
        (addon / 'plugin.json').write_text(json.dumps(plugin))
        for name in ['README.md', 'LICENSE', 'LICENSE-MIT', 'LICENSE-APACHE', 'THIRD-PARTY-NOTICES.txt', 'ENGINE-THIRD-PARTY-NOTICES.txt']:
            (addon / name).write_text('owned extension fixture/' + name)
        self.bind_pair(package, plugin_revision)
        return package

    def bind_pair(self, package, plugin_revision='b' * 40):
        payload = {path.relative_to(package).as_posix(): hashlib.sha256(path.read_bytes()).hexdigest()
                   for path in package.rglob('*') if path.is_file() and path.name != 'development.json'}
        (package / 'development.json').write_text(json.dumps(dict(format_version=1, main_commit=json.loads((package / 'version.json').read_text())['source_commit'],
            plugin_commit=plugin_revision, declared_engine_commit='c' * 40, sha256=payload)))

    def install(self, package, prefix):
        with patch('sys.argv', ['install.py', '--package', str(package), '--prefix', str(prefix)]), contextlib.redirect_stdout(io.StringIO()):
            installer.main()

    def test_paired_bundle_installs_all_files_before_promoting_current(self):
        package = self.paired_package(); prefix = self.root / 'installed'
        original_replace = Path.replace
        def promote(path, target):
            if target == prefix / 'opt/eclipse/current':
                installed = path.resolve()
                _, metadata, payload = installer.verify_installation(installed)
                self.assertEqual(metadata['plugin_commit'], 'b' * 40)
                self.assertTrue(all((installed / name).is_file() for name in payload))
            return original_replace(path, target)
        with patch.object(Path, 'replace', promote):
            self.install(package, prefix)
        current = prefix / 'opt/eclipse/current'
        self.assertEqual(current.resolve().name, 'a' * 12 + '-' + 'b' * 12)
        self.assertEqual(installer.verify_installation(current)[1]['plugin_commit'], 'b' * 40)

    def complete_package(self):
        package = self.package()
        shutil.copy2(ROOT / 'tools/linux/uninstall.py', package / 'uninstall.py')
        manifest = json.loads((package/'version.json').read_text())
        manifest.update(uninstaller='uninstall.py', target='x86_64-unknown-linux-gnu',
                        bundled_plugins={'wallpaper-collects': 'libcollects.so'})
        addon = package/'plugins/wallpaper-collects'; addon.mkdir(parents=True)
        shutil.copy2('/bin/true', addon/'libcollects.so')
        (addon/'plugin.json').write_text(json.dumps(dict(id='wallpaper-collects', api_version=1, sdk_id='f'*64,
            library='libcollects.so', library_sha256=hashlib.sha256((addon/'libcollects.so').read_bytes()).hexdigest())))
        (addon/'build.json').write_text(json.dumps(dict(sdk_id='f'*64, target=manifest['target'],
            source_commit=manifest['source_commit'], application_source_commit=manifest['source_commit'])))
        for name in ('README.md','LICENSE-MIT','LICENSE-APACHE','THIRD-PARTY-NOTICES.txt'):
            (addon/name).write_text('owned notice')
        manifest['sha256'] = {name: hashlib.sha256((package/name).read_bytes()).hexdigest()
                              for name in installer.required_files(manifest)}
        manifest['bundled_plugins']['uu'] = 'libuu_compat.so'
        manifest['bundled_plugin_sources'] = {'uu':dict(repository='https://github.com/TheRainstorm/uu-client-plugins.git',revision='b'*40)}
        manifest['bundled_plugin_notices'] = {'uu':['LICENSE','ENGINE-THIRD-PARTY-NOTICES.txt']}
        uu = package/'plugins/uu'; uu.mkdir()
        shutil.copy2('/bin/true',uu/'libuu_compat.so')
        (uu/'plugin.json').write_text(json.dumps(dict(id='uu',api_version=1,sdk_id='f'*64,library='libuu_compat.so',
            library_sha256=hashlib.sha256((uu/'libuu_compat.so').read_bytes()).hexdigest())))
        (uu/'build.json').write_text(json.dumps(dict(sdk_id='f'*64,target=manifest['target'],source_commit='b'*40,
            source_repository=manifest['bundled_plugin_sources']['uu']['repository'],application_source_commit=manifest['source_commit'])))
        for name in ('README.md','LICENSE','LICENSE-MIT','LICENSE-APACHE','THIRD-PARTY-NOTICES.txt','ENGINE-THIRD-PARTY-NOTICES.txt'):
            (uu/name).write_text('owned UU notice')
        manifest['sha256'] = {name:hashlib.sha256((package/name).read_bytes()).hexdigest() for name in installer.required_files(manifest)}
        (package/'version.json').write_text(json.dumps(manifest))
        return package

    def test_complete_package_installs_plugin_and_prefix_bound_uninstaller(self):
        package = self.complete_package(); prefix = self.root/'custom prefix'
        self.install(package, prefix)
        current = prefix/'opt/eclipse/current'
        self.assertTrue((current/'plugins/wallpaper-collects/plugin.json').is_file())
        self.assertTrue((current/'plugins/uu/ENGINE-THIRD-PARTY-NOTICES.txt').is_file())
        command = prefix/'bin/eclipse-uninstall'
        result = subprocess.run([str(command), '--dry-run'], capture_output=True, text=True, check=True)
        self.assertIn(str(prefix/'opt/eclipse'), json.loads(result.stdout)['paths'])
        self.assertFalse((current/'eclipse-data').exists())
        (package/'plugins/wallpaper-collects/libcollects.so').write_bytes(b'corrupt')
        with self.assertRaises(ValueError): self.install(package, prefix)
        self.assertTrue(command.is_symlink())

    def test_foreign_uninstall_command_is_preserved_before_installation(self):
        package = self.complete_package(); prefix = self.root/'custom'
        command = prefix/'bin/eclipse-uninstall'; command.parent.mkdir(parents=True)
        command.write_text('unrelated command')
        with self.assertRaisesRegex(ValueError, 'another installation'): self.install(package, prefix)
        self.assertEqual(command.read_text(), 'unrelated command')
        self.assertFalse((prefix/'opt/eclipse/current').exists())

    def test_complete_archive_cache_preserves_nested_payload(self):
        package = self.complete_package()
        manifest = json.loads((package/'version.json').read_text())
        manifest.update(platform=f'linux-{platform.machine()}', features=packager.FEATURES, build_glibc=list(platform.libc_ver()))
        (package/'version.json').write_text(json.dumps(manifest))
        destination = self.root/'cached-complete'; package.rename(destination)
        archive = Path(shutil.make_archive(str(self.root/'complete'), 'gztar', root_dir=self.root, base_dir=destination.name))
        shutil.rmtree(destination)
        with patch.object(packager,'source_revision',return_value='a'*40):
            self.assertTrue(packager.reuse_archive(archive,destination,'a'*40)['cached'])
        self.assertTrue((destination/'uninstall.py').stat().st_mode & 0o111)
        self.assertIn('plugins/wallpaper-collects/libcollects.so', installer.verify_package(destination)['sha256'])

    def test_new_plugin_commit_retains_previous_paired_installation(self):
        package = self.paired_package(); prefix = self.root / 'installed'
        self.install(package, prefix)
        first = (prefix / 'opt/eclipse/current').resolve()
        self.bind_pair(package, 'd' * 40)
        self.install(package, prefix)
        self.assertNotEqual((prefix / 'opt/eclipse/current').resolve(), first)
        self.assertEqual(installer.verify_installation(first)[1]['plugin_commit'], 'b' * 40)

    def test_extension_installation_uses_manifest_identity(self):
        package = self.paired_package(); prefix = self.root / 'installed'
        addon = package / 'plugins/example-addon'
        (package / 'plugins/uu').rename(addon)
        (addon / 'libuu_compat.so').rename(addon / 'example.so')
        plugin = json.loads((addon / 'plugin.json').read_text())
        plugin.update(id='example-addon', library='example.so')
        (addon / 'plugin.json').write_text(json.dumps(plugin)); self.bind_pair(package)
        self.install(package, prefix)
        self.assertTrue((prefix / 'opt/eclipse/current/plugins/example-addon/example.so').is_file())

    def test_incompatible_or_incomplete_plugin_never_changes_installation(self):
        first = self.package(); second = self.paired_package('d' * 40)
        prefix = self.root / 'installed'; self.install(first, prefix)
        current = prefix / 'opt/eclipse/current'; before = current.resolve()
        plugin_path = second / 'plugins/uu/plugin.json'
        original = plugin_path.read_text()
        for change in ({'sdk_id': '0' * 64}, {'library': '../outside.so'}, {'library_sha256': '0' * 64}):
            with self.subTest(change=change):
                plugin_path.write_text(json.dumps(dict(json.loads(original), **change))); self.bind_pair(second)
                with self.assertRaises(ValueError): self.install(second, prefix)
                self.assertEqual(current.resolve(), before)
        plugin_path.write_text(original); self.bind_pair(second)
        (second / 'plugins/uu/LICENSE').unlink()
        with self.assertRaises(ValueError): self.install(second, prefix)
        self.assertEqual(current.resolve(), before)

    def test_corrupt_existing_plugin_blocks_reuse_without_switching_current(self):
        package = self.paired_package(); prefix = self.root / 'installed'; self.install(package, prefix)
        first = (prefix / 'opt/eclipse/current').resolve()
        second = self.package('d' * 40); self.install(second, prefix)
        before = (prefix / 'opt/eclipse/current').resolve()
        (first / 'plugins/uu/libuu_compat.so').write_bytes(b'damaged extension')
        with self.assertRaises(ValueError): self.install(package, prefix)
        self.assertEqual((prefix / 'opt/eclipse/current').resolve(), before)

    def test_every_payload_is_checked_including_installer_and_readme(self):
        package = self.package();installer.verify_package(package)
        for name in [*installer.PAYLOAD,*self.runtime]:
            with self.subTest(name=name):
                path = package / name;original = path.read_bytes();path.write_bytes(b'corrupt')
                with self.assertRaisesRegex(ValueError, name): installer.verify_package(package)
                path.write_bytes(original)
        (package / 'README.txt').unlink();(package / 'README.txt').symlink_to(package / 'LICENSE')
        with self.assertRaises(ValueError): installer.verify_package(package)

    def test_upgrade_preserves_old_release_and_user_config(self):
        first = self.package();second = self.package('b' * 40)
        prefix = self.root / 'owned prefix % with spaces'
        config = prefix / 'share/uu-remote/user-settings.json'
        config.parent.mkdir(parents=True);config.write_text('user configuration')
        old_desktop = prefix / 'share/applications/uu-client.desktop'
        old_desktop.parent.mkdir(parents=True)
        old_desktop.write_text('[Desktop Entry]\nName=uu-client\nExec=old-launcher\n')
        old_release = prefix / 'opt/uu-remote-rust/releases/old'
        old_release.mkdir(parents=True); (old_release / 'preserved').write_text('old version')
        for package in (first, second):
            with patch('sys.argv', ['install.py', '--package', str(package), '--prefix', str(prefix)]), contextlib.redirect_stdout(io.StringIO()):
                installer.main()
        base = prefix / 'opt/eclipse'
        self.assertEqual((base / 'current').resolve(), base / 'releases' / ('b' * 12))
        self.assertTrue((base / 'releases' / ('a' * 12) / 'eclipse').exists())
        self.assertEqual(config.read_text(), 'user configuration')
        self.assertEqual((old_release / 'preserved').read_text(), 'old version')
        self.assertIn('NoDisplay=true', old_desktop.read_text())
        self.assertIn(str(base / 'current/eclipse'), old_desktop.read_text())
        self.assertIn('Name=Eclipse', (prefix / 'share/applications/Eclipse.desktop').read_text())
        self.assertEqual(subprocess.run([str(prefix / 'bin/uu-client')]).returncode, 0)
        before = (base / 'current').resolve()
        (second / 'README.txt').write_text('corrupt')
        with patch('sys.argv', ['install.py', '--package', str(second), '--prefix', str(prefix)]), self.assertRaises(ValueError): installer.main()
        self.assertEqual((base / 'current').resolve(), before)

    def test_reusing_damaged_release_never_changes_current_or_launchers(self):
        first = self.package(); second = self.package('b' * 40)
        prefix = self.root / 'installed'
        def install(package):
            with patch('sys.argv', ['install.py', '--package', str(package), '--prefix', str(prefix)]), contextlib.redirect_stdout(io.StringIO()):
                installer.main()
        install(first); install(second)
        base = prefix / 'opt/eclipse'
        metadata = base / 'releases' / ('a' * 12) / 'version.json'
        original = metadata.read_text()
        desktop = prefix / 'share/applications/Eclipse.desktop'
        before = ((base / 'current').resolve(), desktop.read_bytes())
        malformed = [None, 'not json', '[]', json.dumps(dict(json.loads(original), source_commit='c' * 40))]
        for content in malformed:
            with self.subTest(metadata=content):
                if content is None: metadata.unlink()
                else: metadata.write_text(content)
                with self.assertRaises(ValueError): install(first)
                self.assertEqual(((base / 'current').resolve(), desktop.read_bytes()), before)
                metadata.write_text(original)
        metadata.unlink(); metadata.symlink_to(first / 'version.json')
        with self.assertRaises(ValueError): install(first)
        self.assertEqual(((base / 'current').resolve(), desktop.read_bytes()), before)

    def test_same_source_rebuild_metadata_can_reuse_verified_payload(self):
        package = self.package(); prefix = self.root / 'installed'
        def install():
            with patch('sys.argv', ['install.py', '--package', str(package), '--prefix', str(prefix)]), contextlib.redirect_stdout(io.StringIO()):
                installer.main()
        install()
        metadata = package / 'version.json'
        value = json.loads(metadata.read_text()); value['built_at_utc'] = '2000-01-01T00:00:00Z'
        metadata.write_text(json.dumps(value)); install()
        current = prefix / 'opt/eclipse/current'
        self.assertEqual(installer.verify_package(current)['source_commit'], 'a' * 40)
        self.assertEqual(subprocess.run([str(prefix / 'bin/uu-client')]).returncode, 0)

    def test_source_guard_rejects_untracked_and_dirty_inputs(self):
        def git(*args):return subprocess.check_output(['git', *args], cwd=self.root, stderr=subprocess.DEVNULL)
        git('init', '-q');(self.root / 'Cargo.toml').write_text('# owned fixture')
        git('add', 'Cargo.toml');git('-c', 'user.name=Test', '-c', 'user.email=test@example.invalid', 'commit', '-qm', 'fixture')
        with patch.object(packager, 'ROOT', self.root):
            self.assertEqual(len(packager.source_revision()), 40)
            source = self.root / 'tools/linux/README.txt';source.parent.mkdir(parents=True);source.write_text('new package input')
            with self.assertRaises(RuntimeError):packager.source_revision()
            source.unlink();(self.root / 'Cargo.toml').write_text('# modified')
            with self.assertRaises(RuntimeError):packager.source_revision()

    def test_revision_change_during_build_never_publishes_a_package(self):
        metadata = json.dumps({'target_directory': str(self.root / 'custom-target')})
        with patch.object(packager, 'ROOT', self.root), patch.object(packager, 'source_revision', side_effect=['a' * 40, 'b' * 40]), patch.object(packager.subprocess, 'check_output', side_effect=lambda cmd,**kwargs:'host: x86_64-unknown-linux-gnu\n' if cmd[0]=='rustc' else metadata), patch.object(packager.subprocess, 'run'), patch.object(packager.pyrowave_runtime,'build',return_value=self.root/'fixture-runtime.so'):
            with self.assertRaisesRegex(RuntimeError, 'changed during'):packager.main([])
        self.assertFalse((self.root / 'artifacts').exists())

    def test_custom_cargo_target_and_complete_archive(self):
        def component(directory, target):
            self.assertEqual(target, 'x86_64-unknown-linux-gnu')
            (directory/'eclipse-tailnet').write_bytes(b'fixture')
            return 'eclipse-tailnet'
        patch.object(packager.tailnet, 'build', side_effect=component).start()
        metadata = json.dumps({'target_directory': str(self.root / 'custom-target')})
        binaries = self.root / 'custom-target/x86_64-unknown-linux-gnu/release';binaries.mkdir(parents=True)
        for name in ('eclipse-cli', 'eclipse'):(binaries / name).write_bytes(('owned ' + name).encode())
        (self.root/'fixture-runtime.so').write_bytes(b'owned Vulkan runtime fixture')
        for path in ['tools/linux/install.py', 'tools/linux/uninstall.py', 'tools/linux/README.txt', 'assets/branding/eclipse-512.png', 'assets/community.yaml', *packager.LICENSES]:
            target = self.root / path;target.parent.mkdir(parents=True, exist_ok=True);target.write_text(path)
        with patch.object(packager, 'ROOT', self.root), patch.object(packager, 'source_revision', return_value='a' * 40), patch.object(packager.subprocess, 'check_output', side_effect=lambda cmd,**kwargs:'host: x86_64-unknown-linux-gnu\n' if cmd[0]=='rustc' else metadata), patch.object(packager.subprocess, 'run'), patch.object(packager.pyrowave_runtime,'build',return_value=self.root/'fixture-runtime.so'), patch.object(packager.bundled_plugins,'stage') as stage, contextlib.redirect_stdout(io.StringIO()):packager.main([])
        self.assertEqual(stage.call_args.args[2:4], ('x86_64-unknown-linux-gnu',['vaapi']))
        archives = list((self.root / 'artifacts/packages').glob('*.tar.gz'));self.assertEqual(len(archives), 1)
        with tarfile.open(archives[0]) as archive:
            manifest = next(entry for entry in archive if entry.name.endswith('/version.json'))
            record = json.load(archive.extractfile(manifest))
            self.assertEqual(record['tailnet_component'], 'eclipse-tailnet')
            self.assertEqual(set(record['sha256']), set([*installer.PAYLOAD,'uninstall.py','community.yaml','eclipse-tailnet',*self.runtime]))
            with self.assertRaisesRegex(ValueError, 'Tailscale'):
                installer.required_files(dict(record,tailnet_component='../different'))
            self.assertEqual(record['source_commit'], 'a' * 40)
            self.assertIn('intel-vpl', record['features'])


if __name__ == '__main__':unittest.main()
