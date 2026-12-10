---
name: upstream-sync
description: Monitora, compara e integra melhorias dos portais upstream Koimsurai/Arke (koimsurai) e tichdog/ArkeRu (arkeru) no repositório eArke (origin). Use quando o usuário pedir para verificar portais, buscar melhorias, comparar upstreams ou fazer merge/cherry-pick de Arke ou ArkeRu.
---

# Upstream Sync (`eArke` <- `koimsurai` & `arkeru`)

O `eArke` (`origin` -> `https://github.com/eurairapelli/eArke.git`) mantém sua própria versão e diferenciais, enquanto acompanha dois portais upstream com push bloqueado (`no_push`):
- **`koimsurai`**: `https://github.com/Koimsurai/Arke.git`
- **`arkeru`**: `https://github.com/tichdog/ArkeRu.git`

## Fluxo Padrão de Controle

### 1. Atualizar e Listar Melhorias Pendentes
Execute o script auxiliar (read-only) no workspace:
```powershell
.\tools\upstream-sync.ps1
```
Ou manualmente:
```powershell
git fetch koimsurai
git fetch arkeru
git log --oneline --no-merges main..koimsurai/main
git log --oneline --no-merges main..arkeru/main
```

### 2. Inspecionar e Triar Commits
Para commits interessantes, inspecione o diff e arquivos afetados:
```powershell
git show --stat <commit>
git show <commit>
```
Ao avaliar um commit, verifique:
- **Benefício**: performance, correção de bug, UX, suporte Windows/platform, indexação.
- **Risco de conflito com diferenciais do `eArke`**: confira especialmente `crates/core/src/content_index*`, `crates/indexd/src/content.rs`, Win+E multi-window e `docs/prs/agent-diferencial.md`.
- Apresente ao usuário um resumo curto (hash, portal, título, impacto/risco) antes de aplicar, a menos que o usuário já tenha pedido para aplicar tudo de um portal/branch específico.

### 3. Aplicar em Branch de Triagem e Validar
Nunca faça cherry-pick/merge cego direto na `main` sem validar:
```powershell
git checkout -b sync/<portal>-<yyyyMMdd> main
# Para commits específicos:
git cherry-pick -x <commit1> <commit2>
# Ou para merge completo de um branch:
git merge --no-ff <portal>/<branch>
```
Valide antes de integrar na `main`:
```powershell
cargo check --workspace
cargo test -p arke-core -p arke-indexd
```

### 4. Integrar na `main` e Publicar no `eArke`
Após validação:
```powershell
git checkout main
git merge --no-ff sync/<portal>-<yyyyMMdd>
git push origin main
git branch -d sync/<portal>-<yyyyMMdd>
```

> [!CAUTION]
> Nunca altere ou remova `no_push` dos remotes `koimsurai` e `arkeru`. Todo `push` deve ir exclusivamente para `origin` (`eurairapelli/eArke`).
