"""Handshake only. Run a fresh worker with empty profiles, without model requests."""
import asyncio
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

root = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(root))


async def smoke():
    from avs import claudecode, codex, stdio
    if stdio._mode != "rust" or not stdio._lib:
        raise RuntimeError("Native supervision is required for this check")
    codex_host = codex.Bridge(shutil.which("codex"), os.getcwd())
    hub = claudecode.Hub(shutil.which("claude"))
    session = await hub.chat(None, os.getcwd(), mode="default")
    failures = []
    for name, provider, shutdown in [("Codex", codex_host, codex_host.close), ("Claude", session, hub.close)]:
        try:
            await asyncio.wait_for(provider.ensure(), 20)
            if not provider.running() or not isinstance(provider.proc, stdio._Process):
                raise RuntimeError("No live native child")
            print(name, "initialized", flush=True)
        except Exception as exc:
            print(name, "startup failed", type(exc).__name__, flush=True)
            failures.append(name)
        finally:
            await shutdown()
            if provider.running():
                raise RuntimeError("Child still running")
            print(name, "stopped", flush=True)
    if failures:
        raise SystemExit(1)


if __name__ == "__main__":
    if sys.argv[1:] == ["--worker"]:
        import uvloop
        with asyncio.Runner(loop_factory=uvloop.new_event_loop) as runner:
            runner.run(smoke())
    else:
        with tempfile.TemporaryDirectory() as profile:
            env = dict(HOME=profile, PATH=os.environ["PATH"], LANG="C.UTF-8",
                       CODEX_HOME=profile + "/.codex", CLAUDE_CONFIG_DIR=profile + "/.claude",
                       CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1", DISABLE_AUTOUPDATER="1")
            for folder in [env["CODEX_HOME"], env["CLAUDE_CONFIG_DIR"]]:
                Path(folder).mkdir()
            result = subprocess.run([sys.executable, str(Path(__file__).resolve()), "--worker"], cwd=profile, env=env)
            raise SystemExit(result.returncode)
