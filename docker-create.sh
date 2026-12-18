#!/bin/bash
# docker-create.sh [config_dir]: start the stouter container on this host,
# with the config in config_dir (default /srv/stouter/config), from the image
# STOUTER_IMAGE (default `stouter`, as `docker build -t stouter .` makes it).
#
# The config directory is mounted into the container, and so is the
# config's tlsDir if it lies elsewhere: in the container's own filesystem
# the CA node's CA (and every node's certificates) would be lost with the
# container, and a new container would make a new CA no other node trusts.
set -euo pipefail

CONFIG_DIR="${1:-/srv/stouter/config}"
[[ -f "$CONFIG_DIR/stouter.json" ]] || { echo "error: no config at $CONFIG_DIR/stouter.json" >&2; exit 1; }
# Absolute: Docker mounts only absolute paths, and the container sees the
# config at the same path.
CONFIG_DIR=$(cd "$CONFIG_DIR" && pwd)
CONFIG="$CONFIG_DIR/stouter.json"

IMAGE="${STOUTER_IMAGE:-stouter}"
# The user the image runs as (not root, in images that say so) must own
# the config directory and tlsDir: it writes there.
owner=$(docker image inspect -f '{{.Config.User}}' "$IMAGE" 2>/dev/null || true)
# Only if something there isn't that user's already: a user who isn't root
# (in the docker group) can create a container on directories set up for
# it, as before the image ran as its own user. (A user by name, not
# number, can't be checked here: chowned regardless.)
own() {
  [[ -n "$owner" ]] || return 0
  local uid=${owner%%:*}
  if [[ "$uid" =~ ^[0-9]+$ ]] && [[ -z "$(find "$1" ! -uid "$uid" -print -quit 2>/dev/null)" ]]; then
    return 0
  fi
  chown -R "$owner" "$1" ||
    { echo "error: $1 must belong to $owner, the user $IMAGE runs as (run this as root)" >&2; exit 1; }
}
own "$CONFIG_DIR"

mounts=(-v "$CONFIG_DIR:$CONFIG_DIR")
tls_dir=$(sed -n 's/.*"tlsDir"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$CONFIG" | head -n 1)
# The directory tlsDir resolves to (a relative one from the config
# directory, as the daemon takes it; `..` and symlinks followed) is mounted
# if it lies outside the config directory, at that path, and at the path as
# written too if the daemon will look for it there (a symlink elsewhere). By
# the text alone, `config/../tls` was mounted nowhere.
if [[ -z "$tls_dir" ]]; then
  echo "warning: $CONFIG sets no tlsDir: the daemon won't start (\`stouter check --local\` says why)" >&2
else
  case "$tls_dir" in /*) wanted=$tls_dir ;; *) wanted=$CONFIG_DIR/$tls_dir ;; esac
  mkdir -p "$wanted"
  resolved=$(cd "$wanted" && pwd -P)
  own "$resolved"
  config_resolved=$(cd "$CONFIG_DIR" && pwd -P)
  case "$resolved" in "$config_resolved" | "$config_resolved"/*) ;; *) mounts+=(-v "$resolved:$resolved") ;; esac
  case "$wanted" in
    "$CONFIG_DIR" | "$CONFIG_DIR"/* | */.. | */../*) ;;
    *) [[ "$wanted" == "$resolved" ]] || mounts+=(-v "$resolved:$wanted") ;;
  esac
fi

# --stop-timeout 30: stouter's full drain on `docker stop` (Docker's default is 10s).
docker run -d \
    --name stouter \
    --restart unless-stopped \
    --stop-timeout 30 \
    --network host \
    "${mounts[@]}" \
    "$IMAGE" --config "$CONFIG"
