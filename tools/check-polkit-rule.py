#!/usr/bin/env python3
"""CI independent polkit rule checker.

Round-25 F25-P2-1 (`round25_polkit_ci_independent`):
pre-agreed option (2) -- this checker reads the SHIPPED rule
file directly and asserts the exact grant set, without going
through the Rust fixture, helper, or parser. Gutting any of
those cannot turn this check green on a broken rule; the
text pins in check-deploy stay as auxiliary only (no further
pin layer is added here).

Round-26 F26-P2-1 (`round26_polkit_canonical_grammar`): the
round-25 substring/local-regex parse false-greened on block
comments swallowing the grants, dead code (`if (false)`,
early `return`), guard negation / OR-widening, grants moved
outside the guard, variable re-binding, `Result["YES"]` /
template-string / unicode-escape spellings, and non-JS
whitespace Python's ``\\s`` accepts. The checker is now a
full-file anchored canonical grammar: a string-aware
tokenizer (``//`` and ``/* */`` comments, double-quoted
strings with no escapes, JS whitespace only, no other
characters) feeding an exact token-sequence grammar --

    polkit.addRule(function(action, subject) {
        if (action.id == "org.freedesktop.systemd1.manage-units" &&
            subject.user == "xboard") {
            var unit = action.lookup("unit");
            var verb = action.lookup("verb");
            if (unit == "U" && (verb == "a" || ...)) {
                return polkit.Result.YES;
            }
            ... exactly the two grant blocks, any order ...
        }
    });

Any extra token, any other spelling, or any deviation is a
mismatch. Grants must be exactly
    xboard-api.service     -> stop/restart/start/reset-failed
    xboard-migrate.service -> start/reset-failed

Round-27 F27-P2-1 (`round27_polkit_line_terminators`): JS
line terminators are LF, CR, U+2028 and U+2029 (CRLF counts
as one). A line comment ends at ANY of them (a CR-hidden
second addRule is live code), and `return` followed by a
line terminator (incl. inside a block comment, or the
terminator ending a line comment) is ASI -- the grant
returns undefined. Tokens now record whether a line
terminator preceded them; the grammar forbids one between
`return` and its value. No text-pin layer added.

Usage: check-polkit-rule.py [path-to-rules-file]
       check-polkit-rule.py --self-test
Exit 0 = shipped shape exact; exit 1 = mismatch (details on
stderr). No third-party dependencies.
"""

import sys
from pathlib import Path

EXPECTED = {
    "xboard-api.service": {"stop", "restart", "start", "reset-failed"},
    "xboard-migrate.service": {"start", "reset-failed"},
}

# JS WhiteSpace + LineTerminator code points (ECMA-262).
# Deliberately NOT Python str.isspace(): \x1c-\x1f and \x85
# are whitespace to Python but syntax errors to polkitd.
JS_WHITESPACE = set(
    " \t\n\v\f\r\u00a0\ufeff\u1680"
    "\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a"
    "\u2028\u2029\u202f\u205f\u3000"
)


class Reject(Exception):
    pass


LINE_TERMINATORS = set("\n\r\u2028\u2029")


