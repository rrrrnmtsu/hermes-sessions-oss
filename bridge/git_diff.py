"""r13-diff: read-only per-session diff review (bridge op ``git_diff``).

Two views of a session's working directory on its own host: ``worktree``
(staged, unstaged and untracked changes) and ``branch`` (HEAD against its
merge-base with the default/upstream branch).

Strictly read-only git: only status/diff/merge-base/rev-parse/symbolic-ref
and ``log -1`` run, as argv lists with ``--no-pager``, ``core.pager=cat``,
``core.fsmonitor=false`` (a repository's fsmonitor would run a command),
``--no-ext-diff``/``--no-textconv`` on diffs, ``GIT_OPTIONAL_LOCKS=0`` so
status never rewrites the index, inherited ``GIT_*`` variables dropped, a
bounded wall-clock budget and capped output. Nothing stages, commits,
checks out, stashes or resets.

Stdlib only and free of package imports: the same file runs on remote hosts
as ``python3 -c <this source>`` with ``{cwd, mode}`` on stdin (REMOTE_SOURCE).
"""

import json
import os
import re
import selectors
import shutil
import signal
import subprocess
import sys
import tempfile
import time

MODES = ("worktree", "branch")
SECTIONS = ("staged", "unstaged", "untracked", "branch")
STATUSES = ("M", "A", "D", "R", "C", "T", "U", "?")
READ_ONLY_SUBCOMMANDS = frozenset({"status", "diff", "merge-base", "rev-parse", "symbolic-ref", "log"})
GIT = "git"
BUDGET_SECONDS = 20.0
MAX_OUTPUT_BYTES = 4 * 1024 * 1024
MAX_FILES = 1000
MAX_UNTRACKED = 300
MAX_LINE_CHARS = 400
# JSON-encoded size of every hunk line together: keeps the response well
# under the native 4 MiB stdout bound even for escaped non-ASCII text.
MAX_LINE_BUDGET = 2_000_000
MAX_PATH_BYTES = 4096
MAX_TEXT_CHARS = 200

