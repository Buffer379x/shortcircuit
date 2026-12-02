"""Fail if a container filesystem holds a setuid or setgid file.

Reads the tar stream of `docker export <container>` from standard input, so the check does not
depend on tools inside the image:

    docker export "$(docker create IMAGE)" | python3 tests/image_privileges.py
"""

import stat
import sys
import tarfile

SET_ID = stat.S_ISUID | stat.S_ISGID


def privileged_files(stream):
    with tarfile.open(fileobj=stream, mode="r|") as archive:
        return sorted(
            member.name for member in archive if member.isfile() and member.mode & SET_ID
        )


def main():
    found = privileged_files(sys.stdin.buffer)
    for name in found:
        print(f"setuid or setgid file: /{name}", file=sys.stderr)
    if found:
        return 1
    print("No setuid or setgid files.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
