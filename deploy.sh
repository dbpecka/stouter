#!/usr/bin/env bash
set -euo pipefail

VERBOSE=false
debug() { [[ "$VERBOSE" == true ]] && echo "  [DEBUG] $*"; return 0; }

usage() {
  echo "Usage: ./deploy.sh [-c config_file] [-n cluster] [-r] [-v] user@host"
  echo "  -c  config file to upload"
  echo "  -n  cluster name (default: 'default'). Lets multiple stouter clusters"
  echo "      coexist on one host with separate container, config, and build dir."
  echo "  -r  restart only: skip the build, upload the config only if the host has"
  echo "      none (an existing one is never replaced), and restart the container"
  echo "  -v, --verbose  print debug logs"
  exit 1
}

# Translate long options to short equivalents for getopts
ARGS=()
for arg in "$@"; do
  case "$arg" in
    --verbose) ARGS+=("-v") ;;
    --help)    ARGS+=("-h") ;;
    *)         ARGS+=("$arg") ;;
  esac
done
set -- ${ARGS[@]+"${ARGS[@]}"}  # (bash 3.2 calls an empty "${ARGS[@]}" unbound)

CONFIG_FILE=""
RESTART_ONLY=false
CLUSTER="default"
while getopts "c:n:rvh" opt; do
  case $opt in
    c) CONFIG_FILE="$OPTARG" ;;
    n) CLUSTER="$OPTARG" ;;
    r) RESTART_ONLY=true ;;
    v) VERBOSE=true ;;
    *) usage ;;
  esac
done
shift $((OPTIND - 1))

