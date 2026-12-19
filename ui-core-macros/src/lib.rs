//! `#[entity("Nome")]` e `#[entity("Nome", atom)]`.
//!
//! Gera, no crate do app (é onde o FRB lê), Row, Patch, View e as funções da API.
//! O runtime vem de `::ui_core::store`.
//!
//! - `#[entity("Machine")]`: muitos itens com id (pool + cache TTL).
//!   `MACHINES`, `MachineRow { id, .., version }`, `MachineView`, `open_machine_view(id)`,
//!   `open_machine_many_view(ids)`, `update_machine_by_id`, `machine_pool_size`.
//! - `#[entity("Admin", atom)]`: um único valor global, com status.
//!   `ADMIN`, `AdminRow { .., version }`, `AdminSnapshot { status, value, error }`,
//!   `AdminStatus`, `AdminView`, `open_admin_view()`, `get_admin()`, `update_admin(patch)`.
//!
//! Atributos de campo: `#[row("literal")]` e `#[row(with = |d| ...)]` mudam como o campo
//! vira coluna da Row.

use heck::{ToShoutySnakeCase, ToSnakeCase, ToUpperCamelCase};
use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::{format_ident, quote};
use syn::{
    parse::{Parse, ParseStream},
    parse_macro_input, Attribute, Data, DeriveInput, Error, Expr, Fields, Ident, LitStr, Token,
};

// ---------- argumentos: ("Nome") ou ("Nome", atom) ----------

struct Args {
    name: LitStr,
    atom: bool,
}

impl Parse for Args {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let name: LitStr = input.parse()?;
        let mut atom = false;
        if input.parse::<Token![,]>().is_ok() && !input.is_empty() {
            let mode: Ident = input.parse()?;
            if mode == "atom" {
                atom = true;
            } else {
                return Err(Error::new_spanned(
                    mode,
                    "modo desconhecido: use `#[entity(\"Nome\")]` ou `#[entity(\"Nome\", atom)]`",
                ));
            }
        }
        if !input.is_empty() {
            return Err(input.error("argumentos demais em #[entity]"));
        }
        Ok(Self { name, atom })
    }
}

// ---------- #[row(...)] ----------

enum RowSource {
    /// #[row("Olá")] ou #[row(42)]
    Value(Expr),
    /// #[row(with = |d| ...)] ou #[row(with = minha_fn)]
    With(Expr),
}

fn row_source(attrs: &[Attribute]) -> syn::Result<Option<RowSource>> {
    let mut found = None;
    for attr in attrs.iter().filter(|a| a.path().is_ident("row")) {
        if found.is_some() {
            return Err(Error::new_spanned(attr, "#[row] duplicado neste campo"));
        }
        let expr: Expr = attr.parse_args()?;
        found = Some(match expr {
            Expr::Assign(a) if matches!(&*a.left, Expr::Path(p) if p.path.is_ident("with")) => {
                RowSource::With(*a.right)
            }
            other => RowSource::Value(other),
        });
    }
    Ok(found)
}

