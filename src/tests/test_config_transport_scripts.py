"""Tests for portable DB config, transport env parity, and script conf resolution."""

from __future__ import annotations

import importlib
import os
import shutil
import subprocess
import sys
from pathlib import Path

import pytest
import yaml
from hydra import compose, initialize_config_dir

import zotmcp.main as main

REPO_ROOT = Path(__file__).resolve().parent.parent.parent
EXPECTED_CONF_DIR = (REPO_ROOT / "src" / "zotmcp" / "conf").resolve()
SCRIPTS_DIR = REPO_ROOT / "scripts"


class _StopAfterInitCapture(RuntimeError):
    """Sentinel raised at the external init_async boundary after capturing args."""


def test_dev_db_yaml_uses_portable_home_placeholder():
    """db/dev.yaml must use ${oc.env:HOME}, never a hardcoded user home path."""
    dev_yaml = EXPECTED_CONF_DIR / "db" / "dev.yaml"
    raw = yaml.safe_load(dev_yaml.read_text(encoding="utf-8"))
    persist_dir = raw["storage"]["zotero_vectors"]["persist_directory"]
    assert persist_dir == (
        "${oc.env:HOME}/.cache/buttermilk/chromadb/"
        "gs_prosocial-dev_data_zotero-prosocial-fulltext_files"
    )


@pytest.mark.parametrize(
    "config_name,overrides",
    [
        ("mcp", ["db=dev"]),
        ("zotero", ["+db=dev"]),
        ("vectorize", ["db=dev"]),
    ],
)
def test_dev_db_config_resolves_persist_directory_from_home(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    config_name: str,
    overrides: list[str],
):
    """db=dev resolves persist_directory relative to the active HOME env var."""
    custom_home = tmp_path / "portable_home"
    monkeypatch.setenv("HOME", str(custom_home))

    with initialize_config_dir(version_base="1.3", config_dir=str(EXPECTED_CONF_DIR)):
        cfg = compose(config_name=config_name, overrides=overrides)
        persist_dir = cfg.storage.zotero_vectors.persist_directory

    expected = str(
        custom_home
        / ".cache"
        / "buttermilk"
        / "chromadb"
        / "gs_prosocial-dev_data_zotero-prosocial-fulltext_files"
    )
    assert persist_dir == expected


@pytest.mark.parametrize(
    "env_vars,expected_kwargs",
    [
        ({}, {}),
        ({"MODE": "stdio"}, {}),
        (
            {"MODE": "http"},
            {
                "transport": "streamable-http",
                "host": "0.0.0.0",
                "port": 8024,
                "stateless_http": True,
            },
        ),
        (
            {"MODE": "streamable-http"},
            {
                "transport": "streamable-http",
                "host": "0.0.0.0",
                "port": 8024,
                "stateless_http": True,
            },
        ),
        (
            {"MCP_TRANSPORT": "http"},
            {
                "transport": "streamable-http",
                "host": "0.0.0.0",
                "port": 8024,
                "stateless_http": True,
            },
        ),
        (
            {"MCP_TRANSPORT": "streamable-http"},
            {
                "transport": "streamable-http",
                "host": "0.0.0.0",
                "port": 8024,
                "stateless_http": True,
            },
        ),
        (
            {"MCP_TRANSPORT": "", "MODE": "http"},
            {
                "transport": "streamable-http",
                "host": "0.0.0.0",
                "port": 8024,
                "stateless_http": True,
            },
        ),
        ({"MCP_TRANSPORT": "stdio", "MODE": "http"}, {}),
    ],
)
def test_main_transport_parity(
    monkeypatch: pytest.MonkeyPatch,
    env_vars: dict[str, str],
    expected_kwargs: dict[str, object],
):
    """zotmcp.main honors MCP_TRANSPORT when set and falls back to MODE."""
    monkeypatch.delenv("MCP_TRANSPORT", raising=False)
    monkeypatch.delenv("MODE", raising=False)
    for key, val in env_vars.items():
        monkeypatch.setenv(key, val)

    calls: list[dict[str, object]] = []
    monkeypatch.setattr(sys, "argv", ["zotmcp"])
    monkeypatch.setattr(main, "configure_tracing", lambda: None)
    monkeypatch.setattr(main.mcp, "run", lambda **kwargs: calls.append(kwargs))

    main.main()

    assert calls == [expected_kwargs]


