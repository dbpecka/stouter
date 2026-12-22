#!/usr/bin/env bash
# deploy-scripts.sh: deploy.sh and docker-create.sh, run for real against
# fake docker, ssh, sudo and scp (nothing touches Docker or another host;
# the remote /srv/stouter is mapped into a scratch directory). Checks that
# the directory a config's tlsDir resolves to (`..` and symlinks followed)
# is on a bind mount, whatever its text, with nothing warned; and that each
# cluster runs an image of its own, so building for one doesn't change
# what another gets, as its own user if the image says so. Needs bash and
# coreutils (realpath).
DIR=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$DIR/../.." && pwd)
source "$DIR/common.sh"
# A failed step is a failed check (below), not the end of the run.
set +e

W="$WORK/fake"
mkdir -p "$W/bin"
LOG="$W/docker.log"
# Fake docker: logs every call, answers the probes; `image inspect` finds
# the images listed in $W/images, and says they run as the user in $W/user.
cat > "$W/bin/docker" <<EOF
#!/bin/sh
echo "\$*" >> "$LOG"
case "\$1 \$2" in
  "run --rm") case "\$*" in *"check --help"*) echo "  --local";; esac; exit 0 ;;
  "image inspect") if [ "\$3" = -f ]; then cat "$W/user" 2>/dev/null; exit 0; fi; grep -qxF "\$3" "$W/images" 2>/dev/null; exit ;;
  "inspect -f") echo "true 0"; exit 0 ;;
  inspect*) exit 1 ;;
esac
exit 0
EOF
# Fake ssh: runs the command here, with /srv/stouter mapped into scratch.
cat > "$W/bin/ssh" <<EOF
#!/bin/bash
shift  # host
cmd="\$*"
exec sh -c "\${cmd//\/srv\/stouter/$W/srv/stouter}"
EOF
# Fake sudo: drops -S -p '' (and the password on stdin), runs the rest.
cat > "$W/bin/sudo" <<'EOF'
#!/bin/sh
[ "$1" = -S ] && shift; [ "$1" = -p ] && shift 2
cat > /dev/null
exec "$@"
EOF
printf '#!/bin/sh\nexit 0\n' > "$W/bin/scp"
# Fake chown: logs what it would give to whom.
printf '#!/bin/sh\necho "$*" >> "%s/chown.log"\n' "$W" > "$W/bin/chown"
chmod +x "$W/bin/"*
export PATH="$W/bin:$PATH" DEPLOY_SETTLE_SECONDS=0

