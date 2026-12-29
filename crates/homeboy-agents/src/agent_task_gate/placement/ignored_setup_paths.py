# Run from the checkout root while no gate command is running. Paths stay
# in filesystem bytes; NUL is the only separator Git guarantees is safe.
import os
import stat
import subprocess
import sys
import tempfile


def ignored_paths():
    entries = subprocess.check_output([
        'git', 'ls-files', '-z', '--others', '--ignored', '--exclude-standard', '--directory',
    ])
    paths = set()
    pending = [path.rstrip(b'/') for path in entries.split(b'\0') if path]
    while pending:
        path = pending.pop()
        if stat.S_ISDIR(os.lstat(path).st_mode):
            paths.add(path + b'/')
            with os.scandir(path) as children:
                pending.extend(child.path for child in children)
        else:
            paths.add(path)
    return paths


action, mode, manifest = sys.argv[1:]
header = mode.encode('ascii') + b'\0'
if action == 'clean':
    try:
        fd = os.open(manifest, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        with os.fdopen(fd, 'rb') as stream:
            if not stat.S_ISREG(os.fstat(stream.fileno()).st_mode):
                raise ValueError('not a setup path list')
            data = stream.read()
        if not data.startswith(header) or not data.endswith(b'\0'):
            raise ValueError('invalid setup path list')
    except (OSError, ValueError):
        print('setup_paths_unavailable')
        sys.exit(0)
    expected = set(data[len(header):].split(b'\0')[:-1])
    current = ignored_paths()
    if not expected <= current:
        print('setup_paths_missing')
        sys.exit(0)
    # Children sort after their parents. Remove them first, and unlink
    # symlinks themselves rather than touching anything they point to.
    for path in sorted(current - expected, reverse=True):
        if path.endswith(b'/'):
            os.rmdir(path[:-1])
        else:
            os.unlink(path)
    print('ready')
else:
    # Publish only a complete list. A capture error leaves no reusable list.
    paths = ignored_paths() if mode == 'hydrated' else ()
    with tempfile.NamedTemporaryFile(dir=os.path.dirname(manifest)) as stream:
        stream.write(header)
        for path in paths:
            stream.write(path + b'\0')
        stream.flush()
        # Keep the temporary file's own link so it can clean up as usual.
        os.link(stream.name, manifest)