[[ $# -ge 1 ]] || usage
REMOTE_HOST="$1"

# The cluster name becomes part of remote paths (and of `rm -rf`) and the
# container's name: letters, digits, '-' and '_' only. "eu west" would
# otherwise have the remote shell delete all of /srv/stouter/eu.
if [[ ! "$CLUSTER" =~ ^[A-Za-z0-9][A-Za-z0-9_-]*$ ]]; then
  echo "error: cluster name '$CLUSTER' may contain only letters, digits, '-' and '_'" >&2
  exit 1
fi
# A named cluster lives in /srv/stouter/<name>, beside the default cluster's
# own build and config directories: a cluster named after one of them would
# share it, and the next default deploy would wipe its config and CA.
case "$CLUSTER" in
  build|config)
    echo "error: cluster name '$CLUSTER' is taken by the default cluster's $CLUSTER directory; choose another" >&2
    exit 1 ;;
esac

# The config file is named relative to where we were run from; everything
# else (the source to upload) is the repository this script is in, wherever
# it is run from.
if [[ -n "$CONFIG_FILE" ]]; then
  [[ -f "$CONFIG_FILE" ]] || { echo "error: config file '$CONFIG_FILE' not found" >&2; exit 1; }
  CONFIG_FILE="$(cd "$(dirname "$CONFIG_FILE")" && pwd)/$(basename "$CONFIG_FILE")"
fi
cd "$(dirname "${BASH_SOURCE[0]}")"
[[ -f Cargo.toml && -f Dockerfile ]] || { echo "error: $(pwd) isn't the stouter repository" >&2; exit 1; }

if [[ "$CLUSTER" == "default" ]]; then
  REMOTE_DIR="/srv/stouter"
  CONTAINER_NAME="stouter"
else
  REMOTE_DIR="/srv/stouter/$CLUSTER"
  CONTAINER_NAME="stouter-$CLUSTER"
fi
# The cluster's own image: building for one cluster mustn't change what
# another on the same host gets the next time its container is made. Each
# build is also kept under its version (to go back to: `docker tag
# stouter-<cluster>:<version> stouter-<cluster>:current`, then `-r`).
if [[ "$CLUSTER" == "default" ]]; then
  IMAGE="stouter"
else
  IMAGE="stouter-$CLUSTER"
fi
IMAGE_TAG="$IMAGE:current"

debug "REMOTE_HOST=$REMOTE_HOST"
debug "CLUSTER=$CLUSTER"
debug "REMOTE_DIR=$REMOTE_DIR"
debug "CONTAINER_NAME=$CONTAINER_NAME"
debug "CONFIG_FILE=${CONFIG_FILE:-<none>}"
debug "RESTART_ONLY=$RESTART_ONLY"

# Sets the positional parameters to the bind mounts the container needs (on
# the host, as root): the config directory, and the directory the config's
# tlsDir resolves to (`..` and symlinks followed) if that lies outside it,
# at that path, and at the path as written too if the daemon will look for
# it there (a symlink outside the config directory). By the text alone, a
# tlsDir such as `config/../tls` was mounted nowhere, so its CA lived in the
# container and the next deploy made a new one no node trusts. Both are
# given to the user the image runs as (not root, in images that say so).
# Expects D (the cluster's directory), IMG (the image), RO (":ro" or "")
# and CREATE ("yes" to create the directory, "no" to mount it only if it
# exists).
TLS_MOUNTS='
  C="$D/config"
  OWNER=$(docker image inspect -f "{{.Config.User}}" "$IMG" 2>/dev/null)
  [ -z "$OWNER" ] || chown -R "$OWNER" "$C"
  set -- -v "$C:$C$RO"
  TLS_DIR=$(sed -n "s/.*\"tlsDir\"[[:space:]]*:[[:space:]]*\"\([^\"]*\)\".*/\1/p" "$C/stouter.json" | head -n 1)
  if [ -z "$TLS_DIR" ]; then
    [ "$CREATE" = no ] || echo "warning: the config sets no tlsDir: the daemon will not start" >&2
  else
    case "$TLS_DIR" in /*) T=$TLS_DIR ;; *) T=$C/$TLS_DIR ;; esac
    [ "$CREATE" = no ] || mkdir -p "$T"
    if [ -d "$T" ]; then
      R=$(cd "$T" && pwd -P)
      CR=$(cd "$C" && pwd -P)
      [ -z "$OWNER" ] || chown -R "$OWNER" "$R"
      case "$R" in "$CR" | "$CR"/*) ;; *) set -- "$@" -v "$R:$R$RO" ;; esac
      case "$T" in "$C" | "$C"/* | */.. | */../*) ;; *) [ "$T" = "$R" ] || set -- "$@" -v "$R:$T$RO" ;; esac
    fi
  fi
'

# Prompt for the sudo password once. It reaches sudo on stdin, never on a
# command line, where `ps` (on either host) and shell history would show it.
read -rsp "[sudo] password for $REMOTE_HOST: " SUDO_PASS
echo

# Quote a string for a POSIX shell.
shq() { printf "'%s'" "$(printf '%s' "$1" | sed "s/'/'\\\\''/g")"; }

# The remote directory, quoted for the remote shell.
RD=$(shq "$REMOTE_DIR")

# Run a shell script as root on the remote host. The script runs with stdin
# closed, so nothing in it can read the password left there.
remote_sudo() {
  printf '%s\n' "$SUDO_PASS" | ssh "$REMOTE_HOST" "sudo -S -p '' sh -c $(shq "exec </dev/null; $1")"
}

if [[ "$RESTART_ONLY" == false ]]; then
  echo "==> Syncing source to $REMOTE_HOST:$REMOTE_DIR/build/"
  debug "Creating remote directory $REMOTE_DIR/build/"
  # sudo sets SUDO_UID/SUDO_GID to the ssh user's ids.
  remote_sudo "mkdir -p $RD/build && chown \"\$SUDO_UID:\$SUDO_GID\" $RD/build"
  debug "Cleaning remote build directory"
  remote_sudo "rm -rf $RD/build/*"
  # Only the files git tracks, as they are in the working tree (`git add`
  # a new one to deploy it): never whatever else is in the directory, such
  # as the keys and certificates `stouter init` and `stouter cert issue`
  # write to the current directory by default.
  STAGE=$(mktemp -d "${TMPDIR:-/tmp}/stouter-deploy.XXXXXX")
  trap 'rm -rf "$STAGE"' EXIT
  if git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
    debug "Staging the files git tracks"
    TREE=$(git stash create 2>/dev/null || true)
    git archive --format=tar "${TREE:-HEAD}" | tar -xf - -C "$STAGE"
    # The commit, and if the working tree differs, its own (stash) commit
    # too: that one is in no history, but tells such builds apart.
    VERSION=$(git rev-parse --short HEAD)
    [[ -z "$TREE" ]] || VERSION="$VERSION-dirty.$(git rev-parse --short "$TREE")"
  else
    # Only what the image is built from (see the Dockerfile): anything
    # else here, a directory of certificates included, stays here.
    echo "warning: not a git checkout: uploading only what the image is built from (Cargo.toml, Cargo.lock, Dockerfile, src/)" >&2
    cp Cargo.toml Cargo.lock Dockerfile "$STAGE/"
    cp -R src "$STAGE/src"
    VERSION=$(date -u +%Y%m%d%H%M%S)
  fi
  # A loop rather than `mapfile`, which macOS's bash (3.2) doesn't have.
  SOURCES=()
  while IFS= read -r source; do SOURCES+=("$source"); done < <(find "$STAGE" -mindepth 1 -maxdepth 1 -print)
  debug "Running scp"
  scp -r "${SOURCES[@]}" "$REMOTE_HOST:$REMOTE_DIR/build/"
  debug "SCP complete"
fi

if [[ -n "$CONFIG_FILE" ]]; then
  # Only upload config if it doesn't already exist on the remote
  if remote_sudo "test -f $RD/config/stouter.json" >/dev/null 2>&1; then
    echo "==> Config already exists at $REMOTE_DIR/config/stouter.json, skipping upload"
  else
    echo "==> Uploading config: $CONFIG_FILE"
    debug "Creating remote config directory $REMOTE_DIR/config"
    # The build directory too: with -r (no build) it may not exist yet.
    remote_sudo "mkdir -p $RD/config $RD/build && chown \"\$SUDO_UID:\$SUDO_GID\" $RD/build"
    debug "SCP $CONFIG_FILE -> $REMOTE_HOST:$REMOTE_DIR/build/stouter.json"
    scp "$CONFIG_FILE" "$REMOTE_HOST:$REMOTE_DIR/build/stouter.json"
    echo "==> Deploying stouter.json"
    debug "Copying config to $REMOTE_DIR/config/stouter.json"
    remote_sudo "cp $RD/build/stouter.json $RD/config/stouter.json"
  fi
else
  debug "No config file specified, skipping config upload"
fi

if [[ "$RESTART_ONLY" == false ]]; then
  echo "==> Building Docker image $IMAGE:$VERSION on remote"
  debug "Running: docker build --build-arg STOUTER_BUILD=$VERSION -t $IMAGE:$VERSION -t $IMAGE_TAG in $REMOTE_DIR/build"
  remote_sudo "cd $RD/build && docker build --build-arg STOUTER_BUILD=$VERSION -t $IMAGE:$VERSION -t $IMAGE_TAG ."
  debug "Docker build complete"
else
  debug "Restart-only mode, skipping build"
  # Hosts deployed to before clusters had images of their own have only
  # stouter:latest: the cluster takes that, once.
  remote_sudo "docker image inspect $IMAGE_TAG >/dev/null 2>&1 || ! docker image inspect stouter:latest >/dev/null 2>&1 || docker tag stouter:latest $IMAGE_TAG" || true
fi

# The daemon refuses to start with some mistakes in its own settings (no
# tlsDir, a bind without a port, ...): look for them with the new image now,
# while the running container is still up, rather than replace it with one
# that can't start.
# The probe failing (no image, Docker or ssh trouble) is not the same as an
# image too old to know the check: stop rather than skip it.
if ! CHECK_HELP=$(remote_sudo "docker run --rm $IMAGE_TAG check --help" 2>&1); then
  echo "error: can't run $IMAGE_TAG on $REMOTE_HOST to check the config: the running container is left as it is" >&2
  echo "$CHECK_HELP" >&2
  exit 1
fi
if [[ "$CHECK_HELP" == *--local* ]]; then
  echo "==> Checking the config with the new image"
  # With its tlsDir too (read-only), as the daemon will have it: an
  # incomplete set of certificates would stop it as surely as a bad config.
  if ! remote_sudo "
    D=$RD IMG=$IMAGE_TAG RO=:ro CREATE=no
    $TLS_MOUNTS
    docker run --rm --network none \"\$@\" $IMAGE_TAG --config \"\$D/config/stouter.json\" check --local
  "; then
    echo "error: the new daemon would not start with $REMOTE_DIR/config/stouter.json (see above): the running container is left as it is" >&2
    exit 1
  fi
else
  echo "warning: $IMAGE_TAG predates \`stouter check --local\`; not checking the config before replacing the container" >&2
fi

echo "==> Restarting container"
debug "Removing existing container if present: $CONTAINER_NAME"
# Give stouter's whole shutdown (27s, draining in-flight connections) time to run (Docker's default is 10s).
remote_sudo "
  if docker inspect $CONTAINER_NAME >/dev/null 2>&1; then
    docker stop -t 30 $CONTAINER_NAME >/dev/null
    docker rm $CONTAINER_NAME >/dev/null
  fi
" || true
debug "Starting new container: $CONTAINER_NAME (--network host, config=$REMOTE_DIR/config/stouter.json)"
# The config directory is mounted into the container, and so is the
# config's tlsDir if it lies elsewhere: otherwise the CA node's CA (and
# every node's certificates) would live only in the container, and the next
# deploy, replacing the container, would make a new CA no other node trusts.
remote_sudo "
  D=$RD IMG=$IMAGE_TAG RO= CREATE=yes
  $TLS_MOUNTS
  docker run -d \
    --name $CONTAINER_NAME \
    --restart unless-stopped \
    --stop-timeout 30 \
    --network host \
    \"\$@\" \
    $IMAGE_TAG \
    --config \"\$D/config/stouter.json\"
"

# `docker ps` says "Up" right after `docker run -d`, even of a daemon that
# exits at once (and is restarted, over and over): give it a few seconds,
# then make sure it is still running and hasn't been restarted.
SETTLE=${DEPLOY_SETTLE_SECONDS:-5}
echo "==> Started. Checking it stays up (${SETTLE}s)..."
sleep "$SETTLE"
STATE=$(remote_sudo "docker inspect -f '{{.State.Running}} {{.RestartCount}}' $CONTAINER_NAME" 2>/dev/null || true)
debug "Container running, restarts: ${STATE:-<no container>}"
if [[ "$STATE" != "true 0" ]]; then
  echo "error: the new container isn't staying up (running, restarts: ${STATE:-no container}); its last log lines:" >&2
  remote_sudo "docker logs --tail 30 $CONTAINER_NAME 2>&1" >&2 || true
  exit 1
fi
CONTAINER_STATUS=$(remote_sudo "docker ps --filter name=^${CONTAINER_NAME}\$ --format '{{.Status}}'")
echo "$CONTAINER_STATUS"
debug "Container status: ${CONTAINER_STATUS:-<not running>}"

# Only now, with the new daemon up, the CLI on the host to match it: a
# deploy that stopped above leaves the host's CLI with the daemon it talks to.
if [[ "$RESTART_ONLY" == false ]]; then
  echo "==> Copying stouter binary from Docker image to host"
  debug "Extracting /usr/local/bin/stouter from $IMAGE_TAG"
  # A name of its own (a leftover of a failed run can't be reused), and any
  # failing step stops the install rather than leave a stale binary.
  remote_sudo "
    set -e
    name=stouter-extract-\$\$
    docker rm -f \"\$name\" >/dev/null 2>&1 || true
    docker create --name \"\$name\" $IMAGE_TAG >/dev/null
    trap 'docker rm -f \"\$name\" >/dev/null 2>&1' EXIT
    docker cp \"\$name\":/usr/local/bin/stouter /usr/local/bin/stouter.new
    mv /usr/local/bin/stouter.new /usr/local/bin/stouter
  "
  debug "Host binary installed to /usr/local/bin/stouter"
fi
debug "Deploy finished at $(date '+%Y-%m-%d %H:%M:%S')"
