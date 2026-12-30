#!/usr/bin/env python3
"""F-H1/F-M10: shellcheck and `bash -n` cannot see a call to a function
that does not exist -- deploy/host/install.sh shipped with a whole
block of helpers deleted (rand_hex, read_env_var, require_root, ...)
and CI stayed green. This check extracts defined functions and
command-position words from each script and fails on any called word
that is neither a defined function, a shell keyword/builtin, nor a
known external command.

Usage: python3 tools/check-shell-functions.py [script ...]
Default: the deploy/install script set.
"""
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_SCRIPTS = [
    "deploy/host/install.sh",
    "deploy/host/xboard-backup.sh",
    "tools/seed-staging/run-seed.sh",
    "tools/check-deploy-consistency.sh",
]

# External commands the deploy scripts legitimately call. Anything
# else in command position must be a function defined in the same
# file. Adding a new external tool to a script means adding it here,
# which is the review point.
EXTERNAL = set("""
apk apt apt-get awk basename base64 bash cat chmod chown cmp cp curl cut date
df dnf du dirname docker find getent git grep gzip head hostname id
install ln ls mkdir mktemp mv node npm od openssl pacman pg_dump
pg_restore pkaction pkill realpath pnpm psql pwd python3 readlink rm rmdir runuser
sed service sh sha256sum sleep sort stat su sudo sync systemctl systemd-analyze
tail tar timeout uname touch tr uniq useradd groupadd wc xargs xxd yum
cargo
""".split())

BUILTINS = set("""
if then else elif fi for while until do done case esac in function
select time coproc return break continue shift local export readonly
declare typeset set unset trap eval exec exit source echo printf test
true false cd pwd umask wait kill read mapfile shopt command type
hash jobs fg bg let getopts ulimit
""".split())

HEREDOC_RE = re.compile(r"<<-?\s*'?([A-Za-z_][A-Za-z0-9_]*)'?")
FUNC_DEF_RE = re.compile(r"^\s*([a-zA-Z_][a-zA-Z0-9_]*)\s*\(\)", re.M)
ASSIGN_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*(\[[^]]*\])?\+?=")
WORD_RE = re.compile(r"^[a-z_][a-z0-9_]*$")


def strip_heredocs(text: str) -> str:
    out_lines = []
    heredoc_end = None
    for line in text.splitlines():
        if heredoc_end is not None:
            if line.strip() == heredoc_end:
                heredoc_end = None
            continue
        out_lines.append(line)
        m = HEREDOC_RE.search(line)
        if m:
            heredoc_end = m.group(1)
    return "\n".join(out_lines)


def strip_quotes_and_comments(text: str) -> str:
    """Remove quoted-string contents and comments, but keep command
    substitutions (also inside double quotes) so calls like
    x="$(rand_hex 8)" are still seen."""
    out = []
    i, n = 0, len(text)
    state = "normal"  # normal | single | double
    subst_depth = []  # states to return to when a $(...) closes
    while i < n:
        c = text[i]
        nxt = text[i + 1] if i + 1 < n else ""
        if state == "single":
            if c == "'":
                state = "normal"
                out.append("''")
            elif c == "\n":
                out.append("\n")
            i += 1
            continue
        if state == "double":
            if c == "$" and nxt == "(":
                subst_depth.append("double")
                state = "normal"
                out.append("$(")
                i += 2
                continue
            if c == '"':
                state = "normal"
                out.append('""')
            elif c == "\n":
                out.append("\n")
            i += 1
            continue
        # normal state
        if c == "'":
            state = "single"
            i += 1
            continue
        if c == '"':
            state = "double"
            i += 1
            continue
        if c == "$" and nxt == "(":
            subst_depth.append("normal")
            out.append("$(")
            i += 2
            continue
        if c == ")" and subst_depth:
            state = subst_depth.pop()
            out.append(")")
            i += 1
            continue
        if c == "#" and (i == 0 or text[i - 1] in " \t\n;|&("):
            while i < n and text[i] != "\n":
                i += 1
            continue
        out.append(c)
        i += 1
    return "".join(out)


def command_words(text: str):
    # Split into simple-command segments.
    text = re.sub(r"(?m)^\s*[A-Za-z0-9_|*./-]+\).*?$", "", text)
    segments = re.split(r"[;|&\n]|\$\(|`", text)
    words = set()
    for seg in segments:
        seg = seg.strip()
        # Drop leading grouping / negation / keywords, repeatedly.
        changed = True
        while changed and seg:
            changed = False
            for kw in ("!", "time", "if", "elif", "while", "until",
                       "then", "do", "else", "{", "}"):
                if seg == kw or seg.startswith(kw + " "):
                    seg = seg[len(kw):].strip()
                    changed = True
            # Leading env assignments: VAR=value cmd ...
            m = ASSIGN_RE.match(seg)
            if m:
                rest = seg[m.end():]
                # Skip the value token (no spaces in our scripts'
                # command-position assignments after quote stripping).
                parts = rest.split(None, 1)
                seg = parts[1].strip() if len(parts) > 1 else ""
                changed = True
        if not seg:
            continue
        first = seg.split(None, 1)[0]
        # Case labels, function definitions, test brackets, paths,
        # variables, flags, redirections: not bare command words.
        if first.endswith(")") or first.endswith(":"):
            continue
        if first in ("[[", "[", "((", "]]", "]];", "esac"):
            continue
        if not WORD_RE.match(first):
            continue
        words.add(first)
    return words


def check(path: Path) -> list[str]:
    text = path.read_text(encoding="utf-8", errors="replace")
    defined = set(FUNC_DEF_RE.findall(text))
    body = strip_quotes_and_comments(strip_heredocs(text))
    problems = []
    for word in sorted(command_words(body)):
        if word in defined or word in BUILTINS or word in EXTERNAL:
            continue
        problems.append(word)
    return problems


def main(argv: list[str]) -> int:
    scripts = argv[1:] or DEFAULT_SCRIPTS
    fail = 0
    for name in scripts:
        path = Path(name)
        if not path.is_absolute():
            path = ROOT / name
        for word in check(path):
            print(f"FAIL: {name} calls undefined function/command: {word}",
                  file=sys.stderr)
            fail = 1
    if not fail:
        print(f"shell function completeness: OK ({len(scripts)} scripts)")
    return fail


if __name__ == "__main__":
    sys.exit(main(sys.argv))
