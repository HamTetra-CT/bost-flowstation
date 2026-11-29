#!/usr/bin/env bash
# Prepara a mesma fusão em cada tarefa, sem executar código do ramo do Aitor.
set -euo pipefail

die() {
    printf '%s\n' "$*" >&2
    exit 1
}

if [[ $# != 1 && $# != 4 ]]; then
    die "Utilização: sync-aitor.sh DIRETÓRIO [ESTÁVEL AITOR CANDIDATO]"
fi

repo=$1
[[ ! -e $repo ]] || die "O diretório de sincronização já existe."
fork_url=${BOST_SYNC_FORK_URL:-https://github.com/HamTetra-CT/bost-flowstation.git}
upstream_url=${BOST_SYNC_UPSTREAM_URL:-https://github.com/Aitorrio/bost-flowstation.git}
initial_stable=${BOST_SYNC_INITIAL_STABLE:-711077acf94ad20bb87ff691b136ea3b07dc8521}
initial_upstream=${BOST_SYNC_INITIAL_UPSTREAM:-b5a2b17646ac4b9396c5b4356bd028074694017e}

git init --quiet --template= "$repo"
git -C "$repo" remote add hamtetra "$fork_url"
git -C "$repo" remote add aitor "$upstream_url"
git -C "$repo" fetch --quiet --no-tags hamtetra refs/heads/bost-stable:refs/sync/stable
git -C "$repo" fetch --quiet --no-tags aitor refs/heads/beta:refs/sync/upstream
stable=$(git -C "$repo" rev-parse refs/sync/stable)
upstream=$(git -C "$repo" rev-parse refs/sync/upstream)

if [[ $# == 4 && ($stable != "$2" || $upstream != "$3") ]]; then
    die "O ramo HamTetra ou o ramo do Aitor mudou durante a validação. Volta a executar a sincronização."
fi

[[ $initial_upstream =~ ^[0-9a-f]{40}$ ]] || die "Referência inicial do Aitor inválida."
[[ $initial_stable =~ ^[0-9a-f]{40}$ ]] || die "Referência inicial HamTetra inválida."
git -C "$repo" merge-base --is-ancestor "$initial_stable" "$stable" \
    || die "O canal HamTetra perdeu o histórico OTA publicado. É preciso rever o ramo."
previous=$(git -C "$repo" log --first-parent -1 --grep='^Aitor-Upstream:' \
    --format='%(trailers:key=Aitor-Upstream,valueonly)' "$stable")
previous=${previous:-$initial_upstream}
[[ $previous =~ ^[0-9a-f]{40}$ ]] || die "Referência do Aitor inválida na versão HamTetra."
git -C "$repo" merge-base --is-ancestor "$initial_upstream" "$previous" \
    || die "A referência guardada do Aitor é incompatível com a referência inicial."
git -C "$repo" merge-base --is-ancestor "$previous" "$stable" \
    || die "O canal HamTetra perdeu a versão de referência do Aitor."
git -C "$repo" merge-base --is-ancestor "$previous" "$upstream" \
    || die "O histórico do ramo beta do Aitor foi reescrito. É preciso rever a fusão."

if git -C "$repo" merge-base --is-ancestor "$upstream" "$stable"; then
    if [[ $# == 4 && $stable != "$4" ]]; then
        die "O canal HamTetra já inclui esta versão do Aitor num commit diferente do candidato."
    fi
    printf 'update=false\nstable=%s\nupstream=%s\ncandidate=%s\n' "$stable" "$upstream" "$stable"
    printf 'O canal HamTetra já inclui %s.\n' "$upstream" >&2
    exit 0
fi

if ! tree=$(git -C "$repo" merge-tree --write-tree "$stable" "$upstream"); then
    printf '%s\n' "$tree" >&2
    die "A fusão com o ramo beta do Aitor precisa de resolução manual. O canal OTA continua na versão anterior."
fi

# A data depende dos dois commits. A fusão é reproduzida antes dos testes
# e antes da publicação com o mesmo conteúdo, autoria, pais e mensagem.
stable_time=$(git -C "$repo" show -s --format=%ct "$stable")
upstream_time=$(git -C "$repo" show -s --format=%ct "$upstream")
stamp="@$(($stable_time > $upstream_time ? $stable_time + 1 : $upstream_time + 1)) +0000"
candidate=$(
    GIT_AUTHOR_NAME='HamTetra Sync' GIT_AUTHOR_EMAIL='actions@users.noreply.github.com' \
    GIT_COMMITTER_NAME='HamTetra Sync' GIT_COMMITTER_EMAIL='actions@users.noreply.github.com' \
    GIT_AUTHOR_DATE="$stamp" GIT_COMMITTER_DATE="$stamp" \
        git -C "$repo" -c commit.gpgsign=false commit-tree "$tree" -p "$stable" -p "$upstream" \
        -m "Sincronizar o Bost FlowStation com Aitor beta ${upstream:0:8}" \
        -m "Aitor-Upstream: $upstream"
)

if [[ $# == 4 && $candidate != "$4" ]]; then
    die "A fusão reproduzida difere do candidato validado."
fi
printf 'update=true\nstable=%s\nupstream=%s\ncandidate=%s\n' "$stable" "$upstream" "$candidate"