def tokenize(text: str) -> list:
    """Tokens: (kind, value, line_terminator_before).

    Round-27 (`round27_polkit_line_terminators`): line
    comments end at any JS line terminator; whitespace,
    line-comment terminators and block comments containing
    a terminator all set the next token's flag (the ASI
    restricted production after `return` cares about all
    three)."""
    tokens = []
    i, n = 0, len(text)
    line_term = False
    while i < n:
        ch = text[i]
        if ch in JS_WHITESPACE:
            if ch in LINE_TERMINATORS:
                line_term = True
            i += 1
            continue
        if text.startswith("//", i):
            i += 2
            while i < n and text[i] not in LINE_TERMINATORS:
                i += 1
            # The terminator itself is consumed by the
            # whitespace arm next iteration and sets the flag.
            continue
        if text.startswith("/*", i):
            end = text.find("*/", i + 2)
            if end == -1:
                raise Reject("unterminated block comment")
            if any(c in LINE_TERMINATORS for c in text[i:end]):
                line_term = True
            i = end + 2
            continue
        if ch == '"':
            end = text.find('"', i + 1)
            if end == -1:
                raise Reject("unterminated string literal")
            body = text[i + 1 : end]
            if "\\" in body or any(c in LINE_TERMINATORS for c in body):
                raise Reject(f"escape/newline in string literal {body!r}")
            tokens.append(("str", body, line_term))
            line_term = False
            i = end + 1
            continue
        if ch.isascii() and (ch.isalpha() or ch in "_$"):
            j = i
            while j < n and text[j].isascii() and (text[j].isalnum() or text[j] in "_$"):
                j += 1
            tokens.append(("ident", text[i:j], line_term))
            line_term = False
            i = j
            continue
        two = text[i : i + 2]
        if two in ("==", "&&", "||"):
            tokens.append(("punct", two, line_term))
            line_term = False
            i += 2
            continue
        if ch in "(){};,.=":
            tokens.append(("punct", ch, line_term))
            line_term = False
            i += 1
            continue
        raise Reject(f"unexpected character {ch!r} at offset {i}")
    return tokens


class Parser:
    def __init__(self, tokens):
        self.tokens = tokens
        self.pos = 0

    def peek(self):
        if self.pos < len(self.tokens):
            kind, val, _lt = self.tokens[self.pos]
            return (kind, val)
        return (None, None)

    def expect(self, kind, value, no_line_terminator=False):
        got = self.peek()
        if got != (kind, value):
            raise Reject(f"expected {kind} {value!r}, found {got[0]} {got[1]!r}")
        if no_line_terminator and self.tokens[self.pos][2]:
            raise Reject(
                "line terminator before "
                f"{value!r} (ASI would change the meaning)"
            )
        self.pos += 1

    def expect_str(self, value=None):
        kind, val = self.peek()
        if kind != "str" or (value is not None and val != value):
            raise Reject(f"expected string {value!r}, found {kind} {val!r}")
        self.pos += 1
        return val


def check_text(text: str) -> None:
    """Raise Reject unless `text` is exactly the canonical rule."""
    p = Parser(tokenize(text))
    for kind, val in [
        ("ident", "polkit"), ("punct", "."), ("ident", "addRule"),
        ("punct", "("), ("ident", "function"), ("punct", "("),
        ("ident", "action"), ("punct", ","), ("ident", "subject"),
        ("punct", ")"), ("punct", "{"),
        ("ident", "if"), ("punct", "("),
        ("ident", "action"), ("punct", "."), ("ident", "id"),
        ("punct", "=="),
    ]:
        p.expect(kind, val)
    p.expect_str("org.freedesktop.systemd1.manage-units")
    for kind, val in [
        ("punct", "&&"),
        ("ident", "subject"), ("punct", "."), ("ident", "user"),
        ("punct", "=="),
    ]:
        p.expect(kind, val)
    p.expect_str("xboard")
    p.expect("punct", ")")
    p.expect("punct", "{")
    for var in ("unit", "verb"):
        for kind, val in [
            ("ident", "var"), ("ident", var), ("punct", "="),
            ("ident", "action"), ("punct", "."), ("ident", "lookup"),
            ("punct", "("),
        ]:
            p.expect(kind, val)
        p.expect_str(var)
        p.expect("punct", ")")
        p.expect("punct", ";")
    grants = {}
    for _ in range(len(EXPECTED)):
        for kind, val in [
            ("ident", "if"), ("punct", "("),
            ("ident", "unit"), ("punct", "=="),
        ]:
            p.expect(kind, val)
        unit = p.expect_str()
        for kind, val in [("punct", "&&"), ("punct", "(")]:
            p.expect(kind, val)
        verbs = []
        while True:
            p.expect("ident", "verb")
            p.expect("punct", "==")
            verbs.append(p.expect_str())
            if p.peek() == ("punct", "||"):
                p.pos += 1
                continue
            break
        for kind, val in [
            ("punct", ")"), ("punct", ")"), ("punct", "{"),
            ("ident", "return"),
        ]:
            p.expect(kind, val)
        # Round-27: `return <line-terminator> polkit...` is
        # ASI -- the grant would return undefined.
        p.expect("ident", "polkit", no_line_terminator=True)
        for kind, val in [
            ("punct", "."),
            ("ident", "Result"), ("punct", "."), ("ident", "YES"),
            ("punct", ";"), ("punct", "}"),
        ]:
            p.expect(kind, val)
        if unit in grants:
            raise Reject(f"duplicate grant block for unit {unit!r}")
        if len(verbs) != len(set(verbs)):
            raise Reject(f"duplicate verb in grant block for {unit!r}: {verbs}")
        grants[unit] = set(verbs)
    for kind, val in [
        ("punct", "}"), ("punct", "}"), ("punct", ")"), ("punct", ";"),
    ]:
        p.expect(kind, val)
    if p.pos != len(p.tokens):
        raise Reject(f"extra tokens after canonical rule: {p.tokens[p.pos:]!r}")
    if grants != EXPECTED:
        raise Reject(
            "grant set mismatch:\n"
            f"  expected: { {k: sorted(v) for k, v in EXPECTED.items()} }\n"
            f"  actual:   { {k: sorted(v) for k, v in grants.items()} }"
        )


