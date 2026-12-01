"""Compose the disposable SDK consumer lock from the engine and the pinned plugin.

Engine packages keep their own dependency edges. Follow only plugin-local roots
that the engine does not own; when the two graphs meet, continue with the engine
record. References in Cargo.lock are shortened relative to each lock's inventory.
"""
import json
from pathlib import Path
import re
import tomllib


def package_id(package):
    return package['name'], package['version'], package.get('source', '')


class Lock:
    def __init__(self, path):
        self.text = Path(path).read_text()
        self.document = tomllib.loads(self.text)
        self.packages = {package_id(p): p for p in self.document.get('package', [])}
        self.names = {}
        for key in self.packages:
            self.names.setdefault(key[0], []).append(key)

    def dependency(self, reference):
        match = re.fullmatch(r'([^ ]+)(?: ([^ ]+)(?: \((.+)\))?)?', reference)
        if not match:
            raise ValueError('Invalid locked dependency reference: ' + reference)
        name, version, source = match.groups()
        matches = [key for key in self.names.get(name, []) if (not version or key[1] == version)
                   and (not source or key[2] == source or key[2].split('#')[0] == source)]
        if len(matches) != 1:
            raise ValueError('Ambiguous or missing locked dependency: ' + reference)
        return matches[0]


def align(engine, workspace):
    """Write only the generated consumer lock. Cargo must accept it with --locked."""
    host, plugin = Lock(engine/'Cargo.lock'), Lock(workspace/'Cargo.lock')
    selected = {key: host for key in host.packages}
    local = {}
    for key in host.packages:
        if not key[2]:
            local.setdefault(key[0], []).append(key)

    def engine_identity(key):
        matches = local.get(key[0], [])
        return matches[0] if key not in host.packages and not key[2] and len(matches) == 1 else key

    todo = [k for k in plugin.packages if not k[2] and k[0] not in local]
    while todo:
        key = engine_identity(todo.pop())
        if key in selected:
            if plugin.packages.get(key, {}).get('checksum') not in (None, selected[key].packages[key].get('checksum')):
                raise ValueError('Plugin and engine checksum mismatch for ' + key[0])
            continue
        selected[key] = plugin
        todo.extend(plugin.dependency(dep) for dep in plugin.packages[key].get('dependencies', []))

    # Retain Cargo's native short references when unique, including distinct
    # versions/sources of the same crate when the pinned plugin requires them.
    by_name = {}
    for key in selected:
        by_name.setdefault(key[0], []).append(key)

    def reference(key):
        name, version, source = key
        peers = by_name[name]
        if len(peers) == 1:
            return name
        if sum(k[1] == version for k in peers) == 1:
            return f'{name} {version}'
        return f'{name} {version} ({source})' if source else f'{name} {version}'

    if any(set(lock.document) - {'version','package'} for lock in (host, plugin)):
        raise ValueError('Unsupported Cargo.lock section in SDK inputs')
    result = ['# Generated for the pinned SDK consumer.', 'version = ' + str(host.document['version'])]
    for key, lock in sorted(selected.items()):
        package = lock.packages[key]
        if set(package) - {'name','version','source','checksum','dependencies'}:
            raise ValueError('Unsupported locked package fields for ' + key[0])
        result += ['', '[[package]]']
        for field in ('name', 'version', 'source', 'checksum'):
            if field in package:
                result.append(field + ' = ' + json.dumps(package[field]))
        dependencies = [reference(engine_identity(lock.dependency(dep))) for dep in package.get('dependencies', [])]
        if dependencies:
            result += ['dependencies = [', *[' ' + json.dumps(dep) + ',' for dep in sorted(dependencies)], ']']
    (workspace/'Cargo.lock').write_text('\n'.join(result)+'\n')


def prepare_immutable_source(engine, vendor, target):
    """Constrain the unmodified historical resolver to the exact two pinned inputs.

    Cargo reads the source-replacement config from a parent of the disposable
    consumer workspace. The engine checkout, plugin checkout and packaged source
    revision remain untouched, and the real packager still checks both SDKs.
    """
    import importlib.util
    import subprocess
    import sys
    sys.path.insert(0, str(engine/'tools/release'))
    import package_uu
    pin = package_uu.pin()
    plugin = package_uu.checkout(pin, engine/'artifacts/source-cache/uu')
    spec = importlib.util.spec_from_file_location('legacy_pinned_sdk_workspace', plugin/'tools/sdk_workspace.py')
    helper = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(helper)
    workspace, environment = helper.prepare(engine, plugin, target)
    if workspace.resolve() != (plugin/'target/sdk-workspace').resolve():
        raise RuntimeError('Unexpected historical consumer workspace')
    align(engine, workspace)
    config = workspace.parent/'.cargo/config.toml'
    config.parent.mkdir(exist_ok=True)
    # Cargo vendor verifies registry checksums and generates its own checksums
    # for directory sources. This isolated index cannot see newer candidates.
    text = subprocess.check_output(
        ['cargo', 'vendor', '--versioned-dirs', '--locked', str(vendor.resolve())],
        cwd=workspace, env=environment, text=True)
    with config.open('x') as output:
        output.write(text + '\n[net]\noffline = true\n')
    # Prove the original helper can recreate the mirror a second time without
    # losing this constraint; no product packaging helper has been overlaid.
    mirror, _ = package_uu.prepare_workspace(engine, plugin, target)
    package_uu.plugin_sdk.verify_consumer(engine, mirror, target, ['vaapi'] if 'linux' in target else [])


if __name__ == '__main__':
    import argparse
    cli = argparse.ArgumentParser(description='Prepare exact registry inputs for rebuilding the immutable v0.25.1 tag')
    cli.add_argument('--engine', required=True, type=Path)
    cli.add_argument('--vendor', required=True, type=Path)
    cli.add_argument('--target', required=True)
    args = cli.parse_args()
    prepare_immutable_source(args.engine.resolve(), args.vendor, args.target)
