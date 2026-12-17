#!/usr/bin/env python3
"""SUDO_ASKPASS for AVS terminal sessions (avs/bin/sudo sets it): asks AVS, which asks the phone (avs/askpass.py), and
prints the password for sudo. Exits 1 (sudo then fails) on cancel, expiry, or when AVS cannot be reached."""
import json
import os
import socket
import sys


def main() -> int:
    sid, path = os.environ.get("AVS_TERM_SESSION", ""), os.environ.get("AVS_ASKPASS_SOCK", "")
    if not sid or not path:
        return 1
    try:
        with open(f"/proc/{os.getppid()}/cmdline", "rb") as f:
            argv = [a.decode(errors="replace") for a in f.read().split(b"\0") if a]
        while argv and (argv[0].endswith("sudo") or argv[0].startswith("-")):
            argv.pop(0)                     # the command sudo was asked to run, without sudo and its options
        command = " ".join(argv)
    except OSError:
        command = ""
    prompt = sys.argv[1] if len(sys.argv) > 1 else "Password:"
    try:
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.connect(path)
        s.sendall(json.dumps({"sid": sid, "prompt": prompt, "command": command}).encode() + b"\n")
        f = s.makefile("rb")
        reply = json.loads(f.readline() or b"{}")
    except (OSError, ValueError):
        return 1
    pw = reply.get("password")
    if not isinstance(pw, str):
        if reply.get("cancel"):
            # End the waiting sudo before it hears "no password": a failed conversation counts as a failed login
            # (pam_faillock locks the account after 3), but a sudo that is gone never records one. sudo's real uid is
            # ours, so it may be signalled; only our direct parent, and only when it is sudo.
            try:
                with open(f"/proc/{os.getppid()}/comm") as f:
                    if f.read().strip() == "sudo":
                        os.kill(os.getppid(), 9)
            except OSError:
                pass
        return 1
    sys.stdout.write(pw + "\n")
    sys.stdout.flush()
    return 0


if __name__ == "__main__":
    sys.exit(main())
