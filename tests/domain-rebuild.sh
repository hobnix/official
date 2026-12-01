#!/usr/bin/env bash
# The rebuild of the domain recipe, with both kinds of core: one with recipe_rebuild (instance locks: it frees the recipe's locks, then rebuilds)
# and one without (the recipe runs rebuild.sh itself). The recipe runs from "the controller exists" to its end against a stub recipe library,
# stub tools and a stub rebuild.sh. No root, no server, no incus.
# The core checkout (CI puts it in ./core; HS_CORE names another). The packages under test are the ones of THIS repository.
HERE=$(cd "$(dirname "$0")/.." && pwd)
CORE=${HS_CORE:-$HERE/core}
[ -f "$CORE/tests/lib.sh" ] || { echo "no core checkout: set HS_CORE=<folder of hobnix/core>" >&2; exit 77; }
# shellcheck source=/dev/null
. "$CORE/tests/lib.sh"
R=$HERE/recipes/domain/run.sh
bin=$WORK/bin; fake=$WORK/scripts; calls=$WORK/calls; ads=$WORK/ads
mkdir -p "$bin" "$fake"

# only what the recipe uses on this path
cat > "$WORK/lib.sh" <<'LIB'
t() { local f=$1; shift; printf "$f" "$@"; }
say() { echo "$*"; }
step() { echo "$*"; }; ok() { echo "$*"; }; note() { echo "$*"; }; warn() { echo "$*"; }
fail() { echo "$*"; exit 1; }
box() { cat; }
kv() { echo "$*"; }
spin() { :; }
ensure_container() { :; }
address() { echo 192.0.2.40; }
machine_set() { :; }
machine_has() { :; }
recipe_facts() { :; }
docs_hint() { :; }
LIB
# the newer core: the same library and recipe_rebuild
{ cat "$WORK/lib.sh"; echo 'recipe_rebuild() { echo recipe_rebuild >> "$CALLS"; bash "$HS_SCRIPTS/rebuild.sh" via-recipe_rebuild; }'; } > "$WORK/lib-locks.sh"

cat > "$fake/rebuild.sh" <<'SH'
echo "rebuild.sh ${1:-direct}" >> "$CALLS"
[ "$ADS_AFTER" = no ] || touch "$ADS"
exit "$REBUILD_RC"
SH
echo 'echo sync-shares >> "$CALLS"' > "$fake/sync-shares.sh"
cat > "$bin/incus" <<'SH'
#!/usr/bin/env bash
case "$*" in
  *"Netbios domain"*) echo HOME ;;
  *"domain info"*) echo ad.home.lan ;;
esac
SH
printf '#!/usr/bin/env bash\necho "192.0.2.40 dc1.ad.home.lan"\n' > "$bin/getent"
printf '#!/usr/bin/env bash\n[ ! -e "$ADS" ] || echo ADS\n' > "$bin/testparm"
printf '#!/usr/bin/env bash\nexit 0\n' > "$bin/wbinfo"
chmod +x "$bin"/*

run() {   # run <library> <status of the rebuild> <does the configuration name the domain afterwards: yes|no>: sets $out, $rc, $seen
  rm -f "$calls" "$ads"; : > "$calls"
  rc=0
  out=$(env PATH="$bin:$PATH" HS_RECIPE_LIB="$WORK/$1" HS_SCRIPTS="$fake" HS_STATE_DIR="$WORK/state" HS_MACHINE_FILE="$WORK/machine.toml" \
    CALLS="$calls" ADS="$ads" REBUILD_RC="$2" ADS_AFTER="$3" RECIPE_NAME=dc1 RECIPE_SKIP_HOST= RECIPE_JOIN_DC= bash "$R" 2>&1) || rc=$?
  seen=$(tr '\n' ',' < "$calls")
}

for lib in lib.sh lib-locks.sh; do
  if [ "$lib" = lib.sh ]; then core="a core without recipe_rebuild"; want="rebuild.sh direct,"
  else core="a core with recipe_rebuild"; want="recipe_rebuild,rebuild.sh via-recipe_rebuild,"; fi
  echo "-- $core"
  run "$lib" 0 yes
  check_eq "the rebuild runs the right way, then the recipe goes on" "${want}sync-shares," "$seen"
  check_eq "and ends well" 0 "$rc"
  run "$lib" 1 yes
  check_eq "an error of the domain service only: the recipe goes on" "${want}sync-shares," "$seen"
  check_match "and says why" "cannot start before this server has joined" "$out"
  check_eq "and ends well" 0 "$rc"
  run "$lib" 1 no
  check_eq "a rebuild that really failed: nothing after it" "$want" "$seen"
  check_match "and says so" "The rebuild failed" "$out"
  check_eq "and ends with an error" 1 "$rc"
done
finish
