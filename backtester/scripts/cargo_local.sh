#!/bin/sh
set -eu

# Apple’s system Python may lack a linkable library. Honour an explicit
# interpreter first, then the active environment or python3 on PATH.
if [ "$(uname -s)" = Darwin ]; then
    : "${PYO3_PYTHON:=$(command -v python3)}"
    export PYO3_PYTHON
    libdir=$("$PYO3_PYTHON" -c 'import sysconfig; print(sysconfig.get_config_var("LIBDIR") or "")')
    if [ -n "$libdir" ]; then
        export DYLD_FALLBACK_LIBRARY_PATH="$libdir${DYLD_FALLBACK_LIBRARY_PATH:+:$DYLD_FALLBACK_LIBRARY_PATH}"
    fi
fi
exec cargo "$@"
