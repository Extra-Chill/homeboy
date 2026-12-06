#!/usr/bin/env python3
import importlib.util
import json
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location("refresh", Path(__file__).with_name("classify-refresh.py"))
refresh = importlib.util.module_from_spec(spec)
spec.loader.exec_module(refresh)


def report(breaking=False, state="updated"):
    return {"breaking": breaking, "edges": [{"package": "example", "from": "1.0.0", "to": "2.0.0", "state": state, "breaking": breaking, "breaking_reasons": ["Major release"]}]}


class RefreshTests(unittest.TestCase):
    def test_routes(self):
        opted = {"release": {"refresh_dependencies": True}}
        self.assertEqual(refresh.classify(report(state="current"), opted), set())
        self.assertEqual(refresh.classify({"breaking": False, "edges": []}, opted), set())
        self.assertEqual(refresh.classify(report(), opted), {"release"})
        self.assertEqual(refresh.classify(report(), {}), {"pr"})
        for verdict in (True, None):
            self.assertEqual(refresh.classify(report(verdict), opted), {"pr"})
        wrapped = {"success": True, "data": report()}
        self.assertEqual(refresh.classify(wrapped, opted), {"release"})
        # Report-level verdict disagreeing with the edges releases nothing.
        self.assertEqual(refresh.classify(report(False) | {"breaking": True}, opted), {"pr"})

    def test_edges_route_independently(self):
        opted = {"release": {"refresh_dependencies": True}}
        for verdict in (True, None):
            mixed = report(False)
            mixed["breaking"] = True
            mixed["edges"].append(dict(report(verdict)["edges"][0], package="breaking"))
            # The non-breaking edge releases; only the breaking edge waits for review.
            self.assertEqual(refresh.classify(mixed, opted), {"release", "pr"})
            # Consumers not opted into automatic releases review everything.
            self.assertEqual(refresh.classify(mixed, {}), {"pr"})

    def test_fail_closed(self):
        for state in ("failed", "unresolvable", "held", "bogus"):
            with self.assertRaises(ValueError):
                refresh.classify(report(state=state), {})
        with self.assertRaises(ValueError):
            refresh.classify({"success": False, "data": report()}, {})
        malformed = report()
        del malformed["edges"][0]["breaking"]
        with self.assertRaises(ValueError):
            refresh.classify(malformed, {})

    def test_cli_and_body(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory)
            (path / "report").write_text(json.dumps(report(True)))
            (path / "config").write_text('{}')
            result = subprocess.run(["python3", str(ROOT / "scripts/deps/classify-refresh.py"), str(path / "report"), str(path / "config"), str(path / "body")], check=True, capture_output=True, text=True)
            self.assertEqual(result.stdout, "release=false\npr=true\n")
            body = (path / "body").read_text()
            for text in ("example", "1.0.0", "2.0.0", "Major release"):
                self.assertIn(text, body)

    def test_dispatch_forwarding(self):
        workflow = (ROOT / ".github/workflows/deps-refresh.yml").read_text()
        release = (ROOT / ".github/workflows/release.yml").read_text()
        for name in ("dispatch-repo", "dispatch-event"):
            block = "\n".join(workflow.split(f"      {name}:\n", 1)[1].splitlines()[:3])
            release_block = "\n".join(release.split(f"      {name}:\n", 1)[1].splitlines()[:3])
            self.assertEqual(block.splitlines()[0], release_block.splitlines()[0])
            self.assertIn("type: string", block)
            self.assertIn("default: ''", block)
        self.assertIn("      dispatch-repo: ${{ inputs.dispatch-repo }}", workflow)
        event_block = release.split("      dispatch-event:\n", 1)[1].split("\n    secrets:", 1)[0]
        event_default = event_block.split("default: '", 1)[1].split("'", 1)[0]
        self.assertIn("      dispatch-event: ${{ inputs.dispatch-event || '" + event_default + "' }}", workflow)
        self.assertIn("inputs.dispatch-repo != '' && inputs.dry-run != true", release)

    def test_workflow_contract(self):
        workflow = (ROOT / ".github/workflows/deps-refresh.yml").read_text()
        for text in ("workflow_call:", "group: release", "cancel-in-progress: false", "startsWith(github.event.head_commit.message, 'release:')", "actions/create-github-app-token@v3", "persist-credentials: false", "steps.app-token.outputs.token || github.token", "homeboy component deps stack refresh --dry-run", "commands: review lint,review test", "uses: Extra-Chill/homeboy-action/.github/workflows/release.yml@v2", "secrets: inherit", "force-with-lease"):
            source = workflow if text != "force-with-lease" else (ROOT / "scripts/deps/upsert-pr.sh").read_text()
            self.assertIn(text, source)
        # Non-breaking edges release first; the PR job rebuilds from the
        # post-release default branch so it carries only the breaking edges.
        self.assertIn("if: needs.refresh.outputs.release == 'true'", workflow)
        pr_job = workflow.split("\n  pr:\n", 1)[1]
        self.assertIn("needs: [refresh, release]", pr_job)
        self.assertIn("needs.refresh.outputs.pr == 'true'", pr_job)
        self.assertIn("always()", pr_job)
        self.assertIn("ref: ${{ github.event.repository.default_branch }}", pr_job)
        for text in ("homeboy component deps stack refresh >", "commands: review lint,review test", "scripts/deps/upsert-pr.sh"):
            self.assertIn(text, pr_job)
            self.assertNotIn(text, workflow.split("\n  release:\n", 1)[0])
        self.assertNotIn("outputs.route", workflow)
        # A ./ path in a called workflow resolves in the caller's repo.
        self.assertNotIn("uses: ./.github/workflows/", workflow)
        release = (ROOT / ".github/workflows/release.yml").read_text()
        start = "      - name: Generate GitHub App token"
        end = "      - uses: actions/checkout@v6"
        self.assertIn(release[release.index(start):release.index(end, release.index(start))], workflow)


if __name__ == "__main__":
    unittest.main()
