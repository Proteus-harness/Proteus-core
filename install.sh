#!/usr/bin/env sh
set -eu

project_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
bin_dir="${PROTEUS_BIN_DIR:-${HOME}/.local/bin}"
bin_path="${bin_dir}/proteus"
module_path="${bin_dir}/proteus-model-pack-module"
proteus_home="${PROTEUS_HOME:-${HOME}/.proteus}"
releases_dir="${proteus_home}/releases"
current_release="${proteus_home}/current"
config_home="${PROTEUS_CONFIG_HOME:-${HOME}/.config/Proteus-harness}"
configs_dir="${config_home}/configs"
build_target="${CARGO_TARGET_DIR:-${project_dir}/target}"

require_launcher_slots() {
  for target in "${bin_path}" "${module_path}"; do
    if [ -d "${target}" ]; then
      printf 'Cannot install launcher over directory: %s\n' "${target}" >&2
      exit 1
    fi
  done
}
require_launcher_slots

# The shipped model and behavior profiles include pinned Node workers.
for runtime_command in node npm; do
  if ! command -v "${runtime_command}" >/dev/null 2>&1; then
    echo "Cannot install Pi/OpenCode runtimes: required command '${runtime_command}' not found" >&2
    exit 1
  fi
done

# Preflight and delivery visit the same inputs. Decide ownership again at
# delivery time so a profile added during the build is not replaced.
visit_stock_profiles() {
  # Named profiles are user-owned once installed. Keep an explicit list:
  # not every TOML file in this checkout belongs to the CLI installation.
  for profile in config.toml codex.config.toml codex-task.config.toml \
      codex-subscription.config.toml codex-explore.config.toml codex-coder.config.toml \
      opencode.config.toml pi.config.toml proteus.provider.example.toml; do
    if [ ! -e "${configs_dir}/${profile}" ]; then
      "$1" "${project_dir}/configs/${profile}" "${configs_dir}/${profile}"
    fi
  done
}

visit_managed_assets() {
  # Managed assets are refreshed unless source and destination are the same file.
  for asset in fixtures/restricted.toml \
      fragments/openai-chatgpt.toml fragments/opencode-go.toml \
      fragments/codex-runtime.toml fragments/codex-behavior.toml fragments/codex-components.toml \
      fragments/codex-subscription.toml fragments/codex-upstream.toml \
      fragments/restricted-components.toml fragments/codex-profile.toml \
      fragments/codex-peer-runtime.toml fragments/codex-explore-peer.toml fragments/codex-coder-peer.toml \
      prompts/codex-default.md prompts/codex-explore.md prompts/codex-coder.md \
      prompts/opencode-default.md prompts/direct-patch.md; do
    source_path="${project_dir}/configs/${asset}"
    dest_path="${configs_dir}/${asset}"
    if [ ! "${source_path}" -ef "${dest_path}" ]; then
      "$1" "${source_path}" "${dest_path}"
    fi
  done
}

visit_stock_skill() {
  # Optional presentation skill; preserve a user's own version with the same name.
  if [ ! -e "${proteus_home}/skills/interactive-response" ]; then
    "$1" "${project_dir}/configs/skills/interactive-response" "${proteus_home}/skills/"
  fi
}

require_stock_file() {
  if [ ! -f "$1" ] || [ ! -r "$1" ]; then
    echo "Missing or unreadable configuration file: $1" >&2
    exit 1
  fi
}

require_stock_skill() {
  if [ ! -d "$1" ] || [ ! -r "$1" ] || [ ! -x "$1" ]; then
    echo "Missing or unreadable skill directory: $1" >&2
    exit 1
  fi
}

visit_stock_profiles require_stock_file
visit_managed_assets require_stock_file
visit_stock_skill require_stock_skill

# Use the binary Cargo actually emitted, including a configured build triple.
host_binary=$(python3 "${project_dir}/scripts/build_module.py" \
  --host --profile release --target-dir "${build_target}")
build_target=$(CDPATH= cd -- "${build_target}" && pwd)

