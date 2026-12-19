use std::sync::{Arc, Mutex, Weak};

use super::engine::Model;

/// Em que ponto está um átomo.
///
/// Fluxo típico da sessão:
/// `Loading` (app abriu, esperando credenciais) → `Ready` (logado)
///                                              → `Empty` (sem sessão → tela de login)
///                                              → `Failed` (rede/servidor → tentar de novo)
/// Com dado já presente, uma nova busca vira `Refreshing` (a UI mantém a tela).
///
/// A macro `#[entity(.., atom)]` gera uma cópia deste enum no app (ex.: `AdminStatus`),
/// que é a que o FRB leva para o Dart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtomStatus {
    Loading,
    Refreshing,
    Ready,
    Empty,
    Failed,
}

/// O que a UI recebe: status + valor (se houver) + erro (se `Failed`), sempre juntos.
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot<R> {
    pub status: AtomStatus,
    pub value: Option<R>,
    pub error: Option<String>,
}

/// Átomo: UM valor global, sem chave, sem pool, sem TTL.
///
/// Para dados que existem uma vez só no app (sessão do admin, configurações...).
/// Diferenças para o `Store`:
///
/// - não há id: a UI identifica o átomo pelo *nome da função gerada*;
/// - o dono é o próprio átomo (vive no `static`): nunca expira por falta de tela;
/// - tem *status* (`AtomStatus`), então a UI distingue "ainda esperando" de
///   "terminei e não há nada": nasce `Loading` e só sai disso quando alguém decide;
/// - um único `Mutex` guarda versão, status, dado e listeners: não há ordem de
///   locks a respeitar nem versão atrasada para descartar.
///
/// Como no `Store`, `notify` roda com o lock travado: não chame `set`, `mutate`,
/// `clear`, `begin` nem solte um `AtomGuard` do mesmo átomo de dentro dele.
pub struct Atom<M: Model> {
    inner: Arc<Inner<M>>,
}

struct Inner<M: Model> {
    state: Mutex<State<M>>,
}

struct State<M: Model> {
    version: u64,
    status: AtomStatus,
    error: Option<String>,
    data: Option<M>,
    listeners: Vec<Listener<M::Row>>,
    next_listener: u64,
}

struct Listener<R> {
    id: u64,
    notify: Box<dyn Fn(Snapshot<R>) -> bool + Send>, // false = o Dart cancelou → remove
}

impl<M: Model> State<M> {
    fn snapshot(&self) -> Snapshot<M::Row> {
        Snapshot {
            status: self.status,
            // o átomo não tem id: o Row gerado para átomos ignora este argumento
            value: self.data.as_ref().map(|d| d.to_row("", self.version)),
            error: self.error.clone(),
        }
    }

    fn publish(&mut self) {
        self.version += 1;
        let snap = self.snapshot();
        self.listeners.retain(|l| (l.notify)(snap.clone()));
    }

    /// Muda status/erro; só publica se algo mudou de fato.
    fn transition(&mut self, status: AtomStatus, error: Option<String>) {
        if self.status == status && self.error == error {
            return;
        }
        self.status = status;
        self.error = error;
        self.publish();
    }
}

impl<M: Model> Inner<M> {
    fn set(&self, data: M) {
        let mut s = self.state.lock().unwrap();
        s.data = Some(data);
        s.status = AtomStatus::Ready;
        s.error = None;
        s.publish(); // sempre conta como mudança: o dado novo veio da API
    }

    fn clear(&self) -> bool {
        let mut s = self.state.lock().unwrap();
        let had = s.data.take().is_some();
        let was = s.status;
        s.error = None;
        s.status = AtomStatus::Empty;
        if had || was != AtomStatus::Empty {
            s.publish();
        }
        had
    }

    fn fail(&self, msg: String) {
        // o dado antigo (se houver) é mantido: a UI decide se mostra ou não
        self.state
            .lock()
            .unwrap()
            .transition(AtomStatus::Failed, Some(msg));
    }
}