_CONTROL = re.compile(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)?|\x1b|[\x00-\x08\x0a-\x1f\x7f-\x9f]")
_BAD_PATH = re.compile(r"[\x00-\x1f\x7f-\x9f]")
_HUNK = re.compile(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@")
_SAFETY = ("--no-pager", "-c", "core.pager=cat", "-c", "core.fsmonitor=false", "-c", "color.ui=false",
           "-c", "core.quotePath=false", "-c", "diff.noprefix=false")
_DIFF_FLAGS = ("--no-color", "--no-ext-diff", "--no-textconv", "-M", "--src-prefix=a/", "--dst-prefix=b/")


def validate_root(value):
    """An absolute literal path without traversal or shell expansion."""
    if (not isinstance(value, str) or not value.startswith("/") or len(value.encode("utf-8")) > MAX_PATH_BYTES
            or re.search(r"[\x00-\x1f\x7f-\x9f$`~]", value)
            or any(p in (".", "..") for p in value.split("/"))):
        raise ValueError("cwd must be an absolute literal path without traversal or expansion")
    return value


def validate_mode(value):
    if value not in MODES:
        raise ValueError("mode must be worktree or branch")
    return value


def clean(text, limit=MAX_TEXT_CHARS):
    """One display line: control sequences stripped (tabs kept), bounded."""
    if not isinstance(text, str):
        return None
    text = _CONTROL.sub("", text)
    return text if len(text) <= limit else text[:limit] + "…"


def valid_path(path):
    return (isinstance(path, str) and path and not path.startswith("/")
            and len(path.encode("utf-8")) <= MAX_PATH_BYTES and not _BAD_PATH.search(path)
            and not any(p in (".", "..") for p in path.split("/")))


def _env(index_file=None):
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.update(GIT_OPTIONAL_LOCKS="0", GIT_TERMINAL_PROMPT="0", GIT_PAGER="cat", PAGER="cat",
               GIT_NO_REPLACE_OBJECTS="1", LC_ALL="C")
    if index_file:
        env["GIT_INDEX_FILE"] = index_file
    return env


def _argv(cwd, args):
    if not args or args[0] not in READ_ONLY_SUBCOMMANDS:
        raise ValueError("refused git subcommand")
    if args[0] == "log" and "-1" not in args:
        raise ValueError("refused git log without -1")
    return [GIT, *_SAFETY, "-C", cwd, *args]


class GitFailed(Exception):
    def __init__(self, code, stderr):
        super().__init__(stderr)
        self.code, self.stderr = code, stderr


def _run_git(cwd, args, deadline, cap=MAX_OUTPUT_BYTES, index_file=None):
    """(stdout bytes, truncated). Kills the whole process group at the
    deadline or once stdout passes *cap*."""
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise ValueError("git timed out")
    try:
        proc = subprocess.Popen(_argv(cwd, args), stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                stderr=subprocess.PIPE, env=_env(index_file), start_new_session=True)
    except OSError as exc:
        raise ValueError("git is not installed") from exc
    out, err, truncated, timed_out = bytearray(), bytearray(), False, False
    sel = selectors.DefaultSelector()
    sel.register(proc.stdout, selectors.EVENT_READ, "out")
    sel.register(proc.stderr, selectors.EVENT_READ, "err")
    try:
        while sel.get_map():
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                timed_out = True
                break
            for key, _ in sel.select(timeout=min(remaining, 0.5)):
                chunk = os.read(key.fileobj.fileno(), 65536)
                if not chunk:
                    sel.unregister(key.fileobj)
                elif key.data == "out":
                    out.extend(chunk)
                    if len(out) > cap:
                        del out[cap:]
                        truncated = True
                        sel.unregister(key.fileobj)
                elif len(err) < 4096:
                    err.extend(chunk[:4096 - len(err)])
            if truncated:
                break
    finally:
        sel.close()
        if timed_out or truncated:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                pass
        try:
            proc.wait(timeout=2)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                pass
            proc.wait(timeout=2)
        proc.stdout.close()
        proc.stderr.close()
    if timed_out:
        raise ValueError("git timed out")
    if not truncated and proc.returncode != 0:
        raise GitFailed(proc.returncode, err.decode("utf-8", "replace"))
    return bytes(out), truncated


def _text(cwd, args, deadline):
    """Trimmed one-line output, or None when git says no (exit != 0)."""
    try:
        out, _ = _run_git(cwd, args, deadline, 64 * 1024)
    except GitFailed:
        return None
    return out.decode("utf-8", "replace").strip() or None


def _numstat(raw):
    """[(added|None, deleted|None, path, old_path|None)] from ``--numstat -z``."""
    parts = raw.decode("utf-8", "replace").split("\0")
    entries, i = [], 0
    while i < len(parts):
        item = parts[i]
        i += 1
        if not item:
            continue
        fields = item.split("\t", 2)
        if len(fields) != 3:
            raise ValueError("could not parse git diff output")
        added, deleted, path = fields
        old = None
        if path == "":  # rename/copy: old and new follow as their own fields
            if i + 1 >= len(parts):
                raise ValueError("could not parse git diff output")
            old, path = parts[i], parts[i + 1]
            i += 2
        num = lambda s: int(s) if s.isdigit() else None  # noqa: E731
        entries.append((num(added), num(deleted), path, old))
    return entries


class _Budget:
    def __init__(self):
        self.left = MAX_LINE_BUDGET
        self.truncated = False

    def take(self, line):
        cost = len(json.dumps(line))
        if cost > self.left:
            self.truncated = True
            return False
        self.left -= cost
        return True


def _blocks(raw):
    """Per-file patch blocks: (header lines, [hunk dicts])."""
    blocks, cur = [], None
    for line in raw.decode("utf-8", "replace").split("\n"):
        if line.startswith("diff --git "):
            cur = {"header": [line], "hunks": []}
            blocks.append(cur)
        elif cur is None:
            continue
        elif line.startswith("@@"):
            m = _HUNK.match(line)
            if not m:
                continue
            cur["hunks"].append({"header": line, "old_start": int(m[1]),
                                 "old_lines": int(m[2]) if m[2] is not None else 1,
                                 "new_start": int(m[3]), "new_lines": int(m[4]) if m[4] is not None else 1,
                                 "lines": []})
        elif cur["hunks"]:
            if line[:1] in (" ", "+", "-", "\\"):
                cur["hunks"][-1]["lines"].append(line)
        else:
            cur["header"].append(line)
    return blocks


def _status_of(header):
    for line in header:
        if line.startswith("new file mode"):
            return "A"
        if line.startswith("deleted file mode"):
            return "D"
        if line.startswith("rename from"):
            return "R"
        if line.startswith("copy from"):
            return "C"
    return "M"


def _section(cwd, rev_args, section, deadline, budget, index_file=None):
    numstat_raw, ns_cut = _run_git(cwd, ["diff", *_DIFF_FLAGS, "--numstat", "-z", *rev_args], deadline,
                                   index_file=index_file)
    entries = _numstat(numstat_raw)[:MAX_FILES]
    if not entries:
        return [], ns_cut
    patch_raw, cut = _run_git(cwd, ["diff", *_DIFF_FLAGS, "--unified=3", *rev_args], deadline,
                              index_file=index_file)
    blocks = _blocks(patch_raw)
    if not cut and len(blocks) != len(entries):
        raise ValueError("could not parse git diff output")
    files = []
    for idx, (added, deleted, path, old) in enumerate(entries):
        block = blocks[idx] if idx < len(blocks) else None
        binary = added is None and deleted is None
        hunks = []
        if block and not binary:
            for h in block["hunks"]:
                kept = []
                for line in h["lines"]:
                    line = clean(line, MAX_LINE_CHARS)
                    if not budget.take(line):
                        break
                    kept.append(line)
                hunks.append({**h, "header": clean(h["header"], MAX_LINE_CHARS), "lines": kept})
                if budget.truncated:
                    break
        status = "R" if old else (_status_of(block["header"]) if block else "M")
        files.append({"path": path, "old_path": old, "status": status, "section": section,
                      "added": added, "deleted": deleted, "binary": binary, "hunks": hunks})
    return files, cut or ns_cut or len(_numstat(numstat_raw)) > MAX_FILES


class _private_index:
    """A throwaway copy of the repository's index for the worktree diffs:
    ``git diff`` refreshes a stat-dirty index and writes it back even with
    GIT_OPTIONAL_LOCKS=0, so it only ever gets this copy. A split index
    (shared index files beside the real one) cannot be copied this way and
    is refused rather than risk a write."""

    def __init__(self, cwd, deadline):
        self.cwd, self.deadline, self.dir = cwd, deadline, None

    def __enter__(self):
        git_dir = _text(self.cwd, ["rev-parse", "--absolute-git-dir"], self.deadline)
        if not git_dir or not git_dir.startswith("/"):
            raise ValueError("not a git repository")
        self.dir = tempfile.mkdtemp(prefix="hs-diff-")
        copy = os.path.join(self.dir, "index")
        source = os.path.join(git_dir, "index")
        try:
            with open(source, "rb") as f:
                data = f.read(256 * 1024 * 1024 + 1)
        except FileNotFoundError:
            return copy  # nothing staged yet: git starts from an empty index
        if len(data) > 256 * 1024 * 1024:
            raise ValueError("index too large to review")
        if any(n.startswith("sharedindex.") for n in os.listdir(git_dir)):
            raise ValueError("split index is not supported")
        with open(copy, "wb") as f:
            f.write(data)
        return copy

    def __exit__(self, *exc):
        if self.dir:
            shutil.rmtree(self.dir, ignore_errors=True)
        return False


def _untracked(cwd, deadline):
    raw, cut = _run_git(cwd, ["status", "--porcelain=v1", "-z", "--untracked-files=normal"], deadline)
    parts = raw.decode("utf-8", "replace").split("\0")
    out, skip = [], False
    for item in parts:
        if skip:
            skip = False
            continue
        if len(item) < 4:
            continue
        code, path = item[:2], item[3:]
        if code[0] in "RC":
            skip = True  # the original path follows as its own field
        if code == "??":
            out.append({"path": path, "old_path": None, "status": "?", "section": "untracked",
                        "added": None, "deleted": None, "binary": False, "hunks": []})
    return out[:MAX_UNTRACKED], cut or len(out) > MAX_UNTRACKED


def _head(cwd, deadline):
    line = _text(cwd, ["log", "-1", "--format=%h%x1f%s"], deadline)
    if not line or "\x1f" not in line:
        return None
    sha, subject = line.split("\x1f", 1)
    return {"sha": clean(sha, 64), "subject": clean(subject)}


_BASE_CANDIDATES = ("refs/remotes/origin/main", "refs/remotes/origin/master", "refs/heads/main",
                    "refs/heads/master")


def _base_ref(cwd, deadline, branch):
    origin = _text(cwd, ["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"], deadline)
    candidates = ([origin] if origin else []) + list(_BASE_CANDIDATES)
    for ref in candidates:
        if branch and ref == f"refs/heads/{branch}":
            continue  # a branch is not its own base
        if _text(cwd, ["rev-parse", "--verify", "--quiet", ref + "^{commit}"], deadline):
            return ref
    upstream = _text(cwd, ["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{upstream}"], deadline)
    return upstream


def _short_ref(ref):
    for prefix in ("refs/heads/", "refs/remotes/"):
        if ref.startswith(prefix):
            return ref[len(prefix):]
    return ref


def collect(cwd, mode, budget_seconds=None):
    """The diff view of *cwd* (already validated) in *mode*."""
    validate_root(cwd)
    validate_mode(mode)
    if not os.path.isdir(cwd):
        raise ValueError("cwd is not a directory")
    deadline = time.monotonic() + (budget_seconds or BUDGET_SECONDS)
    root = _text(cwd, ["rev-parse", "--show-toplevel"], deadline)
    if not root:
        raise ValueError("not a git repository")
    branch = _text(cwd, ["symbolic-ref", "--quiet", "--short", "HEAD"], deadline)
    head = _head(cwd, deadline)
    budget = _Budget()
    base = None
    if mode == "worktree":
        with _private_index(cwd, deadline) as index_file:
            staged, c1 = _section(cwd, ["--cached"], "staged", deadline, budget, index_file)
            unstaged, c2 = _section(cwd, [], "unstaged", deadline, budget, index_file)
        untracked, c3 = _untracked(cwd, deadline)
        files, cut = staged + unstaged + untracked, c1 or c2 or c3
    else:
        if head is None:
            raise ValueError("no commits yet")
        ref = _base_ref(cwd, deadline, branch)
        if not ref:
            raise ValueError("no base branch (origin/HEAD, main, master or an upstream) found")
        try:
            mb, _ = _run_git(cwd, ["merge-base", "HEAD", ref], deadline, 4096)
        except GitFailed as exc:
            raise ValueError("no common ancestor with the base branch") from exc
        mb = mb.decode("ascii", "replace").strip()
        if not re.fullmatch(r"[0-9a-f]{7,64}", mb):
            raise ValueError("no common ancestor with the base branch")
        files, cut = _section(cwd, [mb, "HEAD"], "branch", deadline, budget)
        base = {"ref": clean(_short_ref(ref)), "sha": mb[:12]}
    files = [f for f in files if valid_path(f["path"]) and (f["old_path"] is None or valid_path(f["old_path"]))]
    return {"ok": True, "mode": mode, "repo_root": clean(root, MAX_PATH_BYTES), "branch": clean(branch),
            "head": head, "base": base, "files": files, "truncated": bool(cut or budget.truncated)}


# ------------------------------------------------------------ revalidation


def _int(v):
    return v if isinstance(v, int) and not isinstance(v, bool) and 0 <= v < 10**9 else None


def revalidate(result):
    """A remote result re-checked field by field: bad entries dropped, every
    string cleaned again, budgets enforced again."""
    if not isinstance(result, dict) or result.get("ok") is not True or not isinstance(result.get("files"), list):
        raise ValueError("remote diff failed")
    budget = _Budget()
    files = []
    for f in result["files"][:MAX_FILES + MAX_UNTRACKED]:
        if not isinstance(f, dict) or not valid_path(f.get("path")):
            continue
        old = f.get("old_path")
        if old is not None and not valid_path(old):
            continue
        if f.get("section") not in SECTIONS or f.get("status") not in STATUSES:
            continue
        hunks = []
        for h in f.get("hunks") or []:
            if not isinstance(h, dict) or not isinstance(h.get("lines"), list) or budget.truncated:
                continue
            nums = [_int(h.get(k)) for k in ("old_start", "old_lines", "new_start", "new_lines")]
            if None in nums or not isinstance(h.get("header"), str):
                continue
            kept = []
            for line in h["lines"]:
                line = clean(line, MAX_LINE_CHARS) if isinstance(line, str) else None
                if line is None or line[:1] not in (" ", "+", "-", "\\"):
                    continue
                if not budget.take(line):
                    break
                kept.append(line)
            hunks.append({"header": clean(h["header"], MAX_LINE_CHARS), "old_start": nums[0], "old_lines": nums[1],
                          "new_start": nums[2], "new_lines": nums[3], "lines": kept})
        files.append({"path": f["path"], "old_path": old, "status": f["status"], "section": f["section"],
                      "added": _int(f.get("added")), "deleted": _int(f.get("deleted")),
                      "binary": f.get("binary") is True, "hunks": hunks})

    def ref(v, keys):
        return {k: clean(v.get(k)) for k in keys} if isinstance(v, dict) else None

    mode = result.get("mode")
    return {"ok": True, "mode": mode if mode in MODES else None,
            "repo_root": clean(result.get("repo_root"), MAX_PATH_BYTES), "branch": clean(result.get("branch")),
            "head": ref(result.get("head"), ("sha", "subject")), "base": ref(result.get("base"), ("ref", "sha")),
            "files": files, "truncated": bool(result.get("truncated")) or budget.truncated}


def remote_command(connection, cwd, mode, config):
    """(ssh argv, stdin payload): a fixed ``python3 -c`` source; the cwd and
    mode ride on stdin."""
    from bridge import transport  # not available (nor needed) in the remote copy

    alias = (config.get("ssh_aliases") or {}).get(connection["id"])
    if connection.get("kind") == "remote" and not alias:
        raise transport.UnsupportedRoute("remote connection has no ssh alias")
    timeout = config.get("ssh_timeout_seconds", 12)
    argv = transport.build_ssh_cli_argv(connection, alias, timeout, ["python3", "-c", REMOTE_SOURCE])
    return argv, {"cwd": cwd, "mode": mode}


def diff_on_host(connection, cwd, mode, config):
    from bridge import transport

    validate_root(cwd)
    validate_mode(mode)
    if connection.get("kind") == "local":
        return collect(cwd, mode)
    argv, payload = remote_command(connection, cwd, mode, config)
    result = transport.run_probe_over_ssh(argv, payload, config.get("ssh_timeout_seconds", 12) + BUDGET_SECONDS)
    if isinstance(result, dict) and result.get("ok") is False:
        raise ValueError(clean(result.get("error")) or "remote diff failed")
    return revalidate(result)


def _remote_main():
    try:
        req = json.load(sys.stdin)
        out = collect(validate_root(req.get("cwd")), validate_mode(req.get("mode")))
    except (ValueError, AttributeError, TypeError) as exc:
        out = {"ok": False, "error": str(exc)}
    except GitFailed:
        out = {"ok": False, "error": "git failed"}
    print(json.dumps(out))


def _remote_source():
    with open(os.path.abspath(__file__), encoding="utf-8") as f:
        return f.read() + "\n_remote_main()\n"


REMOTE_SOURCE = _remote_source() if "__file__" in globals() else None
