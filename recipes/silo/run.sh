#!/usr/bin/env bash
# recipe: Silo: watch your films and series in the browser, on its apps and with Jellyfin clients
# recipe.de: Silo: Filme und Serien im Browser, in den Silo-Apps und mit Jellyfin-Clients ansehen
# kind: generic
# needs: docker share
# uses: gpu
# runs: lxc docker
set -euo pipefail

# What it does: runs Silo (siloserver.org, the all-in-one image ghcr.io/silo-server/silo-server with PostgreSQL and Redis inside) in one of
# two places (the question RUNS, `# runs: lxc docker`): the container "silo" with Docker inside, or, when Docker is on (hs docker enable),
# as an app inside the container docker (compose project "silo" in the share apps, recipes/silo). Its makers ship Docker images only.
#   media     the share "media" (the one of Jellyfin) with the folders movies, series, audiobooks and ebooks; the app gets it READ-ONLY
#             at /mnt/media. In docker mode the share is mounted read-write into the container docker (all media apps share that mount).
#   config    <app folder>/config (database, settings), <app folder>/transcode and <app folder>/downloads; the .env file holds SECRET_KEY,
#             written once and never again: it encrypts the keys Silo stores.
#   ports     8090 the web page (inside 8080), 8097 the Jellyfin-compatible API (inside 8096), 13379 the Audiobookshelf-compatible one
#             (inside 13378), 8094/udp direct streaming. 8096 and 13378 stay free for the Jellyfin and Audiobookshelf recipes.
#   tag       the minor line (SILO_TAG below), not "latest": the project is a pre-release and changes its database between versions.
# The graphics card: lxc mode passes the NVIDIA card or else the processor's chip into the container; docker mode only uses a card the
# container docker has already.
# Accounts are made in Silo itself; the first visit sets it up, and the page is open to anyone on the network until then.
# Not tested on hardware yet.
# Test knobs: RECIPE_NAME=<throwaway name> HS_STATE_DIR=/tmp/<dir> RECIPE_SKIP_STORAGE=1 RECIPE_SKIP_PULL=1
scripts=${HS_SCRIPTS:-$(dirname "$0")/../../scripts}
state=${HS_STATE_DIR:-/var/lib/hs}
ct=${RECIPE_NAME:-silo}; app=$ct
. "${HS_RECIPE_LIB:-$scripts/recipes/_lib.sh}"
. "${HS_RECIPE_MEDIA:-$scripts/recipes/_media.sh}"
SILO_TAG=0.24
PORT=8090
JF_PORT=8097
ABS_PORT=13379
folders="movies series audiobooks ebooks"

if [ "${1:-}" = --dry-run ]; then
  say "Would:"
  printf '%s\n' "$(t "  create the container '%s' (Docker inside, 4096 MB RAM limit) unless it exists, with a fixed address if UniFi is connected (hs net setup)" "$ct")"
  printf '%s\n' "$(t "  (docker mode: no container of its own: a compose project '%s' in the share apps (recipes/%s) inside the container docker, which must be on (hs docker enable); the share comes in with hs docker mount; a graphics card only when the container docker has one)" "$app" "$app")"
  say "  mount the share for films and series (asks for its name, default media), with the folders movies, series, audiobooks, ebooks; Silo only reads it"
  say "  start Silo: web page on port 8090, Jellyfin-compatible API on 8097, Audiobookshelf-compatible API on 13379"
  say "  pass a graphics card into the container: the NVIDIA card, or else the processor's chip (Intel, AMD)"
  say "  put the container in the nightly backup with a database dump"
  exit 0
fi

recipe_runtime lxc docker
if ! $RUNS_DOCKER; then
  port_setting "Silo" 8090 8090
fi
setting SHARE "Name of the share for films, series and books (under /bulk/shares)" media media "$a_name"
share=$SHARE
if $RUNS_DOCKER; then
  for p in "$PORT" "$JF_PORT" "$ABS_PORT"; do child_port_free "$p" "$app"; done
else
  ensure_container "$ct" 4096 --docker
  fixed_address "$ct"
fi
wait_internet "$ct"

# The graphics card goes in before Docker: passing it in restarts the container.
nv=no; dri=""
if $RUNS_DOCKER; then
  media_storage silo   # the user "media" of the container docker, the share at /media of docker (Silo gets it read-only below)
