use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex, RwLock, Weak,
};

use web_time::{Duration, Instant}; // std::time::Instant dá panic em wasm32-unknown-unknown

use super::pool::Pool;

/// O que cada entidade implementa.
pub trait Model: Send + Sync + 'static {
    type Row: Clone + Send + 'static;
    fn to_row(&self, id: &str, version: u64) -> Self::Row;
}

pub struct Change<R> {
    id: String,
    version: u64,
    row: R,
}

/// Item no pool: dado + versão. Publica mudanças direto no hub, na thread de quem mutou.
///
/// Um item recém-aberto está *pendente*: o dado ainda não chegou (fetch da API).
/// Pendente não emite nada, então as telas ficam no placeholder até `Store::insert`.
pub struct Node<M: Model> {
    id: String,
    data: RwLock<(u64, Option<M>)>, // (versão, dados); None = pendente, versão 0
    hub: Arc<Hub<M::Row>>,
}

impl<M: Model> Node<M> {
    /// `None` enquanto o dado não chegou.
    pub fn current(&self) -> Option<(u64, M::Row)> {
        let g = self.data.read().unwrap();
        g.1.as_ref().map(|d| (g.0, d.to_row(&self.id, g.0)))
    }

    pub fn is_ready(&self) -> bool {
        self.data.read().unwrap().1.is_some()
    }

    /// `f` devolve `true` se alterou algo. Sem alteração, ou com o item pendente,
    /// não há versão nova nem notificação (devolve `false`).
    ///
    /// A entrega acontece depois de soltar o lock de dados: `listen` trava `listeners` e
    /// depois lê `data`, então segurar `data` durante `deliver` inverteria a ordem dos locks.
    /// Se duas mutações concorrerem, `deliver` descarta versões antigas, e o listener
    /// termina sempre na mais nova (pode pular uma intermediária).
    pub fn mutate(&self, f: impl FnOnce(&mut M) -> bool) -> bool {
        let change = {
            let mut g = self.data.write().unwrap();
            let Some(d) = g.1.as_mut() else {
                return false; // pendente: não há o que alterar
            };
            if !f(d) {
                return false;
            }
            g.0 += 1;
            Change {
                id: self.id.clone(),
                version: g.0,
                row: g.1.as_ref().unwrap().to_row(&self.id, g.0),
            }
        };
        self.hub.deliver(change);
        true
    }

    /// Coloca (ou troca) o dado vindo da API. Sempre conta como mudança.
    fn fill(&self, data: M) {
        let change = {
            let mut g = self.data.write().unwrap();
            g.0 += 1;
            g.1 = Some(data);
            Change {
                id: self.id.clone(),
                version: g.0,
                row: g.1.as_ref().unwrap().to_row(&self.id, g.0),
            }
        };
        self.hub.deliver(change);
    }
}

struct Listener<R> {
    id: u64,
    last: u64,
    notify: Box<dyn Fn(R) -> bool + Send>, // false = o Dart cancelou → remove
}

pub struct Hub<R> {
    listeners: Mutex<HashMap<String, Vec<Listener<R>>>>,
    next_id: AtomicU64,
}

impl<R: Clone + Send + 'static> Hub<R> {
    fn new() -> Self {
        Self {
            listeners: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(0),
        }
    }

    /// Chama `notify` com o lock de `listeners` travado: o `notify` não pode
    /// chamar `mutate` nem soltar um `Guard` do mesmo store.
    fn deliver(&self, c: Change<R>) {
        let mut map = self.listeners.lock().unwrap();
        if let Some(list) = map.get_mut(&c.id) {
            list.retain_mut(|l| {
                if c.version <= l.last {
                    return true; // já tem esta versão ou uma mais nova
                }
                l.last = c.version;
                (l.notify)(c.row.clone())
            });
            if list.is_empty() {
                map.remove(&c.id);
            }
        }
    }
}

/// Remove o listener quando é dropado.
pub struct Guard<R> {
    hub: Weak<Hub<R>>,
    id: String,
    listener_id: u64,
}

