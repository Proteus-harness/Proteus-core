#!/bin/sh
# Keep Proteus sessions separate from Codex's background-gui state.
set -eu
umask 077
proteus_home=${PROTEUS_HOME:-"$HOME/.proteus"}
case $proteus_home in
  /*) ;;
  *) printf '%s\n' 'PROTEUS_HOME must be absolute' >&2; exit 2 ;;
esac
export XDG_STATE_HOME="$proteus_home/background-gui"
helper="${CODEX_HOME:-"$HOME/.codex"}/skills/background-gui/scripts/bgui.py"
if [ ! -f "$helper" ]; then
  printf 'Install the Codex background-gui helper: %s\n' "$helper" >&2
  exit 2
fi
exec python3 -B "$helper" "$@"