#[proc_macro_attribute]
pub fn entity(attr: TokenStream, item: TokenStream) -> TokenStream {
    let args = parse_macro_input!(attr as Args);
    let input = parse_macro_input!(item as DeriveInput);
    match expand(args, input) {
        Ok(t) => t.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

// ---------- parte comum: struct limpa, Row, Patch, Model ----------

/// Nomes derivados do nome base. Os específicos de cada modo ficam em `keyed`/`atom`.
struct Names {
    data: Ident,
    row: Ident,
    patch: Ident,
    view: Ident,
}

fn expand(args: Args, input: DeriveInput) -> syn::Result<TokenStream2> {
    let base = args.name.value();
    if base.is_empty() {
        return Err(Error::new_spanned(
            &args.name,
            "o nome da entidade não pode ser vazio",
        ));
    }
    if !input.generics.params.is_empty() {
        return Err(Error::new_spanned(
            &input.generics,
            "#[entity] não suporta genéricos (FFI)",
        ));
    }

    let names = Names {
        data: input.ident.clone(),
        row: format_ident!("{}Row", base),
        patch: format_ident!("{}Patch", base),
        view: format_ident!("{}View", base),
    };
    let (data_name, row_name, patch_name) = (&names.data, &names.row, &names.patch);

    let named = match &input.data {
        Data::Struct(s) => match &s.fields {
            Fields::Named(f) => &f.named,
            other => return Err(Error::new_spanned(other, "#[entity] exige campos nomeados")),
        },
        _ => {
            return Err(Error::new_spanned(
                &input,
                "#[entity] só funciona em structs",
            ));
        }
    };

    let mut row_fields = vec![];
    let mut row_inits = vec![];
    let mut patch_enums = vec![];
    let mut patch_fields = vec![];
    let mut update_stmts = vec![];

    for field in named {
        let fname = field.ident.as_ref().unwrap();
        let fty = &field.ty;

        if fname == "version" || (fname == "id" && !args.atom) {
            return Err(Error::new_spanned(
                fname,
                "`id` e `version` são geradas pela macro no Row; renomeie este campo",
            ));
        }

        row_fields.push(quote! { pub #fname: #fty, });

        let init = match row_source(&field.attrs)? {
            None => quote! { self.#fname.clone() },
            Some(RowSource::Value(e)) => quote! { ::core::convert::Into::<#fty>::into(#e) },
            Some(RowSource::With(e)) => quote! {{
                let __f: fn(&#data_name) -> #fty = #e;
                __f(self)
            }},
        };
        row_inits.push(quote! { #fname: #init, });

        // Um enum concreto por campo: CommentAuthorPatch { NotSet, Set(String) }
        let enum_name = format_ident!("{}{}Patch", base, fname.to_string().to_upper_camel_case());
        patch_enums.push(quote! {
            #[derive(Clone, Default)]
            pub enum #enum_name {
                #[default]
                NotSet,
                Set(#fty),
            }
        });
        // valor padrão no lado Dart
        let default_dart = format!("const {}.notSet()", enum_name);
        patch_fields.push(quote! {
            #[frb(default = #default_dart)]
            pub #fname: #enum_name,
        });
        update_stmts.push(quote! {
            if let #enum_name::Set(v) = patch.#fname {
                if d.#fname != v {
                    d.#fname = v;
                    changed = true;
                }
            }
        });
    }

    // Re-emite o struct sem os atributos #[row]
    let mut clean = input.clone();
    if let Data::Struct(s) = &mut clean.data {
        if let Fields::Named(f) = &mut s.fields {
            for field in f.named.iter_mut() {
                field.attrs.retain(|a| !a.path().is_ident("row"));
            }
        }
    }

    // Átomo: o Row não tem `id` (não há chave); a UI identifica o átomo pelo nome da função.
    let (row_id_field, to_row_id_param, row_id_init) = if args.atom {
        (quote! {}, quote! { _id }, quote! {})
    } else {
        (
            quote! { pub id: String, },
            quote! { id },
            quote! { id: id.to_owned(), },
        )
    };

    let common = quote! {
        #clean

        #[derive(Clone)]
        pub struct #row_name {
            #row_id_field
            #(#row_fields)*
            pub version: u64,
        }

        #(#patch_enums)*

        #[flutter_rust_bridge::frb]
        #[derive(Clone, Default)]
        pub struct #patch_name {
            #(#patch_fields)*
        }

        impl #patch_name {
            /// Aplica o patch no dado. `true` se algum campo mudou.
            #[flutter_rust_bridge::frb(ignore)]
            pub(crate) fn apply(self, d: &mut #data_name) -> bool {
                let patch = self;
                let mut changed = false;
                #(#update_stmts)*
                changed
            }
        }

        impl ::ui_core::store::Model for #data_name {
            type Row = #row_name;

            fn to_row(&self, #to_row_id_param: &str, version: u64) -> #row_name {
                #row_name {
                    #row_id_init
                    #(#row_inits)*
                    version,
                }
            }
        }
    };

    let specific = if args.atom {
        atom(&base, &names)
    } else {
        keyed(&base, &names)
    };

    Ok(quote! {
        #common
        #specific
    })
}

// ---------- modo com chave: muitos itens (Store) ----------

fn keyed(base: &str, n: &Names) -> TokenStream2 {
    let (data_name, row_name, patch_name, view_name) = (&n.data, &n.row, &n.patch, &n.view);
    let store_name = format_ident!("{}S", base.to_shouty_snake_case());
    let open_name = format_ident!("open_{}_view", base.to_snake_case());
    let pool_size_name = format_ident!("{}_pool_size", base.to_snake_case());
    let many_name = format_ident!("{}ManyView", base);
    let open_many_name = format_ident!("open_{}_many_view", base.to_snake_case());
    let update_by_id_name = format_ident!("update_{}_by_id", base.to_snake_case());

    quote! {
        pub(crate) static #store_name: ::std::sync::LazyLock<::ui_core::store::Store<#data_name>> =
            ::std::sync::LazyLock::new(::ui_core::store::Store::new);

        /// Handle opaco: lease no pool + inscrição individual.
        #[flutter_rust_bridge::frb(opaque)]
        pub struct #view_name {
            node: ::std::sync::Arc<::ui_core::store::Node<#data_name>>,
            guard: ::std::sync::Mutex<::std::option::Option<::ui_core::store::Guard<#row_name>>>,
        }

        #[flutter_rust_bridge::frb(sync)]
        pub fn #open_name(id: ::std::string::String) -> #view_name {
            #view_name {
                node: #store_name.open(&id),
                guard: ::std::sync::Mutex::new(::std::option::Option::None),
            }
        }

        impl #view_name {
            /// Estado atual + mudanças futuras deste item.
            pub fn watch(&self, sink: crate::frb_generated::StreamSink<#row_name>) {
                let guard = #store_name.listen(&self.node, move |row| sink.add(row).is_ok());
                *self.guard.lock().unwrap() = ::std::option::Option::Some(guard);
            }

            pub fn update(&self, patch: #patch_name) {
                self.node.mutate(|d| patch.apply(d));
            }
        }

        #[flutter_rust_bridge::frb(sync)]
        pub fn #pool_size_name() -> usize {
            #store_name.live_count()
        }

        /// Atualiza um item pelo id, sem precisar da view dele.
        /// Só age se o item está aberto no pool (por exemplo, dentro de um
        /// RustLiveMany ou de um RustLive); senão devolve `false`.
        pub fn #update_by_id_name(id: String, patch: #patch_name) -> bool {
            match #store_name.peek(&id) {
                Some(node) => node.mutate(|d| patch.apply(d)),
                None => false,
            }
        }

        /// Vários itens com um único stream. Mantém todos abertos no pool
        /// enquanto existir; ao ser solto, libera os listeners e os leases.
        #[flutter_rust_bridge::frb(opaque)]
        pub struct #many_name {
            nodes: ::std::vec::Vec<::std::sync::Arc<::ui_core::store::Node<#data_name>>>,
            guards: ::std::sync::Mutex<::std::vec::Vec<::ui_core::store::Guard<#row_name>>>,
        }

        pub fn #open_many_name(ids: ::std::vec::Vec<String>) -> #many_name {
            let mut seen = ::std::collections::HashSet::new();
            let nodes = ids
                .into_iter()
                .filter(|id| seen.insert(id.clone()))
                .map(|id| #store_name.open(&id))
                .collect();
            #many_name { nodes, guards: ::std::default::Default::default() }
        }

        impl #many_name {
            /// Primeiro evento: a row de todos os itens. Depois: só as que mudaram.
            pub fn watch(
                &self,
                sink: crate::frb_generated::StreamSink<
                    ::std::collections::HashMap<String, #row_name>,
                >,
            ) {
                let initial_sink = sink.clone();
                let guards = #store_name.listen_many(
                    &self.nodes,
                    move |rows| {
                        let _ = initial_sink
                            .add(rows.into_iter().map(|r| (r.id.clone(), r)).collect());
                    },
                    move |row| {
                        sink.add(::std::collections::HashMap::from([(row.id.clone(), row)]))
                            .is_ok()
                    },
                );
                *self.guards.lock().unwrap() = guards;
            }
        }
    }
}

