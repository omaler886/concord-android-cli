"""Publish one verified Android pair. Run under a single, non-cancelling writer."""
import hashlib
import io
import json
import os
import re
import stat
import subprocess
import sys
import tempfile
import zipfile
from pathlib import Path


BRANCHES = ("android-cli", "smart")
TAGS = ("android-latest", "smart-latest")
BINS = ("concord-android-arm64", "concord-smart-android-arm64")
ZIPS = tuple(name + ".zip" for name in BINS)
SUMS = "SHA256SUMS"
PREFIX = "android-history-"
BOT = "github-actions[bot]"
KEEP = 5
MAX_FILE = 128 * 1024 * 1024
SHA = r"[0-9a-f]{40}"


def require(ok, message):
    if not ok:
        raise ValueError(message)


def digest(data):
    return hashlib.sha256(data).hexdigest()


def checksums(files):
    return "".join(f"{digest(data)}  {name}\n" for name, data in files.items()).encode()


def members(i):
    common = ("concord", "SOURCE_COMMIT", "LICENSE", "THIRD_PARTY_NOTICES.md", "USAGE.md", "example.yaml", SUMS)
    return common + (("SMART-NOTICES.txt",) if i else ())


def validate(files, i, sha, *, legacy=False):
    require(files["SOURCE_COMMIT"] == (sha + "\n").encode(), "wrong SOURCE_COMMIT")
    expected = checksums({k: v for k, v in files.items() if k != SUMS})
    require(sorted(expected.splitlines()) == sorted(files[SUMS].splitlines()), "bad file list or digest")
    binary = files["concord"]
    require(binary.startswith(b"\x7fELF\x02\x01") and binary[16:20] == b"\x03\x00\xb7\x00"
            and b"/system/bin/linker64\x00" in binary, "not Android AArch64 PIE")
    label = ("Smart-" if i else "CLI-") + sha[:12] + ("" if legacy else "-root")
    require(label.encode() in binary, "wrong binary version or channel")


def package(root, i, sha):
    folder = root / BRANCHES[i]
    require(stat.S_ISDIR(folder.lstat().st_mode) and folder.resolve() == root.resolve() / folder.name,
            "unsafe artifact directory")
    require({p.name for p in folder.iterdir()} == set(members(i)), "unexpected artifact contents")
    files = {}
    total = 0
    for name in members(i):
        path = folder / name
        info = path.lstat()
        total += info.st_size
        require(stat.S_ISREG(info.st_mode) and info.st_nlink == 1 and info.st_size > 0 and total <= MAX_FILE,
                f"unsafe or empty artifact: {name}")
        files[name] = path.read_bytes()
    validate(files, i, sha)
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as archive:
        for name, data in files.items():
            entry = zipfile.ZipInfo(name)
            entry.create_system = 3
            entry.external_attr = (0o100755 if name == "concord" else 0o100644) << 16
            archive.writestr(entry, data, zipfile.ZIP_DEFLATED)
    return buf.getvalue()


def rolling(archives, shas, *, legacy=False):
    result = []
    for i, data in enumerate(archives):
        with zipfile.ZipFile(io.BytesIO(data)) as archive:
            require(sorted(archive.namelist()) == sorted(members(i)), "unexpected ZIP contents")
            require(sum(m.file_size for m in archive.infolist()) <= MAX_FILE, "oversize ZIP contents")
            files = {name: archive.read(name) for name in members(i)}
        validate(files, i, shas[i], legacy=legacy)
        assets = {BINS[i]: files["concord"], ZIPS[i]: data}
        assets[SUMS] = checksums(assets)
        result.append(assets)
    result[0][ZIPS[1]] = archives[1]
    result[0][ZIPS[1] + ".sha256"] = checksums({ZIPS[1]: archives[1]})
    return result


def gh(*args, data=None):
    proc = subprocess.run(["gh", *args], input=data, capture_output=True, timeout=180,
                          env={**os.environ, "GH_HOST": "github.com", "GH_PROMPT_DISABLED": "1"})
    if proc.returncode:
        raise RuntimeError(f"gh {args[0]}: {proc.stderr.decode(errors='replace')[:500]}")
    return proc.stdout