else
  step "User for the files"
  # not a system user: the image refuses a user id that one of its own accounts has (997 to 999)
  incus exec "$ct" -- sh -c 'id silo >/dev/null 2>&1 || useradd --create-home --shell /usr/sbin/nologin silo' </dev/null
  ids=$(incus exec "$ct" -- sh -c 'echo "$(id -u silo):$(id -g silo)"' </dev/null)
  ok "$(t "User '%s' (%s)" silo "$ids")"
  step "Storage for films and series"
  if [ -n "${RECIPE_SKIP_STORAGE:-}" ]; then
    note "skipped (RECIPE_SKIP_STORAGE): the files stay inside the container"
    incus exec "$ct" -- sh -c 'mkdir -p /media' </dev/null
  elif [ "$(incus query "/1.0/instances/$ct" | jq -r '[.expanded_devices[] | select(.path == "/media")] | length')" != 0 ]; then
    ok "/media is mounted already"
  else
    spin "$(t "Creating the share '%s' and mounting it read-only at /media" "$share")" \
      bash "$scripts/manage-ct.sh" "$ct" --add-storage shares "$share" /media --readonly --as "$ids"
    spin "Waiting for the container" bash -c "$wait_address" _ "$ct" "" 30      # the mount may have restarted it
    ip=$(address "$ct")
  fi
fi
if [ -z "${RECIPE_SKIP_STORAGE:-}" ]; then
  for f in $folders; do
    [ -d "/bulk/shares/$share/$f" ] || install -d -o adminuser -g users -m 2775 "/bulk/shares/$share/$f"
  done
  ok "$(t 'Folders in the share: %s' "$folders")"
fi

step "Graphics card"
if $RUNS_DOCKER; then   # read only: the recipe never adds a device to the container docker
  if [ "$(incus config get docker nvidia.runtime 2>/dev/null)" = true ] &&
     incus exec docker -- sh -c 'docker info --format "{{json .Runtimes}}" | grep -q nvidia' </dev/null >/dev/null 2>&1; then
    nv=yes
  fi
elif incus config device get "$ct" gpu type >/dev/null 2>&1; then
  ok "passed in already"
  [ "$(incus config get "$ct" nvidia.runtime)" != true ] || nv=yes
elif nvidia_gpu "$ct"; then
  nv=yes
else
  pci=$(incus query /1.0/resources 2>/dev/null | jq -r '[.gpu.cards[] | select(.driver == "i915" or .driver == "xe" or .driver == "amdgpu")][0].pci_address // empty' 2>/dev/null || true)
  if [ -n "$pci" ]; then
    # the image adds its user to the group of the device, but never to group 0, so the device needs a group of its own
    render=$(incus exec "$ct" -- sh -c 'getent group render >/dev/null || groupadd -r render; getent group render | cut -d: -f3' </dev/null)
    incus config device add "$ct" gpu gpu "pci=$pci" "gid=${render:-0}" mode=0660 >/dev/null
  fi
fi

if ! $RUNS_DOCKER; then
  install_docker
  if [ "$nv" = yes ]; then
    nvidia_docker || { nv=no; warn "Docker can't use the NVIDIA card. Silo converts videos on the CPU; try again with: hs recipe silo --ask"; }
  fi
fi
if [ "$nv" = no ]; then
  dri=$(incus exec "$ct" -- sh -c 'for f in /dev/dri/renderD*; do [ -e "$f" ] && { printf "%s\n" "$f"; exit 0; }; done; exit 0' </dev/null || true)
fi
gpusvc=""; gpuenv=""; nl=$'\n'
if [ "$nv" = yes ]; then
  gpusvc="${nl}    runtime: nvidia"
  gpuenv="${nl}      - NVIDIA_VISIBLE_DEVICES=all${nl}      - NVIDIA_DRIVER_CAPABILITIES=all"
  ok "Silo gets the NVIDIA card"
elif [ -n "$dri" ]; then
  gpusvc="${nl}    devices: [\"/dev/dri:/dev/dri\"]"
  gpuenv="${nl}      - SILO_HW_ACCEL=vaapi${nl}      - SILO_HW_DEVICE=$dri"
  ok "Silo gets the graphics chip (/dev/dri)"
else
  warn "No graphics card for Silo: it converts videos on the CPU."
fi

