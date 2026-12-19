use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
};

/// Pool: só ciclo de vida. Guarda `Weak`; quem segura o `Arc` mantém o dado vivo.
/// Quando o último `Arc` cai, o item some sozinho. Não sabe nada sobre listeners.
pub struct Pool<V> {
    map: Mutex<HashMap<String, Weak<V>>>,
}

impl<V> Pool<V> {
    pub fn new() -> Self {
        Self {
            map: Mutex::new(HashMap::new()),
        }
    }

    pub fn get_or_load(&self, key: &str, load: &impl Fn() -> V) -> Arc<V> {
        let mut map = self.map.lock().unwrap();
        if let Some(arc) = map.get(key).and_then(Weak::upgrade) {
            return arc;
        }
        map.retain(|_, w| w.strong_count() > 0); // limpa entradas mortas
        let arc = Arc::new(load());
        map.insert(key.to_owned(), Arc::downgrade(&arc));
        arc
    }

    /// Quantos itens estão vivos agora (útil para testar a liberação).
    pub fn live_count(&self) -> usize {
        self.map
            .lock()
            .unwrap()
            .values()
            .filter(|w| w.strong_count() > 0)
            .count()
    }
    /// Devolve o item se ainda está vivo. Não cria nada.
    pub fn peek(&self, key: &str) -> Option<Arc<V>> {
        self.map.lock().unwrap().get(key).and_then(Weak::upgrade)
    }
}