def test_deploy_run_sh_passes_both_mode_and_mcp_transport_for_http(tmp_path: Path):
    """deploy/run.sh http passes both MODE=http and MCP_TRANSPORT=http to docker run."""
    fake_bin = tmp_path / "bin"
    fake_bin.mkdir()
    log_file = tmp_path / "docker_args.txt"
    fake_docker = fake_bin / "docker"
    fake_docker.write_text(
        "#!/bin/bash\n"
        'if [ "$1" = "volume" ]; then exit 0; fi\n'
        f'printf "%s\\n" "$@" > "{log_file}"\n',
        encoding="utf-8",
    )
    fake_docker.chmod(0o755)

    env = os.environ.copy()
    env["PATH"] = f"{fake_bin}:{env.get('PATH', '')}:/usr/bin:/bin"
    env["HOME"] = str(tmp_path)

    bash_bin = shutil.which("bash") or "/bin/bash"
    res = subprocess.run(
        [bash_bin, str(REPO_ROOT / "deploy" / "run.sh"), "http"],
        cwd=str(tmp_path),
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )
    assert res.returncode == 0, res.stderr
    args = log_file.read_text(encoding="utf-8").splitlines()
    env_flags = [
        args[i + 1] for i, a in enumerate(args) if a == "-e" and i + 1 < len(args)
    ]
    assert "MODE=http" in env_flags
    assert "MCP_TRANSPORT=http" in env_flags


@pytest.mark.parametrize(
    "module_name,call_fn",
    [
        ("process_single_doc", lambda m: m.process_single_document("DUMMYKEY")),
        ("run_reprocess", lambda m: m.run_reprocessing_pipeline()),
    ],
)
async def test_scripts_using_initialize_config_dir_resolve_conf_from_any_cwd(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    module_name: str,
    call_fn,
):
    """Scripts using initialize_config_dir resolve src/zotmcp/conf from any CWD."""
    monkeypatch.chdir(tmp_path)
    monkeypatch.syspath_prepend(str(SCRIPTS_DIR))
    mod = importlib.import_module(module_name)

    captured: dict[str, object] = {}

    async def fake_init_async(*args, **kwargs):
        captured["args"] = args
        captured["kwargs"] = kwargs
        raise _StopAfterInitCapture()

    monkeypatch.setattr(mod, "init_async", fake_init_async)

    with pytest.raises(_StopAfterInitCapture):
        await call_fn(mod)

    cfg = captured["kwargs"]["config"]
    assert "pipeline" in cfg
    assert "zotero_vectors" in cfg.storage


@pytest.mark.parametrize(
    "module_name,call_fn",
    [
        (
            "remove_corrupt_docs",
            lambda m: m.remove_documents(["DUMMYKEY"], dry_run=True),
        ),
        ("check_zotero_item", lambda m: m.get_zotero_client_from_buttermilk()),
        ("diagnose_corruption", lambda m: m.diagnose_collection(max_documents=1)),
        ("inspect_metadata", lambda m: m.inspect_metadata("test query")),
        ("lookup_item", lambda m: m.lookup_item("DUMMYKEY")),
        ("phase1_citationkey_coverage", lambda m: m.main()),
    ],
)
async def test_scripts_using_init_async_resolve_conf_and_compose_from_any_cwd(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    module_name: str,
    call_fn,
):
    """Scripts calling init_async pass resolved src/zotmcp/conf and valid Hydra overrides."""
    monkeypatch.chdir(tmp_path)
    monkeypatch.syspath_prepend(str(SCRIPTS_DIR))
    mod = importlib.import_module(module_name)

    captured: dict[str, object] = {}

    async def fake_init_async(*args, **kwargs):
        captured["args"] = args
        captured["kwargs"] = kwargs
        raise _StopAfterInitCapture()

    monkeypatch.setattr(mod, "init_async", fake_init_async)

    with pytest.raises(_StopAfterInitCapture):
        await call_fn(mod)

    config_dir = captured["kwargs"]["config_dir"]
    config_name = captured["kwargs"]["config_name"]
    overrides = captured["kwargs"].get("overrides") or []

    assert Path(config_dir).resolve() == EXPECTED_CONF_DIR
    with initialize_config_dir(version_base="1.3", config_dir=config_dir):
        cfg = compose(config_name=config_name, overrides=overrides)
        assert "zotero_vectors" in cfg.storage


def test_run_vectorization_resolves_conf_from_any_cwd(tmp_path: Path):
    """scripts/run_vectorization.py resolves src/zotmcp/conf regardless of CWD."""
    res = subprocess.run(
        [
            sys.executable,
            str(SCRIPTS_DIR / "run_vectorization.py"),
            "--cfg",
            "job",
        ],
        cwd=str(tmp_path),
        capture_output=True,
        text=True,
        check=False,
    )
    assert res.returncode == 0, res.stderr
    assert "zotero_vectorization" in res.stdout
