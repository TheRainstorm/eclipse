"""Verify standalone signal server packages without extracting or executing their contents."""
import hashlib
import json
import re
import tarfile

PAYLOAD = ['eclipse-signal', 'LICENSE', 'LICENSE-MIT', 'LICENSE-APACHE',
           'THIRD-PARTY-NOTICES.txt', 'eclipse-accounts.service', 'eclipse-community-mesh.service',
           'turn-accounts.md', 'community.yaml', 'server.example.yaml']


def verify(path, revision, platform='x86_64', target='x86_64-unknown-linux-gnu'):
    if not re.fullmatch(r'(?:[0-9a-f]{40}|[0-9a-f]{64})', revision):
        raise ValueError('Invalid server source revision')
    root = f'eclipse-signal-linux-{platform}-{revision[:12]}'
    hashes = {}
    manifest = None
    runtime = None
    total = 0
    with tarfile.open(path, 'r|gz') as archive:
        for member in archive:
            prefix, sep, name = member.name.partition('/')
            if (prefix != root or not sep or name in hashes or
                    member.type not in (tarfile.REGTYPE, tarfile.AREGTYPE) or member.sparse is not None):
                raise ValueError('Unexpected server archive entry or root: ' + member.name)
            if name == 'version.json':
                if manifest is not None or member.size > 1024**2:
                    raise ValueError('Duplicate or oversized server manifest')
            elif name not in PAYLOAD:
                if runtime or not re.fullmatch(r'libstd-[A-Za-z0-9]+\.so', name):
                    raise ValueError('Unexpected server payload: ' + name)
                runtime = name
            total += member.size
            if (member.size < 0 or member.size > 128 * 1024**2 or total > 256 * 1024**2 or
                    member.mode & 0o7777 != (0o755 if name == 'eclipse-signal' else 0o644)):
                raise ValueError('Invalid server payload size or permissions: ' + name)
            with archive.extractfile(member) as stream:
                if name == 'version.json':
                    manifest = json.load(stream)
                    if not isinstance(manifest, dict):
                        raise ValueError('Invalid server manifest')
                    continue
                digest = hashlib.sha256()
                if platform == 'x86_64' and name in ('eclipse-signal', runtime):
                    header = stream.read(20)
                    if (len(header) != 20 or header[:7] != b'\x7fELF\x02\x01\x01' or
                            int.from_bytes(header[16:18], 'little') not in (2, 3) or
                            int.from_bytes(header[18:20], 'little') != 62):
                        raise ValueError('Expected an x86-64 ELF server executable and runtime')
                    digest.update(header)
                for chunk in iter(lambda: stream.read(128 * 1024), b''):
                    digest.update(chunk)
                hashes[name] = digest.hexdigest()
    if (not manifest or type(manifest.get('format_version')) is not int or manifest['format_version'] != 1 or manifest.get('source_commit') != revision or
            manifest.get('platform') != platform or manifest.get('target') != target):
        raise ValueError('Server manifest source or target does not match release')
    if not runtime or set(hashes) != set(PAYLOAD) | {runtime} or manifest.get('files') != hashes:
        raise ValueError('Server payload inventory or checksum mismatch')
    return manifest