CANONICAL = """polkit.addRule(function(action, subject) {
    if (action.id == "org.freedesktop.systemd1.manage-units" &&
        subject.user == "xboard") {
        var unit = action.lookup("unit");
        var verb = action.lookup("verb");
        if (unit == "xboard-api.service" &&
            (verb == "stop" || verb == "restart" || verb == "start" ||
             verb == "reset-failed")) {
            return polkit.Result.YES;
        }
        if (unit == "xboard-migrate.service" &&
            (verb == "start" || verb == "reset-failed")) {
            return polkit.Result.YES;
        }
    }
});
"""


def self_test() -> int:
    """Mutation suite (round-26 F26-P2-1): every false-green
    shape from the audit (31 forms incl. the round-25 six)
    must reject; canonical + benign respellings must accept.
    The list is retained here so the shapes cannot silently
    drop out of coverage again."""
    api_block = """        if (unit == "xboard-api.service" &&
            (verb == "stop" || verb == "restart" || verb == "start" ||
             verb == "reset-failed")) {
            return polkit.Result.YES;
        }
"""
    mig_block = """        if (unit == "xboard-migrate.service" &&
            (verb == "start" || verb == "reset-failed")) {
            return polkit.Result.YES;
        }
"""
    accept = {
        "canonical": CANONICAL,
        "crlf": CANONICAL.replace("\n", "\r\n"),
        "bom": "\ufeff" + CANONICAL,
        "nbsp-whitespace": CANONICAL.replace("if (action", "if\u00a0(action"),
        "verb-reorder": CANONICAL.replace(
            'verb == "stop" || verb == "restart"',
            'verb == "restart" || verb == "stop"',
        ),
        "grant-reorder": CANONICAL.replace(api_block + mig_block, mig_block + api_block),
        "comments": "// head\n" + CANONICAL.replace(
            "var unit", "/* mid */ var unit"
        ),
        # Round-27 line-terminator accept shapes.
        "cr-only": CANONICAL.replace("\n", "\r"),
        "ls-only": CANONICAL.replace("\n", "\u2028"),
        "ps-only": CANONICAL.replace("\n", "\u2029"),
        "return-block-comment-no-terminator": CANONICAL.replace(
            "return polkit.Result.YES;",
            "return /*x*/ polkit.Result.YES;",
            1,
        ),
        "line-comment-eof": CANONICAL + "// tail",
    }
    reject = {
        # round-25 six
        "delete-api-stop": CANONICAL.replace('verb == "stop" || ', ""),
        "rename-migrate-unit": CANONICAL.replace(
            "xboard-migrate.service", "xboard-migrate2.service"
        ),
        "extra-yes": CANONICAL.replace(
            "    }\n});", '    }\n    return polkit.Result.YES;\n});'
        ),
        "delete-migrate-reset-failed": CANONICAL.replace(
            ' || verb == "reset-failed")) {\n            return polkit.Result.YES;\n        }\n    }',
            ')) {\n            return polkit.Result.YES;\n        }\n    }',
        ),
        "subject-guard-or-widen": CANONICAL.replace(
            'subject.user == "xboard"',
            'subject.user == "xboard" || subject.user == "root"',
        ),
        "grant-verb-only-in-comment": CANONICAL.replace(
            'verb == "stop" || ', ""
        ).replace("var unit", '// verb == "stop"\n        var unit'),
        # round-26 audit shapes
        "action-guard-or-widen": CANONICAL.replace(
            '"org.freedesktop.systemd1.manage-units"',
            '"org.freedesktop.systemd1.manage-units" || '
            'action.id == "org.freedesktop.systemd1.manage-unit-files"',
        ),
        "block-comment-swallows-grants": CANONICAL.replace(
            api_block + mig_block, "/*\n" + api_block + mig_block + "*/\n"
        ),
        "escaped-quote-comment": CANONICAL.replace(
            api_block + mig_block,
            'var x = "a\\" // ";\n' + api_block + mig_block,
        ),
        "if-false-grants": CANONICAL.replace(
            api_block, "if (false) {\n" + api_block + "}\n"
        ),
        "early-return-no": CANONICAL.replace(
            '    if (action.id', "    return polkit.Result.NO;\n    if (action.id"
        ),
        "grants-outside-guard": CANONICAL.replace(
            api_block + mig_block + "    }\n});",
            "    }\n" + api_block + mig_block + "});",
        ),
        "guard-negated": CANONICAL.replace(
            'if (action.id == "org.freedesktop.systemd1.manage-units" &&\n        subject.user == "xboard")',
            'if (!(action.id == "org.freedesktop.systemd1.manage-units" &&\n        subject.user == "xboard"))',
        ),
        "unit-constant-other-var": CANONICAL.replace(
            'var unit = action.lookup("unit");',
            'var unit = "xboard-api.service"; var other = action.lookup("unit");',
        ),
        "reassign-after-lookup": CANONICAL.replace(
            'var verb = action.lookup("verb");',
            'var verb = action.lookup("verb"); unit = "xboard-api.service"; verb = "stop";',
        ),
        "result-bracket-yes": CANONICAL.replace(
            mig_block,
            mig_block
            + '        if (unit == "sshd\\u002eservice" && (verb == "start")) '
            '{ return polkit.Result["YES"]; }\n',
        ),
        "template-string-grant": CANONICAL.replace(
            mig_block,
            mig_block
            + "        if (unit == `sshd.service` && (verb == `start`)) "
            "{ return polkit.Result[`YES`]; }\n",
        ),
        "fs-whitespace": CANONICAL.replace("if (action", "if\x1c(action"),
        "nel-whitespace": CANONICAL.replace("if (action", "if\x85(action"),
        "duplicate-grant-block": CANONICAL.replace(
            mig_block, mig_block + mig_block
        ),
        "duplicate-verb": CANONICAL.replace(
            'verb == "stop"', 'verb == "stop" || verb == "stop"'
        ),
        "extra-verb-kill": CANONICAL.replace(
            'verb == "stop"', 'verb == "stop" || verb == "kill"'
        ),
        "single-quote-grant": CANONICAL.replace(
            mig_block,
            mig_block
            + "        if (unit == 'sshd.service' && (verb == 'start')) "
            "{ return polkit.Result.YES; }\n",
        ),
        "swap-lookup-order": CANONICAL.replace(
            'var unit = action.lookup("unit");\n        var verb = action.lookup("verb");',
            'var verb = action.lookup("verb");\n        var unit = action.lookup("unit");',
        ),
        "lookup-wrong-key": CANONICAL.replace(
            'action.lookup("unit")', 'action.lookup("verb")'
        ),
        "strict-eq": CANONICAL.replace("unit ==", "unit ==="),
        "trailing-junk": CANONICAL + "polkit.addRule(function(a, s) {});\n",
        "unterminated-block-comment": CANONICAL + "/*",
        "empty": "",
        "guard-user-root": CANONICAL.replace('"xboard")', '"root")'),
        "missing-semicolon": CANONICAL.replace("});", "})"),
        # Round-27 F27-P2-1 line-terminator shapes: hidden
        # live code after a line comment terminated by
        # CR / U+2028 / U+2029 (over-grant), guard-inner
        # hidden return, and `return` ASI dead grants.
        "hidden-addrule-cr": CANONICAL
        + "//x\rpolkit.addRule(function(action, subject) "
        "{ return polkit.Result.YES; });\n",
        "hidden-addrule-ls": CANONICAL
        + "//x\u2028polkit.addRule(function(action, subject) "
        "{ return polkit.Result.YES; });\n",
        "hidden-addrule-ps": CANONICAL
        + "//x\u2029polkit.addRule(function(action, subject) "
        "{ return polkit.Result.YES; });\n",
        "hidden-addrule-cr-no-tail-lf": CANONICAL
        + "//x\rpolkit.addRule(function(action, subject) "
        "{ return polkit.Result.YES; });",
        "hidden-guard-return-cr": CANONICAL.replace(
            "var unit =",
            "//x\r return polkit.Result.YES;\n        var unit =",
            1,
        ),
        "return-asi-lf": CANONICAL.replace(
            "return polkit.Result.YES;", "return\npolkit.Result.YES;", 1
        ),
        "return-asi-cr": CANONICAL.replace(
            "return polkit.Result.YES;", "return\rpolkit.Result.YES;", 1
        ),
        "return-asi-ls": CANONICAL.replace(
            "return polkit.Result.YES;", "return\u2028polkit.Result.YES;", 1
        ),
        "return-asi-ps": CANONICAL.replace(
            "return polkit.Result.YES;", "return\u2029polkit.Result.YES;", 1
        ),
        "return-asi-line-comment": CANONICAL.replace(
            "return polkit.Result.YES;",
            "return //x\npolkit.Result.YES;",
            1,
        ),
        "return-asi-block-comment": CANONICAL.replace(
            "return polkit.Result.YES;",
            "return /*\n*/ polkit.Result.YES;",
            1,
        ),
    }
    failures = []
    for name, text in accept.items():
        try:
            check_text(text)
        except Reject as exc:
            failures.append(f"accept/{name} rejected: {exc}")
    for name, text in reject.items():
        try:
            check_text(text)
        except Reject:
            continue
        failures.append(f"reject/{name} ACCEPTED (false green)")
    try:
        b"\xff\xfe\xfd".decode("utf-8")
        failures.append("invalid-utf8 decoded without error")
    except UnicodeDecodeError:
        pass
    if failures:
        print("polkit checker self-test FAILED:", file=sys.stderr)
        for failure in failures:
            print(f"  - {failure}", file=sys.stderr)
        return 1
    print(
        f"polkit checker self-test: OK "
        f"({len(accept)} accept / {len(reject)} reject mutations)"
    )
    return 0


def main() -> int:
    if len(sys.argv) > 2:
        print("usage: check-polkit-rule.py [--self-test | path]", file=sys.stderr)
        return 1
    if len(sys.argv) > 1 and sys.argv[1] == "--self-test":
        return self_test()
    path = Path(
        sys.argv[1]
        if len(sys.argv) > 1
        else "deploy/host/polkit-49-xboard-api-restart.rules"
    )
    try:
        raw = path.read_bytes()
    except OSError as exc:
        print(f"polkit independent check: cannot read {path}: {exc}", file=sys.stderr)
        return 1
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError as exc:
        print(
            f"polkit independent check FAILED for {path}: "
            f"not valid UTF-8 ({exc})",
            file=sys.stderr,
        )
        return 1
    try:
        check_text(text)
    except Reject as exc:
        print(
            f"polkit independent check FAILED for {path}: {exc}",
            file=sys.stderr,
        )
        return 1
    print(
        "polkit independent check: OK "
        "(xboard-api.service stop/restart/start/reset-failed, "
        "xboard-migrate.service start/reset-failed)"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
