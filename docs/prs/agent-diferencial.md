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

---

## 10. Seção Técnica: Alterações Detalhadas por Arquivo

Base de comparação: `588f3303..158f9739` (**17 arquivos alterados**, `+2045` inserções / `-30` remoções).

### Camada Core (`crates/core`)
| Arquivo | Delta | Alterações Técnicas |
| --- | --- | --- |
| `crates/core/src/content_index.rs` | `+1037` *(novo)* | Motor de índice invertido de trigramas (`ContentIndex`, `ContentIndexService`, `ContentIndexOptions`, `ContentIndexStatus`, `ContentSearchHit`). Suporte a `DEFAULT_CONTENT_EXTENSIONS` (`tlpp`, `prw`, `prx`, `ahu`), construção paralela, decodificação UTF-8 / UTF-16 / Windows-1252, interseção de *posting lists* ordenadas, verificação exata por linha via `ContentMatcher`, refresh incremental por `(caminho, tamanho, mtime)`, persistência atômica comprimida com zlib (`content-index.bin`) e 4 testes unitários. |
| `crates/core/src/lib.rs` | `+1` | Exportação pública do módulo `pub mod content_index;`. |

### Camada Plataforma (`crates/platform`)
| Arquivo | Delta | Alterações Técnicas |
| --- | --- | --- |
| `crates/platform/src/types.rs` | `+2` | Adicionado campo `folders: bool` em `PickRequest` para habilitar seleção de diretórios no diálogo nativo. |
| `crates/platform/src/windows/picker.rs` | `+24 / -?` | Uso de `FOS_PICKFOLDERS` em `IFileOpenDialog` quando `pick.folders == true`, omitindo `SetFileTypes` para diálogos de pasta. |

### Camada Aplicação (`crates/app`)
| Arquivo | Delta | Alterações Técnicas |
| --- | --- | --- |
| `crates/app/src/settings.rs` | `+21` | Adicionados em `Settings`: `content_index_enabled`, `content_index_paths`, `content_index_excluded`, `content_index_extensions` (padrão `tlpp, prw, prx, ahu`) e `win_e_new_window` (padrão `true`), além de normalização de drive em `migrate_to_2`. |
| `crates/app/src/settings/read.rs` | `+5` | Inclusão das novas chaves no macro `settings!` para leitura e gravação automática em `settings.json`. |
| `crates/app/src/global_search.rs` | `+74` | Integração de `ContentIndexService` ao `GlobalSearch` (`sync_content`, `content_service`, `content_search`, `rebuild_content`), gerenciando o ciclo de vida e o cache `content-index.bin`. |
| `crates/app/src/open_request.rs` | `+14` | `open_target_in` (para `Target::Home`) e `open_fresh` passam a respeitar `win_e_new_window`, abrindo nova janela GPUI no mesmo processo residente em vez de aba. |
| `crates/app/src/explorer/scope.rs` | `+82` | `run_global` consulta `ContentIndexService` quando há `content:...` no escopo "Este Computador" e converte `ContentSearchHit` para `SearchResults` com `snippet`; atualizado `contents_usable(cx)`. |
| `crates/app/src/explorer/filters.rs` | `+35` | `contents_unavailable(cx)` e `contents_usable(cx)` liberam o switch *"Pesquisar no conteúdo dos arquivos"* em "Este Computador" quando `content_service` está ativo; `contents_row` ganha link **"Configurar pastas e extensões indexadas..."** que dispara `OpenSettings`. |
| `crates/app/src/workspace/settings_panel.rs` | `+65` | Adicionados `Browse::ContentFolder` e `Browse::ContentExcluded` (diálogo nativo de pastas) e os inputs `content_path_input`, `content_exclude_input` e `content_ext_input` com handlers de `InputEvent::Confirm`. |
| `crates/app/src/workspace/settings_panel/search_page.rs` | `+297` | Implementadas as views `content_index_enabled`, `content_index_status` (com botão *Reindexar agora*), `content_index_paths`, `content_index_excluded` (ambas com botão *Procurar…* + adicionar/remover) e `content_index_extensions` (com *Aplicar*, *Padrão* e chips removíveis `.ext ×`). |
| `crates/app/src/workspace/settings_panel/startup.rs` | `+11` | Adicionado o switch `win_e_new_window` na seção de integração do shell Windows. |
| `crates/app/src/workspace/settings_panel/registry.rs` | `+54` | Registrados `GroupId::ContentIndex` (posicionado logo após `GroupId::Index` em `PageId::Search`) e suas 5 linhas, além da linha `win-e-new-window` em `PageId::Integration`. |
| `crates/app/locales/settings.yml` | `+196` | Traduções das novas opções nos 10 idiomas do app (`settings.content_index_*`, `settings.win_e_new_window*` e `filter.contents_configure`). |
| `crates/app/src/tests/search.rs` | `+52` | Adicionado teste de integração pela janela cobrindo a busca por conteúdo no índice. |