impl<M: Model> Atom<M> {
    /// Nasce `Loading`: o app acabou de abrir e ainda não sabemos se há sessão.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(State {
                    version: 0,
                    status: AtomStatus::Loading,
                    error: None,
                    data: None,
                    listeners: Vec::new(),
                    next_listener: 0,
                }),
            }),
        }
    }

    pub fn snapshot(&self) -> Snapshot<M::Row> {
        self.inner.state.lock().unwrap().snapshot()
    }

    /// Valor atual, ou `None` se vazio.
    pub fn get(&self) -> Option<M::Row> {
        self.snapshot().value
    }

    pub fn is_set(&self) -> bool {
        self.inner.state.lock().unwrap().data.is_some()
    }

    /// Avisa a UI que uma busca começou (`Loading`, ou `Refreshing` se já há dado)
    /// e devolve o `Loader` que a encerra. Chamar com o átomo já `Loading` não gera evento.
    pub fn begin(&self) -> Loader<M> {
        {
            let mut s = self.inner.state.lock().unwrap();
            let next = if s.data.is_some() {
                AtomStatus::Refreshing
            } else {
                AtomStatus::Loading
            };
            s.transition(next, None);
        }
        Loader {
            inner: self.inner.clone(),
            done: false,
        }
    }

    /// Coloca (ou troca) o valor vindo da API, sem passar por `begin`.
    pub fn set(&self, data: M) {
        self.inner.set(data);
    }

    /// `f` devolve `true` se alterou algo. Átomo vazio ou sem alteração: `false`,
    /// sem versão nova e sem notificação. O status não muda.
    pub fn mutate(&self, f: impl FnOnce(&mut M) -> bool) -> bool {
        let mut s = self.inner.state.lock().unwrap();
        let Some(d) = s.data.as_mut() else {
            return false;
        };
        if !f(d) {
            return false;
        }
        s.publish();
        true
    }

    /// Esvazia o átomo (logout): status `Empty`, listeners recebem `value: None`.
    pub fn clear(&self) -> bool {
        self.inner.clear()
    }

    /// Estado atual + mudanças futuras. O estado inicial é entregue dentro do lock,
    /// então nenhuma mudança se perde entre ele e o registro.
    pub fn listen(
        &self,
        notify: impl Fn(Snapshot<M::Row>) -> bool + Send + 'static,
    ) -> AtomGuard<M> {
        let mut s = self.inner.state.lock().unwrap();
        let id = s.next_listener;
        s.next_listener += 1;
        if notify(s.snapshot()) {
            s.listeners.push(Listener {
                id,
                notify: Box::new(notify),
            });
        }
        AtomGuard {
            inner: Arc::downgrade(&self.inner),
            listener_id: id,
        }
    }

    /// Quantos listeners estão ligados (útil para testar a liberação).
    pub fn listener_count(&self) -> usize {
        self.inner.state.lock().unwrap().listeners.len()
    }
}

impl<M: Model> Default for Atom<M> {
    fn default() -> Self {
        Self::new()
    }
}

/// Uma busca em andamento. Termine com `set`, `empty` ou `fail`.
///
/// Se for dropado sem terminar (`?` no meio, panic, future cancelado), vira
/// `Failed("interrompido")`: a tela de loading nunca fica presa para sempre.
#[must_use = "termine a busca com set, empty ou fail"]
pub struct Loader<M: Model> {
    inner: Arc<Inner<M>>,
    done: bool,
}

impl<M: Model> Loader<M> {
    /// Chegou o dado: `Ready`.
    pub fn set(mut self, data: M) {
        self.done = true;
        self.inner.set(data);
    }

    /// A busca terminou e não há dado (sem sessão): `Empty`.
    pub fn empty(mut self) {
        self.done = true;
        self.inner.clear();
    }

    /// A busca falhou (rede, servidor): `Failed`.
    pub fn fail(mut self, msg: impl Into<String>) {
        self.done = true;
        self.inner.fail(msg.into());
    }
}

impl<M: Model> Drop for Loader<M> {
    fn drop(&mut self) {
        if !self.done {
            self.inner.fail("interrompido".into());
        }
    }
}

/// Remove o listener quando é dropado.
pub struct AtomGuard<M: Model> {
    inner: Weak<Inner<M>>,
    listener_id: u64,
}

