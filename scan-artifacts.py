"""Check public release payloads without emitting matching bytes."""

import argparse
import io
import re
import sys
import tarfile
import zipfile
from pathlib import Path
from typing import BinaryIO

RULES = {
    "private key": re.compile(
        rb"-----BEGIN (?:[A-Z0-9]+ )?PRIVATE KEY-----\r?\n[A-Za-z0-9+/=]{40,}"
    ),
    "access key": re.compile(rb"(?<![A-Z0-9])(?:AKIA|ASIA)[A-Z0-9]{16}(?![A-Z0-9])"),
    "service token": re.compile(
        rb"(?<![a-zA-Z0-9_])(?:gh[pousr]_[A-Za-z0-9]{36}|github_pat_[A-Za-z0-9_]{50,}|arch_pat_[A-Za-z0-9_-]{40,})(?![a-zA-Z0-9_])"
    ),
    "signed bearer": re.compile(
        rb"eyJ[A-Za-z0-9_-]{24,}\.eyJ[A-Za-z0-9_-]{40,}\.[A-Za-z0-9_-]{40,}"
    ),
}
LIMIT = 512 * 1024 * 1024


def inspect(stream: BinaryIO, name: str, depth: int = 0) -> set[str]:
    if depth > 4:
        raise ValueError("archive nesting is too deep")
    lower = name.lower()
    if lower.endswith((".zip", ".whl")):
        hits: set[str] = set()
        with zipfile.ZipFile(stream) as archive:
            for member in archive.infolist():
                if not member.is_dir():
                    with archive.open(member) as payload:
                        hits.update(inspect(payload, member.filename, depth + 1))
        return hits
    if lower.endswith((".tar", ".tar.gz", ".tgz", ".crate", ".tar.xz", ".tar.bz2")):
        hits = set()
        with tarfile.open(fileobj=stream, mode="r|*") as archive:
            for member in archive:
                if (
                    member.isfile()
                    and (payload := archive.extractfile(member)) is not None
                ):
                    with payload:
                        hits.update(
                            inspect(
                                io.BytesIO(payload.read(LIMIT + 1)),
                                member.name,
                                depth + 1,
                            )
                        )
        return hits
    contents = stream.read(LIMIT + 1)
    if len(contents) > LIMIT:
        raise ValueError("an artifact member exceeded the scan limit")
    return {kind for kind, expression in RULES.items() if expression.search(contents)}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("paths", type=Path, nargs="+")
    paths = parser.parse_args().paths
    scanned = 0
    failed = False
    for path in paths:
        candidates = sorted(path.rglob("*")) if path.is_dir() else [path]
        for candidate in candidates:
            if candidate.is_symlink() or not candidate.is_file():
                continue
            scanned += 1
            try:
                with candidate.open("rb") as stream:
                    hits = inspect(stream, candidate.name)
            except (OSError, ValueError, tarfile.TarError, zipfile.BadZipFile):
                print(f"Artifact {scanned} could not be inspected.", file=sys.stderr)
                failed = True
                continue
            if hits:
                print(
                    f"Artifact {scanned} contains: {', '.join(sorted(hits))}.",
                    file=sys.stderr,
                )
                failed = True
    if not scanned:
        parser.error("no artifacts found")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
