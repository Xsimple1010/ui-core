//! Usa `#[entity]` como o app usa: a macro expande aqui, neste crate, e referencia
//! `crate::frb_generated::StreamSink`. O `StreamSink` abaixo é um falso que só grava.

use flutter_rust_bridge::frb;
use ui_core::entity;

pub mod frb_generated {
    use std::sync::{Arc, Mutex};

    pub struct StreamSink<T>(pub Arc<Mutex<Vec<T>>>);

    impl<T> Clone for StreamSink<T> {
        fn clone(&self) -> Self {
            Self(self.0.clone())
        }
    }

    impl<T> StreamSink<T> {
        pub fn add(&self, t: T) -> Result<(), ()> {
            self.0.lock().unwrap().push(t);
            Ok(())
        }
    }
}

use frb_generated::StreamSink;
use std::sync::{Arc, Mutex};

fn sink<T>() -> (StreamSink<T>, Arc<Mutex<Vec<T>>>) {
    let log = Arc::new(Mutex::new(Vec::new()));
    (StreamSink(log.clone()), log)
}

// ---------------- modo com chave ----------------

#[entity("Item")]
#[derive(Default)]
#[frb(ignore)]
pub struct ItemData {
    pub name: String,
    #[row(with = |d| d.qty * 2)]
    pub qty: u32,
    #[row("fixo")]
    pub tag: String,
}

#[test]
fn keyed_entity_single_view() {
    ITEMS.insert(
        "1",
        ItemData {
            name: "a".into(),
            qty: 3,
            tag: "x".into(),
        },
    );
    let view = open_item_view("1".into());
    let (s, log) = sink();
    view.watch(s);

    {
        let log = log.lock().unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].id, "1");
        assert_eq!(log[0].qty, 6, "#[row(with = ..)] aplicado");
        assert_eq!(log[0].tag, "fixo", "#[row(\"..\")] aplicado");
        assert_eq!(log[0].version, 1);
    }

    view.update(ItemPatch {
        name: ItemNamePatch::Set("b".into()),
        ..Default::default()
    });
    assert_eq!(log.lock().unwrap().len(), 2);
    assert_eq!(log.lock().unwrap()[1].name, "b");

    view.update(ItemPatch {
        name: ItemNamePatch::Set("b".into()), // igual: não muda
        ..Default::default()
    });
    assert_eq!(log.lock().unwrap().len(), 2, "patch sem mudança não notifica");
    assert!(item_pool_size() >= 1);
}

#[test]
fn keyed_entity_many_view_and_update_by_id() {
    for id in ["m1", "m2"] {
        ITEMS.insert(id, ItemData { name: id.into(), qty: 1, tag: String::new() });
    }
    let many = open_item_many_view(vec!["m1".into(), "m2".into(), "m1".into()]);
    let (s, log) = sink();
    many.watch(s);
    assert_eq!(log.lock().unwrap()[0].len(), 2, "ids repetidos são ignorados");

    assert!(update_item_by_id(
        "m2".into(),
        ItemPatch { qty: ItemQtyPatch::Set(5), ..Default::default() }
    ));
    let log = log.lock().unwrap();
    assert_eq!(log[1]["m2"].qty, 10);
    assert!(!update_item_by_id("nope".into(), ItemPatch::default()));
}

// ---------------- modo átomo ----------------

#[entity("Session", atom)]
#[derive(Default)]
#[frb(ignore)]
pub struct SessionData {
    pub name: String,
    pub verified: bool,
}

#[test]
fn atom_entity_full_flow() {
    // 1. antes de qualquer coisa: Loading, sem valor
    assert_eq!(get_session().status, SessionStatus::Loading);
    let view = open_session_view();
    let (s, log) = sink();
    view.watch(s);
    assert_eq!(log.lock().unwrap()[0].status, SessionStatus::Loading);
    assert!(log.lock().unwrap()[0].value.is_none());

    // 2. login ok
    let load = SESSION.begin();
    load.set(SessionData { name: "ana".into(), verified: false });
    {
        let log = log.lock().unwrap();
        let last = log.last().unwrap();
        assert_eq!(last.status, SessionStatus::Ready);
        assert_eq!(last.value.as_ref().unwrap().name, "ana");
    }

    // 3. update vindo da UI
    assert!(update_session(SessionPatch {
        verified: SessionVerifiedPatch::Set(true),
        ..Default::default()
    }));
    assert!(get_session().value.unwrap().verified);

    // 4. refresh falha: o dado continua, status Failed com mensagem
    SESSION.begin().fail("sem rede");
    let snap = get_session();
    assert_eq!(snap.status, SessionStatus::Failed);
    assert_eq!(snap.error.as_deref(), Some("sem rede"));
    assert!(snap.value.is_some());

    // 5. logout
    SESSION.clear();
    let snap = get_session();
    assert_eq!(snap.status, SessionStatus::Empty);
    assert!(snap.value.is_none());
    assert!(!update_session(SessionPatch::default()), "vazio: nada a atualizar");

    // 6. soltar a view para de entregar
    let n = log.lock().unwrap().len();
    drop(view);
    SESSION.set(SessionData { name: "bia".into(), verified: false });
    assert_eq!(log.lock().unwrap().len(), n);
}
