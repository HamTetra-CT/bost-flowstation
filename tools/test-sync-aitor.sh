#!/usr/bin/env bash
# Teste local do planeamento, sem rede e sem publicar no canal.
set -euo pipefail

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cp "$(dirname "$0")/sync-aitor.sh" "$tmp/"
cd "$tmp"
export BOST_SYNC_FORK_URL="$tmp/source" BOST_SYNC_UPSTREAM_URL="$tmp/source"
git init -q --template= -b beta source
git -C source config user.name 'Teste'
git -C source config user.email 'teste@example.org'
git -C source config commit.gpgsign false

commit_file() {
    printf '%s\n' "$2" > "source/$1"
    git -C source add -- "$1"
    git -C source commit -qm "$2"
    git -C source rev-parse HEAD
}

reject() {
    if bash sync-aitor.sh "$@" >output 2>diagnostic; then
        echo "Foi aceite um candidato inválido em $1." >&2
        exit 1
    fi
    test ! -s output
}

initial=$(commit_file data origem)
git -C source switch -qc bost-stable
stable=$(commit_file data hamtetra)
export BOST_SYNC_INITIAL_STABLE="$stable" BOST_SYNC_INITIAL_UPSTREAM="$initial"
git -C source switch -q beta
beta=$(commit_file data aitor)
reject conflito
grep -q 'resolução manual' diagnostic

# A revisão é um commit com dois pais e a referência beta na mensagem.
git -C source switch -qc reviewed bost-stable
if git -C source merge --no-commit --no-ff beta >merge-log 2>&1; then
    exit 1
fi
printf 'resolvido\n' > source/data
git -C source add data
git -C source commit -qm 'Integrar' -m "Aitor-Upstream: $beta"
reviewed=$(git -C source rev-parse HEAD)
mkdir sync-resolutions
printf '%s\n' "$beta" > "sync-resolutions/$stable"
reject pais-invalidos
printf '%s\n' "$reviewed" > "sync-resolutions/$stable"
bash sync-aitor.sh plan >output
grep -qx 'update=true' output
grep -qx "candidate=$reviewed" output
bash sync-aitor.sh validate "$stable" "$beta" "$reviewed" | diff -u output -
reject trocado "$stable" "$beta" "$stable"

# Uma revisão de outro histórico não pode substituir beta, mesmo com pais válidos.
git -C source switch -qc divergente "$initial"
commit_file data alternativo >/dev/null
git -C source branch -f beta HEAD
reject divergente
grep -q 'histórico atual' diagnostic
git -C source branch -f beta "$beta"

# Se beta avançar, testar novamente a fusão e manter a resolução como pai.
git -C source switch -q beta
next=$(commit_file other novidade)
reject desatualizado "$stable" "$beta" "$reviewed"
bash sync-aitor.sh newer >output
candidate=$(sed -n 's/^candidate=//p' output)
test "$(git -C newer show -s --format=%P "$candidate")" = "$reviewed $next"
test "$(git -C newer show "$candidate:data")" = resolvido
test "$(git -C newer show "$candidate:other")" = novidade
bash sync-aitor.sh repeat "$stable" "$next" "$candidate" | diff -u output -
git -C source switch -qc conflito-seguinte
commit_file data incompatível >/dev/null
git -C source branch -f beta HEAD
reject conflito-seguinte
grep -q 'resolução manual' diagnostic
git -C source branch -f beta "$next"
git -C source switch -q beta
git -C newer push -q hamtetra "$candidate:refs/heads/bost-stable"
bash sync-aitor.sh current | grep -qx 'update=false'
commit_file data novo-conflito >/dev/null
reject novo-conflito
grep -q 'resolução manual' diagnostic
printf 'Sincronização verificada.\n'