impl<M: Model> Drop for AtomGuard<M> {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.upgrade() {
            inner
                .state
                .lock()
                .unwrap()
                .listeners
                .retain(|l| l.id != self.listener_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use AtomStatus::*;

    struct Admin {
        name: String,
        verified: bool,
    }

    #[derive(Clone, Debug, PartialEq)]
    struct AdminRow {
        name: String,
        verified: bool,
        version: u64,
    }

    impl Model for Admin {
        type Row = AdminRow;
        fn to_row(&self, _id: &str, version: u64) -> AdminRow {
            AdminRow {
                name: self.name.clone(),
                verified: self.verified,
                version,
            }
        }
    }

    fn admin(name: &str) -> Admin {
        Admin {
            name: name.into(),
            verified: false,
        }
    }

    type Log = Arc<Mutex<Vec<Snapshot<AdminRow>>>>;

    fn spy(atom: &Atom<Admin>) -> (Log, AtomGuard<Admin>) {
        let log: Log = Default::default();
        let l2 = log.clone();
        let guard = atom.listen(move |r| {
            l2.lock().unwrap().push(r);
            true
        });
        (log, guard)
    }

    fn statuses(log: &Log) -> Vec<AtomStatus> {
        log.lock().unwrap().iter().map(|s| s.status).collect()
    }

    #[test]
    fn starts_loading_so_the_ui_waits() {
        let atom = Atom::<Admin>::new();
        let (log, _g) = spy(&atom);
        assert_eq!(statuses(&log), vec![Loading]);
        assert_eq!(log.lock().unwrap()[0].value, None);
    }

    #[test]
    fn login_success_flow() {
        let atom = Atom::new();
        let (log, _g) = spy(&atom);
        let load = atom.begin(); // já está Loading: sem evento novo
        assert_eq!(statuses(&log), vec![Loading]);

        load.set(admin("ana"));
        assert_eq!(statuses(&log), vec![Loading, Ready]);
        let last = log.lock().unwrap().last().unwrap().clone();
        assert_eq!(last.value.unwrap().name, "ana");
        assert_eq!(last.error, None);
    }

    #[test]
    fn no_session_goes_to_empty() {
        let atom = Atom::<Admin>::new();
        let (log, _g) = spy(&atom);
        atom.begin().empty();
        assert_eq!(statuses(&log), vec![Loading, Empty]);
        assert_eq!(atom.get(), None);
    }

    #[test]
    fn failure_carries_message() {
        let atom = Atom::<Admin>::new();
        let (log, _g) = spy(&atom);
        atom.begin().fail("sem rede");
        let last = log.lock().unwrap().last().unwrap().clone();
        assert_eq!((last.status, last.error), (Failed, Some("sem rede".into())));
    }

    #[test]
    fn dropped_loader_does_not_leave_loading_forever() {
        let atom = Atom::<Admin>::new();
        {
            let _load = atom.begin();
        }
        let snap = atom.snapshot();
        assert_eq!(snap.status, Failed);
        assert_eq!(snap.error.as_deref(), Some("interrompido"));
    }

    #[test]
    fn refresh_keeps_value_and_retry_after_failure_goes_back_to_loading() {
        let atom = Atom::new();
        atom.set(admin("ana"));
        let (log, _g) = spy(&atom);

        let load = atom.begin();
        assert_eq!(atom.snapshot().status, Refreshing);
        assert_eq!(atom.get().unwrap().name, "ana", "a tela mantém o dado");
        load.fail("timeout");
        assert_eq!(atom.snapshot().status, Failed);
        assert!(atom.get().is_some(), "o dado antigo continua");
        assert_eq!(statuses(&log), vec![Ready, Refreshing, Failed]);

        let atom2 = Atom::<Admin>::new();
        atom2.begin().fail("x");
        let _retry = atom2.begin(); // tentar de novo (o Loader precisa continuar vivo)
        assert_eq!(atom2.snapshot().status, Loading);
        assert_eq!(atom2.snapshot().error, None);
    }

    #[test]
    fn clear_is_logout() {
        let atom = Atom::new();
        atom.set(admin("ana"));
        let (log, _g) = spy(&atom);
        assert!(atom.clear());
        assert!(!atom.clear(), "já vazio");
        assert_eq!(statuses(&log), vec![Ready, Empty], "segundo clear sem evento");
        assert!(!atom.is_set());
    }

    #[test]
    fn mutate_bumps_version_only_when_changed() {
        let atom = Atom::new();
        assert!(!atom.mutate(|d: &mut Admin| {
            d.verified = true;
            true
        }), "vazio: nada a alterar");

        atom.set(admin("ana"));
        let (log, _g) = spy(&atom);

        assert!(!atom.mutate(|_| false));
        assert_eq!(log.lock().unwrap().len(), 1, "sem mudança, sem evento");

        assert!(atom.mutate(|d| {
            d.verified = true;
            true
        }));
        let row = atom.get().unwrap();
        assert!(row.verified);
        assert_eq!(row.version, 2);
        assert_eq!(atom.snapshot().status, Ready);
    }

    #[test]
    fn dropping_guard_stops_delivery() {
        let atom = Atom::new();
        let (log, guard) = spy(&atom);
        assert_eq!(atom.listener_count(), 1);
        drop(guard);
        assert_eq!(atom.listener_count(), 0);
        atom.set(admin("ana"));
        assert_eq!(log.lock().unwrap().len(), 1, "só o estado inicial");
    }

    #[test]
    fn listener_returning_false_is_removed() {
        let atom = Atom::new();
        let _g = atom.listen(|_| false);
        assert_eq!(atom.listener_count(), 0, "cancelado já no estado inicial");

        let n = Arc::new(Mutex::new(0));
        let n2 = n.clone();
        let _g2 = atom.listen(move |_| {
            let mut n = n2.lock().unwrap();
            *n += 1;
            *n < 2 // aceita o inicial, recusa o primeiro evento
        });
        atom.set(admin("ana"));
        assert_eq!(atom.listener_count(), 0);
        atom.set(admin("bia"));
        assert_eq!(*n.lock().unwrap(), 2);
    }

    #[test]
    fn concurrent_mutations_all_count() {
        let atom = Arc::new(Atom::new());
        atom.set(admin("0"));
        let (log, _g) = spy(&atom);
        let hs: Vec<_> = (0..8)
            .map(|_| {
                let a = atom.clone();
                std::thread::spawn(move || {
                    for _ in 0..100 {
                        a.mutate(|d| {
                            d.name.push('x');
                            true
                        });
                    }
                })
            })
            .collect();
        hs.into_iter().for_each(|h| h.join().unwrap());

        let versions: Vec<u64> = log
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.value.as_ref().unwrap().version)
            .collect();
        assert_eq!(versions.len(), 801);
        assert!(versions.windows(2).all(|w| w[0] < w[1]), "ordem crescente");
    }
}
