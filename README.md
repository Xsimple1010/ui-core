# ui-core

Esqueleto de estado reativo para Flutter + Rust (FRB). Sem GraphQL, sem regra de negócio.

```
ui-core/           runtime: Store (pool + hub + cache TTL), Atom (valor global + status)
ui-core-macros/    #[entity("Nome")] e #[entity("Nome", atom)]  (proc-macro, re-exportada por ui-core)
```

No app:

```toml
ui-core = { git = "...", package = "ui-core" }   # ou path = "../ui-core/ui-core"
flutter_rust_bridge = "=2.13.0"
```

```rust
use ui_core::entity;

#[entity("Machine")]            // muitos itens com id
#[derive(Default)] #[frb(ignore)]
pub struct MachineData { pub name: String }

#[entity("Admin", atom)]        // um valor global com status
#[derive(Default)] #[frb(ignore)]
pub struct AdminProfileData { pub name: String }
```

Requisitos do app: módulo `crate::frb_generated` (gerado pelo FRB, de onde vem `StreamSink`)
e `use flutter_rust_bridge::frb;` no módulo onde a macro é usada.

Rust: `MACHINES.insert(id, data)` · `ADMIN.begin().set(data)` / `.empty()` / `.fail(msg)` · `ADMIN.clear()`.
