"""Offline integration checks: python -B controller/test_sync.py -v"""

import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


SCRIPT = Path(__file__).resolve().with_name("sync.py")
CONCORD = "https://github.com/concord-net/concord"
SMART = "https://github.com/iCyrene093/FlClash-Smart"
NOTICE = "android-cli/SMART-NOTICES.txt"
MODULE = "crates/group/src/smart/learning.rs"
INPUT = "concord/smart/learning.rs"
PATCH = "concord/integration.patch"
INTEGRATION = "crates/group/src/smart/mod.rs"
ROOT = "crates/tun/src/device/android_root.rs"
LOCAL = "\nline 2\nline 3\nline 4\nline 5\nlocal adaptation\n"
ORIGINAL = LOCAL.replace("local adaptation", "upstream")


def git(repo, *args):
    return subprocess.run(["git", "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                           "-c", "commit.gpgsign=false", "-c", "core.autocrlf=false", *args],
                          cwd=repo, check=True, capture_output=True, timeout=25).stdout.decode().strip()


def write(repo, changes):
    for path, text in changes.items():
        target = repo / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(text.encode())


def commit(repo, changes):
    write(repo, changes)
    git(repo, "add", "--all")
    git(repo, "commit", "-qm", "fixture")
    return git(repo, "rev-parse", "HEAD")


class SyncTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.upstream, self.source, self.product = (self.root / name for name in ("core", "fl", "fork"))
        for repo in (self.upstream, self.source, self.product):
            repo.mkdir()
            git(repo, "init", "-b", "main")
        self.main = commit(self.upstream, {INTEGRATION: "core" + ORIGINAL, "common": "base"})
        self.pin = commit(self.source, {INPUT: "learning" + ORIGINAL, PATCH: self.patch("smart")})
        p = self.product
        git(p, "fetch", str(self.upstream), "main:refs/remotes/origin/main")
        git(p, "checkout", "--detach", self.main)
        self.cli = commit(p, {ROOT: "root", "crates/tun/src/device/mod.rs": "mod android_root;",
                              "crates/engine/src/tun.rs": "fn check_android_tun() {}",
                              "bins/desktop/src/managed.rs": "fn dispatch() {}",
                              "android-cli/build.sh": "exit 1", "common": "adaptation"})
        self.notice = (f"Concord: {CONCORD}/tree/{self.main}\n"
                       f"Smart implementation and integration: {SMART}/tree/{self.pin}/concord\n"
                       "Smart category tables: fixed\nCopyright\n")
        self.smart = commit(p, {NOTICE: self.notice, MODULE: "learning" + LOCAL,
                                INTEGRATION: "smart" + LOCAL,
                                "crates/group/src/smart/tables.rs": "fixed"})
        for name, sha in (("android-cli", self.cli), ("smart", self.smart)):
            git(p, "update-ref", "refs/remotes/origin/" + name, sha)
        git(p, "checkout", "--detach", self.main)

    def patch(self, name):
        write(self.upstream, {INTEGRATION: name + ORIGINAL})
        patch = git(self.upstream, "diff", "--full-index", "--", INTEGRATION) + "\n"
        write(self.upstream, {INTEGRATION: "core" + ORIGINAL})
        return patch

    def run_sync(self, error=None):
        env = dict(os.environ, GIT_ALLOW_PROTOCOL="file", GIT_CONFIG_COUNT="2",
                   GIT_CONFIG_KEY_0=f"url.{self.upstream.as_uri()}.insteadOf",
                   GIT_CONFIG_VALUE_0=CONCORD + ".git",
                   GIT_CONFIG_KEY_1=f"url.{self.source.as_uri()}.insteadOf",
                   GIT_CONFIG_VALUE_1=SMART + ".git")
        p = self.product
        start = git(p, "show-ref")
        head = git(p, "rev-parse", "HEAD")
        result = subprocess.run([sys.executable, "-B", str(SCRIPT)], cwd=p, env=env,
                                capture_output=True, text=True, timeout=60)
        self.assertEqual(head, git(p, "rev-parse", "HEAD"))
        self.assertEqual("", git(p, "status", "--porcelain"))
        if error:
            self.assertNotEqual(0, result.returncode)
            self.assertIn(error, result.stderr)
            self.assertEqual(start, git(p, "show-ref"))
        else:
            self.assertEqual(0, result.returncode, result.stderr)
            return tuple(git(p, "rev-parse", "refs/heads/" + name)
                         for name in ("main", "android-cli", "smart"))

    def test_docs_only_and_repeat(self):
        commit(self.source, {"README.md": "ignored"})
        for _ in range(2):
            self.assertEqual((self.main, self.cli, self.smart), self.run_sync())

    def test_both_and_repeat(self):
        patch = self.patch("new smart")
        latest = commit(self.upstream, {"new": "upstream"})
        pin = commit(self.source, {INPUT: "new learning" + ORIGINAL, PATCH: patch,
                                   "concord/smart/sample.rs": "new", "app": "ignored"})
        main, cli, smart = self.run_sync()
        p = self.product
        self.assertEqual(main, latest)
        for tip, previous in ((cli, self.cli), (smart, self.smart)):
            self.assertEqual(main, git(p, "merge-base", main, tip))
            self.assertEqual(previous, git(p, "merge-base", previous, tip))
            self.assertEqual("root", git(p, "show", tip + ":" + ROOT))
        self.assertEqual("core" + ORIGINAL.rstrip(), git(p, "show", cli + ":" + INTEGRATION))
        self.assertEqual("new smart" + LOCAL.rstrip(), git(p, "show", smart + ":" + INTEGRATION))
        self.assertEqual("new learning" + LOCAL.rstrip(), git(p, "show", smart + ":" + MODULE))
        self.assertEqual("new", git(p, "show", smart + ":crates/group/src/smart/sample.rs"))
        self.assertEqual(self.notice.replace(self.pin, pin).replace(self.main, main).rstrip(),
                         git(p, "show", smart + ":" + NOTICE))
        self.assertNotIn("app", git(p, "ls-tree", "--name-only", smart))
        for branch in ("main", "android-cli", "smart"):
            git(p, "update-ref", "refs/remotes/origin/" + branch, "refs/heads/" + branch)
        self.assertEqual((main, cli, smart), self.run_sync())

    def test_concord_conflict(self):
        commit(self.upstream, {"common": "collision"})
        self.run_sync("merge-tree")

    def test_smart_conflict(self):
        commit(self.upstream, {"new": "not published"})
        commit(self.source, {INPUT: "learning" + ORIGINAL.replace("upstream", "collision")})
        self.run_sync("apply failed")

    def test_workflow_change(self):
        commit(self.upstream, {".github/workflows/other.yml": "blocked"})
        self.run_sync("protected workflow")

    def test_unreviewed_integration(self):
        patch = self.patch("new") + ("diff --git a/.github/workflows/x.yml b/.github/workflows/x.yml\n"
                                     "new file mode 100644\nindex 0000000..587be6b\n"
                                     "--- /dev/null\n+++ b/.github/workflows/x.yml\n@@ -0,0 +1 @@\n+x\n")
        commit(self.source, {PATCH: patch})
        self.run_sync("outside reviewed")

    def test_rewritten_history(self):
        for repo in (self.source, self.upstream):
            with self.subTest(repo=repo):
                previous = git(repo, "rev-parse", "main")
                unrelated = git(repo, "commit-tree", "HEAD^{tree}", "-m", "unrelated")
                git(repo, "update-ref", "refs/heads/main", unrelated)
                self.run_sync("merge-base")
                git(repo, "update-ref", "refs/heads/main", previous)

    def test_stale_local_branch(self):
        git(self.product, "branch", "smart", self.cli)
        self.run_sync("update-ref")

    def test_root_loss(self):
        git(self.product, "update-ref", "refs/remotes/origin/android-cli", self.main)
        self.run_sync("missing " + ROOT)

    def test_invalid_pin(self):
        bad = commit(self.product, {NOTICE: self.notice.replace(self.pin, "HEAD")})
        git(self.product, "update-ref", "refs/remotes/origin/smart", bad)
        self.run_sync("invalid Smart")


if __name__ == "__main__":
    unittest.main()