step "Silo"
tz=$(timedatectl show -p Timezone --value 2>/dev/null || echo Etc/UTC)
uid=${ids%%:*}; gid=${ids##*:}
if $RUNS_DOCKER; then dir=$APP_DIR; else dir=/opt/silo; fi
# NOT a recursive chown: the image's database files in config belong to its own users. SECRET_KEY is written once, inside the container,
# so it never passes argv or the host.
in_ct "Preparing the folders and the secret key" '
  mkdir -p "$1/config" "$1/transcode" "$1/downloads"
  if [ ! -s "$1/.env" ]; then
    umask 077
    key=$(head -c 48 /dev/urandom | base64 | tr -d "\n")
    printf "SECRET_KEY=%s\n" "$key" > "$1/.env.new"
    mv "$1/.env.new" "$1/.env"
  fi' "$dir"
compose_file() {
  cat <<YML
services:
  $app:
    image: ghcr.io/silo-server/silo-server:$SILO_TAG
    container_name: $app
    restart: unless-stopped
    stop_grace_period: 2m
    env_file: [".env"]
    ports: ["$PORT:8080", "$JF_PORT:8096", "$ABS_PORT:13378", "8094:8094/udp"]
    environment:
      - TZ=$tz
      - PUID=$uid
      - PGID=$gid
      - ENABLE_REDIS=true
      - JF_PORT=8096
      - ABS_PORT=13378$gpuenv
    volumes:
      - $dir/config:/config
      - $dir/transcode:/tmp/silo-transcode
      - $dir/downloads:/tmp/silo-download-artifacts
      - /media:/mnt/media:ro
      - /proc/meminfo:/host/proc/meminfo:ro
      - /proc/stat:/host/proc/stat:ro
      - /proc/loadavg:/host/proc/loadavg:ro$gpusvc
YML
}
# the compose file is written again at every run; Silo's data and .env stay in <dir>
if $RUNS_DOCKER; then
  compose_file | child_compose "$app"
else
  compose_file | incus exec "$ct" -- sh -c "cat > $dir/docker-compose.yml.new && mv $dir/docker-compose.yml.new $dir/docker-compose.yml" ||
    fail "$(t "Could not write the compose file of '%s'." "$app")"
  in_ct "Checking the settings" 'cd "$1" && docker compose config -q' "$dir"
fi

logs="docker compose -p $app -f $dir/docker-compose.yml logs --tail 50"
if [ -n "${RECIPE_SKIP_PULL:-}" ]; then
  note "skipped (RECIPE_SKIP_PULL): nothing downloaded, Silo not started"
elif $RUNS_DOCKER; then
  in_ct "Downloading Silo (several hundred MB)" 'cd "$1" && docker compose -p "$2" pull -q' "$dir" "$app"
  spin "Starting Silo" child_up "$app"
  wait_page Silo "$logs" --path /api/v1/health --ok --tries 300
else
  in_ct "Downloading Silo (several hundred MB)" 'cd "$1" && docker compose -p "$2" pull -q' "$dir" "$app"
  in_ct "Starting Silo" 'cd "$1" && docker compose -p "$2" up -d --remove-orphans' "$dir" "$app"
  wait_page Silo "$logs" --path /api/v1/health --ok --tries 300
fi

step "Backup"
# The database runs inside the app's container and lets only its own user in without a password, so hs-dump postgres-compose (which
# runs as root there) does not fit: the recipe declares its own command.
dump="mkdir -p /var/backups/hs/$app && cd $dir && docker compose -p $app exec -T -u silo $app pg_dump -h /run/postgresql -U silo -Fc silo > /var/backups/hs/$app/silo.pgdump.tmp && [ -s /var/backups/hs/$app/silo.pgdump.tmp ] && mv /var/backups/hs/$app/silo.pgdump.tmp /var/backups/hs/$app/silo.pgdump"
media_backup "$dump"
$RUNS_DOCKER || ok "$(t "'%s' is in the nightly backup (hs backup ct %s off: take it out)" "$ct" "$ct")"

# The web page has logins of its own, but the project is a pre-release: private by default.
if $RUNS_DOCKER; then   # ct is docker here: the service is the app (RECIPE_NAME= keeps declare_service from renaming it to "docker")
  RECIPE_NAME= declare_service "$app" Silo silo private-ok Apps "Films, series"
else
  declare_service silo Silo silo private-ok Apps "Films, series"
fi

recipe_facts web
kv "Share" "\\\\$(hostname)\\$share"
kv "Folders" "$folders"
kv "Jellyfin apps" "$(t '%s, port %s' "${ip:-?}" "$JF_PORT")"
box <<DONE
$(say "1. Open the page NOW and finish the setup: until then anyone on your network can make the admin account.")
$(say "2. Add the libraries in Silo, from /mnt/media/movies and /mnt/media/series.")
$([ "$nv" != yes ] || say "3. NVIDIA: check the hardware transcoding setting in Silo's admin pages.")
$(t '4. Keep a copy of %s (in the container %s): without its SECRET_KEY the keys stored in Silo are lost.' "$dir/.env" "$ct")
$(docs_hint silo)
DONE