C="$W/srv/stouter/config"
# The bind mounts of the container started (`docker run -d`).
mounts() { grep '^run -d' "$LOG" | grep -o -- '-v [^ ]*' | sed 's/^-v //'; }
# Whether the resolved directory $1 is under a mount's source.
on_a_mount() {
  local m src
  for m in $(mounts); do
    src=$(realpath -m "${m%%:*}")
    [[ "$1" == "$src" || "$1" == "$src"/* ]] && return 0
  done
  return 1
}
# Whether the container path $1 is a mount's target, or under one.
in_container() {
  local m dst
  for m in $(mounts); do
    dst=${m#*:}
    [[ "$1" == "$dst" || "$1" == "$dst"/* ]] && return 0
  done
  return 1
}
setup() { # tls_dir [setup commands]
  rm -rf "$W/srv" "$LOG"; mkdir -p "$C"
  [[ -n "${2:-}" ]] && eval "$2"
  printf '{"mode": "node", "nodeId": "n1", "tlsDir": "%s"}\n' "$1" > "$C/stouter.json"
}
resolved() { case "$1" in /*) realpath -m "$1" ;; *) realpath -m "$C/$1" ;; esac; }

check_tls() { # tls_dir [setup commands]
  local tls=$1 shown=${1//$W/}
  setup "$@"
  local warned
  warned=$(cd "$C" && bash "$REPO/docker-create.sh" "$C" 2>&1 >/dev/null)
  check "docker-create: tlsDir $shown is on a mount" on_a_mount "$(resolved "$tls")"
  check "docker-create: tlsDir $shown warns of nothing" test -z "$warned"
  setup "$@"
  warned=$(echo pw | "$REPO/deploy.sh" -r user@host 2>&1 >/dev/null | grep -v '^\[sudo\]' | grep -i warning)
  check "deploy.sh: tlsDir $shown is on a mount" on_a_mount "$(resolved "$tls")"
  check "deploy.sh: tlsDir $shown warns of nothing" test -z "$warned"
}

for t in "tls" "$C/tls" "$C/../tls" "$C/sub/../../tls" "sub/../tls" "../config/tls" "../tls" "$W/srv/stouter/tls"; do
  check_tls "$t"
done
# Inside the config directory by its text, but a symlink out of it (say to
# a bigger disk): the container must see where it leads.
LINK='mkdir -p "$W/srv/disk/tls" && ln -s "$W/srv/disk/tls" "$C/tls"'
check_tls "tls" "$LINK"
check_tls "$C/tls" "$LINK"
# A symlink outside the config directory: the daemon looks for it as written.
setup "$W/srv/link/tls" 'mkdir -p "$W/srv/disk/tls" "$W/srv/link" && ln -s "$W/srv/disk/tls" "$W/srv/link/tls"'
(cd "$C" && bash "$REPO/docker-create.sh" "$C" >/dev/null 2>&1)
check "docker-create: a tlsDir through a symlink is where the daemon looks" in_container "$W/srv/link/tls"
check "docker-create: ... and on a mount" on_a_mount "$W/srv/disk/tls"

# Each cluster runs its own image. A build for alpha makes
# stouter-alpha:<version> and :current and runs that.
setup tls
rm -f "$W/images"
echo pw | "$REPO/deploy.sh" -n alpha user@host >/dev/null 2>&1
check "a build tags the cluster's image" grep -qE '^build .*-t stouter-alpha:[0-9a-f]+(-dirty\.[0-9a-f]+)? -t stouter-alpha:current \.$' "$LOG"
check "  and gives the binary the same version" grep -qE '^build --build-arg STOUTER_BUILD=([^ ]+) -t stouter-alpha:\1 ' "$LOG"
check "the cluster's container runs its image" grep -qE '^run -d --name stouter-alpha .* stouter-alpha:current --config' "$LOG"
check "nothing builds or runs stouter:latest" bash -c "! grep -q 'stouter:latest' '$LOG'"
# beta, restarted without a build, runs its own image, not alpha's.
setup tls
echo stouter-beta:current > "$W/images"
echo pw | "$REPO/deploy.sh" -r -n beta user@host >/dev/null 2>&1
check "a restart (-r) runs the cluster's own image" grep -qE '^run -d --name stouter-beta .* stouter-beta:current --config' "$LOG"
check "... and tags nothing" bash -c "! grep -q '^tag ' '$LOG'"
# A host deployed to before clusters had images of their own: -r takes
# stouter:latest for the cluster, once.
setup tls
echo stouter:latest > "$W/images"
echo pw | "$REPO/deploy.sh" -r -n beta user@host >/dev/null 2>&1
check "a restart on a host with only stouter:latest takes it for the cluster" grep -qx 'tag stouter:latest stouter-beta:current' "$LOG"
# An image that runs as its own user gets the config directory and tlsDir
# (resolved) as that user's; an older one (root) changes no owner.
chowned() { grep -qxF -- "-R 10001:10001 $1" "$W/chown.log" 2>/dev/null; }
LINK='mkdir -p "$W/srv/disk/tls" && ln -s "$W/srv/disk/tls" "$C/tls"'
setup tls "$LINK"; echo 10001:10001 > "$W/user"; rm -f "$W/chown.log"
echo pw | "$REPO/deploy.sh" -r user@host >/dev/null 2>&1
check "deploy.sh: the config directory is the image's user's" chowned "$C"
check "deploy.sh: the tlsDir it resolves to too" chowned "$W/srv/disk/tls"
setup tls "$LINK"; rm -f "$W/chown.log"
(cd "$C" && STOUTER_IMAGE=stouter bash "$REPO/docker-create.sh" "$C" >/dev/null 2>&1)
check "docker-create: the config directory is the image's user's" chowned "$C"
check "docker-create: the tlsDir it resolves to too" chowned "$W/srv/disk/tls"
# Run by a user who isn't root (chown refused) on directories already the
# image's user's (here, this user's): nothing to change, and it goes on.
setup tls "$LINK"; echo "$(id -u):$(id -g)" > "$W/user"; rm -f "$W/chown.log" "$LOG"
mv "$W/bin/chown" "$W/chown.ok"
printf '#!/bin/sh\necho "$*" >> "%s/chown.log"\necho "chown: Operation not permitted" >&2\nexit 1\n' "$W" > "$W/bin/chown"; chmod +x "$W/bin/chown"
(cd "$C" && STOUTER_IMAGE=stouter bash "$REPO/docker-create.sh" "$C" >/dev/null 2>&1)
check "docker-create, not as root, on directories already the image user's: goes on" grep -q '^run -d' "$LOG"
check "  changing no owner" test ! -e "$W/chown.log"
# Something there that isn't: it must chown, and says so when it can't.
setup tls "$LINK"; echo "$(( $(id -u) + 1 )):0" > "$W/user"; rm -f "$W/chown.log" "$LOG"
out=$(cd "$C" && STOUTER_IMAGE=stouter bash "$REPO/docker-create.sh" "$C" 2>&1)
check "  but refuses when an owner must change and can't" bash -c "! grep -q '^run -d' '$LOG'"
check "  saying why" grep -q "must belong to" <<< "$out"
mv "$W/chown.ok" "$W/bin/chown"
rm -f "$W/user" "$W/chown.log"
setup tls
echo pw | "$REPO/deploy.sh" -r user@host >/dev/null 2>&1
(cd "$C" && bash "$REPO/docker-create.sh" "$C" >/dev/null 2>&1)
check "an image running as root changes no owner" test ! -e "$W/chown.log"

# The default cluster's image is plain `stouter`.
setup tls
echo pw | "$REPO/deploy.sh" -r user@host >/dev/null 2>&1
check "the default cluster runs stouter:current" grep -qE '^run -d --name stouter .* stouter:current --config' "$LOG"

finish
