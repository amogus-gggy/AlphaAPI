#!/usr/bin/env python
"""Tiny manage.py-style runner for the example project.

Run from the ``examples`` directory:

    python manage.py runserver --port 8000
"""
from __future__ import annotations

from alphaapi.cli import manage

if __name__ == "__main__":
    manage("project.app:app")
