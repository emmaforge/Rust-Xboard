#!/usr/bin/env bash
# L44: deploy-surface consistency checks (run in CI and by hand).
#  * frontend package versions == workspace Cargo version
#  * Docker deployment surface stays removed (round-3 P0-5: this
#    fork is host/systemd only; the Docker files must not creep back
#    into the repo or the release bundle)
set -euo pipefail
cd "$(dirname "$0")/.."
fail=0
err() { echo "FAIL: $*" >&2; fail=1; }

cargo_version="$(grep -m1 '^version = ' Cargo.toml | sed -E 's/.*"([^"]+)".*/\1/')"
for pkg in web-admin/package.json web-user/package.json; do
  v="$(grep -m1 '"version"' "$pkg" | sed -E 's/.*"version": *"([^"]+)".*/\1/')"
  [ "$v" = "$cargo_version" ] || err "$pkg version $v != Cargo $cargo_version"
done

# Round-3 P0-5: Docker is not provided or supported. These paths
# were deleted; if any reappears, the docs ("host only") and the
# shipped surface disagree again.
for gone in install.sh .env.example docker-compose.yml Dockerfile .dockerignore \
            .github/workflows/docker.yml deploy/entrypoint.sh \
            deploy/postgres; do
  [ ! -e "$gone" ] || err "$gone exists again (Docker surface removed in round-3 P0-5; host/systemd only)"
done
# Round-4 T1 (F4-01): paths the workflows reference must exist.
# release.yml shellcheck-ed the deleted root install.sh for a whole
# round while this script stayed green. Check (a) shellcheck / bash -n
# script arguments, (b) repo-prefixed paths, (c) `cp <src> staging/...`
# bundle sources. Build outputs (*/dist, target/, staging/, generated
# tarballs/notes) are not repo paths and are excluded.
python3 - <<'PYEOF' || fail=1
import glob, json, os, pathlib, re, shlex, sys
bad = []
REPO_PREFIX = r"(?:deploy|tools|crates|migrations|rules|docs|\.github|web-admin|web-user|web-shared)"
REPO_FILE = r"(?:Cargo\.toml|Cargo\.lock|README\.md|LICENSE|deny\.toml|rust-toolchain\.toml|\.nvmrc|pnpm-lock\.yaml|package\.json)"
PATH_RE = re.compile(r"(?<![.\w/$-])((?:\.\.?/)*(?:" + REPO_PREFIX
                     + r"/[\w./*?-]+|" + REPO_FILE + r"))(?![\w./*?$\[-])")
KEY_RE = re.compile(r"""(?:([\w.-]+)|"([^"]+)"|'([^']+)'):\s*(.*)""")
QUOTED_RE = re.compile(r"""("(?:[^"\\]|\\.)*"|'(?:[^']|'')*')\s*(?:#.*)?$""")
SHELL_BREAK_RE = re.compile(r"""'[^']*'|"(?:[^"\\]|\\.)*"|\\.|([;&|]+)|(?<!\S)(#)""")


def indent(line):
    return len(line) - len(line.lstrip(" "))


def fields(lines):
    """Read direct keys of the block mappings used by the workflows."""
    width = min((indent(s) for s in lines if s.strip() and not s.lstrip().startswith("#")), default=0)
    starts = [(i, m) for i, s in enumerate(lines) if indent(s) == width
              and (m := KEY_RE.fullmatch(s[width:]))]
    children = {}
    for (i, match), (end, _) in zip(starts, starts[1:] + [(len(lines), None)]):
        key = next(key for key in match.groups()[:3] if key is not None)
        body = [s for s in lines[i+1:end] if indent(s) > width or not s.lstrip().startswith("#")]
        children[key] = match[4], body
    return children


def steps(lines):
    width = min((indent(s) for s in lines if s.strip() and not s.lstrip().startswith("#")), default=0)
    starts = [i for i, s in enumerate(lines) if indent(s) == width and re.match(r"-(?:\s|$)", s[width:])]
    for i, end in zip(starts, starts[1:] + [len(lines)]):
        # Re-indent the first field as if it started on the next line.
        first = " " * (width + 1) + lines[i][width + 1:]
        yield fields([first, *lines[i+1:end]])


ABSENT = ("", [])


def scalar(value):
    value = value.strip()
    if m := QUOTED_RE.fullmatch(value):
        quoted = m[1]
        if quoted.startswith("'"):
            return quoted[1:-1].replace("''", "'")
        try:
            return json.loads(quoted)
        except ValueError:
            return value
    return re.split(r"\s+#", value, maxsplit=1)[0].rstrip()


def default_dir(mapping, fallback):
    run = fields(fields(mapping.get("defaults", ABSENT)[1]).get("run", ABSENT)[1])
    return scalar(run["working-directory"][0]) if "working-directory" in run else fallback


def block_lines(raw, lines):
    header = scalar(raw)
    if not re.fullmatch(r"[|>][+-]?[1-9]?[+-]?", header):
        return [scalar(raw)] if header else []
    width = min((indent(s) for s in lines if s.strip()), default=0)
    body = [s[width:] for s in lines]
    if header.startswith("|"):
        return body
    # Adjacent nonblank lines with the base indentation are folded in YAML.
    folded = []
    for line in body:
        if folded and folded[-1] and line and not line.startswith(" ") and not folded[-1].startswith(" "):
            folded[-1] += " " + line
        else:
            folded.append(line)
    return folded


def logical_lines(lines):
    prefix = ""
    for line in lines:
        if line.endswith("\\") and not line.lstrip().startswith("#"):
            prefix += line[:-1]
        else:
            yield prefix + line
            prefix = ""


def commands(line):
    """Split simple commands at unquoted shell control operators and comments."""
    start = 0
    for match in SHELL_BREAK_RE.finditer(line):
        if match[1] or match[2]:
            yield line[start:match.start()]
            start = match.end()
            if match[2]:
                return
    yield line[start:]


def path_parts(path):
    return tuple(p for p in pathlib.PurePosixPath(path).parts if p != "..")


def generated(path):
    parts = path_parts(path)
    return bool(parts and ("dist" in parts or parts[0] in
                          {"target", "staging", "release-out", "dist-release", "frontend-dist",
                           "frontend-dist.tar.gz"}))


def check_path(wf, wd, path, kind="referenced path"):
    if not path or path.startswith(("/", "~", "-")) or any(c in path for c in "${}\x60") or generated(path):
        return
    # A prior step creates build/artifact directories on the runner. Resolve
    # a parent-relative repo input even when that working directory is absent.
    target = pathlib.Path(wd, path)
    pattern = str(pathlib.Path(glob.escape(wd), path))
    if generated(wd) and not pathlib.Path(wd).is_dir():
        target, pattern = pathlib.Path(os.path.normpath(target)), os.path.normpath(pattern)
    wildcard = glob.has_magic(path)
    if not (glob.glob(pattern) if wildcard else target.exists()):
        why = "matches nothing" if wildcard else "does not exist"
        bad.append(f"{wf}: working-directory={wd}: {kind} {path} {why}")


def check_command(wf, wd, command):
    # These commands also take literal paths without known repo prefixes.
    simple = re.sub(r"^(?:\s*(?:\(|\{|!|if\b|then\b|do\b)\s+)+", "", command).lstrip()
    if re.match(r"(?:shellcheck\s|bash\s+-n(?:\s|$)|cp\s)", simple):
        try:
            args = shlex.split(simple)
        except ValueError:
            args = []
        if args and args[0] == "cp":
            args = [arg for arg in args[1:] if not arg.startswith("-")]
            if args and path_parts(args[-1])[:1] == ("staging",):
                for src in args[:-1]:
                    check_path(wf, wd, src, "bundle cp source")
                return
        elif args:
            for arg in args[1:]:
                if arg.endswith(".sh"):
                    check_path(wf, wd, arg, "shellcheck/bash -n path")
            return
    for match in PATH_RE.finditer(command):
        check_path(wf, wd, match[1].rstrip("."))


def check_run(wf, wd, script):
    # Expressions and absolute runner directories cannot be resolved in a checkout.
    if any(c in wd for c in "${}\x60") or wd.startswith(("/", "~")):
        return
    for line in logical_lines(script):
        for command in commands(line):
            check_command(wf, wd or ".", command)


def check_action(wf, mapping):
    action = scalar(mapping.get("uses", ABSENT)[0])
    if action.startswith("./"):
        check_path(wf, ".", action, "local action or workflow")
    for value in fields(mapping.get("with", ABSENT)[1]).values():
        for line in block_lines(*value):
            if not line.lstrip().startswith("#"):
                for match in PATH_RE.finditer(line):
                    check_path(wf, ".", match[1].rstrip("."))


for wf in sorted(list(pathlib.Path(".github/workflows").glob("*.yml"))
                 + list(pathlib.Path(".github/workflows").glob("*.yaml"))):  # F12-P2-1: .yaml must not escape
    workflow = fields(wf.read_text(encoding="utf-8").splitlines())
    workflow_dir = default_dir(workflow, ".")
    for _, job_body in fields(workflow.get("jobs", ABSENT)[1]).values():
        job = fields(job_body)
        job_dir = default_dir(job, workflow_dir)
        check_action(wf, job)
        for step in steps(job.get("steps", ABSENT)[1]):
            check_action(wf, step)
            if "run" in step:
                wd = scalar(step["working-directory"][0]) if "working-directory" in step else job_dir
                check_run(wf, wd, block_lines(*step["run"]))
# Round-7 F7-P1-3: deployment completeness gate. A bundle/source
# missing the migrate unit used to pass CI and brick the install
# (xboard-api Requires it). Assert every deploy/host file install.sh
# references, the bundle-required set, and marker-path consistency.
required = [
    "deploy/host/install.sh", "deploy/host/xboard-api.service",
    "deploy/host/xboard-migrate.service", "deploy/host/xboard-backup.sh",
    "deploy/host/xboard-backup.service", "deploy/host/xboard-backup.timer",
    "deploy/host/xboard-backup-failure.service",
    "deploy/host/polkit-49-xboard-api-restart.rules",
    "deploy/host/env.example", "deploy/host/Caddyfile",
    "deploy/host/nginx.conf", "docs/migration-operations.md",
    # Round-8 F8-P2-3: bundle/docs completeness additions.
    "deploy/host/NOTES-postgres-redis.md", "docs/host-deployment.md",
    "docs/self-update.md", "deploy/host/logrotate-xboard",
    # Round-9 F9-P2-1: gate inputs themselves are required.
    "deny.toml", ".cargo/audit.toml", ".github/dependabot.yml",
    "tools/check-deploy-consistency.sh", "openapi.json",
    # Round-10 F10-P2-4: generated schemas are required, not
    # checked only when present.
    "web-shared/schema.d.ts", "web-admin/src/api/schema.d.ts", "web-user/src/api/schema.d.ts",
]
for path in required:
    pp = pathlib.Path(path)
    # Round-11 F11-P2-6: existence is not enough -- an emptied
    # backup script / unit / schema passes -e and bricks later.
    if not pp.is_file() or pp.is_symlink() or pp.stat().st_size == 0:
        bad.append(f"deploy completeness: required file {path} missing/empty/not-regular")
# Content markers for the files whose emptiness is silent.
# Round-12 F12-P2-1: content markers for every required file
# whose garbage form is silent (timer without OnCalendar, unit
# without ExecStart, env/nginx/Caddy/logrotate/docs shells).
# Round-13 F13-P2-2: markers anchored to non-comment directive
# lines (a comment-only "# OnCalendar" used to pass). logrotate
# is a commented example by design, so its marker stays a
# substring (recorded residual).
for path, marker_re in (("deploy/host/xboard-backup.sh", r"(?m)^[^#\n]*\bpg_dump\b"),
                     ("deploy/host/xboard-migrate.service", r"(?m)^ExecStart="),
                     ("deploy/host/xboard-api.service", r"(?m)^ExecStart="),
                     ("deploy/host/xboard-backup.service", r"(?m)^ExecStart="),
                     ("deploy/host/xboard-backup.timer", r"(?m)^OnCalendar="),
                     ("deploy/host/xboard-backup-failure.service", r"(?m)^ExecStart="),
                     ("deploy/host/env.example", r"(?m)^DATABASE_URL="),
                     ("deploy/host/nginx.conf", r"(?m)^\s*proxy_pass\b"),
                     ("deploy/host/Caddyfile", r"(?m)^\s*reverse_proxy\b"),
                     ("deploy/host/logrotate-xboard", r"rotate"),
                     ("deploy/host/polkit-49-xboard-api-restart.rules",
                      r"(?m)^\s*polkit\.addRule\b")):
    pp = pathlib.Path(path)
    if pp.is_file() and not re.search(marker_re, pp.read_text(errors="replace")):
        bad.append(f"deploy completeness: {path} lacks marker {marker_re!r}")
for path in ("docs/migration-operations.md", "docs/host-deployment.md",
             "docs/self-update.md", "deploy/host/NOTES-postgres-redis.md"):
    pp = pathlib.Path(path)
    if pp.is_file() and pp.stat().st_size < 1024:
        bad.append(f"deploy completeness: {path} suspiciously small ({pp.stat().st_size} bytes)")
install_sh = pathlib.Path("deploy/host/install.sh").read_text()
for m in sorted(set(re.findall(r"deploy/host/[A-Za-z0-9_.-]+", install_sh))):
    if not pathlib.Path(m).exists():
        bad.append(f"deploy completeness: install.sh references missing {m}")
for unit in ("xboard-backup.service", "xboard-backup.timer", "xboard-backup-failure.service"):
    if unit not in install_sh:
        bad.append(f"deploy completeness: install.sh no longer installs {unit}")
marker = "data/migrate-allow-unknown.env"
# Round-8 F8-P2-3: comment-stripped checks -- a comment mentioning
# the marker must not satisfy the gate after the code is deleted.
def code_text(path):
    # Round-9 F9-P2-1: strip trailing comments too (a verb/marker
    # mentioned in a line-end comment must not satisfy the gate).
    # Round-10 F10-P2-4: strip /* */ block comments first.
    raw = pathlib.Path(path).read_text()
    raw = re.sub(r"/\*.*?\*/", "", raw, flags=re.S)
    lines = []
    for line in raw.splitlines():
        stripped = line.strip()
        if stripped.startswith(("#", "//")):
            continue
        # Trailing // comment outside quotes (polkit JS / Rust).
        in_str = False
        cut = len(line)
        i = 0
        while i < len(line) - 1:
            if line[i] == '"' and (i == 0 or line[i - 1] != "\\"):
                in_str = not in_str
            elif not in_str and line[i:i + 2] == "//":
                cut = i
                break
            elif not in_str and line[i] == "#" and (i == 0 or line[i - 1] in " \t"):
                cut = i
                break
            i += 1
        lines.append(line[:cut])
    return "\n".join(lines)
# Round-14 F14-P2-9: marker gate checks the REAL string
# values anchored to the full path (see _marker_ok below);
# any-shape joins, echo'd fakes and #[cfg(any())] dead items
# no longer pass.
def _strip_dead_items_round16(text):
    # F16-P2-9 (`round16_check_deploy_callers`): cfg(any()) is
    # not the only dead form -- cfg(feature = "never..."),
    # cfg_attr(... ignore) and #[ignore] items are stripped
    # before caller assertions, so dead code cannot satisfy
    # the gate. (if false / early-return bodies are caught by
    # the caller checks below requiring real call sites in
    # production functions, not mere definitions.)
    text = _strip_cfg_any_items(text)
    for pat in (r'#\[cfg\(feature\s*=\s*"never[^"]*"\)\]',
                r'#\[cfg_attr\([^\]]*ignore[^\]]*\)\]',
                r'#\[ignore(?:\([^\]]*\))?\]'):
        while True:
            m = re.search(pat, text)
            if not m:
                break
            brace = text.find("{", m.end())
            semi = text.find(";", m.end())
            if brace < 0 or (0 <= semi < brace):
                end = semi + 1 if semi >= 0 else len(text)
                text = text[:m.start()] + text[end:]
                continue
            depth, i, in_str = 0, brace, False
            while i < len(text):
                c = text[i]
                if in_str:
                    if c == "\\":
                        i += 1
                    elif c == '"':
                        in_str = False
                elif c == '"':
                    in_str = True
                elif c == "{":
                    depth += 1
                elif c == "}":
                    depth -= 1
                    if depth == 0:
                        i += 1
                        break
                i += 1
            text = text[:m.start()] + text[i:]
    return text

def _strip_cfg_any_items(text):
    # Round-14 F14-P2-9: remove whole #[cfg(any())] items
    # (balanced braces), however far the join sits inside --
    # the old 300-char lookback let a long dead function pass.
    while True:
        idx = text.find("#[cfg(any())]")
        if idx < 0:
            return text
        brace = text.find("{", idx)
        semi = text.find(";", idx)
        if brace < 0 or (0 <= semi < brace):
            # Item without a body (use/const ending in ;).
            end = semi + 1 if semi >= 0 else len(text)
            text = text[:idx] + text[end:]
            continue
        depth, i, in_str = 0, brace, False
        while i < len(text):
            c = text[i]
            if in_str:
                if c == "\\":
                    i += 1
                elif c == '"':
                    in_str = False
            elif c == '"':
                in_str = True
            elif c == "{":
                depth += 1
            elif c == "}":
                depth -= 1
                if depth == 0:
                    i += 1
                    break
            i += 1
        text = text[:idx] + text[i:]


def _balanced_span_round17(text, brace):
    """(start, end) of the balanced {...} at brace, string-aware."""
    depth, i, in_str = 0, brace, False
    while i < len(text):
        c = text[i]
        if in_str:
            if c == "\\":
                i += 1
            elif c == '"':
                in_str = False
        elif c == '"':
            in_str = True
        elif c == "{":
            depth += 1
        elif c == "}":
            depth -= 1
            if depth == 0:
                return brace, i + 1
        i += 1
    return brace, len(text)

def _strip_strings_round18(text):
    # Round-18 F18-P2-3: a name mentioned only inside a string
    # literal is not a reference. Blank string contents
    # (keeping quotes/length) before counting refs/calls.
    out, i, in_str = [], 0, False
    while i < len(text):
        c = text[i]
        if in_str:
            if c == "\\" and i + 1 < len(text):
                out.append("  "); i += 2; continue
            if c == '"':
                in_str = False; out.append(c); i += 1; continue
            out.append("\n" if c == "\n" else " "); i += 1; continue
        if c == '"':
            in_str = True
        out.append(c); i += 1
    return "".join(out)

def _strip_dead_code_round17(text):
    # F17-P2-8 (`round17_check_deploy_dead`): `if false {}` /
    # `while false {}` bodies and code after an unconditional
    # `return ...;` in the same block are dead -- a call or a
    # marker join sitting there must not satisfy the gate.
    for pat in (r"\bif\s+false\s*\{", r"\bwhile\s+false\s*\{"):
        while True:
            m = re.search(pat, text)
            if not m:
                break
            _a, end = _balanced_span_round17(text, m.end() - 1)
            text = text[:m.start()] + text[end:]
    # After-return: scan with brace depth; on `return...;` at
    # depth d, drop everything until depth would fall below d
    # (the closing brace of the enclosing block stays).
    out, i, depth, in_str = [], 0, 0, False
    while i < len(text):
        c = text[i]
        if in_str:
            out.append(c)
            if c == "\\" and i + 1 < len(text):
                out.append(text[i + 1]); i += 2; continue
            if c == '"':
                in_str = False
            i += 1; continue
        if c == '"':
            in_str = True; out.append(c); i += 1; continue
        if c == "{":
            depth += 1; out.append(c); i += 1; continue
        if c == "}":
            depth -= 1; out.append(c); i += 1; continue
        # Round-18 F18-P2-3: diverging forms beyond plain
        # return -- panic!/unreachable!/todo!/unimplemented!
        # and `if true { return ...; }` (the caller after it
        # is unreachable even though the return sits one
        # brace deeper).
        _diverge_end = None
        # Only statement position counts: panic!/return inside
        # a closure or argument (prev token |, (, =, ,, =>) is
        # conditional, and a ";" inside a string literal is
        # not a statement end. (Candidate check first: this
        # scan is per-character over whole files.)
        _candidate = depth > 0 and (
            text.startswith(("return", "panic!", "unreachable!",
                             "todo!", "unimplemented!", "if"), i))
        _stmt_pos = False
        if _candidate:
            _j = i - 1
            while _j >= 0 and text[_j] in " \t\r\n":
                _j -= 1
            _stmt_pos = _j < 0 or text[_j] in ";{}"
        if depth > 0 and _stmt_pos:
            for _kw in ("panic!", "unreachable!", "todo!", "unimplemented!"):
                if text.startswith(_kw, i) and not (
                        i > 0 and (text[i - 1].isalnum() or text[i - 1] == "_")):
                    _semi, _s2, _j = -1, False, i
                    while _j < len(text):
                        _cj = text[_j]
                        if _s2:
                            if _cj == "\\":
                                _j += 1
                            elif _cj == '"':
                                _s2 = False
                        elif _cj == '"':
                            _s2 = True
                        elif _cj == ";":
                            _semi = _j
                            break
                        _j += 1
                    if _semi > 0:
                        _diverge_end = _semi + 1
                    break
            if _diverge_end is None:
                _m = re.match(r"if\s+true\s*\{", text[i:])
                if _m:
                    _a, _end = _balanced_span_round17(text, i + _m.end() - 1)
                    _inner = text[i + _m.end():_end - 1]
                    if re.search(r"\b(return|panic!|unreachable!)\b", _inner):
                        _diverge_end = _end
        if _diverge_end is not None:
            out.append(text[i:_diverge_end])
            j, d, s2 = _diverge_end, depth, False
            while j < len(text):
                cj = text[j]
                if s2:
                    if cj == "\\":
                        j += 1
                    elif cj == '"':
                        s2 = False
                elif cj == '"':
                    s2 = True
                elif cj == "{":
                    d += 1
                elif cj == "}":
                    if d == depth:
                        break
                    d -= 1
                j += 1
            i = j
            continue
        if (depth > 0 and _stmt_pos and text.startswith("return", i)
                and not (text[i + 6:i + 7].isalnum() or text[i + 6:i + 7] == "_")
                and not (i > 0 and (text[i - 1].isalnum() or text[i - 1] == "_"))):
            semi, brace, _s2, _j = -1, -1, False, i
            while _j < len(text):
                _cj = text[_j]
                if _s2:
                    if _cj == "\\":
                        _j += 1
                    elif _cj == '"':
                        _s2 = False
                elif _cj == '"':
                    _s2 = True
                elif _cj == ";" and semi < 0:
                    semi = _j
                    break
                elif _cj == "{" and brace < 0:
                    brace = _j
                _j += 1
            if semi > 0 and (brace < 0 or semi < brace):
                out.append(text[i:semi + 1])
                j, d, s2 = semi + 1, depth, False
                while j < len(text):
                    cj = text[j]
                    if s2:
                        if cj == "\\":
                            j += 1
                        elif cj == '"':
                            s2 = False
                    elif cj == '"':
                        s2 = True
                    elif cj == "{":
                        d += 1
                    elif cj == "}":
                        if d == depth:
                            break
                        d -= 1
                    j += 1
                i = j
                continue
        out.append(c); i += 1
    return "".join(out)

def _strip_uncalled_closures_round19(text):
    # Round-19 F19-P2-3 (`round19_check_deploy_closure`): a
    # reference inside an UNCALLED closure
    # (`let _f = || { marker(); };`) is not a caller. Strip
    # closure bodies bound to a variable that is never
    # invoked in the remaining text. Closures passed inline
    # (map/filter/...) stay -- they run.
    pos = 0
    while True:
        m = re.search(r"\blet\s+(?:mut\s+)?(_\w*|[A-Za-z_]\w*)\s*(?::[^=;]+)?=\s*(?:move\s+)?\|[^|]*\|", text[pos:])
        if not m:
            return text
        m_start, m_end = pos + m.start(), pos + m.end()
        name = m.group(1)
        rest = text[m_end:]
        if name != "_" and re.search(r"\b" + re.escape(name) + r"\s*\(", rest):
            # Called somewhere: keep it, keep scanning after.
            pos = m_end
            continue
        brace = text.find("{", m_end)
        semi = text.find(";", m_end)
        if brace >= 0 and (semi < 0 or brace < semi):
            _a, end = _balanced_span_round17(text, brace)
        elif semi >= 0:
            end = semi + 1
        else:
            return text
        text = text[:m_start] + text[end:]
        pos = m_start

def _strip_uncalled_fns_round17(text, keep, external_refs=frozenset()):
    # F17-P2-8: a private fn nobody calls cannot lend its body
    # calls to the gate.
    # Round-18 F18-P2-3: `pub` alone is NOT a root -- in a bin
    # crate a pub fn nobody calls is still dead; a pub fn is
    # a root only when another file references it
    # (external_refs). String-literal mentions do not count.
    # Reachability graph instead of iterative rescans (the
    # iterative form was O(fns x filesize) and a brace-count
    # span gone wrong -- char literals like '{' in a JS
    # parser -- could swallow half the file): a span that
    # contains another top-level fn is truncated at that fn.
    fns = []  # (name, is_pub, start, end, body_names)
    for m in re.finditer(
            r"(?m)^([ \t]*)(pub(?:\([^)]*\))?\s+)?(?:(?:const|async|unsafe)\s+)*fn\s+(\w+)\s*(?:<[^>]*>)?\s*\(",
            text):
        brace = text.find("{", m.end())
        semi = text.find(";", m.end())
        if brace < 0 or (0 <= semi < brace):
            continue
        _a, end = _balanced_span_round17(text, brace)
        nxt = re.search(
            r"(?m)^(?:pub(?:\([^)]*\))?\s+)?(?:(?:const|async|unsafe)\s+)*fn\s+\w+\s*(?:<[^>]*>)?\s*\(",
            text[m.end():end])
        if nxt:
            end = m.end() + nxt.start()
        body = _strip_strings_round18(
            _strip_uncalled_closures_round19(text[brace:end]))
        fns.append((m.group(3), bool(m.group(2)), m.start(), end,
                    set(re.findall(r"\b([A-Za-z_]\w*)\b", body))))
    if not fns:
        return text
    # Names referenced outside every fn body are roots too
    # (const/static initializers, impl blocks are fn bodies
    # here only when indented fn matches above).
    outside = list(text)
    for _name, _pub, start, end, _refs in fns:
        for i in range(start, min(end, len(outside))):
            if outside[i] != "\n":
                outside[i] = " "
    outside_names = set(re.findall(
        r"\b([A-Za-z_]\w*)\b", _strip_strings_round18("".join(outside))))
    by_name = {}
    for idx, (name, _pub, _s, _e, _r) in enumerate(fns):
        by_name.setdefault(name, []).append(idx)
    live = set()
    stack = []
    for idx, (name, is_pub, _s, _e, _r) in enumerate(fns):
        if name == "main" or name in keep or name in outside_names \
                or (is_pub and name in external_refs):
            stack.append(idx)
    while stack:
        idx = stack.pop()
        if idx in live:
            continue
        live.add(idx)
        for ref in fns[idx][4]:
            for target in by_name.get(ref, ()):
                if target not in live:
                    stack.append(target)
    out, last = [], 0
    for idx, (_name, _pub, start, end, _r) in enumerate(fns):
        if idx in live:
            continue
        if start < last:
            continue
        out.append(text[last:start])
        last = end
    out.append(text[last:])
    return "".join(out)

def _marker_ok(path):
    # Round-14 F14-P2-9: check the REAL string values anchored
    # to the full marker path, not any .join("").join("") shape.
    raw = code_text(path)
    if path.endswith(".service"):
        section = None
        for line in raw.splitlines():
            s = line.strip()
            if s.startswith("[") and s.endswith("]"):
                section = s
            elif section == "[Service]" and re.match(
                    r"EnvironmentFile=-\S*/data/migrate-allow-unknown\.env\s*$", s):
                return True
        return False
    if path.endswith("install.sh"):
        return bool(re.search(
            r"migrate_allow_unknown_file\(\)\s*\{\s*printf\s+'%s'\s+\"\$\{INSTALL_DIR\}/data/migrate-allow-unknown\.env\"\s*;\s*\}",
            raw))
    if path.endswith("xboard-backup.sh"):
        return "config_items+=(data/migrate-allow-unknown.env)" in raw
    # Rust: exact join values inside the marker-path function
    # body (F15-P2-9 `round15_marker_gate_anchor`), outside
    # #[cfg(any())] dead items. A join in an unrelated/dead
    # function no longer satisfies the gate.
    live = _strip_dead_items_round16(raw)
    fn_m = re.search(
        r"fn\s+(?:migrate_allow_unknown_marker_path|migrate_allow_unknown_path)\s*\([^)]*\)[^{]*\{",
        live)
    if not fn_m:
        return False
    depth, i = 1, fn_m.end()
    while i < len(live) and depth:
        if live[i] == "{":
            depth += 1
        elif live[i] == "}":
            depth -= 1
        i += 1
    body = _strip_dead_code_round17(live[fn_m.end():i])
    return bool(re.search(
        r'\.join\("data"\)\s*\.join\("migrate-allow-unknown\.env"\)', body))

for path in ("deploy/host/install.sh", "deploy/host/xboard-migrate.service",
             "crates/core/src/db.rs", "deploy/host/xboard-backup.sh",
             "crates/api/src/bin/update_apply.rs"):
    if not _marker_ok(path):
        bad.append(f"deploy completeness: marker path {marker} missing from {path} code (real assignment/use form)")
# F16-P2-9: the marker-path functions must have production
# callers outside their definition and outside #[cfg(test)].
def _production_callers_round16(path, fn_name, min_calls):
    live = _strip_dead_items_round16(code_text(path))
    # Drop the test module tail.
    live = re.split(r"#\[cfg\(test\)\]", live, maxsplit=1)[0]
    # F17-P2-8: if-false / after-return / never-called-fn
    # bodies do not count as production callers.
    # Round-18 F18-P2-3: pub fns referenced from other files
    # are roots; unreferenced pub fns are dead like private.
    global _EXTERNAL_REFS_ROUND18
    try:
        external_refs = _EXTERNAL_REFS_ROUND18[path]
    except (NameError, KeyError):
        external_refs = set()
        for other in pathlib.Path("crates").rglob("*.rs"):
            if str(other) == path:
                continue
            # Round-19 F19-P2-3: a name mentioned only in a
            # COMMENT of another file is not an external
            # reference either (code_text strips comments).
            external_refs.update(re.findall(
                r"\b([A-Za-z_]\w*)\b",
                _strip_strings_round18(code_text(str(other)))))
        try:
            _EXTERNAL_REFS_ROUND18[path] = external_refs
        except NameError:
            _EXTERNAL_REFS_ROUND18 = {path: external_refs}
    live = _strip_dead_code_round17(live)
    live = _strip_uncalled_fns_round17(live, keep={fn_name},
                                       external_refs=external_refs)
    live = _strip_dead_code_round17(live)
    calls = len(re.findall(
        r"\b" + re.escape(fn_name) + r"\s*\(",
        _strip_strings_round18(_strip_uncalled_closures_round19(live))))
    defs = len(re.findall(r"fn\s+" + re.escape(fn_name) + r"\s*\(", live))
    return calls - defs >= min_calls
if not _production_callers_round16(
        "crates/core/src/db.rs", "migrate_allow_unknown_marker_path", 1):
    bad.append("deploy completeness: migrate_allow_unknown_marker_path has no production caller in db.rs")
if not _production_callers_round16(
        "crates/core/src/db.rs", "migrate_allow_unknown_marker_allows", 1):
    bad.append("deploy completeness: migrate_allow_unknown_marker_allows has no production caller in db.rs")
if not _production_callers_round16(
        "crates/api/src/bin/update_apply.rs", "migrate_allow_unknown_path", 2):
    bad.append("deploy completeness: migrate_allow_unknown_path has <2 production callers in update_apply.rs")
# Migrations: count floor + unique version prefixes (a missing
# migration file builds green and bricks upgrades at runtime).
mig = sorted(p.name for p in pathlib.Path("migrations").glob("*.sql"))
if len(mig) < 37:
    bad.append(f"deploy completeness: only {len(mig)} migrations (< 37 floor)")
# Round-9 F9-P2-1: known-version list -- deleting/renaming an
# applied migration must fail even if a new file keeps the count.
KNOWN_MIGRATIONS = {
    "20261201000001", "20261201000002", "20261201000003", "20261201000004",
    "20261201000005", "20261201000007", "20261201000008", "20261201000009",
    "20261204000001", "20261206000001", "20261206000002", "20261208000001",
    "20261208000002", "20261208000003", "20261208000004", "20261208000005",
    "20261208000006", "20261208000007", "20261208000008", "20261208000009",
    "20261208000010", "20261208000011", "20261209000001", "20261209000002",
    "20261228000001", "20261228000002", "20261228000003", "20261228000004",
    "20261228000005", "20261228000006", "20261228000007", "20261228000008",
    "20261229000001",
    "20261229000002", "20261229000003", "20261229000004",
    "20261229000005", "20261229000006", "20261229000007", "20261229000008",
}
present = {m.split("_", 1)[0] for m in mig}
for v in sorted(KNOWN_MIGRATIONS - present):
    bad.append(f"deploy completeness: known migration {v} missing")
# Round-10 F10-P2-4: known == present (a new migration must be
# registered here deliberately, not slip in unlisted).
for v in sorted(present - KNOWN_MIGRATIONS):
    bad.append(f"deploy completeness: migration {v} not in KNOWN_MIGRATIONS (register it)")
for m in mig:
    mp = pathlib.Path("migrations") / m
    # F12-P2-1: symlink + 1-byte comment migrations must not pass.
    if not mp.is_file() or mp.is_symlink() or mp.stat().st_size < 100 \
            or ";" not in mp.read_text(errors="replace"):
        bad.append(f"deploy completeness: migration {m} empty/symlink/not SQL")
versions = [m.split("_", 1)[0] for m in mig]
if len(set(versions)) != len(versions):
    bad.append("deploy completeness: duplicate migration version prefix")
if versions != sorted(versions):
    bad.append("deploy completeness: migration versions not sorted")
# Round-23 F23-P2-1 (`round23_polkit_helper_shape`) shape
# change + Round-24 F24-P2-1 (`round24_polkit_pin_fullset`)
# pin full-set alignment, option (1) chosen over a CI
# independent checker for this round. PRE-AGREED TRIGGER:
# if a further false-green layer regenerates in round 25,
# switch to option (2) -- a CI independent checker binary
# reading the shipped rule directly, not a sixth text layer.
# Round-25 F25-P2-1 (`round25_polkit_ci_independent`): the
# trigger fired (sixth layer) and option (2) is EXECUTED --
# tools/check-polkit-rule.py runs as its own CI/release step
# and asserts both units / all verbs on the shipped rule
# directly. The text pins below stay auxiliary only; do not
# add a seventh pin layer here.
# The shipped-rule assertion lives in production code
# (assert_shipped_polkit_grants_round23 in db.rs) over an
# include_str!-embedded copy of the shipped rule file.
# This gate pins the shape on COMMENT-STRIPPED text (a fake
# helper/fixture inside a comment satisfies nothing),
# definition uniqueness == 1, bodies passed through the
# dead-code / uncalled-closure strips before pinning, no
# return/if/else/match/while/chain/is_empty/all/vec! or
# text/grants/unit/verb rebinding in the helper, fixture
# body exactly the one unconditional top-level call, no
# cfg/cfg_attr/ignore/should_panic gating (attribute window
# on comment-stripped text, so a comment between #[ignore]
# and the fn no longer hides it), and polkit_grants itself
# pinned to its whitelist-first shape with no unit literals
# or contains() targeted-fake surface. Cell stays partial:
# a text gate cannot prove execution; cargo test in CI runs
# the fixture by name.
def _rust_code_round24(_raw, _blank_strings=False):
    # String/raw-string/char-aware comment strip (code_text's
    # regex block strip eats across string literals in db.rs,
    # and a '"' char literal opens a fake string in the older
    # string stripper). Optionally also blank string contents.
    _out, _i, _n = [], 0, len(_raw)
    while _i < _n:
        _c = _raw[_i]
        _prev = _raw[_i - 1] if _i else ""
        _m = re.match(r'(?:br|r)(#+)"', _raw[_i:]) \
            if _c in "br" and not (_prev.isalnum() or _prev == "_") \
            else None
        if _m:
            _end = _raw.find('"' + _m.group(1), _i + _m.end())
            _end = _n if _end < 0 else _end + 1 + len(_m.group(1))
            _seg = _raw[_i:_end]
            if _blank_strings:
                _seg = "".join(
                    "\n" if ch == "\n" else " " for ch in _seg)
            _out.append(_seg); _i = _end; continue
        if _c == "'":
            _cm = re.match(r"'(?:\\.|[^'\\\n])'", _raw[_i:])
            if _cm:
                _out.append("   " if _blank_strings else _cm.group(0))
                _i += _cm.end(); continue
        if _c == '"':
            _j = _i + 1
            while _j < _n:
                if _raw[_j] == "\\":
                    _j += 2; continue
                if _raw[_j] == '"':
                    _j += 1; break
                _j += 1
            _seg = _raw[_i:_j]
            if _blank_strings and len(_seg) >= 2:
                _seg = '"' + "".join(
                    "\n" if ch == "\n" else " "
                    for ch in _seg[1:-1]) + '"'
            _out.append(_seg); _i = _j; continue
        if _raw.startswith("//", _i):
            _j = _raw.find("\n", _i)
            _j = _n if _j < 0 else _j
            _out.append(" " * (_j - _i)); _i = _j; continue
        if _raw.startswith("/*", _i):
            _depth, _j = 1, _i + 2
            while _j < _n and _depth:
                if _raw.startswith("/*", _j):
                    _depth += 1; _j += 2
                elif _raw.startswith("*/", _j):
                    _depth -= 1; _j += 2
                else:
                    _j += 1
            _out.append("".join(
                "\n" if ch == "\n" else " "
                for ch in _raw[_i:_j]))
            _i = _j; continue
        _out.append(_c); _i += 1
    return "".join(_out)
_db_raw24 = pathlib.Path("crates/core/src/db.rs").read_text()
_db_code = _rust_code_round24(_db_raw24)
_db_nostr = _rust_code_round24(_db_raw24, _blank_strings=True)
_helper_defs = len(re.findall(
    r"fn\s+assert_shipped_polkit_grants_round23\s*\(", _db_nostr))
_fixture_defs = len(re.findall(
    r"fn\s+shipped_polkit_rule_file_grants_round14\s*\(", _db_nostr))
_grants_defs = len(re.findall(r"fn\s+polkit_grants\s*\(", _db_nostr))
_helper_m = re.search(
    r"pub fn assert_shipped_polkit_grants_round23\(\) \{", _db_code)
_fixture_m = re.search(
    r"fn shipped_polkit_rule_file_grants_round14\(\) \{", _db_code)
_grants_m = re.search(
    r"pub fn polkit_grants\(text: &str\) -> Vec<\(String, Vec<String>\)> \{",
    _db_code)
if not _helper_m or not _fixture_m or not _grants_m \
        or _helper_defs != 1 or _fixture_defs != 1 or _grants_defs != 1:
    bad.append("deploy completeness: polkit helper/fixture/polkit_grants missing or not unique in crates/core/src/db.rs (comment-stripped)")
else:
    def _body_of(_m):
        _brace = _db_code.find("{", _m.start())
        _a, _end = _balanced_span_round17(_db_code, _brace)
        return _db_code[_brace:_end]
    def _live(_body):
        return _strip_uncalled_closures_round19(
            _strip_dead_code_round17(_body))
    _hbody = _live(_body_of(_helper_m))
    _fbody = _live(_body_of(_fixture_m))
    _gbody = _live(_body_of(_grants_m))
    _hcode = _rust_code_round24(_hbody, _blank_strings=True)
    _fcode = _rust_code_round24(_fbody, _blank_strings=True)
    def _attr_blob(_m):
        _lines = _db_code[:_m.start()].rstrip().splitlines()
        _out = []
        for _line in reversed(_lines):
            if _line.strip().startswith("#["):
                _out.append(_line)
            elif _line.strip() == "":
                continue
            else:
                break
        # Same-line attributes before the fn on its own line.
        _line_start = _db_code.rfind("\n", 0, _m.start()) + 1
        _out.append(_db_code[_line_start:_m.start()])
        return "\n".join(_out)
    _mod = re.search(r"((?:#\[[^\]]+\]\s*)+)mod\s+tests\s*\{", _db_code)
    _gated = any(
        marker in blob
        for blob in (_attr_blob(_helper_m), _attr_blob(_fixture_m),
                     _mod.group(1) if _mod else "")
        for marker in ("#[ignore", "cfg(any())", "cfg_attr",
                       "should_panic", 'feature = "never')) or any(
        "#[cfg" in blob
        for blob in (_attr_blob(_helper_m), _attr_blob(_fixture_m)))
    _rebind = (
        len(re.findall(r"\blet\s+(?:mut\s+)?text\b", _hcode)) == 1
        and len(re.findall(r"\blet\s+(?:mut\s+)?grants\b", _hcode)) == 1
        and not re.search(r"\blet\s+(?:mut\s+)?(unit|verb)\b", _hcode)
        and len(re.findall(
            r"\blet\s",
            _rust_code_round24(_body_of(_helper_m),
                               _blank_strings=True))) == 2
        and len(re.findall(r"\b(text|grants)\s*=(?!=)", _hcode)) == 2
        and not re.search(r"\b(unit|verb)\s*=(?!=)", _hcode))
    _shape_ok = (
        'include_str!("../../../deploy/host/polkit-49-xboard-api-restart.rules")' in _hbody
        and "polkit_grants(text)" in _hbody
        and "!polkit_file_is_unverified(text)" in _hbody
        and '"xboard-api.service"' in _hbody
        and '"xboard-migrate.service"' in _hbody
        and '&["stop", "restart", "start", "reset-failed"]' in _hbody
        and '&["start", "reset-failed"]' in _hbody
        and ".any(|(u, vs)| u == unit && vs.iter().any(|v| v == verb))" in _hbody
        and _hbody.count("assert!(") >= 2
        and _rebind
        and not re.search(
            r"\b(return|if|else|match|while|loop)\b", _hcode)
        and not re.search(
            r"(\.chain\s*\(|\.cloned\s*\(|is_empty\s*\(|\.all\s*\(|vec!|\|\|)",
            _hcode)
        and "#[cfg" not in _hbody and "#[cfg" not in _fbody
        and re.sub(r"\s+", " ", _fcode).strip()
            == "{ super::assert_shipped_polkit_grants_round23(); }"
        and re.sub(r"\s+", " ", _gbody).strip().startswith(
            "{ let code = strip_js_comments(text); "
            "if !polkit_whitelist_ok(&code) { return Vec::new();}")
        and '"xboard-api.service"' not in _gbody
        and '"xboard-migrate.service"' not in _gbody
        and "text.contains(" not in _rust_code_round24(_gbody, _blank_strings=True)
        and not _gated)
    if not _shape_ok:
        bad.append("deploy completeness: polkit helper shape broken (round24 pin full-set: comment-stripped unique definitions / live-body pins / no rebinding or vacuum forms / unconditional fixture call / polkit_grants whitelist-first / no cfg gating required)")
# OpenAPI drift gate (R2): DTO fields must exist in openapi.json
# and the shared schema with both app entry points.
for app in ("web-admin", "web-user"):
    entry = pathlib.Path(app, "src/api/schema.d.ts")
    if not entry.is_file() or entry.read_text().strip() != "export type * from '../../../web-shared/schema';":
        bad.append(f"openapi drift: {entry} must re-export web-shared/schema")
for path in ("openapi.json", "web-shared/schema.d.ts"):
    p = pathlib.Path(path)
    schema = p.read_text() if p.is_file() else ""
    for field in ("migration_unknown_accepted", "migration_unknown_legacy_dropin",
                  "multi_instance_detected", "multi_instance_status",
                  "polkit_rule_stale", "payment_id"):
        if field not in schema:
            bad.append(f"openapi drift: {field} missing from {path} (regenerate)")
# Round-9 F9-P2-1: every advisory ignore needs a review-by date
# in the future, mirrored between deny.toml and .cargo/audit.toml.
import datetime
def _ignores(path):
    text = pathlib.Path(path).read_text()
    return set(re.findall(r'RUSTSEC-\d+-\d+', text)), text
deny_ids, deny = _ignores("deny.toml")
audit_ids, audit = _ignores(".cargo/audit.toml")
if deny_ids != audit_ids:
    bad.append(f"advisory ignores differ: deny.toml {sorted(deny_ids)} vs .cargo/audit.toml {sorted(audit_ids)}")
for label, text in (("deny.toml", deny), (".cargo/audit.toml", audit)):
    # Round-10 F10-P2-4: date bound to its own line (or the
    # comment block directly above it); invalid dates are a
    # FAIL line, never a traceback.
    lines = text.splitlines()
    for idx, line in enumerate(lines):
        if "RUSTSEC-" in line and not line.strip().startswith("#"):
            # Round-11 F11-P2-1: date must be on the entry line
            # itself or in the contiguous comment block directly
            # above it -- a neighbour entry's date must not cover
            # this one (the old +-6 window did exactly that).
            window_lines = [line]
            j = idx - 1
            while j >= 0 and lines[j].strip().startswith("#"):
                window_lines.append(lines[j])
                j -= 1
            window = "\n".join(window_lines)
            m = re.search(r"review by (\d{4}-\d{2}-\d{2})", window)
            if not m:
                bad.append(f"{label}: advisory ignore without review-by date: {line.strip()[:80]}")
                continue
            try:
                deadline = datetime.date.fromisoformat(m.group(1))
            except ValueError:
                bad.append(f"{label}: advisory ignore review-by date invalid: {m.group(1)}")
                continue
            if deadline < datetime.date.today():
                bad.append(f"{label}: advisory ignore review deadline {m.group(1)} passed")
for b in sorted(set(bad)):
    print(f"FAIL: {b}", file=sys.stderr)
sys.exit(1 if bad else 0)
PYEOF

if grep -q 'docker-compose' .github/workflows/release.yml; then
  err "release.yml bundles docker-compose again (round-3 P0-5)"
fi
if grep -rq "licenses=MIT\|licenses: MIT\|image.licenses=MIT" .github/workflows/; then
  err "workflow license label says MIT (repo is Apache-2.0)"
fi

# Secrets hygiene: generated credential files must be gitignored and
# the tracked seed.sql must not contain live seed credentials.
for pat in 'migration.env' 'credentials.txt' 'tools/seed-staging/seed.sql'; do
  grep -Fxq "$pat" .gitignore || err ".gitignore missing $pat"
done
if [ -f tools/seed-staging/seed.sql ] && grep -Eq "'[0-9a-f]{32}'" tools/seed-staging/seed.sql; then
  err "tools/seed-staging/seed.sql contains 32-hex credential material (generate at run time, do not commit)"
fi

[ "$fail" -eq 0 ] && echo "deploy consistency: OK (version $cargo_version)"
exit "$fail"
