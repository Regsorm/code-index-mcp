#!/bin/bash
# Проверка deploy/docker/entrypoint.sh без Docker: вместо bsl-indexer — заглушка.
# Когда один из процессов падает, второй должен быть остановлен, код выхода 1.
#
#   bash tests/docker_entrypoint.sh
#
# Код выхода 0 — все проверки прошли.
set -uo pipefail

ENTRYPOINT="$(cd "$(dirname "$0")/.." && pwd)/deploy/docker/entrypoint.sh"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
mkdir "$WORK/bin"
cat > "$WORK/bin/bsl-indexer" <<'STUB'
#!/bin/bash
# $1 — daemon или serve; упавшим становится тот, кто назван в FAILING.
echo $$ > "$CODE_INDEX_HOME/$1.pid"
[[ "$1" == daemon ]] && echo '{}' > "$CODE_INDEX_HOME/daemon.json"
if [[ "$1" == "$FAILING" ]]; then
  sleep 2
  exit 3
fi
exec sleep 30
STUB
chmod +x "$WORK/bin/bsl-indexer"

failures=0
for failing in serve daemon; do
  other=$([[ $failing == serve ]] && echo daemon || echo serve)
  home="$WORK/$failing"
  mkdir "$home"
  : > "$home/daemon.toml"
  FAILING=$failing CODE_INDEX_HOME="$home" PATH="$WORK/bin:$PATH" \
    bash "$ENTRYPOINT" > "$home/out" 2>&1
  code=$?
  sleep 0.5
  problem=""
  [[ $code -eq 1 ]] || problem="код выхода $code"
  grep -q "останавливаю контейнер" "$home/out" || problem="$problem; нет строки об остановке"
  if kill -0 "$(cat "$home/$other.pid")" 2>/dev/null; then
    kill "$(cat "$home/$other.pid")"
    problem="$problem; процесс $other остался"
  fi
  if [[ -z "$problem" ]]; then
    echo "ok   упал $failing, $other остановлен"
  else
    echo "FAIL упал $failing: $problem"
    failures=$((failures + 1))
  fi
done
[[ $failures -eq 0 ]]