### Artefatos de Build e Distribuição (fora do controle de versão)
- **Binário Release:** `target/release/arke.exe` (`53.527.040` bytes).
- **Cópia Local Atualizada:** `%LOCALAPPDATA%\Programs\Arke\arke.exe` (`53.527.040` bytes).
- **Instalador Inno Setup 7:** `dist/arke-0.12.3-setup.exe` (`15.657.143` bytes).

---

## 11. Evolução: Índice de Conteúdo no Serviço (`arke-indexd`) e Auto-Start

Para evitar reconstruir o índice de trigramas a cada abertura do app e mantê-lo residente mesmo com o app fechado, o `ContentIndexService` passou a ser hospedado diretamente no serviço de background **`arke-indexd`** (com *fallback* automático para execução local no processo do app caso o serviço não esteja instalado ou seja incompatível).

- **Inicialização automática (`install.rs`):** O serviço Windows do `arke-indexd` passou de `SERVICE_DEMAND_START` para **`SERVICE_AUTO_START`** (`CreateServiceW` e `ChangeServiceConfigW`), subindo automaticamente com o sistema.
- **Persistência e residência (`server.rs`):**
  - Ao iniciar com modo *idle* habilitado, o servidor carrega `%ProgramData%\Arke\content-index.cfg` (`load_content_config`) e já inicia o `ContentIndexService` com `rebuild()`.
  - Quando há índice de conteúdo ativo (`server.content`), o loop de ociosidade não encerra o serviço por *idle*, mantendo o índice quente em memória.
  - `Server::stop()` encerra de forma limpa o `ContentIndexService` hospedado.
- **Protocolo IPC via Named Pipe (`proto.rs`, `client.rs`):**
  - Novos comandos `Request::ContentSync`, `Request::ContentRebuild`, `Request::ContentStatus` e `Request::ContentSearch`.
  - Novas respostas `Reply::ContentAck`, `Reply::ContentStatus(ContentIndexStatus)` e `Reply::ContentHits(Option<Vec<WireContentHit>>)`.
- **Integração no App (`global_search.rs`, `platform/sys.rs`, `scope.rs`, `filters.rs`, `search_page.rs`):**
  - `GlobalSearch` detecta `use_remote_content()` (`Roots::LocalDrives`, não-portable e serviço instalado) e sincroniza as configurações via `search_service_content_sync`, consultando status (`poll_content_status`) e executando buscas (`search_service_content_search`) no serviço.
  - Se o serviço não responder (ex.: versão antiga), faz *fallback* transparente para o `ContentIndexService` local em memória.

---

## 12. Cancelamento, Progresso e Otimizações de Exclusão/Lixeira

Melhorias na responsividade de exclusão de arquivos no Windows e na atualização da lista no Explorer:

- **Cancelamento imediato na Lixeira rápida (`fast_recycle.rs`, `bin_evict.rs`, `fileops/perform.rs`):**
  - `Evictor::evict_while` interrompe a remoção de itens antigos da Lixeira quando `stop()` retorna `true`.
  - `tree_size_stop`, `tree_size_over_stop`, `tree_size_upto_stop` e `Limits::exceeds_bin_stop` verificam `progress.cancel` durante a travessia de diretórios e o expurgo (`Drive::add`), evitando travamentos ao cancelar.
  - `perform_tracked` passa a registrar `work_total`/`work_done` e logs de duração para a passagem rápida e para o *fallback* da engine (`delete(recycle): fast pass ...` / `engine fallback ...`).
- **Cache de detecção de SSD no `purge` (`purge.rs`):**
  - `purge` atualiza `work_total`/`work_done` por item e usa `solid_state_cached` + `remove_tree_with`, evitando consultar `solid_state_at` repetidamente para arquivos da mesma unidade.
