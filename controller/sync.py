"""Prepare three fast-forwardable heads in a detached product clone; never push.

Requires Python 3.10+ and Git 2.38+. No code from either upstream is run.
Only modify temporary indexes and publish local refs in one transaction.
"""

import os
from pathlib import Path
import re
import subprocess
import sys
from tempfile import TemporaryDirectory


CONCORD = "https://github.com/concord-net/concord"
FLCLASH = "https://github.com/iCyrene093/FlClash-Smart"
NOTICE = "android-cli/SMART-NOTICES.txt"
PATCH = "concord/integration.patch"
MODULE = "crates/group/src/smart/"
BRANCHES = ("main", "android-cli", "smart")
PROTECTED = (".github", ".gitmodules", ".gitattributes", "android-cli")
ROOT = "crates/tun/src/device/android_root.rs"
REQUIRED = {
    ROOT: b"",
    "crates/tun/src/device/mod.rs": b"mod android_root;",
    "crates/engine/src/tun.rs": b"fn check_android_tun(",
    "bins/desktop/src/managed.rs": b"fn dispatch(",
    "android-cli/build.sh": b"",
}


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def git(*args, cwd=None, data=b"", index=None):
    env = dict(os.environ, GIT_TERMINAL_PROMPT="0", GIT_NO_REPLACE_OBJECTS="1")
    if index is not None:
        env["GIT_INDEX_FILE"] = str(index)
    command = ["git", "-c", "credential.helper=", "-c", "http.https://github.com/.extraheader=",
               "-c", "user.name=github-actions[bot]",
               "-c", "user.email=41898282+github-actions[bot]@users.noreply.github.com", *args]
    result = subprocess.run(command, cwd=cwd, input=data, capture_output=True, env=env, timeout=300)
    if result.returncode:
        # Quote untrusted paths and diagnostics, including Actions workflow commands.
        detail = (result.stderr or result.stdout)[:1500].decode("utf-8", "replace")
        raise ValueError(f"git {args[0]} failed ({result.returncode}): {detail!r}")
    return result.stdout


def oid(*args, **kwargs):
    value = git(*args, **kwargs).decode("ascii").strip()
    require(re.fullmatch("[0-9a-f]{40}", value), "expected a full Git object ID")
    return value


def ancestor(base, tip, cwd=None):
    require(oid("merge-base", base, tip, cwd=cwd) == base,
            f"history rewrite or missing ancestry: {base} -> {tip}")


def files(tree, *paths, cwd=None):
    result = {}
    for record in git("ls-tree", "-rz", tree, "--", *paths, cwd=cwd).split(b"\0")[:-1]:
        header, name = record.split(b"\t", 1)
        mode, kind, digest = header.decode("ascii").split()
        require(kind == "blob" and mode in ("100644", "100755"), f"unsafe file {name!r}")
        result[name.decode()] = (mode, digest)
    return result


def tree_of(entries, index):
    git("read-tree", "--empty", index=index)
    rows = "".join(f"100644 {sha}\t{path}\n" for path, sha in sorted(entries.items()))
    git("update-index", "--index-info", index=index, data=rows.encode())
    return oid("write-tree", index=index)


def integration(patch, index):
    # FlClash ships an aggregate Git patch against an older Concord checkout.
    # Rehydrate its exact preimages from full Concord history, not from our adapted port.
    require(patch.startswith(b"diff --git "), "invalid Smart integration patch")
    git("apply", f"--build-fake-ancestor={index}", data=patch, index=index)
    base = files(oid("write-tree", index=index))
    git("apply", "--cached", "--whitespace=nowarn", data=patch, index=index)
    after = files(oid("write-tree", index=index))
    require(all(mode == "100644" for mode, _ in after.values()), "executable in integration patch")
    return base, after


def smart_delta(source, old, new, port, index):
    """Return a sparse 3-way delta, never the entire FlClash patch or app tree."""
    before, after = {}, {}
    inputs = ("concord", "scripts/prepare_concord.sh", "scripts/smart_tables.py")
    a, b = (files(rev, *inputs, cwd=source) for rev in (old, new))
    require(PATCH in a and PATCH in b, "missing Smart integration patch")
    for path in sorted(a.keys() | b.keys()):
        if a.get(path) == b.get(path):
            continue
        require(all(snapshot[path][0] == "100644" for snapshot in (a, b) if path in snapshot),
                f"unexpected Smart mode: {path!r}")
        if path == PATCH:
            start, left = integration(git("cat-file", "blob", a[path][1], cwd=source), index)
            end, right = integration(git("cat-file", "blob", b[path][1], cwd=source), index)
            for name in sorted(start.keys() | end.keys() | left.keys() | right.keys()):
                if (start.get(name), left.get(name)) == (end.get(name), right.get(name)):
                    continue
                require(name in port, f"integration outside reviewed Smart port: {name!r}")
                require(start.get(name) == end.get(name), f"integration base changed: {name!r}")
                require(name in left and name in right, f"integration added/removed path: {name!r}")
                before[name], after[name] = left[name][1], right[name][1]
            continue
        match = re.fullmatch(r"concord/smart/([A-Za-z0-9_]+[.]rs)", path)
        require(match and match[1] != "tables.rs", f"review Smart input change: {path!r}")
        name = MODULE + match[1]
        require(name not in before and name not in after, f"overlapping Smart sources: {name!r}")
        for snapshot, target in ((a, before), (b, after)):
            if path in snapshot:
                data = git("cat-file", "blob", snapshot[path][1], cwd=source)
                require(data and b"\0" not in data, f"invalid Smart source: {path!r}")
                target[name] = oid("hash-object", "-w", "--stdin", data=data)
    if not before and not after:
        return b""
    return git("diff", "--no-ext-diff", "--no-textconv", "--no-renames", "--full-index",
               "--binary", tree_of(before, index), tree_of(after, index), "--")


