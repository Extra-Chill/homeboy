#!/usr/bin/env python3
"""contract-bump.py caps CLI-absorbed breaking commits at minor (#20175)."""

import os
import subprocess
import sys
import tempfile
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "contract-bump.py"

ACTION = """\
name: Homeboy
inputs:
  commands:
    required: false
outputs:
  results:
    value: x
runs:
  using: composite
  steps: []
"""

WORKFLOW = """\
on:
  workflow_call:
    inputs:
      component:
        type: string
        required: false
    secrets:
      token:
        required: false
jobs: {}
"""


def run(cwd: Path, *args: str) -> str:
    env = {
        **os.environ,
        "GIT_AUTHOR_NAME": "t",
        "GIT_AUTHOR_EMAIL": "t@example.com",
        "GIT_COMMITTER_NAME": "t",
        "GIT_COMMITTER_EMAIL": "t@example.com",
    }
    result = subprocess.run(args, cwd=cwd, capture_output=True, text=True, env=env)
    if result.returncode != 0:
        sys.exit(f"FAIL: {' '.join(args)}: {result.stderr}")
    return result.stdout


def write(repo: Path, relative: str, text: str) -> None:
    path = repo / "action" / relative
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)


def commit(repo: Path, message: str) -> None:
    run(repo, "git", "add", "-A")
    run(repo, "git", "commit", "-q", "--allow-empty", "-m", message)


def bump(repo: Path) -> str:
    return run(repo, sys.executable, str(SCRIPT)).strip()


def fresh_repo(root: Path, name: str, tagged: bool = True) -> Path:
    repo = root / name
    repo.mkdir()
    run(repo, "git", "init", "-q")
    write(repo, "action.yml", ACTION)
    write(repo, ".github/workflows/deps-refresh.yml", WORKFLOW + "# homeboy deps\n")
    commit(repo, "feat: initial action")
    if tagged:
        run(repo, "git", "tag", "homeboy-action-v2.28.8")
    return repo


def expect(label: str, actual: str, expected: str) -> None:
    if actual != expected:
        sys.exit(f"FAIL: {label}: expected {expected!r}, got {actual!r}")
    print(f"ok - {label}")


with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)

    # #20052: a CLI rename the action absorbs without changing its interface.
    repo = fresh_repo(root, "absorbed")
    write(repo, ".github/workflows/deps-refresh.yml", WORKFLOW + "# homeboy component deps\n")
    commit(repo, "refactor(cli)!: consolidate Homeboy commands under their owners")
    expect("absorbed CLI break releases as minor", bump(repo), "bump=minor")

    # The release commit's own push reruns the workflow; it must not bump again.
    write(repo, "VERSION", "2.29.0")
    commit(repo, "release(homeboy-action): v2.29.0")
    run(repo, "git", "tag", "homeboy-action-v2.29.0")
    expect("release commit at HEAD does not bump again", bump(repo), "bump=")

    # Adding an optional input keeps the contract.
    write(repo, "action.yml", ACTION.replace("outputs:", "  extra:\n    required: false\noutputs:"))
    commit(repo, "feat!: add optional input")
    expect("optional input addition stays minor", bump(repo), "bump=minor")

    # Breaking commits outside action/ do not count.
    repo = fresh_repo(root, "outside")
    (repo / "src.rs").write_text("x")
    commit(repo, "refactor(cli)!: outside the action")
    write(repo, "README.md", "docs")
    commit(repo, "docs: readme")
    expect("breaking commit outside action/ auto-detects", bump(repo), "bump=")

    # No breaking commits: auto-detect.
    repo = fresh_repo(root, "nonbreaking")
    write(repo, "README.md", "docs")
    commit(repo, "fix: small fix")
    expect("non-breaking range auto-detects", bump(repo), "bump=")

    # Real contract breaks keep requiring an explicit major bump.
    breaks = {
        "removed action input": ("action.yml", ACTION.replace("  commands:\n    required: false\n", "  {}\n")),
        "removed action output": ("action.yml", ACTION.replace("  results:\n    value: x\n", "  {}\n")),
        "newly required workflow input": (
            ".github/workflows/deps-refresh.yml",
            WORKFLOW.replace("type: string\n        required: false", "type: string\n        required: true"),
        ),
        "changed workflow input type": (
            ".github/workflows/deps-refresh.yml",
            WORKFLOW.replace("type: string", "type: boolean"),
        ),
        "newly required secret": (
            ".github/workflows/deps-refresh.yml",
            WORKFLOW.replace("token:\n        required: false", "token:\n        required: true"),
        ),
    }
    for index, (label, (relative, text)) in enumerate(breaks.items()):
        repo = fresh_repo(root, f"break-{index}")
        write(repo, relative, text)
        commit(repo, "refactor!: break the action contract")
        expect(f"{label} auto-detects (major requires flag)", bump(repo), "bump=")

    repo = fresh_repo(root, "removed-workflow")
    (repo / "action/.github/workflows/deps-refresh.yml").unlink()
    commit(repo, "refactor!: drop deps-refresh")
    expect("removed reusable workflow auto-detects", bump(repo), "bump=")

    repo = fresh_repo(root, "untagged", tagged=False)
    commit(repo, "refactor!: no release yet")
    expect("no release tag auto-detects", bump(repo), "bump=")

print("contract-bump: all checks passed")