def api(path, method="GET", **payload):
    args = ["api", "repos/" + os.environ["GH_REPO"] + path, "-X", method]
    if payload:
        args.extend(["--input", "-"])
    result = gh(*args, data=json.dumps(payload).encode() if payload else None)
    return json.loads(result) if result else None


def ref(path):
    obj = api("/git/ref/" + path)["object"]
    require(obj["type"] == "commit" and re.fullmatch(SHA, obj["sha"]), "unexpected ref: " + path)
    return obj["sha"]


def check_heads(shas):
    require(tuple(ref("heads/" + b) for b in BRANCHES) == shas, "branch head changed")


def release(tag):
    row = api("/releases/tags/" + tag)
    require(row["tag_name"] == tag and not row["draft"] and not row.get("immutable"),
            "wrong or immutable release: " + tag)
    return row


def assets(row):
    by_name = {a["name"]: a for a in row["assets"]}
    require(len(by_name) == len(row["assets"]), "duplicate asset")
    return by_name


def hashes(row):
    return {name: a.get("digest") if a["state"] == "uploaded" else "incomplete"
            for name, a in assets(row).items()}


def wanted(files):
    return {name: "sha256:" + digest(data) for name, data in files.items()}


def download(row, name):
    asset = assets(row)[name]
    require(0 < asset["size"] <= MAX_FILE, "bad asset size")
    data = gh("release", "download", row["tag_name"], "--pattern", name, "-O", "-")
    require("sha256:" + digest(data) == hashes(row)[name], "corrupt download: " + name)
    return data


def upload(tag, files, *, replace=False):
    if not files:
        return
    with tempfile.TemporaryDirectory() as tmp:
        paths = []
        for name, data in files.items():
            require(name in (*BINS, *ZIPS, SUMS, ZIPS[1] + ".sha256"), "unknown filename")
            path = Path(tmp) / name
            path.write_bytes(data)
            paths.append(str(path))
        gh("release", "upload", tag, *paths, *(["--clobber"] if replace else []))


def history(shas, zip_hashes):
    version = "-".join(sha[:12] for sha in shas)
    manifest = "".join(f"{h}  {name}\n" for h, name in zip(zip_hashes, ZIPS)).encode()
    tag = PREFIX + version + "-" + digest(manifest)[:16]
    title = "Concord Android ARM64 · 历史版本 " + version
    body = (f"普通版 `{shas[0]}` · Smart `{shas[1]}`\n\n"
            f"按需下载 `{ZIPS[0]}` 或 `{ZIPS[1]}`；用 SHA256SUMS 校验，解压后阅读 USAGE.md。\n\n"
            f"<!-- concord-android-history-v1 {zip_hashes[0]} {zip_hashes[1]} -->")
    return tag, title, body, manifest


def owned(row, *, partial=False):
    body = (row.get("body") or "").replace("\r\n", "\n")
    shas = tuple(re.findall(f"`({SHA})`", body))
    sums = re.findall(r"[0-9a-f]{64}", body)
    if len(shas) != 2 or len(sums) != 2:
        return None
    tag, title, notes, manifest = history(shas, sums)
    expected = {k: "sha256:" + v for k, v in zip(ZIPS, sums)} | wanted({SUMS: manifest})
    actual = hashes(row)
    if partial:
        # GitHub may retain a zero-byte starter after a failed upload.
        for item in row["assets"]:
            if item["name"] in expected and item["state"] == "starter" and item["size"] == 0:
                del actual[item["name"]]
    if (row["tag_name"] == tag and row["name"] == title and body == notes and row["prerelease"]
            and not row["draft"] and not row.get("immutable") and row["author"]["login"] == BOT
            and all(a["uploader"]["login"] == BOT for a in row["assets"])
            and (actual == expected or (partial and actual.items() <= expected.items()))):
        return shas
    return None


def histories():
    pages = json.loads(gh("api", "repos/" + os.environ["GH_REPO"] + "/releases?per_page=100",
                          "--paginate", "--slurp"))
    rows = [row for page in pages for row in page if row["tag_name"].startswith(PREFIX)]
    return sorted(rows, key=lambda r: (r.get("published_at") or "", r["id"]), reverse=True)