impl<R> Drop for Guard<R> {
    fn drop(&mut self) {
        if let Some(hub) = self.hub.upgrade() {
            let mut map = hub.listeners.lock().unwrap();
            if let Some(list) = map.get_mut(&self.id) {
                list.retain(|l| l.id != self.listener_id);
                if list.is_empty() {
                    map.remove(&self.id);
                }
            }
        }
    }
}

/// Por quanto tempo o item inserido pela API fica no pool sem ninguém usando.
pub const DEFAULT_TTL: Duration = Duration::from_secs(300);

/// Item que o pool segura sozinho (cache) até `expires`.
struct Held<M: Model> {
    _node: Arc<Node<M>>, // só segura o item vivo; nunca é lido
    expires: Instant,
}

struct Cache<M: Model> {
    held: HashMap<String, Held<M>>,
    next_sweep: Instant,
}

/// Pool + hub + cache com TTL de uma entidade.
///
/// O pool em si só guarda `Weak`: um item vive enquanto alguém o mantém aberto.
/// Itens que chegam da API (`insert`) ganham além disso uma referência forte
/// que expira depois de `ttl`, para existirem antes de qualquer tela abri-los.
/// A limpeza é preguiçosa (sem thread, para funcionar na web): roda dentro de
/// `insert`, `live_count` e `sweep`.
pub struct Store<M: Model> {
    pool: Pool<Node<M>>,
    hub: Arc<Hub<M::Row>>,
    ttl: Duration,
    cache: Mutex<Cache<M>>,
}

impl<M: Model> Store<M> {
    pub fn new() -> Self {
        Self::with_ttl(DEFAULT_TTL)
    }

    /// `Duration::ZERO` desliga o cache: o item só existe enquanto alguém o mantém aberto.
    pub fn with_ttl(ttl: Duration) -> Self {
        Self {
            pool: Pool::new(),
            hub: Arc::new(Hub::new()),
            ttl,
            cache: Mutex::new(Cache {
                held: HashMap::new(),
                next_sweep: Instant::now(),
            }),
        }
    }

    /// Mantém o item vivo no pool. Se ninguém o abriu antes, ele nasce *pendente*
    /// (sem dado): as telas mostram o placeholder até o fetch chamar `insert`.
    pub fn open(&self, id: &str) -> Arc<Node<M>> {
        self.pool.get_or_load(id, &|| Node {
            id: id.to_owned(),
            data: RwLock::new((0, None)),
            hub: self.hub.clone(),
        })
    }

    /// Não cria nada: devolve o item só se alguém o mantém aberto (no pool).
    /// Usado por `update_*_by_id`: atualizar um id que ninguém abriu não faz nada.
    pub fn peek(&self, id: &str) -> Option<Arc<Node<M>>> {
        self.pool.peek(id)
    }

    /// Entrega o dado vindo da API (primeira carga ou atualização) ao item `id`,
    /// mesmo que ninguém o tenha aberto: o item é criado no pool e fica lá por `ttl`
    /// (renovado a cada insert). Telas que o abrirem nesse prazo já o encontram pronto.
    /// Uso interno, nas funções de fetch.
    pub fn insert(&self, id: &str, data: M) {
        let node = self.open(id); // reaproveita o item aberto, ou cria um pendente
        node.fill(data);

        let now = Instant::now();
        let mut cache = self.cache.lock().unwrap();
        cache.held.insert(
            id.to_owned(),
            Held {
                _node: node,
                expires: now + self.ttl,
            },
        );
        self.sweep_locked(&mut cache, now);
    }

    /// Solta do cache os itens expirados. Um item que alguma tela mantém aberta
    /// continua no pool; só deixa de ser segurado pelo cache.
    pub fn sweep(&self) {
        let now = Instant::now();
        let mut cache = self.cache.lock().unwrap();
        cache.next_sweep = now; // força a limpeza agora
        self.sweep_locked(&mut cache, now);
    }

