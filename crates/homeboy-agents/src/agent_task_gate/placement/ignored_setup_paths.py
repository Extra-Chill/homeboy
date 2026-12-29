# Run from the checkout root while no gate command is running.
import json
import os
import stat
import subprocess
import sys
import tempfile


def ignored_paths():
    entries = subprocess.check_output([
        'git', 'ls-files', '-z', '--others', '--ignored', '--exclude-standard', '--directory',
    ])
    paths = {}
    pending = [path.rstrip(b'/') for path in entries.split(b'\0') if path]
    while pending:
        path = pending.pop()
        info = os.lstat(path)
        metadata = [stat.S_IFMT(info.st_mode), stat.S_IMODE(info.st_mode)]
        if stat.S_ISDIR(info.st_mode):
            # Adding or cleaning up a child changes directory size and mtime.
            with os.scandir(path) as children:
                pending.extend(child.path for child in children)
        else:
            metadata.extend([info.st_size, info.st_mtime_ns])
            if stat.S_ISLNK(info.st_mode):
                metadata.append(os.fsdecode(os.readlink(path)))
        # fsdecode preserves arbitrary path bytes via surrogate escapes, which
        # the manifest's ASCII JSON encoding preserves in turn.
        paths[os.fsdecode(path)] = metadata
    return paths


def read_manifest(manifest, mode):
    fd = os.open(manifest, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, 'r', encoding='ascii') as stream:
        if not stat.S_ISREG(os.fstat(stream.fileno()).st_mode):
            raise ValueError('not a setup path manifest')
        data = json.load(stream)
    if (not isinstance(data, dict) or data.get('mode') != mode
            or not isinstance(data.get('paths'), dict)):
        raise ValueError('invalid setup path manifest')
    for metadata in data['paths'].values():
        if not isinstance(metadata, list) or not metadata or type(metadata[0]) is not int:
            raise ValueError('invalid setup path metadata')
        kind = metadata[0]
        fields = (int, int) if kind == stat.S_IFDIR else (int, int, int, int)
        if kind == stat.S_IFLNK:
            fields += (str,)
        if tuple(map(type, metadata)) != fields:
            raise ValueError('invalid setup path metadata')
    return data['paths']


action, mode, manifest = sys.argv[1:]
if action == 'clean':
    try:
        expected = read_manifest(manifest, mode)
    except (OSError, ValueError):
        print('setup_paths_unavailable')
        sys.exit(0)
    current = ignored_paths()
    if expected.keys() - current.keys():
        print('setup_paths_missing')
        sys.exit(0)
    if any(current[path] != metadata for path, metadata in expected.items()):
        print('setup_paths_changed')
        sys.exit(0)
    # Children sort after their parents. Remove them first, and unlink
    # symlinks themselves rather than touching anything they point to.
    for path in sorted(current.keys() - expected.keys(), reverse=True):
        if current[path][0] == stat.S_IFDIR:
            os.rmdir(path)
        else:
            os.unlink(path)
    print('ready')
else:
    # Publish only a complete manifest. A capture error leaves no reusable manifest.
    paths = ignored_paths() if mode == 'hydrated' else {}
    with tempfile.NamedTemporaryFile(mode='w', encoding='ascii', dir=os.path.dirname(manifest)) as stream:
        json.dump({'mode': mode, 'paths': paths}, stream, separators=(',', ':'))
        stream.flush()
        # Keep the temporary file's own link so it can clean up as usual.
        os.link(stream.name, manifest)