def backup(shas, pair):
    files = {name: pair[i][name] for i, name in enumerate(ZIPS)}
    tag, name, body, files[SUMS] = history(shas, [digest(data) for data in files.values()])
    if not any(r["tag_name"] == tag for r in histories()):
        # A maintainer can pre-create the exact historical source tag if the release
        # token cannot tag a past commit. Never repoint a pre-existing tag.
        target = {}
        if api("/git/matching-refs/tags/" + tag):
            require(ref("tags/" + tag) == shas[0], "history tag points elsewhere: " + tag)
        else:
            target["target_commitish"] = BRANCHES[0] if ref("heads/" + BRANCHES[0]) == shas[0] else shas[0]
        api("/releases", "POST", tag_name=tag, name=name, body=body,
            prerelease=True, make_latest="false", **target)
    row = release(tag)
    require(owned(row, partial=True) == shas and ref("tags/" + tag) == shas[0],
            "unrecognized history: " + tag)
    pending = {k: v for k, v in files.items() if hashes(row).get(k) == "incomplete"}
    upload(tag, pending, replace=True)
    upload(tag, {k: v for k, v in files.items() if k not in assets(row)})
    require(owned(release(tag)) == shas, "history verification failed: " + tag)
    print("Verified backup:", tag, flush=True)
    return tag


def prune(current):
    valid = [r for r in histories() if owned(r) and ref("tags/" + r["tag_name"]) == owned(r)[0]]
    require(any(r["tag_name"] == current for r in valid), "current backup missing")
    for row in [r for r in valid if r["tag_name"] != current][KEEP - 1:]:
        tag = row["tag_name"]
        fresh = release(tag)
        sha = owned(row)[0]
        require(fresh["id"] == row["id"] and owned(fresh) == owned(row) and ref("tags/" + tag) == sha,
                "history changed; refusing cleanup")
        api(f"/releases/{row['id']}", "DELETE")
        require(ref("tags/" + tag) == sha, "history tag moved; refusing cleanup")
        api("/git/refs/tags/" + tag, "DELETE")
        print("Pruned:", tag)


def previous(rows, old, shas):
    # Only certify a pair as history if both release channels and the mirror agree.
    try:
        pair = rolling([download(rows[i], name) for i, name in enumerate(ZIPS)], old, legacy=True)
        require(all(wanted(pair[i]).items() <= hashes(rows[i]).items() for i in range(2)),
                "rolling files disagree")
    except (KeyError, ValueError, zipfile.BadZipFile) as error:
        # A killed writer may have replaced some files or advanced one of the tags.
        for row in histories():
            prior = owned(row)
            if prior == old or (prior and old != shas and all(old[i] in (prior[i], shas[i]) for i in range(2))):
                require(ref("tags/" + row["tag_name"]) == prior[0], "history tag changed")
                return rolling([download(row, name) for name in ZIPS], prior, legacy=True)
        if old == shas:
            print("Repairing current release without a valid prior pair:", error, file=sys.stderr)
            return None
        raise ValueError("inconsistent old release without verified backup; stopping") from error
    backup(old, pair)
    return pair


def notes(i, shas):
    url = "https://github.com/" + os.environ["GH_REPO"]
    label = "Smart" if i else "Standard"
    sha = shas[i]
    body = ("Android 7.0+ · ARM64 · 独立命令行内核（非 APK）。下载 ZIP 获取 concord、示例、许可和说明。"
            "单文件需要赋予执行权限。\n\n支持 Redirect 和由外部脚本管理路由的 Root TUN（auto-route: false）。"
            "操作前请阅读 USAGE.md，不要覆盖现有内核。\n\n")
    if not i:
        body += (f"普通版下载 `{ZIPS[0]}`；[Smart 渠道]({url}/releases/tag/smart-latest) "
                 f"镜像 `{ZIPS[1]}`（`{shas[1]}`）请使用同名 `.sha256` 校验。\n\n")
    body += f"[Source {sha}]({url}/tree/{sha})"
    run = os.getenv("GITHUB_RUN_ID", "")
    if run.isdecimal():
        body += f" · [Build]({url}/actions/runs/{run})"
    return {"name": "Concord Android ARM64 · " + label, "body": body, "prerelease": bool(i)}


def metadata(row):
    return {"name": row["name"], "body": (row["body"] or "").replace("\r\n", "\n"),
            "prerelease": row["prerelease"]}


def edit(row, fields):
    api(f"/releases/{row['id']}", "PATCH", **fields,
        make_latest="false" if fields["prerelease"] else "true")


