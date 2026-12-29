#!/usr/bin/env python3
"""Check the Git index or a single committed snapshot. Never print matched values.

Run at the repository root. Enable with git config --local core.hooksPath .githooks.
Optional private denylist: one literal per line in the untracked Git metadata file
returned by git rev-parse --git-path tidetty-private-patterns.
"""
import argparse
import ipaddress
import re
import subprocess
import sys
from pathlib import Path

NOREPLY = re.compile(rb"[A-Za-z0-9+-]+@users\.noreply\.github\.com", re.I)
PRIVATE_FILE = re.compile(
    rb"(^|/)(\.ssh|passwords-v\d+|[^/]*\.keys-v\d+)(/|$)|"
    rb"(^|/)(\.env(\..*)?|\.netrc|\.git-credentials|authorized_keys|known_hosts"
    rb"|id_(?:ed25519|ecdsa|rsa|dsa)(?:_sk)?|tidetty-private-patterns)$|"
    rb"\.(?:sqlite\d*|db)(?:-wal|-shm|-journal)?$|\.(?:pem|ppk|key|pub|p12|pfx)$", re.I
)
KEY = re.compile(rb"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----|ssh-(?:rsa|ed25519) AAAA[\w+/]{24,}")
TOKEN = re.compile(rb"gh[pousr]_[a-zA-Z0-9]{24,}|github_pat_[\w]{40,}|(?:AKIA|ASIA)[A-Z0-9]{16}")
SECRET = re.compile(
    rb"""(?i)(?:password|passwd|passphrase|secret|api[_-]?key|token)["']?\s*[:=]\s*"""
    rb"""(?:b?["'][^"'\r\n]+["']|[a-z0-9_./+!%-]{6,}[ \t]*$)|"""
    rb"""(?:https?|s?ftp|ssh)://[^:/\s]+:[^/\s]+@|authorization:\s*bearer\s+\S{12,}""",
    re.M,
)
HOME = re.compile(rb"(?:/Users/|/Volumes/|/home/(?!guest\b)|[A-Za-z]:\\Users\\)[\w.\x80-\xff-]+")
EMAIL = re.compile(rb"\b[\w.+-]{1,64}@([A-Za-z0-9.-]+\.[A-Za-z]{2,})\b")
IP = re.compile(rb"(?<![\w.])(?:\d{1,3}\.){3}\d{1,3}(?!\w|\.\d)")
EXAMPLES = (b"example.com", b"example.net", b"example.org", b"example", b"invalid", b"test")


def git(*args):
    return subprocess.check_output(["git", *args], stderr=subprocess.DEVNULL)


def report(label, issue):
    print(f"{label}: {issue}", file=sys.stderr)


def findings(data):
    if b"SQLite format 3\0" in data:
        yield "SQLite 数据"
    if KEY.search(data) or TOKEN.search(data):
        yield "密钥或令牌"
    if HOME.search(data):
        yield "个人目录"
    if b"\0" in data:
        return
    if SECRET.search(data):
        yield "疑似明文凭据"
    for match in EMAIL.finditer(data):
        domain = match[1].lower()
        if not NOREPLY.fullmatch(match[0]) and not any(
            domain == d or domain.endswith(b"." + d) for d in EXAMPLES
        ):
            yield "邮箱或主机地址"
            break
    for addr in IP.findall(data):
        try:
            ip = ipaddress.IPv4Address(addr.decode("ascii"))
        except ipaddress.AddressValueError:
            continue  # e.g. SDK version strings
        if not (ip.is_loopback or ip.is_unspecified or addr.startswith(
            (b"192.0.2.", b"198.51.100.", b"203.0.113.")
        )):
            yield "IPv4 地址"
            break


def snapshot(tree):
    if tree is None:
        identities = [git("var", key).split(b"<")[-1].split(b">")[0]
                      for key in ("GIT_AUTHOR_IDENT", "GIT_COMMITTER_IDENT")]
        index = git("ls-files", "--stage", "--full-name", "-z")
    else:
        oid = git("rev-parse", "--verify", "--end-of-options", tree + "^{}").strip().decode()
        identities = []
        if git("cat-file", "-t", oid).strip() == b"commit":
            identities = git("show", "-s", "--format=%ae%x00%ce", oid).strip().split(b"\0")
        index = git("ls-tree", "-rz", oid)
    return identities, index


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tree", help="Audit one committed snapshot (for example HEAD)")
    parser.add_argument("--message", type=Path, help="Check the proposed commit message and index")
    args = parser.parse_args()
    identities, index = snapshot(args.tree)
    failed = False
    if any(not NOREPLY.fullmatch(email) for email in identities):
        report("Git", "作者和提交者都须使用 GitHub noreply 邮箱")
        failed = True
    local = Path(git("rev-parse", "--git-path", "tidetty-private-patterns").decode().rstrip("\n"))
    words = [s.lower() for s in local.read_bytes().splitlines() if s] if local.exists() else []

    message = args.message.read_bytes() if args.message else b""
    if args.tree:
        oid = git("rev-parse", "--verify", "--end-of-options", args.tree + "^{}").strip().decode()
        if git("cat-file", "-t", oid).strip() == b"commit":
            message = git("show", "-s", "--format=%an%n%cn%n%B", oid)
    if any(findings(message)) or any(w in message.lower() for w in words):
        report("Git", "提交说明或作者包含隐私信息")
        failed = True

    # Read Git objects, never the corresponding working files. This also handles
    # partially staged files, symlinks, unusual filenames, and alternate indexes.
    with subprocess.Popen(["git", "cat-file", "--batch"], stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, stderr=subprocess.DEVNULL) as cat:
        for row in index.split(b"\0"):
            if not row:
                continue
            meta, name = row.split(b"\t", 1)
            mode, middle, last = meta.split()
            if mode == b"160000":  # Submodule reference
                continue
            oid = last if middle == b"blob" else middle
            cat.stdin.write(oid + b"\n")
            cat.stdin.flush()
            actual, kind, size = cat.stdout.readline().split()
            if actual != oid or kind != b"blob":
                raise ValueError
            data = cat.stdout.read(int(size))
            if len(data) != int(size) or cat.stdout.read(1) != b"\n":
                raise ValueError
            if PRIVATE_FILE.search(name) or any(findings(name)) or any(w in name.lower() for w in words):
                report("[路径已隐藏]", "敏感文件名或路径")
                failed = True
            else:
                issues = list(findings(data))
                if words:
                    lower = data.lower()
                    # Short words often match random compressed image data.
                    # Binary assets also require a visual review before release.
                    binary = b"\0" in data
                    if any(w in lower for w in words if not binary or len(w) >= 8):
                        issues.append("本地隐私词")
                if issues:
                    report(repr(name.decode("utf-8", errors="replace")), "、".join(issues))
                    failed = True
    if cat.returncode:
        raise ValueError
    return int(failed)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, subprocess.CalledProcessError, ValueError):
        report("Git", "无法完整检查，已阻止提交")
        sys.exit(2)
