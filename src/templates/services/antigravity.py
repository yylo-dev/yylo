#!/usr/bin/env python3
"""Adapt YYLO's shell service arguments to the shared Antigravity ACP client or Pi live UI."""
import argparse
import json
import os
from pathlib import Path
import shlex
import signal
import subprocess
import sys
import tempfile
from typing import Optional


def _resolve_pi_extension_path() -> Optional[Path]:
    env_override = os.environ.get("YYLO_ANTIGRAVITY_PI_EXTENSION", "").strip()
    candidates = []
    if env_override:
        candidates.append(Path(env_override))
    script_path = Path(__file__).resolve()
    candidates.append(script_path.parent.parent / "extensions" / "pi" / "antigravity.js")
    for candidate in candidates:
        if candidate.is_file():
            return candidate
    return None


def _capture_reported_error(capture_path: Optional[Path]) -> bool:
    if not capture_path or not capture_path.is_file():
        return False
    try:
        raw = capture_path.read_text(encoding="utf-8").strip()
        if not raw:
            return False
        parsed = json.loads(raw)
        return parsed.get("is_error") is True or parsed.get("subtype") == "error"
    except Exception:
        return False


def _run_live(args: argparse.Namespace) -> int:
    extension_path = _resolve_pi_extension_path()
    if extension_path is None:
        print(
            "Error: Unable to locate bundled Antigravity Pi extension (extensions/pi/antigravity.js).",
            file=sys.stderr,
        )
        return 1

    extra_args = []
    if args.additional_args:
        try:
            extra_args = shlex.split(args.additional_args)
        except ValueError as exc:
            print(f"Error: Invalid --additional-args value: {exc}", file=sys.stderr)
            return 2

    live_manual = bool(args.live_manual)
    prompt_text: Optional[str] = None
    if args.prompt_file is not None:
        prompt_text = args.prompt_file.read_text(encoding="utf-8")
    elif args.prompt is not None:
        prompt_text = args.prompt

    if not live_manual and (prompt_text is None or not prompt_text.strip()):
        if args.resume or args.continue_conversation:
            live_manual = True
        else:
            print("Error: --prompt or --prompt-file is required unless --live-manual is set.", file=sys.stderr)
            return 2

    cwd = Path(args.cd or os.environ.get("JUNO_PROJECT_PATH") or ".").resolve()

    capture_env = os.environ.get("JUNO_SUBAGENT_CAPTURE_PATH")
    capture_path: Optional[Path] = Path(capture_env) if capture_env else None
    temp_capture_path: Optional[Path] = None
    if capture_path is not None:
        try:
            capture_path.unlink(missing_ok=True)
        except OSError:
            pass
    elif not live_manual:
        fd, temp_name = tempfile.mkstemp(prefix="juno-antigravity-capture-", suffix=".json")
        os.close(fd)
        temp_capture_path = Path(temp_name)
        temp_capture_path.unlink(missing_ok=True)
        capture_path = temp_capture_path

    command = [
        "pi",
        "--no-extensions",
        "--no-skills",
        "--no-prompt-templates",
        "--no-tools",
        "-e",
        str(extension_path),
        "--provider",
        "yylo-antigravity",
        "--model",
        "auto",
    ]
    if args.session_dir:
        session_dir = Path(args.session_dir)
        if not session_dir.is_absolute():
            session_dir = (cwd / session_dir).resolve()
        session_dir.mkdir(parents=True, exist_ok=True)
        command.extend(["--session-dir", str(session_dir)])
    if args.continue_conversation and not args.resume:
        command.append("--continue")
    if extra_args:
        command.extend(extra_args)
    if not live_manual and prompt_text is not None:
        command.extend(["--", prompt_text])

    env = os.environ.copy()
    env.pop("JUNO_INSTRUCTION", None)
    env.pop("JUNO_SUBAGENT_CAPTURE_PATH", None)
    if args.model and args.model != "auto":
        env["YYLO_ANTIGRAVITY_MODEL"] = args.model
    if args.resume:
        env["YYLO_ANTIGRAVITY_SESSION"] = args.resume
    if args.session_file:
        session_file = Path(args.session_file)
        if not session_file.is_absolute():
            session_file = (cwd / session_file).resolve()
        env["YYLO_ANTIGRAVITY_SESSION_FILE"] = str(session_file)
    if live_manual:
        env.pop("YYLO_ANTIGRAVITY_AUTO_EXIT", None)
    else:
        env["YYLO_ANTIGRAVITY_AUTO_EXIT"] = "1"
    if capture_path is not None:
        env["YYLO_ANTIGRAVITY_CAPTURE_FILE"] = str(capture_path)

    tty_stdin = None
    stdin_arg = None
    stdout_is_tty = hasattr(sys.stdout, "isatty") and sys.stdout.isatty()
    stdin_is_tty = hasattr(sys.stdin, "isatty") and sys.stdin.isatty()
    if stdout_is_tty and not stdin_is_tty:
        try:
            tty_stdin = open("/dev/tty", "r", encoding="utf-8", errors="ignore")
            stdin_arg = tty_stdin
        except OSError:
            stdin_arg = None
    elif not stdout_is_tty:
        stdin_arg = subprocess.DEVNULL

    process: Optional[subprocess.Popen] = None

    def _forward_signal(signum, _frame):
        if process is not None and process.poll() is None:
            try:
                process.send_signal(signum)
            except OSError:
                pass

    prev_sigint = signal.signal(signal.SIGINT, _forward_signal)
    prev_sigterm = signal.signal(signal.SIGTERM, _forward_signal)
    try:
        try:
            process = subprocess.Popen(command, cwd=str(cwd), env=env, stdin=stdin_arg)
        except FileNotFoundError:
            print("Error: 'pi' executable not found on PATH. Install Pi for --live mode.", file=sys.stderr)
            return 127
        returncode = process.wait()
        if returncode < 0:
            return 128 + abs(returncode)
        if returncode == 0 and not live_manual and _capture_reported_error(capture_path):
            return 1
        return returncode
    finally:
        signal.signal(signal.SIGINT, prev_sigint)
        signal.signal(signal.SIGTERM, prev_sigterm)
        if tty_stdin is not None:
            try:
                tty_stdin.close()
            except OSError:
                pass
        if temp_capture_path is not None:
            try:
                temp_capture_path.unlink(missing_ok=True)
            except OSError:
                pass