    // no máximo a cada ttl/4: um fetch com milhares de itens não vira O(n²)
    fn sweep_locked(&self, cache: &mut Cache<M>, now: Instant) {
        if now < cache.next_sweep {
            return;
        }
        cache.held.retain(|_, h| h.expires > now);
        cache.next_sweep = now + self.ttl / 4;
    }

    pub fn listen(
        &self,
        node: &Node<M>,
        notify: impl Fn(M::Row) -> bool + Send + 'static,
    ) -> Guard<M::Row> {
        let listener_id = self.hub.next_id.fetch_add(1, Ordering::Relaxed);
        // o lock cobre "ler o estado atual + registrar": nenhuma mudança se perde entre os dois
        let mut map = self.hub.listeners.lock().unwrap();
        let last = match node.current() {
            Some((version, row)) => {
                let _ = notify(row); // estado inicial
                version
            }
            None => 0, // pendente: o primeiro evento será o insert
        };
        map.entry(node.id.clone()).or_default().push(Listener {
            id: listener_id,
            last,
            notify: Box::new(notify),
        });
        Guard {
            hub: Arc::downgrade(&self.hub),
            id: node.id.clone(),
            listener_id,
        }
    }

    /// Observa vários itens com UM notify. `on_initial` recebe o estado atual dos itens
    /// que já têm dado (pendentes ficam de fora) e roda dentro do lock, então nenhuma
    /// mudança chega antes dele. É chamado mesmo sem nenhum item pronto.
    /// `nodes` não deve ter ids repetidos.
    pub fn listen_many(
        &self,
        nodes: &[Arc<Node<M>>],
        on_initial: impl FnOnce(Vec<M::Row>),
        notify: impl Fn(M::Row) -> bool + Clone + Send + 'static,
    ) -> Vec<Guard<M::Row>> {
        let mut map = self.hub.listeners.lock().unwrap();
        let mut initial = Vec::with_capacity(nodes.len());
        let mut guards = Vec::with_capacity(nodes.len());
        for node in nodes {
            let listener_id = self.hub.next_id.fetch_add(1, Ordering::Relaxed);
            let last = match node.current() {
                Some((version, row)) => {
                    initial.push(row);
                    version
                }
                None => 0,
            };
            map.entry(node.id.clone()).or_default().push(Listener {
                id: listener_id,
                last,
                notify: Box::new(notify.clone()),
            });
            guards.push(Guard {
                hub: Arc::downgrade(&self.hub),
                id: node.id.clone(),
                listener_id,
            });
        }
        on_initial(initial);
        guards
    }

