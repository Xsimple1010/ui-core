//! Esqueleto de estado reativo para apps Flutter + Rust (FRB).
//!
//! - [`store`]: `Store` (muitos itens com id: pool + hub + cache TTL) e
//!   `Atom` (um único valor global com status).
//! - [`entity`]: a macro que gera Row, Patch, View e as funções do FRB.
//!
//! No app: `ui-core = { path = "..." }` e `use ui_core::entity;`.
//! O app também precisa de `flutter_rust_bridge` (a macro emite `#[frb]`) e do
//! módulo gerado `crate::frb_generated` (para `StreamSink`).

pub mod store;

pub use ui_core_macros::entity;
