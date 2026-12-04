#!/usr/bin/env python3
"""Adapt YYLO's shell service arguments to the shared Antigravity ACP client."""
import argparse
import os
from pathlib import Path
import tempfile


def main():
    parser = argparse.ArgumentParser(allow_abbrev=False)
    prompt = parser.add_mutually_exclusive_group(required=True)
    prompt.add_argument("-p", "--prompt")
    prompt.add_argument("-pp", "--prompt-file", type=Path)
    parser.add_argument("-m", "--model", default="auto")
    parser.add_argument("--resume")
    parser.add_argument("--verbose", action="store_true")
    args = parser.parse_args()
    command = ["node", str(Path(__file__).resolve().with_name("antigravity-acp.mjs"))]
    if args.model != "auto":
        command.extend(["--model", args.model])
    if args.resume:
        command.extend(["--session", args.resume])
    capture = os.environ.pop("JUNO_SUBAGENT_CAPTURE_PATH", None)
    if capture:
        command.extend(["--capture-file", capture])
    os.environ.pop("JUNO_INSTRUCTION", None)
    # Replace this process so cancellation reaches the ACP client directly.
    with tempfile.TemporaryFile() as stream:
        stream.write(args.prompt_file.read_bytes() if args.prompt_file else args.prompt.encode())
        stream.seek(0)
        os.dup2(stream.fileno(), 0)
        os.chdir(os.environ.get("JUNO_PROJECT_PATH") or ".")
        os.execvp(command[0], command)


if __name__ == "__main__":
    main()