    /// Itens vivos no pool (abertos por telas ou segurados pelo cache). Limpa os
    /// expirados antes de contar.
    pub fn live_count(&self) -> usize {
        self.sweep();
        self.pool.live_count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread::sleep;

    struct D {
        n: u32,
    }

    #[derive(Clone, Debug, PartialEq)]
    struct R {
        id: String,
        n: u32,
        v: u64,
    }

    impl Model for D {
        type Row = R;

        fn to_row(&self, id: &str, v: u64) -> R {
            R {
                id: id.into(),
                n: self.n,
                v,
            }
        }
    }

    /// Sem cache: o item só existe enquanto alguém o mantém aberto.
    fn store() -> Store<D> {
        Store::with_ttl(Duration::ZERO)
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// Abre e já entrega um dado inicial (versão 1).
    fn ready(store: &Store<D>, id: &str, n: u32) -> Arc<Node<D>> {
        let node = store.open(id);
        store.insert(id, D { n });
        node
    }

    #[test]
    fn pool_listener_and_release() {
        let store = store();
        let a = ready(&store, "1", 0);
        let b = store.open("1");
        assert!(Arc::ptr_eq(&a, &b), "mesmo id compartilha o mesmo item");

        let got = Arc::new(Mutex::new(Vec::new()));
        let g2 = got.clone();
        let guard = store.listen(&a, move |r| {
            g2.lock().unwrap().push(r);
            true
        });

        a.mutate(|d| {
            d.n = 5;
            true
        });
        {
            let got = got.lock().unwrap();
            assert_eq!(got.len(), 2, "estado inicial + 1 mudança");
            assert_eq!(
                got[1],
                R {
                    id: "1".into(),
                    n: 5,
                    v: 2
                }
            );
        }

        drop(guard);
        a.mutate(|d| {
            d.n = 6;
            true
        });
        assert_eq!(
            got.lock().unwrap().len(),
            2,
            "sem listener, nada é entregue"
        );

        assert_eq!(store.live_count(), 1);
        drop(a);
        drop(b);
        assert_eq!(store.live_count(), 0, "sem leases, o item sai do pool");
    }

    #[test]
    fn dead_listener_is_removed() {
        let store = store();
        let a = ready(&store, "x", 0);
        let _guard = store.listen(&a, |_| false); // retorna false → será removido
        a.mutate(|d| {
            d.n = 1;
            true
        });
        assert_eq!(store.hub.listeners.lock().unwrap().len(), 0);
    }

    #[test]
    fn unchanged_mutation_is_not_delivered() {
        let store = store();
        let a = ready(&store, "1", 0);

        let got = Arc::new(Mutex::new(Vec::new()));
        let g2 = got.clone();
        let _guard = store.listen(&a, move |r| {
            g2.lock().unwrap().push(r);
            true
        });

        assert!(!a.mutate(|d| d.n == 99), "nada mudou");
        assert_eq!(got.lock().unwrap().len(), 1, "só o estado inicial");
        assert_eq!(a.current().unwrap().0, 1, "a versão não avançou");
    }

    #[test]
    fn stale_version_is_ignored() {
        let store = store();
        let a = ready(&store, "1", 0);

        let got = Arc::new(Mutex::new(Vec::new()));
        let g2 = got.clone();
        let _guard = store.listen(&a, move |r| {
            g2.lock().unwrap().push(r.v);
            true
        });

        a.mutate(|d| {
            d.n = 1;
            true
        });
        // simula uma entrega atrasada de uma versão que o listener já passou
        store.hub.deliver(Change {
            id: "1".into(),
            version: 1,
            row: R {
                id: "1".into(),
                n: 0,
                v: 1,
            },
        });
        assert_eq!(*got.lock().unwrap(), vec![1, 2], "versão antiga descartada");
    }

    #[test]
    fn peek_does_not_create() {
        let store = store();
        assert!(store.peek("1").is_none(), "ninguém abriu");
        let a = store.open("1");
        assert!(Arc::ptr_eq(&a, &store.peek("1").unwrap()));
        drop(a);
        assert!(store.peek("1").is_none(), "sem leases, saiu do pool");
    }

    #[test]
    fn pending_item_is_silent_until_insert() {
        let store = store();
        let a = store.open("p");
        assert!(a.current().is_none() && !a.is_ready(), "nasce pendente");

        let got = Arc::new(Mutex::new(Vec::new()));
        let g2 = got.clone();
        let _guard = store.listen(&a, move |r| {
            g2.lock().unwrap().push(r);
            true
        });
        assert!(
            got.lock().unwrap().is_empty(),
            "pendente: sem evento inicial"
        );
        assert!(
            !a.mutate(|d| {
                d.n = 1;
                true
            }),
            "não dá para alterar o que não chegou"
        );

        store.insert("p", D { n: 3 });
        assert_eq!(got.lock().unwrap().len(), 1);
        assert_eq!(
            got.lock().unwrap()[0],
            R {
                id: "p".into(),
                n: 3,
                v: 1
            }
        );

        // segundo insert = atualização vinda da API
        store.insert("p", D { n: 4 });
        assert_eq!(
            got.lock().unwrap()[1],
            R {
                id: "p".into(),
                n: 4,
                v: 2
            }
        );
    }

    #[test]
    fn listen_many_skips_pending_then_delivers_them() {
        let store = store();
        let a = ready(&store, "a", 0);
        let b = store.open("b"); // pendente
        let c = ready(&store, "c", 7);

        let initial = Arc::new(Mutex::new(None));
        let changes = Arc::new(Mutex::new(Vec::new()));
        let (i2, c2) = (initial.clone(), changes.clone());
        let guards = store.listen_many(
            &[a.clone(), b.clone(), c.clone()],
            move |rows| *i2.lock().unwrap() = Some(rows),
            move |row| {
                c2.lock().unwrap().push(row);
                true
            },
        );

        let initial_rows = initial.lock().unwrap().clone().unwrap();
        assert_eq!(initial_rows.len(), 2, "só a e c, que já têm dado");
        assert_eq!(initial_rows[1].n, 7);
        assert!(changes.lock().unwrap().is_empty());

        store.insert("b", D { n: 9 });
        assert_eq!(changes.lock().unwrap().len(), 1, "b chega pelo notify");
        assert_eq!(changes.lock().unwrap()[0].id, "b");

        a.mutate(|d| {
            d.n = 1;
            true
        });
        assert_eq!(changes.lock().unwrap().len(), 2);

        drop(guards);
        a.mutate(|d| {
            d.n = 2;
            true
        });
        assert_eq!(
            changes.lock().unwrap().len(),
            2,
            "guards soltos = sem entrega"
        );
        assert_eq!(store.hub.listeners.lock().unwrap().len(), 0);
    }

    #[test]
    fn listen_many_calls_initial_even_if_all_pending() {
        let store = store();
        let a = store.open("a");
        let called = Arc::new(Mutex::new(None));
        let c2 = called.clone();
        let _g = store.listen_many(
            &[a.clone()],
            move |rows| *c2.lock().unwrap() = Some(rows.len()),
            |_| true,
        );
        assert_eq!(*called.lock().unwrap(), Some(0), "evento inicial vazio");
    }

    // ---- cache com TTL ----

    #[test]
    fn insert_without_open_is_cached_until_ttl() {
        let store: Store<D> = Store::with_ttl(ms(60));
        store.insert("a", D { n: 4 }); // ninguém abriu: vem de um fetch em lote
        assert!(store.peek("a").is_some(), "o cache segura o item");

        let a = store.open("a");
        assert_eq!(a.current().unwrap().1.n, 4, "a tela já o encontra pronto");
        drop(a);

        sleep(ms(120));
        store.sweep();
        assert!(store.peek("a").is_none(), "expirou e ninguém usa");
        assert_eq!(store.live_count(), 0);
        assert!(!store.open("a").is_ready(), "volta a ser pendente");
    }

    #[test]
    fn expired_item_stays_while_a_view_holds_it() {
        let store: Store<D> = Store::with_ttl(ms(60));
        store.insert("a", D { n: 4 });
        let held = store.open("a");

        sleep(ms(120));
        store.sweep();
        assert!(store.peek("a").is_some(), "a tela ainda o mantém aberto");
        assert_eq!(held.current().unwrap().1.n, 4, "o dado não se perdeu");

        drop(held);
        assert!(store.peek("a").is_none(), "o cache já tinha soltado");
    }

    #[test]
    fn insert_renews_the_ttl() {
        let store: Store<D> = Store::with_ttl(ms(150));
        store.insert("a", D { n: 1 });
        sleep(ms(100));
        store.insert("a", D { n: 2 }); // renova
        sleep(ms(100)); // 200ms desde o primeiro, 100ms desde o segundo
        store.sweep();
        assert_eq!(store.peek("a").unwrap().current().unwrap().1.n, 2);
    }

    #[test]
    fn many_inserts_do_not_sweep_every_time() {
        let store: Store<D> = Store::with_ttl(ms(400));
        for i in 0..2000 {
            store.insert(&i.to_string(), D { n: i });
        }
        assert_eq!(store.live_count(), 2000);
    }
}
