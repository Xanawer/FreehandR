"""Harbor host adapter. The task container needs only Bash and the uploaded Rust executable."""

from __future__ import annotations

import asyncio
import json
import os
import shlex
import shutil
import tempfile
import time
import tomllib
from contextlib import suppress
from pathlib import Path, PurePosixPath

try:
    from harbor.agents.base import BaseAgent
    from harbor.environments.base import BaseEnvironment
    from harbor.models.agent.context import AgentContext
except ImportError as exc:
    raise ImportError("Install harbor on the benchmark host with Python 3.12 or newer.") from exc

PROJECT = Path(__file__).resolve().parents[1]


class FreehandAgent(BaseAgent):
    def __init__(self, logs_dir: Path, model_name=None, logger=None, mcp_servers=None, skills_dir=None, *,
                 binary=None, session_root="/freehand", extra_env=None, load_trajectory=None,
                 environment_logs_dir=None, skip_model_parsing=False, **options):
        super().__init__(logs_dir, model_name, logger, mcp_servers, skills_dir, extra_env=extra_env,
                         load_trajectory=load_trajectory, environment_logs_dir=environment_logs_dir,
                         skip_model_parsing=skip_model_parsing)
        self.binary = Path(binary or os.environ.get("FREEHAND_HARBOR_BIN") or PROJECT / "target/release/freehand")
        self.root = str(PurePosixPath(session_root))
        if (not self.root.startswith("/") or not self.root.strip("/") or ".." in PurePosixPath(self.root).parts
                or "\n" in self.root or "\0" in self.root):
            raise ValueError("session_root must be an absolute trial directory")
        self.overrides = options
        self._version = tomllib.loads((PROJECT / "Cargo.toml").read_text("utf-8"))["package"]["version"].split("-")[0]
        self._user = "an unknown user"

    @staticmethod
    def name() -> str:
        return "freehand"

    def version(self) -> str:
        return self._version

    async def _root(self, environment: BaseEnvironment) -> str:
        # Test writability as the image's own USER. Quote the custom path literally, including dollar signs.
        roots = [shlex.quote(self.root), '"$HOME/.freehand/session"', "/tmp/.freehand/session",
                 "/var/tmp/.freehand/session"]
        probe = "for r in " + " ".join(roots) + r"""; do
            case "$r" in /*) ;; *) continue ;; esac
            [ ! -e "$r/config.json" ] && [ ! -e "$r/task.md" ] && [ ! -e "$r/transcript.json" ] &&
            [ ! -e "$r/.state/meta.json" ] && [ ! -e "$r/src/freehand" ] || continue
            mkdir -p "$r/src" "$r/log" "$r/.state" 2>/dev/null &&
            t=$(mktemp -d "$r/.state/.check.XXXXXXXX" 2>/dev/null) && rmdir "$t" &&
            { printf '%s\n' "$r"; exit 0; }
        done; exit 1"""
        result = await environment.exec(probe)
        if result.return_code or not (result.stdout or "").strip():
            raise RuntimeError("Freehand could not find a writable, unused trial directory")
        return result.stdout.rstrip("\n").splitlines()[-1]

    async def _upload(self, environment: BaseEnvironment, path: Path, name: str, mode: str) -> None:
        # docker cp may leave the upload owned by root. Copy it as the task user from a private directory.
        stage = await environment.exec(f"umask 077; mktemp -d {shlex.quote(self.root)}/.upload.XXXXXXXX")
        if stage.return_code or not (stage.stdout or "").strip():
            raise RuntimeError("Could not stage the Freehand upload")
        folder = stage.stdout.rstrip("\n").splitlines()[-1]
        source = f"{folder}/input"
        target = shlex.quote(f"{self.root}/{name}")
        try:
            await environment.upload_file(path, source)
            install = await environment.exec(
                f"set -C; umask 077; cat {shlex.quote(source)} > {target} && chmod {mode} {target}"
            )
            if install.return_code:
                raise RuntimeError(f"Could not install {name} in the trial directory")
        finally:
            await environment.exec(f"rm -f {shlex.quote(source)}; rmdir {shlex.quote(folder)}")

    async def setup(self, environment: BaseEnvironment) -> None:
        if not self.binary.is_file():
            raise RuntimeError("Build Freehand for the task image and set FREEHAND_HARBOR_BIN. See docs/harbor.md.")
        user = await environment.exec("id -un 2>/dev/null || id -u")
        self._user = (user.stdout or "").strip() or self._user
        self.root = await self._root(environment)
        with tempfile.TemporaryDirectory() as td:
            exe = Path(td) / "freehand"
            shutil.copyfile(self.binary, exe)
            exe.chmod(0o755)
            await self._upload(environment, exe, "src/freehand", "700")
        check = await environment.exec("command -v bash >/dev/null && ./src/freehand --version", cwd=self.root)
        if check.return_code or not (check.stdout or "").startswith("freehand "):
            raise RuntimeError("The task needs Bash and a compatible Freehand binary. See docs/harbor.md.")
        self._version = check.stdout.strip().split()[-1].split("-")[0]

    async def _refresh(self, environment: BaseEnvironment, context: AgentContext, start: float) -> None:
        result = await environment.exec("cat .state/meta.json 2>/dev/null", cwd=self.root)
        if result.return_code or not (result.stdout or "").strip():
            return
        meta = json.loads(result.stdout)
        context.n_input_tokens = int(meta.get("input_tokens") or 0)
        context.n_cache_tokens = int(meta.get("cached_tokens") or 0)
        context.n_output_tokens = int(meta.get("output_tokens") or 0)
        # An unpriced call leaves the runtime's running total at zero or a partial sum.
        if not meta.get("cost_known", True):
            meta["cost_usd"] = None
        context.cost_usd = meta.get("cost_usd")
        meta.pop("t0", None)
        context.metadata = {"harness": self.name(), "version": self.version(), **meta,
                            "run_elapsed_s": round(time.monotonic() - start, 1), "logs": str(self.logs_dir / "harness")}

    async def _poll(self, environment, context, start):
        while True:
            await asyncio.sleep(60)
            with suppress(Exception):
                await self._refresh(environment, context, start)

    async def run(self, instruction: str, environment: BaseEnvironment, context: AgentContext) -> None:
        start = time.monotonic()
        request = {"user": self._user, "model": self.model_name, "instruction": instruction,
                   "overrides": self.overrides}
        with tempfile.TemporaryDirectory() as td:
            trial = Path(td) / "trial.json"
            trial.write_text(json.dumps(request), encoding="utf-8")
            trial.chmod(0o644)
            await self._upload(environment, trial, ".state/trial.json", "600")
        env = {"FREEHAND_SESSION": self.root}
        setup = await environment.exec(
            "./src/freehand run --prepare-harbor < .state/trial.json; rc=$?; rm -f .state/trial.json; exit $rc",
            cwd=self.root, env=env,
        )
        if setup.return_code:
            raise RuntimeError("Could not prepare Freehand. Check the agent options and the trial folder.")
        poller = asyncio.create_task(self._poll(environment, context, start))
        try:
            result = await environment.exec(
                "exec ./src/freehand run 2>>log/stderr.log", cwd=self.root, env={**self.extra_env, **env}
            )
            self.logger.info("Freehand exited with status %s", result.return_code)
        finally:
            poller.cancel()
            with suppress(asyncio.CancelledError, Exception):
                await poller
            try:
                await self._refresh(environment, context, start)
            except Exception:
                self.logger.warning("Could not read Freehand's final usage")
            try:
                await environment.download_dir(self.root, self.logs_dir / "harness")
            except Exception:
                self.logger.warning("Could not download the Freehand trial")