def pin(notice, label, repo, suffix=""):
    prefix = f"{label}: {repo}/tree/"
    matches = [line for line in notice.splitlines() if line.startswith(label + ":")]
    require(len(matches) == 1, f"expected one {label} notice")
    match = re.fullmatch(re.escape(prefix) + "([0-9a-f]{40})" + re.escape(suffix), matches[0])
    require(match, f"invalid {label} source")
    return match[1]


def check_product(tree, smart):
    required = dict(REQUIRED)
    if smart:
        required.update({NOTICE: b"", MODULE + "learning.rs": b"", MODULE + "tables.rs": b""})
    entries = files(tree, *required, NOTICE)
    require((NOTICE in entries) == smart, "incorrect CLI variant")
    for name, marker in required.items():
        require(name in entries, f"missing {name}")
        data = git("cat-file", "blob", entries[name][1])
        require(data and marker in data, f"lost CLI or Root TUN adaptation: {name}")


def merge(product, main):
    if oid("merge-base", product, main) == main:
        return product
    tree = oid("merge-tree", "--write-tree", product, main)
    return oid("commit-tree", tree, "-p", product, "-p", main,
               "-m", f"build(android): merge Concord {main[:12]}")


def sync(tmp):
    require(git("rev-parse", "--is-shallow-repository").strip() == b"false", "full clone required")
    require(git("rev-parse", "--abbrev-ref", "HEAD").strip() == b"HEAD", "detached HEAD required")
    origin = {name: oid("rev-parse", "--verify", f"refs/remotes/origin/{name}^{{commit}}")
              for name in BRANCHES}
    previous, cli, smart = (origin[name] for name in BRANCHES)
    ancestor(previous, cli)
    ancestor(previous, smart)
    notice = git("cat-file", "blob", f"{smart}:{NOTICE}").decode()
    require(pin(notice, "Concord", CONCORD) == previous, "Concord provenance mismatch")
    old = pin(notice, "Smart implementation and integration", FLCLASH, "/concord")
    git("fetch", "--no-tags", "--no-recurse-submodules", CONCORD + ".git", "refs/heads/main")
    main = oid("rev-parse", "FETCH_HEAD^{commit}")
    ancestor(previous, main)
    protected = git("diff", "--no-ext-diff", "--no-textconv", "--no-renames", "--raw",
                    "-z", "--no-abbrev", previous, main, "--", *PROTECTED)
    if protected:
        reviewer = os.environ.get("CONCORD_UPSTREAM_REVIEWER")
        require(reviewer, "review protected workflow, Git or CLI changes in Concord")
        review = subprocess.run([reviewer, previous, main], input=protected, capture_output=True,
                                timeout=30)
        require(review.returncode == 0 and
                review.stdout == f"approved {previous} {main}\n".encode(),
                "review protected workflow, Git or CLI changes in Concord: unapproved exact delta")
    source = tmp / "flclash.git"
    git("clone", "--bare", "--filter=blob:none", "--single-branch", "--no-tags",
        "--branch", "main", FLCLASH + ".git", str(source))
    new = oid("rev-parse", "refs/heads/main^{commit}", cwd=source)
    ancestor(old, new, cwd=source)
    # The original Android port deliberately excluded FlClash app and transport patches.
    port = set(git("diff", "--no-renames", "--name-only", "-z", cli, smart, "--",
                   "crates", "Cargo.toml", "Cargo.lock", "schema/config-schema.json",
                   "docs/compatibility.md").decode().split("\0"))
    delta = smart_delta(source, old, new, port, tmp / "projection")
    cli = merge(cli, main)
    smart = merge(smart, main)
    if delta or previous != main:
        index = tmp / "product"
        git("read-tree", smart, index=index)
        if delta:
            git("apply", "--cached", "--3way", "--whitespace=nowarn", data=delta, index=index)
            notice = notice.replace(f"{FLCLASH}/tree/{old}/concord", f"{FLCLASH}/tree/{new}/concord")
        notice = notice.replace(f"{CONCORD}/tree/{previous}", f"{CONCORD}/tree/{main}")
        blob = oid("hash-object", "-w", "--stdin", data=notice.encode())
        git("update-index", "--cacheinfo", f"100644,{blob},{NOTICE}", index=index)
        tree = oid("write-tree", index=index)
        smart = oid("commit-tree", tree, "-p", smart,
                    "-m", f"build(android): sync Concord {main[:12]} and Smart {(new if delta else old)[:12]}")
    check_product(cli, False)
    check_product(smart, True)
    result = {"main": main, "android-cli": cli, "smart": smart}
    local = git("for-each-ref", "--format=%(refname)", "refs/heads/").decode().splitlines()
    transaction = []
    for name, sha in result.items():
        ref = f"refs/heads/{name}"
        transaction.append(f"verify refs/remotes/origin/{name} {origin[name]}")
        expected = origin[name] if ref in local else "0" * 40
        transaction.append(f"update {ref} {sha} {expected}")
    git("update-ref", "--no-deref", "--stdin", data=("\n".join(transaction) + "\n").encode())
    for name, sha in result.items():
        print(f"{name}: {origin[name]} -> {sha}")


if __name__ == "__main__":
    try:
        with TemporaryDirectory(prefix="concord-sync-") as directory:
            sync(Path(directory))
    except (OSError, ValueError, subprocess.TimeoutExpired) as exc:
        sys.exit(f"sync stopped: {exc}")
