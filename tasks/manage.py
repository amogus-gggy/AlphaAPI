#!/usr/bin/env python
"""Manage the tasks AlphaAPI project."""
from __future__ import annotations

from alphaapi.cli import manage

if __name__ == "__main__":
    manage("tasks.app:app")
