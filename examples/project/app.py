"""Application entry point."""
from __future__ import annotations

from alphaapi import Application


def create_app() -> Application:
    return Application(settings_module=f"{__package__}.settings")


app = create_app()
