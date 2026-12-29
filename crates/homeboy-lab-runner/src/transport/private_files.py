import hashlib
import json
import os
import signal
import sys
import tempfile


def interrupted(signum, _frame):
    raise SystemExit(128 + signum)


for sig in (signal.SIGHUP, signal.SIGINT, signal.SIGTERM):
    signal.signal(sig, interrupted)

staged = []
try:
    for dest, digest, size in json.loads(sys.argv[1]):
        parent = os.path.dirname(dest) or "."
        os.makedirs(parent, exist_ok=True)
        with tempfile.NamedTemporaryFile(
            mode="w+b", dir=parent, prefix=".homeboy-", suffix=".tmp", delete=False
        ) as output:
            staged.append((output.name, dest))
            remaining = size
            while remaining:
                chunk = sys.stdin.buffer.read(min(remaining, 65536))
                if not chunk:
                    raise ValueError("private input size mismatch")
                output.write(chunk)
                remaining -= len(chunk)
            output.flush()
            if os.fstat(output.fileno()).st_size != size:
                raise ValueError("private input size mismatch")
            output.seek(0)
            actual = hashlib.sha256()
            for chunk in iter(lambda: output.read(65536), b""):
                actual.update(chunk)
            if actual.hexdigest() != digest:
                raise ValueError("private input digest mismatch")
            os.fchmod(output.fileno(), 0o600)
    if sys.stdin.buffer.read(1):
        raise ValueError("private input size mismatch")
    for temporary, dest in staged:
        os.replace(temporary, dest)
except (OSError, ValueError) as error:
    sys.exit(str(error))
finally:
    for temporary, _ in staged:
        try:
            os.unlink(temporary)
        except FileNotFoundError:
            pass
