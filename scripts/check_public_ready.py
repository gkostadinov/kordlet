#!/usr/bin/env python3
"""Check Git-tracked source without printing secret values or source snippets."""
from pathlib import Path
import re
import subprocess
import sys

PLACEHOLDERS = {"user", "username", "token", "password", "secret"}


def inspect(root: Path):
    found = subprocess.run(["git", "ls-files", "-z"], cwd=root, capture_output=True, check=True).stdout
    paths = [p.decode() for p in found.split(b"\0") if p]
    failures = []
    for name in paths:
        path = Path(name)
        private = path.name.startswith(".env") and path.name != ".env.example"
        private |= path.suffix in {".key", ".sqlite", ".sqlite3", ".bundle", ".tgz", ".log", ".pem", ".p12", ".pfx"}
        private |= any(part in {"node_modules", ".expo", ".playwright-cli", "__pycache__", "keys", "secrets", ".swarmhub"} for part in path.parts)
        if private:
            failures.append((name, "private runtime artifact is tracked"))
            continue
        staged = subprocess.run(["git", "show", ":" + name], cwd=root, capture_output=True, check=False)
        if staged.returncode:
            failures.append((name, "cannot inspect the staged source"))
            continue
        data = staged.stdout
        if b"\x00" in data[:4096]:
            continue
        text = data.decode("utf-8", errors="replace")
        checks = [
            (r"-----BEGIN (?:OPENSSH|RSA|EC|DSA|PRIVATE|ENCRYPTED PRIVATE) KEY-----\s+[A-Za-z0-9+/=\r\n]{80,}", "private key material"),
            (r"\bgh[pousr]_[A-Za-z0-9]{30,}\b", "GitHub credential"),
            (r"\bsk-(?:proj-)?[A-Za-z0-9_-]{40,}\b", "provider credential"),
            # POSIX home directories and Windows ones (also as escaped in source text), whatever the length of the user
            # name. The placeholder names stay allowed; `person` and `owner` join them because existing fixtures spell
            # Windows paths that way.
            (r"(?:/(?:Users|home)/|(?:[A-Za-z]:)?\\{1,2}Users\\{1,2})(?!(?i:your-user|example|user|person|owner)(?:/|\\))[A-Za-z][A-Za-z0-9._-]*(?:/|\\)", "personal machine path"),
        ]
        for pattern, reason in checks:
            if re.search(pattern, text):
                failures.append((name, reason))
        for match in re.finditer(r"(?i)https?://([^\s/@]+):([^\s/@]+)@([A-Za-z0-9.-]+)", text):
            user, secret, host = match.group(1).lower(), match.group(2).lower(), match.group(3).lower()
            # Test fixtures spell the credential as a placeholder, e.g. https://user:token@github.com.
            if user in PLACEHOLDERS and secret in PLACEHOLDERS:
                continue
            if host not in {"example.com", "example.org", "example.net", "localhost"} and not host.endswith((".test", ".invalid", ".example", ".example.com", ".example.org", ".example.net")):
                failures.append((name, "authenticated URL"))
    return paths, failures


def main():
    root = Path(__file__).resolve().parents[1]
    paths, failures = inspect(root)
    for path, reason in failures:
        print(f"FAIL {path}: {reason}")
    if not paths:
        print("FAIL no tracked files; stage the intended public source before checking")
    if failures or not paths:
        return 1
    print(f"Public source check passed for {len(paths)} tracked files. No values were printed.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
