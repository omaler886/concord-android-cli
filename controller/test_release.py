"""Offline simulation of the gh boundary. Never run an artifact or contact GitHub."""
import contextlib
import io
import json
import os
import tempfile
import unittest
import zipfile
from pathlib import Path
from unittest.mock import patch

if __package__:
    from . import release as r
else:
    import release as r


OLD = ("a" * 40, "b" * 40)
NEW = ("c" * 40, "d" * 40)


def build(root, shas):
    for i, sha in enumerate(shas):
        folder = root / r.BRANCHES[i]
        folder.mkdir(exist_ok=True)
        files = {name: b"text" for name in r.members(i) if name != r.SUMS}
        files["SOURCE_COMMIT"] = (sha + "\n").encode()
        files["concord"] = (b"\x7fELF\x02\x01" + bytes(10) + b"\x03\x00\xb7\x00/system/bin/linker64\x00"
                            + (("Smart-" if i else "CLI-") + sha[:12] + "-root").encode())
        files[r.SUMS] = r.checksums(files)
        for name, data in files.items():
            (folder / name).write_bytes(data)
    return r.rolling([r.package(root, i, sha) for i, sha in enumerate(shas)], shas)


class GitHub:
    def __init__(self, pair):
        self.heads = dict(zip(r.BRANCHES, NEW))
        self.tags = dict(zip(r.TAGS, OLD))
        self.rows = {}
        self.files = dict(zip(r.TAGS, pair))
        self.files[r.TAGS[0]]["keep.txt"] = b"unrelated"
        self.writes = []
        self.fault = None
        self.latest = r.TAGS[0]
        for i, tag in enumerate(r.TAGS):
            self.create(tag, "old", "old notes", bool(i))

    def create(self, tag_name, name, body, prerelease, **options):
        number = max([x["id"] for x in self.rows.values()] + [0]) + 1
        self.rows[tag_name] = dict(id=number, tag_name=tag_name, name=name, body=body, draft=False,
                                   prerelease=prerelease, published_at=f"{number:06}", author={"login": r.BOT})
        if options:
            assert options["make_latest"] == "false" and prerelease
            if tag_name in self.tags:
                assert "target_commitish" not in options
            else:
                target = options["target_commitish"]
                assert target != self.heads["android-cli"]
                self.tags[tag_name] = self.heads.get(target, target)
            self.files[tag_name] = {}

    def view(self, tag):
        assets = [dict(name=k, size=len(v), state="uploaded" if v else "starter", digest="sha256:" + r.digest(v),
                       uploader={"login": r.BOT}) for k, v in self.files[tag].items()]
        return dict(self.rows[tag], assets=assets)

    def event(self, operation, tag):
        self.writes.append((operation, tag))
        if self.fault:
            self.fault(operation, tag)

    def gh(self, *args, data=None):
        if args[0] == "release":
            _, command, tag, *paths = args
            if command == "download":
                assert paths[0] == "--pattern" and paths[2:] == ["-O", "-"]
                return self.files[tag][paths[1]]
            assert command == "upload"
            overwrite = paths[-1] == "--clobber"
            assert overwrite or tag not in r.TAGS
            for path in map(Path, paths[:-1] if overwrite else paths):
                if overwrite:
                    assert tag in r.TAGS or self.files[tag][path.name] == b""
                    self.files[tag].pop(path.name, None)
                assert path.name not in self.files[tag]
                self.event("upload", tag)
                self.files[tag][path.name] = path.read_bytes()
            return b""
        assert args[0] == "api" and args[1].startswith("repos/example/repo")
        path = args[1].removeprefix("repos/example/repo")
        if path == "/releases?per_page=100":
            assert args[2:] == ("--paginate", "--slurp")
            return json.dumps([[self.view(t)] for t in self.rows]).encode()
        assert args[2] == "-X"
        result = self.api(path, args[3], json.loads(data) if data else {})
        return json.dumps(result).encode() if result is not None else b""

    def api(self, path, method, payload):
        key = path.split("/")[-1]
        if method == "GET":
            if path == "":
                return {"id": 1513306894}
            if path == "/releases/latest":
                return self.view(self.latest)
            if path.startswith("/releases/tags/"):
                return self.view(key)
            if path.startswith("/git/ref/"):
                refs = self.heads if "/heads/" in path else self.tags
                return {"object": {"type": "commit", "sha": refs[key]}}
            if path.startswith("/git/matching-refs/tags/"):
                return [t for t in self.tags if t.startswith(key)]
        elif method == "POST" and path == "/releases":
            self.event("create", payload["tag_name"])
            return self.create(**payload)
        elif path.startswith("/git/refs/tags/"):
            if method == "PATCH":
                assert key in r.TAGS
                self.tags[key] = payload["sha"]
                self.event("ref", key)
                return
            if method == "DELETE" and key.startswith(r.PREFIX):
                self.event("delete-tag", key)
                del self.tags[key]
                return
        elif path.startswith("/releases/"):
            tag = next(t for t, row in self.rows.items() if row["id"] == int(key))
            if method == "PATCH" and tag in r.TAGS:
                assert payload.pop("make_latest") == ("false" if payload["prerelease"] else "true")
                self.rows[tag].update(payload)
                self.event("edit", tag)
                return
            if method == "DELETE" and tag.startswith(r.PREFIX):
                self.event("delete-release", tag)
                del self.rows[tag], self.files[tag]
                return
        raise AssertionError((method, path))


