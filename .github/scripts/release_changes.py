#!/usr/bin/env python3
"""Print the commits of a release for its notes (Markdown), for release-notes.sh.

    python3 -I .github/scripts/release_changes.py <git range> <max bytes> [<compare URL>]

Run in the clone. Breaking commits come first (`type(scope)!:` or a `BREAKING CHANGE:` footer), each
with the text of its footers; then every other commit, newest first. Merge commits and the
`chore(release): v<version>` commits of the Prerelease workflow are left out. Commit messages are
plain text, so what GitHub would read as HTML, a link or a mention is escaped, except in `code`.
When the list would not fit in
<max bytes>, its oldest commits are cut and a last line says how many; breaking commits are never
cut. Standard library only.
"""

import re
import subprocess
import sys

BREAKING_SUBJECT = re.compile(r"^[a-z]+(\([^)]*\))?!:")
BREAKING_FOOTER = re.compile(r"^BREAKING[ -]CHANGE: *(.*)$")
# What ends a footer's text: another footer. By name, so that a line of the text that happens to look
# like one (`T-Deck: ...`) does not cut it short.
OTHER_FOOTER = re.compile(
    r"^((?i:(Co-authored|Signed-off|Reviewed|Acked|Tested|Reported|Suggested)-by|Claude-Session): "
    r"|(Refs|Closes|Fixes|Resolves)(: | #))")
# The commit the Prerelease workflow makes for a tag. Another `chore(release)` commit is a change.
RELEASE_COMMIT = re.compile(r"^chore\(release\): v\d+(\.\d+){3}(-rc\.\d+)?$")
# A code span: some backticks, up to the next run of as many. Backticks without a partner are text.
CODE_SPAN = re.compile(r"(?<!`)(`+)(?!`).+?(?<!`)\1(?!`)")
LIST_ITEM = re.compile(r"^\s*([-*]|\d+\.) ")


def commits(rev_range):
    """[(short hash, subject, body)], newest first."""
    out = subprocess.run(["git", "log", "--no-merges", "-z", "--format=%h%x00%s%x00%b", rev_range],
                         check=True, stdout=subprocess.PIPE).stdout.decode("utf-8", "replace")
    if not out:
        return []
    fields = out.removesuffix("\0").split("\0")
    if len(fields) % 3:
        sys.exit(f"release-changes: cannot read the output of git log {rev_range}")
    return [tuple(fields[i:i + 3]) for i in range(0, len(fields), 3)]


def breaking_texts(body):
    """The text of each BREAKING CHANGE footer, as a list of paragraphs (and list items)."""
    texts, new = [], False
    for line in body.splitlines():
        m = BREAKING_FOOTER.match(line)
        if m:
            texts.append([m[1].strip()])
            new = False
        elif OTHER_FOOTER.match(line):
            texts.append(None)
        elif texts and texts[-1] is not None:
            # Join wrapped lines: GitHub shows a line end in release notes as a line break.
            if not line.strip():
                new = True
            elif new or LIST_ITEM.match(line):
                texts[-1].append(line.strip())
                new = False
            else:
                texts[-1][-1] = f"{texts[-1][-1]} {line.strip()}".strip()
    return [[p for p in t if p] for t in texts if t is not None]


def escape_text(text):
    """Escape plain text outside code spans. A backslash too, or it would undo the one after it."""
    # GitHub finds mentions after it has resolved escapes, so `\@` does not stop one: a zero-width
    # space after the `@` does.
    return re.sub(r"[\\<\[\]]", r"\\\g<0>", text).replace("@", "@&#8203;")


def escape(text):
    """`text`, one line of a commit message, as Markdown that shows it as it is; code spans stay."""
    out, at = "", 0
    for span in CODE_SPAN.finditer(text):
        out += escape_text(text[at:span.start()]) + span[0]
        at = span.end()
    return out + escape_text(text[at:])


def render(log, max_bytes, compare=""):
    log = [c for c in log if not RELEASE_COMMIT.match(c[1])]
    if not log:
        return None
    breaking, others = [], []
    for short, subject, body in log:
        texts = breaking_texts(body)
        if texts or BREAKING_SUBJECT.match(subject):
            breaking.append(f"- {escape(subject)} ({short})\n"
                            + "".join(f"\n  {escape(p)}\n" for text in texts for p in text))
        else:
            others.append(f"- {escape(subject)} ({short})\n")
    out = ""
    if breaking:
        out += "#### Breaking changes\n\n" + "\n".join(breaking) + "\n"
        if others:
            out += "#### Other changes\n\n"

    def cut(n):
        """The line for n commits left out."""
        where = f": see [all of them]({compare})" if compare else ""
        return f"- ... and {n} older commits that do not fit here{where}.\n"

    size = len(out.encode())
    if size + sum(len(o.encode()) for o in others) > max_bytes:
        size += len(cut(len(others)).encode())  # room for the longest such line
        if size > max_bytes:
            sys.exit(f"release-changes: the breaking changes alone need more than {max_bytes} bytes")
        kept = 0
        while size + len(others[kept].encode()) <= max_bytes:
            size += len(others[kept].encode())
            kept += 1
        others = others[:kept] + [cut(len(others) - kept)]
    return (out + "".join(others)).rstrip("\n") + "\n"


def main():
    if len(sys.argv) not in (3, 4):
        sys.exit("usage: release_changes.py <git range> <max bytes> [<compare URL>]")
    text = render(commits(sys.argv[1]), int(sys.argv[2]), *sys.argv[3:])
    sys.stdout.write("- No changes.\n" if text is None else text)


if __name__ == "__main__":
    main()
