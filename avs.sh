#!/bin/sh
# Runs AVS from the caller's folder, so relative paths (avs show README.md, avs send build/app.apk) mean the caller's
# files. -P keeps that folder off Python's import path, so a file there can never shadow a module.
here="$(dirname "$(readlink -f "$0")")"
PYTHONPATH="$here${PYTHONPATH:+:$PYTHONPATH}" exec "$here/.venv/bin/python" -P -m avs.cli "$@"
