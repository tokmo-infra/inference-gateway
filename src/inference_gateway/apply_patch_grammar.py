"""Bounded validation of explicitly allowlisted OpenAI Codex patch grammars.

Only syntax is checked: this module never opens paths or applies a patch. The
grammar strings are from OpenAI Codex (Apache-2.0, Copyright 2025 OpenAI); see
ops/responses-tools/vendor/openai-codex for pinned sources, LICENSE and NOTICE.
The validator is independently implemented; it does not evaluate Lark or regex
provided by a caller. Unknown grammars fail closed.
"""
from functools import partial


MAX_DEFINITION_CHARS = 16 * 1024
MAX_INPUT_BYTES = 4 * 1024 * 1024
MAX_INPUT_LINES = 100_000
MAX_HUNKS = 10_000

# Exact file at openai/codex 6478a751fde8884b2fdc76486fe23175a8e795d4.
APPLY_PATCH_GRAMMAR = '''start: begin_patch hunk+ end_patch
begin_patch: "*** Begin Patch" LF
end_patch: "*** End Patch" LF?

hunk: add_hunk | delete_hunk | update_hunk
add_hunk: "*** Add File: " filename LF add_line+
delete_hunk: "*** Delete File: " filename LF
update_hunk: "*** Update File: " filename LF change_move? change?

filename: /(.+)/
add_line: "+" /(.*)/ LF -> line

change_move: "*** Move to: " filename LF
change: (change_context | change_line)+ eof_line?
change_context: ("@@" | "@@ " /(.+)/) LF
change_line: ("+" | "-" | " ") /(.*)/ LF
eof_line: "*** End of File" LF

%import common.LF'''

# The official apply_patch_spec.rs constructs this exact variant when the
# environment ID feature is enabled. This does not permit arbitrary rewrites.
APPLY_PATCH_ENV_GRAMMAR = APPLY_PATCH_GRAMMAR.replace(
    "start: begin_patch hunk+ end_patch",
    'start: begin_patch environment_id? hunk+ end_patch\n'
    'environment_id: "*** Environment ID: " filename LF',
)
_KNOWN = {APPLY_PATCH_GRAMMAR: False, APPLY_PATCH_ENV_GRAMMAR: True}


class GrammarError(ValueError):
    """Fixed, non-customer-bearing message safe for translation/logging."""


def _invalid():
    return GrammarError("The custom tool input does not match its supported grammar.")


def _has_name(line, prefix):
    # filename is /(.+)/, so any nonempty string on the LF-delimited line fits.
    return line.startswith(prefix) and len(line) > len(prefix)


def validate_patch(text, *, environment_id=False):
    """Validate the allowlisted grammar in O(n), with bounded input/memory.

    Return None on success, raise GrammarError on mismatch. All body lines need
    LF; only the final End Patch line may omit LF. Input is never normalized.
    This intentionally does not check filesystem/duplicate-path semantics.
    """
    if not isinstance(text, str) or len(text) > MAX_INPUT_BYTES:
        raise _invalid()
    try:
        if len(text.encode("utf-8")) > MAX_INPUT_BYTES:
            raise _invalid()
    except UnicodeError:
        raise _invalid() from None
    if text.count("\n") > MAX_INPUT_LINES:
        raise _invalid()
    lines = text.split("\n")
    if lines[-1] == "":
        lines.pop()  # Precisely one optional final LF, not arbitrary whitespace.
    if len(lines) < 3 or lines[0] != "*** Begin Patch" or lines[-1] != "*** End Patch":
        raise _invalid()
    end, i, hunks = len(lines) - 1, 1, 0
    if environment_id and i < end and _has_name(lines[i], "*** Environment ID: "):
        i += 1
    while i < end:
        hunks += 1
        if hunks > MAX_HUNKS:
            raise _invalid()
        line = lines[i]
        if _has_name(line, "*** Add File: "):
            i += 1
            start = i
            while i < end and lines[i].startswith("+"):
                i += 1
            if i == start:
                raise _invalid()
        elif _has_name(line, "*** Delete File: "):
            i += 1
        elif _has_name(line, "*** Update File: "):
            i += 1
            if i < end and _has_name(lines[i], "*** Move to: "):
                i += 1
            start = i
            while i < end:
                line = lines[i]
                if (line == "@@" or _has_name(line, "@@ ")
                        or (line and line[0] in "+- ")):
                    i += 1
                else:
                    break
            if i > start and i < end and lines[i] == "*** End of File":
                i += 1
        else:
            raise _invalid()
    if not hunks:
        raise _invalid()


def prepare_format(fmt):
    """Return a validator or None for text; reject unknown custom constraints.

    Grammar matching only normalizes CRLF in the definition and strips its
    outer whitespace. Even harmless internal changes require explicit review.
    """
    if fmt is None or fmt == {"type": "text"}:
        return None
    if (not isinstance(fmt, dict) or set(fmt) != {"type", "syntax", "definition"}
            or fmt.get("type") != "grammar" or fmt.get("syntax") != "lark"):
        raise GrammarError("This custom tool grammar is not supported.")
    definition = fmt.get("definition")
    if not isinstance(definition, str) or len(definition) > MAX_DEFINITION_CHARS:
        raise GrammarError("This custom tool grammar is not supported.")
    normalized = definition.replace("\r\n", "\n").strip()
    if normalized not in _KNOWN:
        raise GrammarError("This custom tool grammar is not supported.")
    return partial(validate_patch, environment_id=_KNOWN[normalized])