def verify_pair(rows, pair, shas, fields):
    for i, tag in enumerate(TAGS):
        row = release(tag)
        require(row["id"] == rows[i]["id"] and wanted(pair[i]).items() <= hashes(row).items()
                and ref("tags/" + tag) == shas[i] and metadata(row) == fields[i],
                "verification failed: " + tag)
    require(api("/releases/latest")["id"] == rows[0]["id"], "wrong stable release")


def rollback(rows, old, prior, pair, shas, fields, touched):
    for i in reversed(touched):
        tag = TAGS[i]
        try:
            current = release(tag)
            require(current["id"] == rows[i]["id"], "release replaced")
            now = ref("tags/" + tag)
            require(now in (old[i], shas[i]), "tag moved externally")
            if prior:
                live, before, after = hashes(current), hashes(rows[i]), wanted(pair[i])
                restore = {k: v for k, v in prior[i].items() if live.get(k) != "sha256:" + digest(v)
                           and live.get(k) in (None, "incomplete", after[k], before.get(k))}
                upload(tag, restore, replace=True)
                require(wanted(prior[i]).items() <= hashes(release(tag)).items(), "restore incomplete")
            if now != old[i]:
                require(ref("tags/" + tag) == shas[i], "tag moved during rollback")
                api("/git/refs/tags/" + tag, "PATCH", sha=old[i], force=True)
            if metadata(current) == fields[i] and metadata(current) != metadata(rows[i]):
                edit(current, metadata(rows[i]))
        except Exception as error:
            print("Recovery required:", tag, error, file=sys.stderr)


def publish(root, shas):
    shas = tuple(shas)
    require(len(shas) == 2 and all(re.fullmatch(SHA, s) for s in shas),
            "usage: python release.py <android-cli-full-sha> <smart-full-sha>")
    require(re.fullmatch(r"[A-Za-z0-9-]+/[A-Za-z0-9_.-]+", os.environ.get("GH_REPO", ""))
            and os.environ.get("GH_TOKEN"), "GH_REPO and GH_TOKEN required")
    pair = rolling([package(root, i, s) for i, s in enumerate(shas)], shas)
    require(api("")["id"] == 1513306894, "unexpected repository")
    check_heads(shas)
    rows = [release(tag) for tag in TAGS]
    require(api("/releases/latest")["id"] == rows[0]["id"] and not rows[0]["prerelease"]
            and rows[1]["prerelease"], "incorrect rolling channels")
    old = tuple(ref("tags/" + t) for t in TAGS)
    fields = [notes(i, shas) for i in range(2)]
    changed = [not wanted(pair[i]).items() <= hashes(row).items() for i, row in enumerate(rows)]
    prior = previous(rows, old, shas) if any(changed) or old != shas else pair
    touched = []
    try:
        # Make the independent Smart channel available before switching its stable mirror.
        for i in (1, 0):
            tag = TAGS[i]
            check_heads(shas)
            current = release(tag)
            require(current["id"] == rows[i]["id"] and metadata(current) == metadata(rows[i])
                    and hashes(current) == hashes(rows[i]) and ref("tags/" + tag) == old[i],
                    "release changed during publication: " + tag)
            touched.append(i)
            if changed[i]:
                actual, expected = hashes(current), wanted(pair[i])
                upload(tag, {n: b for n, b in pair[i].items() if actual.get(n) != expected[n]}, replace=True)
                require(expected.items() <= hashes(release(tag)).items(), "upload verification failed")
            if old[i] != shas[i]:
                require(ref("tags/" + tag) == old[i], "tag moved during upload")
                api("/git/refs/tags/" + tag, "PATCH", sha=shas[i], force=False)
            if metadata(current) != fields[i]:
                edit(current, fields[i])
        verify_pair(rows, pair, shas, fields)
        check_heads(shas)
    except (Exception, KeyboardInterrupt):
        rollback(rows, old, prior, pair, shas, fields, touched)
        raise

    # From here on the rolling pair is committed. A retry only needs to finish archival.
    current = backup(shas, pair)
    verify_pair(rows, pair, shas, fields)
    check_heads(shas)
    prune(current)
    print("Verified rolling pair:", *shas)


if __name__ == "__main__":
    publish(Path.cwd(), tuple(sys.argv[1:]))