mkdir -p "${bin_dir}" "${releases_dir}"
release_id=$(date -u +%Y%m%dT%H%M%SZ)-$$
release_dir="${releases_dir}/${release_id}"
release_guard="${releases_dir}/.${release_id}.lock"
# PID and wall-clock time are not unique across installers sharing a home.
if ! mkdir "${release_guard}"; then
  printf 'Cannot reserve runtime generation: %s\n' "${release_id}" >&2
  exit 1
fi
if [ -e "${release_dir}" ] || [ -L "${release_dir}" ]; then
  rmdir "${release_guard}"
  printf 'Runtime generation already exists: %s\n' "${release_dir}" >&2
  exit 1
fi
release_tmp="${release_guard}/.${release_id}.tmp"
bin_tmp="${bin_path}.tmp.${release_id}"
module_tmp="${module_path}.tmp.${release_id}"
current_tmp="${proteus_home}/.current.${release_id}"
release_installed=0
release_published=0
remove_staged_paths() {
  rm -f "${bin_tmp}" "${module_tmp}" "${current_tmp}"
  rm -rf "${release_guard}"
}

cleanup_install() {
  status=$?
  trap - EXIT HUP INT TERM
  set +e
  if [ "${release_installed}" -eq 1 ] && [ "${release_published}" -eq 0 ]; then
    rm -rf "${release_dir}"
  fi
  remove_staged_paths
  exit "${status}"
}

trap cleanup_install EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
write_launcher() {
  cat > "${1}" <<WRAPPER
#!/usr/bin/env sh
set -eu
proteus_home="\${PROTEUS_HOME:-\${HOME}/.proteus}"
${2}
WRAPPER
  chmod 755 "${1}"
}

# The selected Core and any later bare-name worker must use the same release.
# Keep external layouts and the caller's spelling of PROTEUS_HOME intact.
write_launcher "${bin_tmp}" '_proteus_release="${proteus_home}/current"
if [ -L "${_proteus_release}" ] &&
    _proteus_dir=$(CDPATH= cd -P -- "${_proteus_release}" 2>/dev/null && printf "%s/" "${PWD}"); then
  _proteus_dir=${_proteus_dir%/}
  case "${_proteus_dir##*/}" in
    *[!0123456789TZ-]*) ;;
    ????????T??????Z-?*)
      if [ "${_proteus_dir%/*}" -ef "${proteus_home}/releases" ]; then
        # Worker commands may run after Core changes to a workspace directory.
        case "${proteus_home}" in
          /*) _proteus_release="${proteus_home}/releases/${_proteus_dir##*/}" ;;
          *) _proteus_release="${_proteus_dir}" ;;
        esac
      fi ;;
  esac
fi
export PATH="${_proteus_release}/bin:${_proteus_release}:${PATH}"
exec "${_proteus_release}/proteus" "$@"'

# The provider's management commands use the same atomically selected snapshot.
write_launcher "${module_tmp}" 'exec "${proteus_home}/current/bin/proteus-model-pack-module" "$@"'

# Stage the host and independent modules before the atomic snapshot switch.
mkdir -p "${release_tmp}"
cp "${host_binary}" "${release_tmp}/proteus"
# Keep Cargo's target directory shared when the module builder changes cwd.
CARGO_TARGET_DIR="${build_target}" python3 "${project_dir}/scripts/build_module.py" \
  --profile release --bundle "${release_tmp}" --node-runtimes
chmod 755 "${release_tmp}/proteus"

copy_stock_profile() (
  stage=$(mktemp -d "${2%/*}/.proteus-profile.XXXXXX")
  trap 'rm -rf "${stage}"' 0
  trap 'exit 129' HUP
  trap 'exit 130' INT
  trap 'exit 143' TERM
  cp "$1" "${stage}/profile"
  # Publish complete bytes only if the name is still free. When this file
  # system cannot make a hard link, fail rather than falling back to overwrite.
  python3 -I -S -c '
import os, sys
try:
    os.link(sys.argv[1], sys.argv[2])
except FileExistsError:
    pass
' "${stage}/profile" "$2"
)
# If publishing a new default profile fails, do not switch the runtime.
mkdir -p "${configs_dir}"
visit_stock_profiles copy_stock_profile