def main():
    parser = argparse.ArgumentParser(allow_abbrev=False)
    prompt = parser.add_mutually_exclusive_group(required=False)
    prompt.add_argument("-p", "--prompt")
    prompt.add_argument("-pp", "--prompt-file", type=Path)
    parser.add_argument("-m", "--model", default="auto")
    parser.add_argument("--resume")
    parser.add_argument("--continue", dest="continue_conversation", action="store_true")
    parser.add_argument("--cd")
    parser.add_argument("--live", action="store_true")
    parser.add_argument("--live-manual", action="store_true")
    parser.add_argument("--session-dir")
    parser.add_argument("--session-file")
    parser.add_argument("--thinking")
    parser.add_argument("--additional-args")
    parser.add_argument("--verbose", action="store_true")
    args = parser.parse_args()

    if args.live:
        raise SystemExit(_run_live(args))

    if args.prompt is None and args.prompt_file is None:
        parser.error("one of the arguments -p/--prompt -pp/--prompt-file is required")

    if args.verbose and args.thinking:
        print(
            f"Note: antigravity direct mode ignores --thinking={args.thinking} (select model via -m).",
            file=sys.stderr,
        )
    if args.verbose and args.additional_args:
        print(
            "Note: antigravity direct mode ignores --additional-args (supported with --live).",
            file=sys.stderr,
        )

    command = ["node", str(Path(__file__).resolve().with_name("antigravity-acp.mjs"))]
    if args.model != "auto":
        command.extend(["--model", args.model])
    if args.resume:
        command.extend(["--session", args.resume])
    if args.session_file:
        command.extend(["--session-file", args.session_file])
    capture = os.environ.pop("JUNO_SUBAGENT_CAPTURE_PATH", None)
    if capture:
        command.extend(["--capture-file", capture])
    os.environ.pop("JUNO_INSTRUCTION", None)
    # Replace this process so cancellation reaches the ACP client directly.
    with tempfile.TemporaryFile() as stream:
        stream.write(args.prompt_file.read_bytes() if args.prompt_file else args.prompt.encode())
        stream.seek(0)
        os.dup2(stream.fileno(), 0)
        os.chdir(args.cd or os.environ.get("JUNO_PROJECT_PATH") or ".")
        os.execvp(command[0], command)


if __name__ == "__main__":
    main()