- **Atualização de visualização após operações em lote (`explorer/ops.rs`):**
  - Quando a lista de nomes pendentes e a visualização são grandes (`names.len() > 8 && view.len() > 32`), `still_present` usa `HashSet<&str>` em vez de busca linear aninhada, evitando custo quadrático na atualização da UI.

---

## 13. Seção Técnica: Alterações Incrementais sobre `158f9739` (Working Tree)

Delta atual sobre `158f9739`: **16 arquivos alterados**, `+893` inserções / `-59` remoções.

### Serviço de Indexação (`crates/indexd`)
| Arquivo | Delta | Alterações Técnicas |
| --- | --- | --- |
| `crates/indexd/src/proto.rs` | `+303 / -?` | Adicionados `Request::{ContentSync, ContentRebuild, ContentStatus, ContentSearch}`, `Reply::{ContentAck, ContentStatus, ContentHits}`, `WireContentHit` e testes de serialização binária. |
| `crates/indexd/src/server.rs` | `+142 / -?` | `HostedContent` em `Server`, `sync_content`, despacho dos novos `Request::Content*`, persistência em `%ProgramData%\Arke\content-index.cfg` e bloqueio de *idle shutdown* enquanto o índice de conteúdo estiver ativo. |
| `crates/indexd/src/client.rs` | `+70` | Adicionados `content_sync`, `content_rebuild`, `content_status` e `content_search` com timeout `CONNECT_TIMEOUT * 2`. |
| `crates/indexd/src/install.rs` | `+8 / -?` | Alterado início do serviço Windows de `SERVICE_DEMAND_START` para `SERVICE_AUTO_START` em `CreateServiceW` e `ChangeServiceConfigW`. |

### Camada Core e Plataforma (`crates/core`, `crates/platform`)
| Arquivo | Delta | Alterações Técnicas |
| --- | --- | --- |
| `crates/core/src/content_index.rs` | `+3 / -?` | Tornado `pub fn to_entry(&self) -> Entry` em `IndexedContentFile`. |
| `crates/platform/src/windows/fast_recycle.rs` | `+56 / -?` | Suporte a `stop: Option<&AtomicBool>` em `tree_size_*_stop`, `Limits::exceeds_bin_stop`, `Batch::add` e `Drive::add`, além de teste unitário de cancelamento imediato. |
| `crates/platform/src/windows/bin_evict.rs` | `+14 / -?` | Adicionado `Evictor::evict_while` com predicado `stop: &dyn Fn() -> bool`. |
| `crates/platform/src/windows/fileops/perform.rs` | `+58 / -?` | Verificação de `progress.cancel` na passagem rápida, atualização de `work_total`/`work_done` e logs de tempo para *fast pass* e *engine fallback*. |
| `crates/platform/src/windows/purge.rs` | `+35 / -?` | Adicionado `solid_state_cached` e `remove_tree_with`, além de progresso `work_total`/`work_done` por item. |

### Camada Aplicação (`crates/app`)
| Arquivo | Delta | Alterações Técnicas |
| --- | --- | --- |
| `crates/app/src/global_search.rs` | `+204 / -?` | Suporte a índice de conteúdo remoto via `arke-indexd` (`content_remote`, `content_remote_status`, `content_remote_polled`, `poll_content_status`, `has_content_index`, `content_status`) com *fallback* para `ContentIndexService` local. |
| `crates/app/src/platform/sys.rs` | `+11 / -?` | Reexportação das funções `search_service_content_*` para Windows e não-Windows. |
| `crates/app/src/platform/unported/sys.rs` | `+25` | Stubs `search_service_content_*` para plataformas não-Windows. |
| `crates/app/src/explorer/scope.rs` | `+8 / -?` | `run_global` e `computer_placeholder` atualizados para usar `GlobalSearch::has_content_index`, `poll_content_status` e `content_status`. |
| `crates/app/src/explorer/filters.rs` | `+2 / -?` | `contents_unavailable` atualizado para verificar `!GlobalSearch::has_content_index(cx)`. |
| `crates/app/src/workspace/settings_panel/search_page.rs` | `+4 / -?` | `content_index_status` atualizado para usar `poll_content_status(cx)` e `content_status(cx)`. |
| `crates/app/src/explorer/ops.rs` | `+9 / -?` | Uso de `HashSet<&str>` em `still_present` quando `names.len() > 8 && view.len() > 32`. |
