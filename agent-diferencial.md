# Diferencial do Agente: indexação de conteúdo de arquivos

Melhoria no **Arke**: escolher **pastas**, **subpastas excluídas** e **extensões** cujo conteúdo é indexado, para buscar dentro de fontes AdvPL/TLPP. Padrão: `tlpp`, `prw`, `prx`, `ahu`.

---

## 1. Como usar

1. Abra **Configurações (`Ctrl+,`) › Pesquisa › Indexação de conteúdo**.
2. Ative **Indexar conteúdo dos arquivos**.
3. Em **Pastas indexadas**, clique em **Procurar…** (ou cole o caminho e clique em **Adicionar**).
4. Se quiser ignorar subpastas, adicione-as em **Subpastas excluídas**.
5. Ajuste **Extensões indexadas** se precisar e clique em **Aplicar**.
6. Busque com `Ctrl+K` e `content:FwExecAuto`. Filtros combinam: `ext:tlpp content:MinhaFuncao`.

A busca por conteúdo no escopo "Este Computador" funciona mesmo com o índice de nomes desligado. Ela só encontra o que está nas pastas indexadas.

---

## 2. Como funciona

- Cada arquivo é lido e convertido em **trigramas** (sequências de 3 bytes) do texto em minúsculas. A busca cruza as listas de trigramas e abre só os candidatos, para confirmar e mostrar a linha. Por isso trechos no meio de um nome (`ExecAuto` dentro de `FwExecAuto`) são encontrados.
- **Codificação:** UTF-8, UTF-16 (com BOM) e **Windows-1252**, comum em fontes AdvPL. Buscas com acento (`content:geração`) funcionam sem diferenciar maiúsculas.
- **Atualização incremental:** só relê arquivos cujo tamanho ou data mudaram. Roda ao abrir o app, ao mudar as configurações, em **Reindexar agora** e automaticamente **a cada 5 minutos**.
- **Cache:** `content-index.bin`, comprimido com zlib, na mesma pasta do índice de nomes.

---

## 3. Limites

- Um arquivo novo ou alterado pode levar até 5 minutos para aparecer (não há monitoramento em tempo real como o do Windows Search).
- Só arquivos de texto de até 20 MB. PDF e Office não entram no índice.
- Links simbólicos, arquivos só na nuvem e pastas ignoradas pelo índice de nomes ficam de fora.
- A busca por conteúdo em **"esta pasta"/subpastas** continua sendo a original do Arke: não usa este índice e não trata acentos em Windows-1252.
- O desempenho não foi medido contra o Windows Search nem em uma base real de fontes.

---

## 4. Arquivos

### Core
- `crates/core/src/content_index.rs` *(novo)*: índice, busca, cache, decodificação, serviço em segundo plano e testes.
- `crates/core/src/lib.rs`: exporta o módulo.

### Aplicação
- `settings.rs`, `settings/read.rs`: campos `content_index_enabled`, `content_index_paths`, `content_index_excluded`, `content_index_extensions`.
- `global_search.rs`: liga o serviço às configurações.
- `explorer/scope.rs`: `content:` em "Este Computador" usa o índice e mostra os resultados.
- `workspace/settings_panel.rs`, `search_page.rs`, `registry.rs`: grupo de configurações e botão **Procurar…**.
- `locales/settings.yml`: textos nos 10 idiomas do app.
- `tests/search.rs`: teste pela janela da busca por conteúdo.

### Plataforma
- `types.rs`, `windows/picker.rs`: o diálogo de abrir passa a poder escolher **pasta**.

---

## 5. Correções feitas na conferência

| Problema | Efeito |
| --- | --- |
| A tela mostrava sempre "não é possível pesquisar dentro de arquivos" | A busca rodava, mas os resultados não apareciam |
| ID errado após um arquivo binário ou ilegível | Resultados faltando ou apontando para outro arquivo |
| Fontes em Windows-1252 | Busca com acento não encontrava |
| Índice só atualizava ao abrir o app ou mudar configurações | Arquivos novos não apareciam |
| Reindexações concorrentes | Status errado e risco de gravar índice antigo por cima |
| Textos só em inglês e português, com status fixo em português | Outros idiomas incompletos |

---

## 6. Testes

- Testes novos (core e janela) passam; `cargo clippy` sem avisos em core, platform e app.
- A suíte completa já tem falhas **sem estas mudanças** (conferido em uma cópia limpa do `HEAD`): testes de janela instáveis em paralelo, `finish_first`, `startup`, `virtual_drop`, `whats_new`, entre outros.
- Falta o teste manual no app aberto, em especial o botão **Procurar…**.

---

## 7. `Win+E` e Múltiplas Janelas no Estilo Windows Explorer

- **Processo único residente (`instance.rs`):** O Arke abre novas janelas GPUI dentro do mesmo `arke.exe` residente via *Named Pipe*, compartilhando GPU, `GlobalSearch`, `ContentIndexService`, fontes e caches — permitindo abrir várias telas com baixo consumo de memória.
- **Nova configuração `win_e_new_window` (`settings.rs`, `read.rs`):**
  - Padrão `true`: pressionar `Win+E` (`open_fresh` / `open_target_in` em `open_request.rs`) sempre abre uma nova janela leve no mesmo processo, igual ao Windows Explorer, mesmo que `single_window` continue ativo para pastas abertas por outros programas.
  - Exposta em **Configurações › Integração** (`startup.rs`, `registry.rs`) como **"Win+E sempre abre uma nova janela"**.

---

## 8. Melhorias de UX na Pesquisa e Configuração

- **Atalho direto na barra de busca (`filters.rs`, `scope.rs`):**
  - Adicionado o link **"Configurar pastas e extensões indexadas..."** logo abaixo de *"Pesquisar no conteúdo dos arquivos"* no painel dropdown de busca.
  - Liberado o switch *"Pesquisar no conteúdo dos arquivos"* no escopo **Este Computador** quando o índice de conteúdo está ativo.
- **Configurações › Pesquisa (`registry.rs`, `search_page.rs`):**
  - Grupo **Indexação de conteúdo** posicionado logo após **Índice** (antes de Escopo, Rede e Classificação) para fácil acesso.
  - Botão nativo **Procurar...** (`FOS_PICKFOLDERS` via `Browse::ContentFolder` / `Browse::ContentExcluded`) para escolher pastas e subpastas excluídas.
  - **Chips clicáveis** (`.tlpp ×`, `.prw ×`, `.prx ×`, `.ahu ×`) para visualizar e remover extensões com um clique.

---

## 9. Build Release, Atualização Local e Instalador (Inno Setup 7)

- **Binário Release:** `cargo build --release -p arke-app` (LTO fat, `opt-level = 3`, `codegen-units = 1`) gera `target\release\arke.exe`.
- **Atualização local:** O executável instalado em `%LOCALAPPDATA%\Programs\Arke\arke.exe` é atualizado diretamente com o binário compilado.
- **Instalador:** Gerado via Inno Setup 7 (`ISCC.exe`) a partir de `installer\arke.iss`, produzindo `dist\arke-0.12.3-setup.exe`.
- **Versionamento:** Alterações versionadas em commits Git locais com mensagens descritivas.
