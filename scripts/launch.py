#!/usr/bin/env python3
"""Start the native manager with a compatible, installation-owned Python."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]


def main():
    binary = Path(os.environ.get('HERMES_SESSIONS_BINARY', str(ROOT / 'target/release/hermes-sessions')))
    if not binary.is_file():
        print('hermes-sessions: native binary is missing; run cargo build --release in ' + str(ROOT), file=sys.stderr)
        return 2
    python = os.environ.get('HERMES_SESSIONS_PYTHON')
    if not python:
        try:
            resolved = subprocess.run(['hermes', '--print-runtime-command'], capture_output=True, text=True, timeout=8, check=True)
            command = json.loads(resolved.stdout)
            if not isinstance(command, list) or not command or not isinstance(command[0], str):
                raise ValueError('invalid runtime descriptor')
            python = command[0]
        except (OSError, ValueError, subprocess.SubprocessError):
            print('hermes-sessions: cannot resolve Hermes Python; set HERMES_SESSIONS_PYTHON to a compatible interpreter.', file=sys.stderr)
            return 2
    python = shutil.which(python)
    if not python:
        print('hermes-sessions: configured Python executable is unavailable.', file=sys.stderr)
        return 2
    python = str(Path(python).resolve())
    env = os.environ.copy()
    env['HERMES_SESSIONS_PYTHON'] = python
    env['PATH'] = str(Path(python).parent) + os.pathsep + env.get('PATH', '')
    os.execvpe(str(binary), [str(binary), *sys.argv[1:]], env)


if __name__ == '__main__':
    raise SystemExit(main())
