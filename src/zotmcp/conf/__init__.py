"""Configuration package and path resolution helpers for ZotMCP."""

from pathlib import Path

CONF_DIR = Path(__file__).resolve().parent


def get_conf_dir() -> str:
    """Return the resolved absolute path to the ZotMCP configuration directory."""
    return str(CONF_DIR)