// ---------- modo átomo: um valor global com status ----------

fn atom(base: &str, n: &Names) -> TokenStream2 {
    let (data_name, row_name, patch_name, view_name) = (&n.data, &n.row, &n.patch, &n.view);
    let atom_name = format_ident!("{}", base.to_shouty_snake_case());
    let status_name = format_ident!("{}Status", base);
    let snap_name = format_ident!("{}Snapshot", base);
    let open_name = format_ident!("open_{}_view", base.to_snake_case());
    let get_name = format_ident!("get_{}", base.to_snake_case());
    let update_name = format_ident!("update_{}", base.to_snake_case());

    quote! {
        /// Use do lado Rust: `.begin()`, `.set(..)`, `.clear()`, `.mutate(..)`.
        pub(crate) static #atom_name: ::std::sync::LazyLock<::ui_core::store::Atom<#data_name>> =
            ::std::sync::LazyLock::new(::ui_core::store::Atom::new);

        /// Cópia local de `ui_core::store::AtomStatus`, para o FRB gerar no Dart.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum #status_name {
            Loading,
            Refreshing,
            Ready,
            Empty,
            Failed,
        }

        impl ::std::convert::From<::ui_core::store::AtomStatus> for #status_name {
            fn from(s: ::ui_core::store::AtomStatus) -> Self {
                match s {
                    ::ui_core::store::AtomStatus::Loading => Self::Loading,
                    ::ui_core::store::AtomStatus::Refreshing => Self::Refreshing,
                    ::ui_core::store::AtomStatus::Ready => Self::Ready,
                    ::ui_core::store::AtomStatus::Empty => Self::Empty,
                    ::ui_core::store::AtomStatus::Failed => Self::Failed,
                }
            }
        }

        /// O que a UI recebe: status + valor + erro, sempre coerentes entre si.
        #[derive(Clone)]
        pub struct #snap_name {
            pub status: #status_name,
            pub value: ::std::option::Option<#row_name>,
            pub error: ::std::option::Option<::std::string::String>,
        }

        impl ::std::convert::From<::ui_core::store::Snapshot<#row_name>> for #snap_name {
            fn from(s: ::ui_core::store::Snapshot<#row_name>) -> Self {
                Self { status: s.status.into(), value: s.value, error: s.error }
            }
        }

        /// Handle opaco: só segura a inscrição (o átomo vive no `static`).
        #[flutter_rust_bridge::frb(opaque)]
        pub struct #view_name {
            guard: ::std::sync::Mutex<::std::option::Option<::ui_core::store::AtomGuard<#data_name>>>,
        }

        #[flutter_rust_bridge::frb(sync)]
        pub fn #open_name() -> #view_name {
            #view_name { guard: ::std::sync::Mutex::new(::std::option::Option::None) }
        }

        impl #view_name {
            /// Estado atual + mudanças futuras.
            pub fn watch(&self, sink: crate::frb_generated::StreamSink<#snap_name>) {
                let guard = #atom_name.listen(move |s| sink.add(s.into()).is_ok());
                *self.guard.lock().unwrap() = ::std::option::Option::Some(guard);
            }
        }

        #[flutter_rust_bridge::frb(sync)]
        pub fn #get_name() -> #snap_name {
            #atom_name.snapshot().into()
        }

        /// `false` se o átomo está vazio ou o patch não mudou nada.
        pub fn #update_name(patch: #patch_name) -> bool {
            #atom_name.mutate(|d| patch.apply(d))
        }
    }
}
