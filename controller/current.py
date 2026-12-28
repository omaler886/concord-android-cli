"""Require a complete pair and its verified recovery copy before skipping builds."""
import os
import sys
from pathlib import Path

import release as r


def healthy(shas):
    if tuple(r.ref("tags/" + tag) for tag in r.TAGS) != shas:
        return False
    rows = [r.release(tag) for tag in r.TAGS]
    if r.api("/releases/latest")["id"] != rows[0]["id"]:
        return False
    for i, row in enumerate(rows):
        if row["prerelease"] != bool(i) or shas[i] not in row["body"]:
            return False
        if not all((r.hashes(row).get(k) or "").startswith("sha256:") for k in (r.ZIPS[i], r.BINS[i], r.SUMS)):
            return False
    h = [r.hashes(row) for row in rows]
    if h[0].get(r.ZIPS[1]) != h[1][r.ZIPS[1]]:
        return False
    mirror = (h[1][r.ZIPS[1]][7:] + "  " + r.ZIPS[1] + "\n").encode()
    if h[0].get(r.ZIPS[1] + ".sha256") != "sha256:" + r.digest(mirror):
        return False
    backups = [row for row in r.histories() if r.owned(row)]
    return len(backups) <= r.KEEP and any(
        r.owned(row) == shas and all(r.hashes(row)[name] == h[i][name] for i, name in enumerate(r.ZIPS))
        and r.ref("tags/" + row["tag_name"]) == shas[0] for row in backups
    )


if __name__ == "__main__":
    current = healthy(tuple(sys.argv[1:]))
    with Path(os.environ["GITHUB_OUTPUT"]).open("a") as output:
        print("ready=" + str(current).lower(), file=output)