copy_managed_file() (
  # Preserve the existing behavior for a user-linked regular file.
  if [ -L "$2" ] && [ -f "$2" ]; then
    cp "$1" "$2"
    exit
  fi
  if { [ -e "$2" ] || [ -L "$2" ]; } && [ ! -f "$2" ]; then
    printf 'Cannot install managed config over non-file: %s\n' "$2" >&2
    exit 1
  fi
  stage=$(mktemp -d "${2%/*}/.proteus-asset.XXXXXX")
  trap 'rm -rf "${stage}"' 0
  trap 'exit 129' HUP
  trap 'exit 130' INT
  trap 'exit 143' TERM
  # Preserve the existing write permission check and file mode.
  if [ -f "$2" ]; then
    if [ ! -w "$2" ]; then
      printf 'Cannot write managed config: %s\n' "$2" >&2
      exit 1
    fi
    cp -p "$2" "${stage}/asset"
  fi
  cp "$1" "${stage}/asset"
  python3 -I -S -c '
import os, sys
source, target = sys.argv[1:]
if os.path.islink(target) or (os.path.lexists(target) and not os.path.isfile(target)):
    raise SystemExit(f"Managed config destination changed during installation: {target}")
os.replace(source, target)
' "${stage}/asset" "$2"
)
# Check again before touching managed files after the potentially long build.
require_launcher_slots
# A failed required asset copy must not select the newly staged runtime.
mkdir -p "${configs_dir}/fragments" "${configs_dir}/prompts" "${configs_dir}/fixtures"
visit_managed_assets copy_managed_file

require_launcher_slots

# Both renames must record ownership before running an interrupt trap.
# Rename the release to its exact destination and never nest it in another.
trap '' HUP INT TERM
python3 -I -S -c '
import os, sys
source, target = sys.argv[1:]
try:
    if os.path.lexists(target):
        raise FileExistsError("runtime generation already exists")
    os.rename(source, target)
except OSError as error:
    raise SystemExit(f"Cannot publish runtime generation {target}: {error}")
' "${release_tmp}" "${release_dir}"
release_installed=1
ln -s "releases/${release_id}" "${current_tmp}"

# Rename the link itself, even if another first install just published current.
python3 -I -S -c '
import os, sys
try:
    os.replace(sys.argv[1], sys.argv[2])
except OSError as error:
    raise SystemExit(f"Cannot atomically replace {sys.argv[2]}: {error}")
' "${current_tmp}" "${current_release}"
release_published=1
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

# Unlike mv, replace addresses the destination itself, not a child of a directory.
python3 -I -S -c '
import os, sys
for source, target in zip(sys.argv[1::2], sys.argv[2::2]):
    try:
        if os.path.isdir(target):
            raise IsADirectoryError("launcher destination is a directory")
        os.replace(source, target)
    except OSError as error:
        raise SystemExit(f"Cannot install launcher {target}: {error}")
' "${bin_tmp}" "${bin_path}" "${module_tmp}" "${module_path}"
rm -f "${bin_dir}/proteus-reference-worker" "${bin_dir}/proteus-reference-module"

trap - EXIT HUP INT TERM
rmdir "${release_guard}"

mkdir -p "${proteus_home}/skills"
copy_stock_skill() { cp -R "$@"; }
visit_stock_skill copy_stock_skill

echo "Installed: ${bin_path}"
echo "Snapshot:  ${release_dir}"
echo "Modules:   ${current_release}/bin"
echo "Configs:   ${configs_dir}"
echo "Next:      ${bin_path} doctor"
case ":${PATH}:" in
  *:"${bin_dir}":*) ;;
  *) echo "Add this to your shell config if needed: export PATH=\"${bin_dir}:\$PATH\"" ;;
esac