class Publication(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.hub = GitHub(build(self.root, OLD))
        self.expected = build(self.root, NEW)
        self.enterContext(patch.dict(os.environ, GH_REPO="example/repo", GH_TOKEN="offline", GITHUB_RUN_ID="12"))
        self.enterContext(patch.object(r, "gh", self.hub.gh))
        self.enterContext(contextlib.redirect_stdout(io.StringIO()))

    def publish(self):
        r.publish(self.root, NEW)

    def state(self):
        return [(self.hub.tags[t], self.hub.view(t) | {"assets": r.hashes(self.hub.view(t))}) for t in r.TAGS]

    def test_dual_publish_and_retry(self):
        self.publish()
        self.assertEqual([r.owned(x) for x in r.histories()], [NEW, OLD])
        for i, t in enumerate(r.TAGS):
            self.assertEqual(self.hub.tags[t], NEW[i])
            self.assertIn(NEW[i], self.hub.rows[t]["body"])
            self.assertLessEqual(self.expected[i].items(), self.hub.files[t].items())
            with zipfile.ZipFile(io.BytesIO(self.hub.files[t][r.ZIPS[i]])) as archive:
                self.assertEqual(archive.getinfo("concord").external_attr >> 16, 0o100755)
        self.assertEqual(self.hub.files[r.TAGS[0]]["keep.txt"], b"unrelated")
        self.hub.writes.clear()
        self.publish()
        self.assertFalse(self.hub.writes)

    def test_precreated_history_tag_must_match_the_previous_source(self):
        sums = [r.digest(self.hub.files[tag][r.ZIPS[i]]) for i, tag in enumerate(r.TAGS)]
        tag = r.history(OLD, sums)[0]
        self.hub.tags[tag] = NEW[0]
        with self.assertRaisesRegex(ValueError, "points elsewhere"):
            self.publish()
        self.assertFalse(self.hub.writes)
        self.hub.tags[tag] = OLD[0]
        self.publish()
        self.assertEqual(r.owned(r.release(tag)), OLD)

    def test_bad_inputs_do_not_publish(self):
        for args in [(), ("1", "2"), NEW[::-1]]:
            with self.assertRaises(ValueError):
                r.publish(self.root, args)
        folder = self.root / "smart"
        (folder / r.SUMS).write_bytes(b"0" * 64 + b"  ../../secret\n")
        with self.assertRaises(ValueError):
            self.publish()
        build(self.root, NEW)
        os.link(folder / "concord", self.root / "other")
        with self.assertRaises(ValueError):
            self.publish()
        self.assertFalse(self.hub.writes)

    def test_wrong_stable_or_stale_build(self):
        self.hub.latest = r.TAGS[1]
        with self.assertRaises(ValueError):
            self.publish()
        self.hub.latest = r.TAGS[0]
        self.hub.heads["smart"] = OLD[1]
        with self.assertRaises(ValueError):
            self.publish()
        self.assertFalse(self.hub.writes)

    def test_failure_after_each_write_restores_or_finishes_on_retry(self):
        for event, tag in [("upload", r.TAGS[0]), ("ref", r.TAGS[0]), ("edit", r.TAGS[0]),
                           ("upload", r.TAGS[1]), ("edit", r.TAGS[1])]:
            with self.subTest(event=event, tag=tag):
                def fail(op, target):
                    if (op, target) == (event, tag):
                        self.hub.fault = None
                        raise TimeoutError("simulated disconnect")

                self.hub.fault = fail
                before = self.state()
                with self.assertRaises(TimeoutError):
                    self.publish()
                self.assertEqual(self.state(), before)
        self.publish()
        self.assertEqual([r.owned(x) for x in r.histories()], [NEW, OLD])

    def test_branch_moves_after_smart_update(self):
        before = self.state()

        def move(op, tag):
            if op == "edit" and tag == r.TAGS[1]:
                self.hub.heads["smart"] = "f" * 40

        self.hub.fault = move
        with self.assertRaisesRegex(ValueError, "branch head changed"):
            self.publish()
        self.assertEqual(before, self.state())

    def test_interrupted_backup_and_retry(self):
        def interrupt(op, tag):
            if op == "upload" and tag.startswith(r.PREFIX) and len(self.hub.files[tag]) == 1:
                self.hub.fault = None
                raise PermissionError("asset write denied")

        self.hub.fault = interrupt
        before = self.state()
        with self.assertRaises(PermissionError):
            self.publish()
        self.assertEqual(before, self.state())
        self.hub.files[r.histories()[0]["tag_name"]][r.ZIPS[1]] = b""
        self.publish()
        self.assertEqual([r.owned(x) for x in r.histories()], [NEW, OLD])

    def test_backup_failure_after_commit_does_not_undo_verified_pair(self):
        def fail(op, tag):
            if op == "create" and tag.startswith(r.PREFIX + NEW[0][:12]):
                self.hub.fault = None
                raise TimeoutError("unavailable")

        self.hub.fault = fail
        with self.assertRaises(TimeoutError):
            self.publish()
        self.assertEqual([self.hub.tags[t] for t in r.TAGS], list(NEW))
        self.hub.writes.clear()
        self.publish()
        self.assertFalse(any(t in r.TAGS for _, t in self.hub.writes))
        self.assertEqual([r.owned(x) for x in r.histories()], [NEW, OLD])

    def test_unverified_old_pair_blocks_first_replacement(self):
        self.hub.files[r.TAGS[0]][r.ZIPS[1]] = b"wrong mirror"
        with self.assertRaisesRegex(ValueError, "without verified backup"):
            self.publish()
        self.assertFalse(self.hub.writes)

    def test_repair_same_tags_and_interrupted_pair(self):
        self.publish()
        del self.hub.files[r.TAGS[0]][r.ZIPS[1]]
        self.hub.files[r.TAGS[1]][r.BINS[1]] = b"corrupt"
        self.publish()
        self.assertEqual(self.hub.files[r.TAGS[1]], self.expected[1])
        self.assertEqual(self.hub.files[r.TAGS[0]][r.ZIPS[1]], self.expected[1][r.ZIPS[1]])
        self.hub.tags[r.TAGS[0]] = OLD[0]
        del self.hub.files[r.TAGS[0]][r.SUMS]
        self.publish()
        self.assertEqual(self.hub.tags[r.TAGS[0]], NEW[0])
        self.assertEqual(len(r.histories()), 2)

    def test_only_verified_history_is_pruned(self):
        self.publish()
        first = r.histories()[-1]["tag_name"]
        self.hub.files[first]["user-data"] = b"keep"
        second = r.histories()[0]["tag_name"]
        for n in range(7):
            shas = (str(n) * 40, "e" * 40)
            self.hub.heads.update(zip(r.BRANCHES, shas))
            build(self.root, shas)
            r.publish(self.root, shas)
            self.hub.rows[second]["author"] = {"login": "someone"}
        self.assertEqual([r.owned(x)[0][0] for x in r.histories() if r.owned(x)], list("65432"))
        self.assertIn(first, self.hub.tags)
        self.assertIn(second, self.hub.tags)
        self.assertEqual(self.hub.files[first]["user-data"], b"keep")


if __name__ == "__main__":
    unittest.main()
